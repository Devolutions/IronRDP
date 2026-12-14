using Avalonia;
using Avalonia.Controls;
using Avalonia.Input;
using Avalonia.Interactivity;
using Avalonia.Markup.Xaml;
using Avalonia.Media.Imaging;
using Avalonia.Platform;
using Avalonia.Threading;
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.CompilerServices;
using System.Threading;
using System.Threading.Tasks;
using Image = Avalonia.Controls.Image;

namespace Devolutions.IronRdp.AvaloniaExample;

public partial class MainWindow : Window, IRdpClientListener
{
    private const int WheelUnitsPerNotch = 120;

    private readonly RendererModel _model = new();
    private readonly object _frameLock = new();

    private Image? _imageControl;
    private RdpClient? _client;
    private Thread? _eventThread;
    private volatile bool _stopping;

    private uint[]? _frameBuffer;
    private int _desktopWidth;
    private int _desktopHeight;
    private bool _hasDirtyRect;
    private int _dirtyLeft;
    private int _dirtyTop;
    private int _dirtyRight;
    private int _dirtyBottom;
    private bool _presentScheduled;

    private WriteableBitmap? _cursorBitmap;
    private Cursor? _customCursor;
    private ushort _lastRequestedWidth;
    private ushort _lastRequestedHeight;

    public MainWindow()
    {
        InitializeComponent();
        DataContext = _model;

        Opened += OnOpened;
        Deactivated += (_, _) => TrySendInput(static c => c.ReleaseAllKeys());
        Closing += (_, _) => StopClient();
    }

    private void InitializeComponent() => AvaloniaXamlLoader.Load(this);

    private void OnOpened(object? sender, EventArgs e)
    {
        Log.InitWithEnv();
        WindowState = WindowState.Maximized;

        _imageControl = this.FindControl<Image>("RdpImage")
            ?? throw new InvalidOperationException("RdpImage control not found");
        _imageControl.SizeChanged += OnImageSizeChanged;

        var username = Environment.GetEnvironmentVariable("IRONRDP_USERNAME");
        var password = Environment.GetEnvironmentVariable("IRONRDP_PASSWORD");
        var domain = Environment.GetEnvironmentVariable("IRONRDP_DOMAIN");
        var server = Environment.GetEnvironmentVariable("IRONRDP_SERVER");
        var portEnv = Environment.GetEnvironmentVariable("IRONRDP_PORT");
        var strictCert = Environment.GetEnvironmentVariable("IRONRDP_STRICT_CERT") == "1";

        var gatewayUrl = Environment.GetEnvironmentVariable("IRONRDP_GATEWAY_URL");
        var gatewayToken = Environment.GetEnvironmentVariable("IRONRDP_GATEWAY_TOKEN");
        var tokengenUrl = Environment.GetEnvironmentVariable("IRONRDP_TOKENGEN_URL");

        if (string.IsNullOrEmpty(username) || password is null || string.IsNullOrEmpty(server))
        {
            var message = "Set IRONRDP_SERVER, IRONRDP_USERNAME, and IRONRDP_PASSWORD environment variables.";
            Trace.TraceError(message);
            _model.Status = message;
            return;
        }

        if (server.Contains(':'))
        {
            var message = $"IRONRDP_SERVER must be a host or IP only, not '{server}'. Use IRONRDP_PORT for the port.";
            Trace.TraceError(message);
            _model.Status = message;
            return;
        }

        int port = 3389;
        if (!string.IsNullOrEmpty(portEnv) && (!int.TryParse(portEnv, out port) || port <= 0 || port > 65535))
        {
            var message = $"IRONRDP_PORT must be a valid port (1-65535), got '{portEnv}'.";
            Trace.TraceError(message);
            _model.Status = message;
            return;
        }

        var (initialWidth, initialHeight) = ComputeDesktopSize(_imageControl.Bounds.Size);
        _model.Status = $"Connecting to {server}:{port}...";

        _ = ConnectAsync(
            server,
            port,
            username,
            password,
            domain,
            initialWidth,
            initialHeight,
            strictCert,
            gatewayUrl,
            gatewayToken,
            tokengenUrl);
    }

    private async Task ConnectAsync(
        string server,
        int port,
        string username,
        string password,
        string? domain,
        ushort width,
        ushort height,
        bool strictCert,
        string? gatewayUrl,
        string? gatewayToken,
        string? tokengenUrl)
    {
        try
        {
            using var properties = RdpPropertySet.New()
                .Set("full address", $"{server}:{port}")
                .Set("server port", port)
                .Set("username", username)
                .Set("ClearTextPassword", password)
                .Set("desktopwidth", width)
                .Set("desktopheight", height)
                .Set("redirectclipboard", true);

            if (!string.IsNullOrEmpty(domain))
            {
                properties.Set("domain", domain);
            }

            if (!string.IsNullOrEmpty(gatewayUrl))
            {
                if (string.IsNullOrEmpty(gatewayToken))
                {
                    using var tokenGen = new TokenGenerator(tokengenUrl ?? "http://localhost:8080");
                    gatewayToken = await tokenGen.GenerateRdpTlsToken(
                        dstHost: $"{server}:{port}",
                        proxyUser: string.IsNullOrEmpty(domain) ? username : $"{username}@{domain}",
                        proxyPassword: password,
                        destUser: username,
                        destPassword: password);
                }

                properties
                    .Set("ironrdp_rdcleanpathurl", gatewayUrl)
                    .Set("ironrdp_rdcleanpathtoken", gatewayToken);
            }

            var certValidation = strictCert
                ? CertificateValidationMode.Strict
                : CertificateValidationMode.DangerouslyAcceptInvalidCertificate;

            // clipboardListener: null uses ironrdp-client's native OS clipboard backend (WinClipboard on Windows).
            var client = RdpClient.Connect(properties, this, clipboardListener: null, certValidation);
            if (_stopping)
            {
                client.Dispose();
                return;
            }

            _client = client;
            _eventThread = new Thread(RunEventLoop)
            {
                Name = "ironrdp-avalonia-events",
                IsBackground = true,
            };
            _eventThread.Start(client);
        }
        catch (Exception ex)
        {
            Trace.TraceError($"Connection setup failed: {ex}");
            _model.Status = $"Connection failed: {ex.Message}";
        }
    }

    private void RunEventLoop(object? state)
    {
        var client = (RdpClient)state!;
        try
        {
            while (!_stopping && client.IsRunning)
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
            }
            client.PollEvents();
        }
        catch (ObjectDisposedException) { }
        catch (Exception ex)
        {
            Trace.TraceError($"Event loop error: {ex}");
            Dispatcher.UIThread.Post(() => _model.Status = $"Event error: {ex.Message}");
        }
    }

    private void StopClient()
    {
        _stopping = true;
        var client = Interlocked.Exchange(ref _client, null);
        if (client is not null)
        {
            try { client.ForceClose(); } catch { }
        }

        var thread = Interlocked.Exchange(ref _eventThread, null);
        if (thread is not null && thread.IsAlive && !ReferenceEquals(thread, Thread.CurrentThread))
        {
            thread.Join(TimeSpan.FromSeconds(3));
        }

        client?.Dispose();
        DisposeCustomCursor();
    }

    // ── IRdpClientListener (invoked on _eventThread) ──────────────────────────

    void IRdpClientListener.OnConnected()
    {
        Dispatcher.UIThread.Post(() => _model.Status = "Connected");
    }

    void IRdpClientListener.OnDesktopSize(ushort width, ushort height)
    {
        Dispatcher.UIThread.Post(() => _model.Status = $"Connected ({width}x{height})");
    }

    void IRdpClientListener.OnDesktopUpdate(DesktopFrameUpdate update, ReadOnlySpan<uint> pixels)
    {
        int width = update.DesktopWidth;
        int height = update.DesktopHeight;
        int regionWidth = update.RegionWidth;
        int regionHeight = update.RegionHeight;
        if (width <= 0 || height <= 0 || regionWidth <= 0 || regionHeight <= 0)
        {
            return;
        }
        if (update.Left + regionWidth > width || update.Top + regionHeight > height)
        {
            return;
        }
        if (pixels.Length < regionWidth * regionHeight)
        {
            return;
        }

        bool schedulePresent;
        lock (_frameLock)
        {
            bool resized = _frameBuffer is null || _desktopWidth != width || _desktopHeight != height;
            if (resized)
            {
                _desktopWidth = width;
                _desktopHeight = height;
                _frameBuffer = new uint[width * height];
                _hasDirtyRect = true;
                _dirtyLeft = 0;
                _dirtyTop = 0;
                _dirtyRight = width - 1;
                _dirtyBottom = height - 1;
            }

            var buffer = _frameBuffer!;
            for (int y = 0; y < regionHeight; y++)
            {
                var srcRow = pixels.Slice(y * regionWidth, regionWidth);
                int dstOffset = (update.Top + y) * width + update.Left;
                for (int x = 0; x < regionWidth; x++)
                {
                    // ironrdp-client delivers 0x00RRGGBB; set opaque alpha for Bgra8888.
                    buffer[dstOffset + x] = srcRow[x] | 0xFF00_0000u;
                }
            }

            if (!_hasDirtyRect)
            {
                _hasDirtyRect = true;
                _dirtyLeft = update.Left;
                _dirtyTop = update.Top;
                _dirtyRight = update.Right;
                _dirtyBottom = update.Bottom;
            }
            else
            {
                if (update.Left < _dirtyLeft) _dirtyLeft = update.Left;
                if (update.Top < _dirtyTop) _dirtyTop = update.Top;
                if (update.Right > _dirtyRight) _dirtyRight = update.Right;
                if (update.Bottom > _dirtyBottom) _dirtyBottom = update.Bottom;
            }

            schedulePresent = !_presentScheduled;
            _presentScheduled = true;
        }

        if (schedulePresent)
        {
            Dispatcher.UIThread.Post(PresentFrame, DispatcherPriority.Render);
        }
    }

    void IRdpClientListener.OnPointerDefault()
    {
        Dispatcher.UIThread.Post(() =>
        {
            if (_imageControl is not null)
            {
                _imageControl.Cursor = Cursor.Default;
            }
            DisposeCustomCursor();
        });
    }

    void IRdpClientListener.OnPointerHidden()
    {
        Dispatcher.UIThread.Post(() =>
        {
            if (_imageControl is not null)
            {
                _imageControl.Cursor = new Cursor(StandardCursorType.None);
            }
            DisposeCustomCursor();
        });
    }

    void IRdpClientListener.OnPointerBitmap(PointerBitmapInfo info, ReadOnlySpan<byte> rgba)
    {
        if (info.Width == 0 || info.Height == 0 || rgba.Length < info.Width * info.Height * 4)
        {
            return;
        }

        var copy = rgba[..(info.Width * info.Height * 4)].ToArray();
        Dispatcher.UIThread.Post(() =>
        {
            if (_imageControl is null || _stopping)
            {
                return;
            }

            var bitmap = new WriteableBitmap(
                new PixelSize(info.Width, info.Height),
                new Vector(96, 96),
                Avalonia.Platform.PixelFormat.Rgba8888,
                AlphaFormat.Unpremul);

            using (var fb = bitmap.Lock())
            {
                unsafe
                {
                    int rowBytes = info.Width * 4;
                    for (int y = 0; y < info.Height; y++)
                    {
                        var src = new ReadOnlySpan<byte>(copy, y * rowBytes, rowBytes);
                        var dst = new Span<byte>((byte*)fb.Address + y * fb.RowBytes, rowBytes);
                        src.CopyTo(dst);
                    }
                }
            }

            var cursor = new Cursor(bitmap, new PixelPoint(info.HotspotX, info.HotspotY));
            _imageControl.Cursor = cursor;
            DisposeCustomCursor();
            _cursorBitmap = bitmap;
            _customCursor = cursor;
        });
    }

    void IRdpClientListener.OnConnectionFailure(string message)
    {
        Trace.TraceError($"RDP connection failure: {message}");
        Dispatcher.UIThread.Post(() => _model.Status = $"Connection failed: {message}");
    }

    void IRdpClientListener.OnTerminated(DisconnectReasonKind kind, string message)
    {
        Trace.TraceInformation($"RDP session terminated ({kind}): {message}");
        Dispatcher.UIThread.Post(() => _model.Status = $"Disconnected ({kind}): {message}");
    }

    // ── Frame presentation (UI thread) ────────────────────────────────────────

    private void PresentFrame()
    {
        if (_imageControl is null || _stopping)
        {
            return;
        }

        lock (_frameLock)
        {
            _presentScheduled = false;
            if (!_hasDirtyRect || _frameBuffer is null || _desktopWidth <= 0 || _desktopHeight <= 0)
            {
                return;
            }

            var targetSize = new PixelSize(_desktopWidth, _desktopHeight);
            var writable = _imageControl.Source as WriteableBitmap;
            if (writable is null || writable.PixelSize != targetSize)
            {
                writable = new WriteableBitmap(
                    targetSize,
                    new Vector(96, 96),
                    Avalonia.Platform.PixelFormat.Bgra8888,
                    AlphaFormat.Opaque);
                _imageControl.Source = writable;
                _dirtyLeft = 0;
                _dirtyTop = 0;
                _dirtyRight = _desktopWidth - 1;
                _dirtyBottom = _desktopHeight - 1;
            }

            int left = Math.Clamp(_dirtyLeft, 0, _desktopWidth - 1);
            int top = Math.Clamp(_dirtyTop, 0, _desktopHeight - 1);
            int right = Math.Clamp(_dirtyRight, left, _desktopWidth - 1);
            int bottom = Math.Clamp(_dirtyBottom, top, _desktopHeight - 1);
            int rowPixels = right - left + 1;

            using (var fb = writable.Lock())
            {
                unsafe
                {
                    for (int y = top; y <= bottom; y++)
                    {
                        var src = new ReadOnlySpan<uint>(_frameBuffer, y * _desktopWidth + left, rowPixels);
                        var dst = new Span<uint>((byte*)fb.Address + y * fb.RowBytes + left * 4, rowPixels);
                        src.CopyTo(dst);
                    }
                }
            }

            _hasDirtyRect = false;
        }

        _imageControl.InvalidateVisual();
    }

    private void DisposeCustomCursor()
    {
        _customCursor?.Dispose();
        _customCursor = null;
        _cursorBitmap?.Dispose();
        _cursorBitmap = null;
    }

    // ── Input & Resize (UI thread) ────────────────────────────────────────────

    private void OnImageSizeChanged(object? sender, SizeChangedEventArgs e)
    {
        var (width, height) = ComputeDesktopSize(e.NewSize);
        if (width == _lastRequestedWidth && height == _lastRequestedHeight)
        {
            return;
        }

        _lastRequestedWidth = width;
        _lastRequestedHeight = height;
        TrySendInput(c => c.Resize(width, height));
    }

    private void TrySendInput(System.Action<RdpClient> send)
    {
        var client = _client;
        if (client is null || _stopping)
        {
            return;
        }

        try
        {
            send(client);
        }
        catch (ObjectDisposedException) { }
        catch (IronRdpException ex)
        {
            Trace.TraceWarning($"Input send skipped: {ex.Message}");
        }
    }

    private void OnPointerMoved(object? sender, PointerEventArgs e)
    {
        if (_imageControl is null)
        {
            return;
        }

        var (x, y) = MapPointerPosition(e.GetPosition(_imageControl));
        TrySendInput(c => c.MoveMouse(x, y));
    }

    private void OnPointerPressed(object? sender, PointerPressedEventArgs e)
    {
        if (_imageControl is null)
        {
            return;
        }

        var (x, y) = MapPointerPosition(e.GetPosition(_imageControl));
        var button = MapMouseButton(e.GetCurrentPoint(_imageControl).Properties.PointerUpdateKind);
        TrySendInput(c =>
        {
            c.MoveMouse(x, y);
            if (button is { } b)
            {
                c.MouseDown(b);
            }
        });
    }

    private void OnPointerReleased(object? sender, PointerReleasedEventArgs e)
    {
        if (_imageControl is null)
        {
            return;
        }

        var (x, y) = MapPointerPosition(e.GetPosition(_imageControl));
        var button = MapMouseButton(e.GetCurrentPoint(_imageControl).Properties.PointerUpdateKind);
        TrySendInput(c =>
        {
            c.MoveMouse(x, y);
            if (button is { } b)
            {
                c.MouseUp(b);
            }
        });
    }

    private void OnPointerWheelChanged(object? sender, PointerWheelEventArgs e)
    {
        if (e.Delta.Y != 0)
        {
            short units = (short)Math.Clamp((int)Math.Round(e.Delta.Y * WheelUnitsPerNotch), short.MinValue, short.MaxValue);
            TrySendInput(c => c.ScrollVertical(units));
        }

        if (e.Delta.X != 0)
        {
            short units = (short)Math.Clamp((int)Math.Round(e.Delta.X * WheelUnitsPerNotch), short.MinValue, short.MaxValue);
            TrySendInput(c => c.ScrollHorizontal(units));
        }
    }

    private void OnKeyDown(object? sender, KeyEventArgs e)
    {
        var scancode = KeyCodeMapper.GetScancode(e.PhysicalKey);
        if (scancode is { } code)
        {
            TrySendInput(c => c.KeyDown(code));
            e.Handled = true;
        }
    }

    private void OnKeyUp(object? sender, KeyEventArgs e)
    {
        var scancode = KeyCodeMapper.GetScancode(e.PhysicalKey);
        if (scancode is { } code)
        {
            TrySendInput(c => c.KeyUp(code));
            e.Handled = true;
        }
    }

    public void OnDisconnectClick(object? sender, RoutedEventArgs e)
    {
        _model.Status = "Disconnecting...";
        TrySendInput(static c => c.Disconnect());
    }

    private (ushort X, ushort Y) MapPointerPosition(Point position)
    {
        int desktopWidth;
        int desktopHeight;
        lock (_frameLock)
        {
            desktopWidth = _desktopWidth;
            desktopHeight = _desktopHeight;
        }

        var bounds = _imageControl!.Bounds;
        if (desktopWidth <= 0 || desktopHeight <= 0 || bounds.Width <= 0 || bounds.Height <= 0)
        {
            return ((ushort)Math.Clamp(position.X, 0, ushort.MaxValue), (ushort)Math.Clamp(position.Y, 0, ushort.MaxValue));
        }

        double x = position.X * desktopWidth / bounds.Width;
        double y = position.Y * desktopHeight / bounds.Height;
        return (
            (ushort)Math.Clamp((int)Math.Round(x), 0, desktopWidth - 1),
            (ushort)Math.Clamp((int)Math.Round(y), 0, desktopHeight - 1));
    }

    private (ushort Width, ushort Height) ComputeDesktopSize(Size size)
    {
        double scale = RenderScaling > 0 ? RenderScaling : 1.0;
        double width = size.Width >= 200 ? size.Width * scale : 1280;
        double height = size.Height >= 200 ? size.Height * scale : 720;
        // MS-RDPEDISP requires even widths and dimensions in [200, 8192].
        int w = Math.Clamp((int)Math.Round(width), 200, 8192) & ~1;
        int h = Math.Clamp((int)Math.Round(height), 200, 8192);
        return ((ushort)w, (ushort)h);
    }

    private static MouseButtonType? MapMouseButton(PointerUpdateKind kind) => kind switch
    {
        PointerUpdateKind.LeftButtonPressed or PointerUpdateKind.LeftButtonReleased => MouseButtonType.Left,
        PointerUpdateKind.RightButtonPressed or PointerUpdateKind.RightButtonReleased => MouseButtonType.Right,
        PointerUpdateKind.MiddleButtonPressed or PointerUpdateKind.MiddleButtonReleased => MouseButtonType.Middle,
        PointerUpdateKind.XButton1Pressed or PointerUpdateKind.XButton1Released => MouseButtonType.X1,
        PointerUpdateKind.XButton2Pressed or PointerUpdateKind.XButton2Released => MouseButtonType.X2,
        _ => null,
    };
}

public sealed class RendererModel : INotifyPropertyChanged
{
    private string _status = "Idle";

    public string Status
    {
        get => _status;
        set
        {
            if (_status != value)
            {
                _status = value;
                OnPropertyChanged();
            }
        }
    }

    public event PropertyChangedEventHandler? PropertyChanged;

    private void OnPropertyChanged([CallerMemberName] string? propertyName = null) =>
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(propertyName));
}
