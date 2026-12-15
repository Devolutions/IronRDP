using System.Text;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp;

/// <summary>
/// Well-known Windows / MS-RDPECLIP standard clipboard format identifiers.
/// </summary>
public static class RdpClipboardFormats
{
    public const uint Text = 1;
    public const uint Dib = 8;
    public const uint UnicodeText = 13;
}

/// <summary>
/// A clipboard format advertised by either endpoint.
/// </summary>
public readonly record struct RdpClipboardFormat(uint Id, string? Name = null);

/// <summary>
/// High-level event callbacks delivered on the thread calling <see cref="RdpClient.PollEvents"/>
/// or <see cref="RdpClient.WaitAndPollEvents"/>.
/// </summary>
/// <remarks>
/// <para>
/// <paramref name="pixels"/> and <paramref name="rgba"/> are zero-copy views into Rust memory
/// and are valid only for the duration of the callback.
/// </para>
/// <para>
/// Throw <see cref="CallbackException"/> with <see cref="CallbackError.Cancelled"/> or
/// <see cref="CallbackError.Failed"/> to abort polling with a specific error code.
/// </para>
/// </remarks>
public interface IRdpClientListener
{
    void OnConnected() { }
    void OnDesktopSize(ushort width, ushort height) { }
    void OnDesktopUpdate(DesktopFrameUpdate update, ReadOnlySpan<uint> pixels) { }
    void OnPointerDefault() { }
    void OnPointerHidden() { }
    void OnPointerPosition(ushort x, ushort y) { }
    void OnPointerBitmap(PointerBitmapInfo info, ReadOnlySpan<byte> rgba) { }
    void OnServerRedirected(string target) { }
    void OnKeyboardIndicators(ushort ledFlags) { }
    void OnConnectionFailure(string message) { }
    void OnTerminated(DisconnectReasonKind kind, string message) { }
}

/// <summary>
/// High-level clipboard callbacks delivered on the thread calling <see cref="RdpClient.PollEvents"/>
/// or <see cref="RdpClient.WaitAndPollEvents"/> when managed clipboard mode is enabled.
/// </summary>
public interface IRdpClipboardListener
{
    void OnReady() { }
    void OnRequestFormatList() { }
    void OnFormatListResponse(bool accepted) { }
    void OnRemoteCopy(IReadOnlyList<RdpClipboardFormat> formats) { }
    void OnFormatDataRequest(uint formatId) { }
    void OnFormatDataResponse(bool isError, ReadOnlySpan<byte> data) { }
}

/// <summary>
/// Outbound clipboard operations for an active <see cref="RdpClient"/> session.
/// </summary>
public sealed class RdpClientClipboard
{
    private readonly RdpClientSession _session;
    private readonly object _sessionLock;

    internal RdpClientClipboard(RdpClientSession session, object sessionLock)
    {
        _session = session;
        _sessionLock = sessionLock;
    }

    public void CopyText()
    {
        lock (_sessionLock) _session.ClipboardCopyUnicodeText();
    }

    public void CopyFormats(params RdpClipboardFormat[] formats) =>
        CopyFormats((IEnumerable<RdpClipboardFormat>)formats);

    public void CopyFormats(IEnumerable<RdpClipboardFormat> formats)
    {
        ArgumentNullException.ThrowIfNull(formats);
        using var list = ClipboardFormatList.New();
        foreach (var format in formats)
        {
            if (string.IsNullOrEmpty(format.Name))
            {
                list.AddFormat(format.Id);
            }
            else
            {
                list.AddNamedFormat(format.Id, format.Name);
            }
        }
        lock (_sessionLock) _session.ClipboardCopyFormats(list);
    }

    public void RequestText()
    {
        lock (_sessionLock) _session.ClipboardRequestFormatData(RdpClipboardFormats.UnicodeText);
    }

    public void RequestFormatData(uint formatId)
    {
        lock (_sessionLock) _session.ClipboardRequestFormatData(formatId);
    }

    public void SubmitText(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        var encoded = EncodeUnicodeText(text);
        lock (_sessionLock) _session.ClipboardSubmitFormatData(encoded);
    }

    public void SubmitFormatData(ReadOnlySpan<byte> data)
    {
        var copy = data.ToArray();
        lock (_sessionLock) _session.ClipboardSubmitFormatData(copy);
    }

    public void SubmitFormatData(byte[] data)
    {
        ArgumentNullException.ThrowIfNull(data);
        lock (_sessionLock) _session.ClipboardSubmitFormatData(data);
    }

    public void SubmitFormatDataError()
    {
        lock (_sessionLock) _session.ClipboardSubmitFormatDataError();
    }

    /// <summary>
    /// Encodes a .NET string as null-terminated UTF-16LE bytes for <c>CF_UNICODETEXT</c>.
    /// </summary>
    public static byte[] EncodeUnicodeText(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        var byteCount = Encoding.Unicode.GetByteCount(text);
        var bytes = new byte[byteCount + 2];
        Encoding.Unicode.GetBytes(text, bytes);
        return bytes;
    }

    /// <summary>
    /// Decodes a <c>CF_UNICODETEXT</c> payload (null-terminated UTF-16LE) into a .NET string.
    /// </summary>
    public static string DecodeUnicodeText(ReadOnlySpan<byte> data)
    {
        if (data.IsEmpty)
        {
            return string.Empty;
        }

        // Trim any trailing odd byte and stop at the first UTF-16 NUL terminator.
        int evenLength = data.Length & ~1;
        int end = evenLength;
        for (int i = 0; i < evenLength; i += 2)
        {
            if (data[i] == 0 && data[i + 1] == 0)
            {
                end = i;
                break;
            }
        }

        return Encoding.Unicode.GetString(data[..end]);
    }
}

/// <summary>
/// High-level .NET RDP client backed by Rust's <c>ironrdp-client</c> engine.
/// </summary>
/// <remarks>
/// Rust owns the connection lifecycle, TLS, channels, and background Tokio runtime thread.
/// .NET configures the session via <see cref="RdpPropertySet"/>, sends mouse/keyboard/clipboard
/// actions, and drains zero-copy frame and clipboard callbacks on its owner thread.
/// </remarks>
public sealed class RdpClient : IDisposable
{
    private readonly RdpClientSession _session;
    private readonly RdpClientEventReceiver _receiver;
    private readonly EventHandlerAdapter _eventAdapter;
    private readonly ClipboardHandlerAdapter? _clipboardAdapter;
    private readonly object _sessionLock = new();
    private volatile bool _disposed;

    public RdpClientClipboard Clipboard { get; }

    public bool IsRunning
    {
        get
        {
            lock (_sessionLock)
            {
                return !_disposed && _session.IsRunning;
            }
        }
    }

    private RdpClient(
        RdpClientSession session,
        RdpClientEventReceiver receiver,
        IRdpClientListener listener,
        IRdpClipboardListener? clipboardListener)
    {
        _session = session;
        _receiver = receiver;
        _eventAdapter = new EventHandlerAdapter(listener);
        _clipboardAdapter = clipboardListener is not null ? new ClipboardHandlerAdapter(clipboardListener) : null;
        Clipboard = new RdpClientClipboard(session, _sessionLock);
    }

    /// <summary>
    /// Connects to an RDP server configured by <paramref name="properties"/>.
    /// </summary>
    /// <remarks>
    /// When <paramref name="clipboardListener"/> is provided, clipboard events are routed to it
    /// instead of the native OS clipboard backend.
    /// </remarks>
    public static RdpClient Connect(
        RdpPropertySet properties,
        IRdpClientListener listener,
        IRdpClipboardListener? clipboardListener = null,
        CertificateValidationMode certificateValidation = CertificateValidationMode.Strict)
    {
        ArgumentNullException.ThrowIfNull(properties);
        ArgumentNullException.ThrowIfNull(listener);

        var options = new RdpClientOptions
        {
            CertificateValidation = certificateValidation,
            ManagedClipboard = clipboardListener is not null,
        };

        var session = RdpClientSession.Connect(properties, options);
        try
        {
            var receiver = session.TakeEventReceiver();
            return new RdpClient(session, receiver, listener, clipboardListener);
        }
        catch
        {
            session.Dispose();
            throw;
        }
    }

    public void MoveMouse(ushort x, ushort y) { lock (_sessionLock) _session.MouseMove(x, y); }

    public void MouseDown(MouseButtonType button) { lock (_sessionLock) _session.MouseDown(button); }

    public void MouseUp(MouseButtonType button) { lock (_sessionLock) _session.MouseUp(button); }

    public void ScrollVertical(short rotationUnits) { lock (_sessionLock) _session.ScrollVertical(rotationUnits); }

    public void ScrollHorizontal(short rotationUnits) { lock (_sessionLock) _session.ScrollHorizontal(rotationUnits); }

    public void KeyDown(ushort scancode, bool extended = false) { lock (_sessionLock) _session.KeyDown(scancode, extended); }

    public void KeyUp(ushort scancode, bool extended = false) { lock (_sessionLock) _session.KeyUp(scancode, extended); }

    public void UnicodeKey(char ch, bool pressed) { lock (_sessionLock) _session.UnicodeKey(ch, pressed); }

    public void ReleaseAllKeys() { lock (_sessionLock) _session.ReleaseAllKeys(); }

    public void Resize(ushort width, ushort height, uint scaleFactor = 100)
    {
        lock (_sessionLock) _session.Resize(width, height, scaleFactor);
    }

    /// <summary>
    /// Dispatches all currently queued session and clipboard events on the calling thread.
    /// </summary>
    public int PollEvents()
    {
        int count = checked((int)_receiver.PollEvents(_eventAdapter));
        if (_clipboardAdapter is not null)
        {
            count += checked((int)_receiver.PollClipboardEvents(_clipboardAdapter));
        }
        return count;
    }

    /// <summary>
    /// Waits up to <paramref name="timeout"/> for events to arrive, then dispatches all queued
    /// session and clipboard events on the calling thread.
    /// </summary>
    public int WaitAndPollEvents(TimeSpan timeout)
    {
        uint timeoutMs = timeout <= TimeSpan.Zero
            ? 0u
            : (uint)Math.Min(timeout.TotalMilliseconds, uint.MaxValue);
        _receiver.WaitEvents(timeoutMs);
        return PollEvents();
    }

    /// <summary>
    /// Requests a graceful RDP disconnect (Shutdown Request PDU).
    /// </summary>
    public void Disconnect() { lock (_sessionLock) _session.RequestGracefulClose(); }

    /// <summary>
    /// Requests immediate cancellation of the connection attempt or active session.
    /// </summary>
    public void ForceClose() { lock (_sessionLock) _session.RequestClose(); }

    public void Dispose()
    {
        lock (_sessionLock)
        {
            if (_disposed)
            {
                return;
            }

            _disposed = true;
            _session.Dispose();
        }
        _receiver.Dispose();
    }

    private sealed class EventHandlerAdapter : RdpClientEventHandler
    {
        private readonly IRdpClientListener _listener;

        internal EventHandlerAdapter(IRdpClientListener listener)
        {
            _listener = listener;
        }

        public DiplomatVoid OnConnected()
        {
            _listener.OnConnected();
            return default;
        }

        public DiplomatVoid OnDesktopSize(ushort width, ushort height)
        {
            _listener.OnDesktopSize(width, height);
            return default;
        }

        public DiplomatVoid OnDesktopUpdate(DesktopFrameUpdate update, ReadOnlySpan<uint> pixels)
        {
            _listener.OnDesktopUpdate(update, pixels);
            return default;
        }

        public DiplomatVoid OnPointerDefault()
        {
            _listener.OnPointerDefault();
            return default;
        }

        public DiplomatVoid OnPointerHidden()
        {
            _listener.OnPointerHidden();
            return default;
        }

        public DiplomatVoid OnPointerPosition(ushort x, ushort y)
        {
            _listener.OnPointerPosition(x, y);
            return default;
        }

        public DiplomatVoid OnPointerBitmap(PointerBitmapInfo info, ReadOnlySpan<byte> rgba)
        {
            _listener.OnPointerBitmap(info, rgba);
            return default;
        }

        public DiplomatVoid OnServerRedirected(DiplomatUtf8Span target)
        {
            _listener.OnServerRedirected(target.ToString());
            return default;
        }

        public DiplomatVoid OnKeyboardIndicators(ushort ledFlags)
        {
            _listener.OnKeyboardIndicators(ledFlags);
            return default;
        }

        public DiplomatVoid OnConnectionFailure(DiplomatUtf8Span message)
        {
            _listener.OnConnectionFailure(message.ToString());
            return default;
        }

        public DiplomatVoid OnTerminated(DisconnectReasonKind kind, DiplomatUtf8Span message)
        {
            _listener.OnTerminated(kind, message.ToString());
            return default;
        }
    }

    private sealed class ClipboardHandlerAdapter : RdpClipboardHandler
    {
        private readonly IRdpClipboardListener _listener;
        private List<RdpClipboardFormat>? _pendingRemoteFormats;

        internal ClipboardHandlerAdapter(IRdpClipboardListener listener)
        {
            _listener = listener;
        }

        public DiplomatVoid OnReady()
        {
            _listener.OnReady();
            return default;
        }

        public DiplomatVoid OnRequestFormatList()
        {
            _listener.OnRequestFormatList();
            return default;
        }

        public DiplomatVoid OnFormatListResponse(bool accepted)
        {
            _listener.OnFormatListResponse(accepted);
            return default;
        }

        public DiplomatVoid OnRemoteCopyStart(uint formatCount)
        {
            _pendingRemoteFormats = new List<RdpClipboardFormat>(checked((int)Math.Min(formatCount, 1024u)));
            return default;
        }

        public DiplomatVoid OnRemoteFormat(uint formatId, DiplomatUtf8Span name)
        {
            _pendingRemoteFormats ??= new List<RdpClipboardFormat>();
            string? formatName = name.IsEmpty ? null : name.ToString();
            _pendingRemoteFormats.Add(new RdpClipboardFormat(formatId, formatName));
            return default;
        }

        public DiplomatVoid OnRemoteCopyEnd()
        {
            var formats = _pendingRemoteFormats ?? new List<RdpClipboardFormat>();
            _pendingRemoteFormats = null;
            _listener.OnRemoteCopy(formats);
            return default;
        }

        public DiplomatVoid OnFormatDataRequest(uint formatId)
        {
            _listener.OnFormatDataRequest(formatId);
            return default;
        }

        public DiplomatVoid OnFormatDataResponse(bool isError, ReadOnlySpan<byte> data)
        {
            _listener.OnFormatDataResponse(isError, data);
            return default;
        }
    }
}
