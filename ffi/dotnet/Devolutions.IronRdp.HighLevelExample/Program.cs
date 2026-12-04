using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using Devolutions.IronRdp;

if (args.Contains("--self-test"))
{
    SelfTest();
    await CertificateSelfTest();
    await RawTransportSelfTest();
    await KdcHttpSelfTest();
    return;
}

string host = Environment.GetEnvironmentVariable("IRONRDP_SERVER")
    ?? throw new InvalidOperationException("Set IRONRDP_SERVER");
string username = Environment.GetEnvironmentVariable("IRONRDP_USERNAME")
    ?? throw new InvalidOperationException("Set IRONRDP_USERNAME");
string password = Environment.GetEnvironmentVariable("IRONRDP_PASSWORD")
    ?? throw new InvalidOperationException("Set IRONRDP_PASSWORD");
ushort port = ushort.Parse(Environment.GetEnvironmentVariable("IRONRDP_PORT") ?? "3389");
using var stop = new CancellationTokenSource();
Console.CancelKeyPress += (_, e) => { e.Cancel = true; stop.Cancel(); };
await using var transport = Enabled("IRONRDP_RAW_TRANSPORT")
    ? await RawTransportPump.ConnectAsync(host, port, stop.Token)
    : null;
string? kdcUrl = Environment.GetEnvironmentVariable("IRONRDP_KDC_PROXY_URL");
await using var kdc = kdcUrl is null ? null : new KdcPump(kdcUrl);
using var options = HighLevelOptions.New();
if (transport is not null) options.RawTransport(transport.LocalAddress);
options.KdcForwarding(kdc is not null);
if (Enabled("IRONRDP_CERTIFICATE_PROMPT")) options.CertificateTrust(30000);
options.DesktopUpdates(Enabled("IRONRDP_DIRTY_UPDATES"));
options.Audio(Enabled("IRONRDP_AUDIO"), Enabled("IRONRDP_MICROPHONE"), "", "");
if (Enabled("IRONRDP_CAMERAS")) options.Cameras(true);
if (Enabled("IRONRDP_WEBAUTHN")) options.Webauthn(true, 0);
if (Environment.GetEnvironmentVariable("IRONRDP_DRIVE_PATH") is { } drivePath)
    options.AddDrive("Shared", drivePath, readOnly: true);
using var session = HighLevelSession.ConnectWithOptions(host, port, username, password, 1024, 768, options);
var input = InputDatabase.New();
bool saved = false;
bool closing = false;
uint[] framebuffer = [];
ushort framebufferWidth = 0, framebufferHeight = 0;
Stopwatch? shutdownTimer = null;

while (true)
{
    if (kdc is not null && !stop.IsCancellationRequested)
        kdc.Service(session);
    if (transport is not null && !stop.IsCancellationRequested)
    {
        try { await transport.ServiceAsync(session, stop.Token); }
        catch (OperationCanceledException) when (stop.IsCancellationRequested) { break; }
    }
    using var certificate = session.PollCertificateRequest();
    if (certificate is not null)
    {
        if (stop.IsCancellationRequested)
        {
            try { session.RespondCertificate(certificate.Id(), false); }
            catch (IronRdpException) { }
            break;
        }
        var der = new byte[checked((int)certificate.DerLen())];
        certificate.CopyDer(der);
        Console.WriteLine($"Certificate validation failed for {certificate.Endpoint()}: {certificate.Failure()}");
        Console.WriteLine($"Leaf SHA-256: {Convert.ToHexString(System.Security.Cryptography.SHA256.HashData(der))}");
        Console.Write("Trust this certificate for this handshake only? Type YES to approve: ");
        using var promptTimeout = CancellationTokenSource.CreateLinkedTokenSource(stop.Token);
        promptTimeout.CancelAfter(TimeSpan.FromSeconds(25));
        string? answer = null;
        try { answer = await Console.In.ReadLineAsync(promptTimeout.Token); }
        catch (OperationCanceledException) { }
        try { session.RespondCertificate(certificate.Id(), answer == "YES" && !stop.IsCancellationRequested); }
        catch (IronRdpException) { Console.WriteLine("Certificate request expired or was cancelled"); }
        if (stop.IsCancellationRequested) break;
    }
    if (stop.IsCancellationRequested && !closing)
    {
        session.RequestGracefulClose();
        closing = true;
        shutdownTimer = Stopwatch.StartNew();
    }
    if (shutdownTimer?.Elapsed > TimeSpan.FromSeconds(5)) break;
    using var evt = session.Poll(transport is null ? 100u : 5u);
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
        case HighLevelEventType.DesktopUpdate:
            var desktopWidth = evt.DesktopWidth();
            var desktopHeight = evt.DesktopHeight();
            if (desktopWidth != framebufferWidth || desktopHeight != framebufferHeight)
            {
                framebuffer = new uint[checked(desktopWidth * desktopHeight)];
                framebufferWidth = desktopWidth;
                framebufferHeight = desktopHeight;
            }
            evt.CopyDesktopUpdate(framebuffer, desktopWidth);
            Console.WriteLine($"Updated [{evt.DesktopLeft()},{evt.DesktopTop()}]-[{evt.DesktopRight()},{evt.DesktopBottom()}]");
            if (!saved)
            {
                SavePpm("desktop.ppm", desktopWidth, desktopHeight, framebuffer);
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

static async Task RawTransportSelfTest()
{
    // oracle: mutant bypass the supplied socket or fail to deliver EOF to the client
    using var deadline = new CancellationTokenSource(TimeSpan.FromSeconds(5));
    using var listener = new TcpListener(IPAddress.Loopback, 0);
    listener.Start();
    var port = checked((ushort)((IPEndPoint)listener.LocalEndpoint).Port);
    await using var transport = await RawTransportPump.ConnectAsync("127.0.0.1", port, deadline.Token);
    using var peer = await listener.AcceptTcpClientAsync(deadline.Token);
    using var options = HighLevelOptions.New();
    options.RawTransport(transport.LocalAddress);
    using var session = HighLevelSession.ConnectWithOptions("127.0.0.1", port, "user", "password", 32, 32, options);
    ExpectFailure(() => session.TransportRead([], 1));
    while (!peer.GetStream().DataAvailable)
    {
        deadline.Token.ThrowIfCancellationRequested();
        await transport.ServiceAsync(session, deadline.Token);
    }
    byte[] request = new byte[4096];
    if (await peer.GetStream().ReadAsync(request, deadline.Token) == 0)
        throw new Exception("Raw transport did not deliver negotiation bytes");
    peer.Close();
    while (true)
    {
        deadline.Token.ThrowIfCancellationRequested();
        await transport.ServiceAsync(session, deadline.Token);
        using var evt = session.Poll(1);
        if (evt?.EventType == HighLevelEventType.ConnectionFailure) break;
    }
    session.Close();
    Console.WriteLine("Loopback raw transport checks passed");
}

static async Task KdcHttpSelfTest()
{
    // oracle: mutant lose KDC bytes, accept HTTP errors, or ignore cancellation
    using var deadline = new CancellationTokenSource(TimeSpan.FromSeconds(5));
    using var listener = new TcpListener(IPAddress.Loopback, 0);
    listener.Start();
    int port = ((IPEndPoint)listener.LocalEndpoint).Port;
    var server = Task.Run(async () =>
    {
        for (int attempt = 0; attempt < 2; attempt++)
        {
            using var peer = await listener.AcceptTcpClientAsync(deadline.Token);
            NetworkStream stream = peer.GetStream();
            var header = new List<byte>();
            byte[] one = new byte[1];
            while (header.Count < 8192)
            {
                if (await stream.ReadAsync(one, deadline.Token) == 0) throw new Exception("Incomplete HTTP request");
                header.Add(one[0]);
                if (header.Count >= 4 && header.TakeLast(4).SequenceEqual(new byte[] { 13, 10, 13, 10 })) break;
            }
            if (!System.Text.Encoding.ASCII.GetString(header.ToArray()).Contains("Content-Length: 2", StringComparison.OrdinalIgnoreCase))
                throw new Exception("KDC request length was not preserved");
            var body = new byte[2];
            await stream.ReadExactlyAsync(body, deadline.Token);
            if (!body.SequenceEqual(new byte[] { 1, 2 })) throw new Exception("KDC request bytes changed");
            string response = attempt == 0
                ? "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK"
                : "HTTP/1.1 500 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            await stream.WriteAsync(System.Text.Encoding.ASCII.GetBytes(response), deadline.Token);
        }
    }, deadline.Token);
    await using var pump = new KdcPump($"http://127.0.0.1:{port}/kdc");
    var success = await pump.ForwardAsync([1, 2], deadline.Token);
    if (success.Response is null || !success.Response.SequenceEqual("OK"u8.ToArray()))
        throw new Exception("KDC response bytes changed");
    var failure = await pump.ForwardAsync([1, 2], deadline.Token);
    if (failure.Response is not null || failure.Cancelled) throw new Exception("HTTP failure was not reported");
    using var cancelled = new CancellationTokenSource();
    cancelled.Cancel();
    if (!(await pump.ForwardAsync([1, 2], cancelled.Token)).Cancelled)
        throw new Exception("KDC cancellation was not reported");
    await server;
    Console.WriteLine("Loopback KDC HTTP checks passed");
}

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

static async Task CertificateSelfTest()
{
    await CertificateHandshake("default");
    await CertificateHandshake("approve");
    await CertificateHandshake("reject");
    await CertificateHandshake("timeout");
    await CertificateHandshake("close");
    await CertificateHandshake("graceful");
    await CertificateHandshake("dispose");
    Console.WriteLine("Loopback certificate checks passed");
}

// oracle: strict verification first, explicit handshake-scoped approval, rejection on close or timeout
static async Task CertificateHandshake(string mode)
{
    using var key = System.Security.Cryptography.RSA.Create(2048);
    var builder = new System.Security.Cryptography.X509Certificates.CertificateRequest(
        "CN=localhost", key, System.Security.Cryptography.HashAlgorithmName.SHA256,
        System.Security.Cryptography.RSASignaturePadding.Pkcs1);
    using var serverCertificate = builder.CreateSelfSigned(
        DateTimeOffset.UtcNow.AddMinutes(-1), DateTimeOffset.UtcNow.AddHours(1));
    using var listener = new TcpListener(IPAddress.Loopback, 0);
    listener.Start();
    ushort port = checked((ushort)((IPEndPoint)listener.LocalEndpoint).Port);
    using var serverTimeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
    var server = Task.Run(async () =>
    {
        using var peer = await listener.AcceptTcpClientAsync(serverTimeout.Token);
        using var stream = peer.GetStream();
        var header = new byte[4];
        await stream.ReadExactlyAsync(header, serverTimeout.Token);
        var remaining = new byte[(header[2] << 8 | header[3]) - header.Length];
        await stream.ReadExactlyAsync(remaining, serverTimeout.Token);
        byte[] response = [3, 0, 0, 19, 14, 0xd0, 0, 0, 0, 0, 0, 2, 0, 8, 0, 2, 0, 0, 0];
        await stream.WriteAsync(response, serverTimeout.Token);
        using var tls = new System.Net.Security.SslStream(stream);
        try
        {
            await tls.AuthenticateAsServerAsync(
                new System.Net.Security.SslServerAuthenticationOptions { ServerCertificate = serverCertificate },
                serverTimeout.Token);
            return true;
        }
        catch (Exception error) when (error is System.Security.Authentication.AuthenticationException or IOException)
        {
            return false;
        }
    });

    using var options = HighLevelOptions.New();
    if (mode != "default") options.CertificateTrust(mode == "timeout" ? 1000u : 5000u);
    using var session = HighLevelSession.ConnectWithOptions("127.0.0.1", port, "user", "password", 32, 32, options);
    var elapsed = Stopwatch.StartNew();
    HighLevelCertificateRequest? request = null;
    bool failed = false;
    while (elapsed.Elapsed < TimeSpan.FromSeconds(5))
    {
        request = session.PollCertificateRequest();
        if (request is not null) break;
        using var evt = session.Poll(20);
        if (evt?.EventType == HighLevelEventType.ConnectionFailure)
        {
            failed = true;
            break;
        }
    }

    if (mode == "default")
    {
        if (!failed || request is not null) throw new Exception("Default trust accepted an untrusted certificate");
    }
    else
    {
        using (request ?? throw new Exception("Missing certificate request"))
        {
            var der = new byte[checked((int)request.DerLen())];
            request.CopyDer(der);
            if (!der.SequenceEqual(serverCertificate.RawData) || !request.Endpoint().Contains(port.ToString())
                || string.IsNullOrWhiteSpace(request.Failure()))
                throw new Exception("Certificate request payload mismatch");
            using var pending = session.Poll(30);
            if (pending is not null) throw new Exception("Unexpected event while certificate verification waits");
            if (mode == "close") session.Close();
            else if (mode == "graceful") session.RequestGracefulClose();
            else if (mode == "dispose") session.Dispose();
            else if (mode == "timeout") await Task.Delay(1200);
            else session.RespondCertificate(request.Id(), mode == "approve");
            if (mode != "dispose") ExpectFailure(() => session.RespondCertificate(request.Id(), true));
        }
    }
    bool accepted = await server.WaitAsync(TimeSpan.FromSeconds(5));
    if (accepted != (mode == "approve")) throw new Exception($"Unexpected TLS outcome for {mode}");
    if (mode != "dispose") session.Close();
}
