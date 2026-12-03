using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using Devolutions.IronRdp;

if (args.Contains("--self-test"))
{
    SelfTest();
    return;
}

string host = Environment.GetEnvironmentVariable("IRONRDP_SERVER")
    ?? throw new InvalidOperationException("Set IRONRDP_SERVER");
string username = Environment.GetEnvironmentVariable("IRONRDP_USERNAME")
    ?? throw new InvalidOperationException("Set IRONRDP_USERNAME");
string password = Environment.GetEnvironmentVariable("IRONRDP_PASSWORD")
    ?? throw new InvalidOperationException("Set IRONRDP_PASSWORD");
ushort port = ushort.Parse(Environment.GetEnvironmentVariable("IRONRDP_PORT") ?? "3389");
using var options = HighLevelOptions.New();
options.Audio(Enabled("IRONRDP_AUDIO"), Enabled("IRONRDP_MICROPHONE"), "", "");
if (Enabled("IRONRDP_CAMERAS")) options.Cameras(true);
if (Enabled("IRONRDP_WEBAUTHN")) options.Webauthn(true, 0);
if (Environment.GetEnvironmentVariable("IRONRDP_DRIVE_PATH") is { } drivePath)
    options.AddDrive("Shared", drivePath, readOnly: true);
using var session = HighLevelSession.ConnectWithOptions(host, port, username, password, 1024, 768, options);
var input = InputDatabase.New();
using var stop = new CancellationTokenSource();
bool saved = false;
bool closing = false;
Stopwatch? shutdownTimer = null;
Console.CancelKeyPress += (_, e) => { e.Cancel = true; stop.Cancel(); };

while (true)
{
    if (stop.IsCancellationRequested && !closing)
    {
        session.RequestGracefulClose();
        closing = true;
        shutdownTimer = Stopwatch.StartNew();
    }
    if (shutdownTimer?.Elapsed > TimeSpan.FromSeconds(5)) break;
    using var evt = session.Poll(100);
    if (evt is null) continue;

    switch (evt.EventType)
    {
        case HighLevelEventType.Connected:
            Console.WriteLine("Connected");
            session.SendInput(input.Apply(MousePosition.New(10, 10).AsMoveOperation()));
            session.Resize(1024, 768, 100);
            break;
        case HighLevelEventType.LoginComplete:
            Console.WriteLine("Login complete");
            break;
        case HighLevelEventType.RemoteSessionId:
            Console.WriteLine($"Remote session ID: {evt.RemoteSessionId()}");
            break;
        case HighLevelEventType.ServerRedirected:
            Console.WriteLine($"Redirected to {evt.Detail()}");
            break;
        case HighLevelEventType.PointerDefault:
        case HighLevelEventType.PointerHidden:
            Console.WriteLine($"Pointer: {evt.EventType}");
            break;
        case HighLevelEventType.PointerPosition:
            Console.WriteLine($"Pointer position: {evt.PointerX()}, {evt.PointerY()}");
            break;
        case HighLevelEventType.PointerBitmap:
            using (var pointer = evt.PointerBitmap())
                Console.WriteLine($"Pointer {pointer.Width}x{pointer.Height}, hotspot {pointer.HotspotX},{pointer.HotspotY}");
            break;
        case HighLevelEventType.ResizeFallback:
            Console.WriteLine($"Resize requires reconnect: {evt.ResizeFallbackReason()}");
            break;
        case HighLevelEventType.MonitorLayoutRejected:
            Console.WriteLine("Monitor layout rejected");
            break;
        case HighLevelEventType.Image:
            if (!saved)
            {
                var width = evt.ImageWidth();
                var height = evt.ImageHeight();
                var pixels = new uint[checked(width * height)];
                evt.CopyImage(pixels);
                SavePpm("desktop.ppm", width, height, pixels);
                Console.WriteLine($"Saved {width}x{height} desktop to desktop.ppm");
                saved = true;
            }
            break;
        case HighLevelEventType.ConnectionFailure:
            throw new InvalidOperationException($"{evt.FailureKind()}: {evt.Detail()}");
        case HighLevelEventType.Terminated:
            if (evt.DisconnectReason() == HighLevelDisconnectReason.Error)
                throw new InvalidOperationException($"{evt.FailureKind()}: {evt.Detail()}");
            Console.WriteLine($"{evt.DisconnectReason()}: {evt.Detail()}");
            return;
    }
}
session.Close();

static bool Enabled(string name) => Environment.GetEnvironmentVariable(name) == "1";

static void SavePpm(string path, int width, int height, uint[] pixels)
{
    using var file = File.Create(path);
    using var writer = new BinaryWriter(file);
    writer.Write(System.Text.Encoding.ASCII.GetBytes($"P6\n{width} {height}\n255\n"));
    foreach (uint pixel in pixels)
    {
        writer.Write((byte)(pixel >> 16));
        writer.Write((byte)(pixel >> 8));
        writer.Write((byte)pixel);
    }
}

static void SelfTest()
{
    // oracle: mutant block shutdown while negotiation is stalled
    using var options = HighLevelOptions.New();
    options.Audio(true, true, "", "");
    if (!OperatingSystem.IsWindows())
    {
        ExpectFailure(() => options.Cameras(true));
        ExpectFailure(() => options.Webauthn(true, 0));
        ExpectFailure(() => options.AddDrive("Shared", "C:\\", true));
    }
    using var listener = new TcpListener(IPAddress.Loopback, 0);
    listener.Start();
    ushort port = checked((ushort)((IPEndPoint)listener.LocalEndpoint).Port);
    using var session = HighLevelSession.ConnectWithOptions("127.0.0.1", port, "user", "password", 32, 32, options);
    using var accepted = listener.AcceptTcpClientAsync().WaitAsync(TimeSpan.FromSeconds(5)).GetAwaiter().GetResult();
    using var pending = session.Poll(1);
    if (pending is not null) throw new Exception("Stalled negotiation unexpectedly produced an event");
    var input = InputDatabase.New();
    session.SendInput(input.Apply(MousePosition.New(1, 1).AsMoveOperation()));
    ExpectFailure(() => session.Resize(0, 100, 100));
    session.Resize(100, 100, 100);
    session.RequestGracefulClose();
    var elapsed = Stopwatch.StartNew();
    session.Close();
    if (elapsed.Elapsed > TimeSpan.FromSeconds(5))
        throw new Exception("Close did not interrupt a stalled connection");
    ExpectFailure(() => session.Poll(1));
    ExpectFailure(() => session.RequestGracefulClose());

    // oracle: mutant discard a connection failure
    using var failing = HighLevelSession.Connect("127.0.0.1", port, "user", "password", 32, 32);
    using var peer = listener.AcceptTcpClientAsync().WaitAsync(TimeSpan.FromSeconds(5)).GetAwaiter().GetResult();
    peer.Close();
    elapsed.Restart();
    bool reported = false;
    while (elapsed.Elapsed < TimeSpan.FromSeconds(5))
    {
        using var evt = failing.Poll(100);
        if (evt?.EventType == HighLevelEventType.ConnectionFailure)
        {
            _ = evt.FailureKind();
            if (string.IsNullOrWhiteSpace(evt.Detail())) throw new Exception("Missing failure detail");
            reported = true;
            break;
        }
    }
    if (!reported) throw new Exception("Connection failure was not delivered");
    failing.Close();
    Console.WriteLine("Loopback lifecycle checks passed");
}

static void ExpectFailure(System.Action action)
{
    try { action(); }
    catch (IronRdpException) { return; }
    throw new Exception("Expected IronRdpException");
}
