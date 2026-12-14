using System.Buffers.Binary;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.Net;
using System.Net.Security;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text;

namespace Devolutions.IronRdp.Tests;

internal static class HighLevelClientTests
{
    private static readonly byte[] TpktX224ConfirmSelectingTls =
    [
        0x03, 0x00, 0x00, 0x13,
        0x0e, 0xd0, 0x00, 0x00, 0x12, 0x34, 0x00,
        0x02, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00,
    ];

    // MCS Connect Response with SKIP_CHANNELJOIN_SUPPORTED and 1 static channel: 1004 (drdynvc).
    private static readonly byte[] McsConnectResponseWithDrdynvc =
    [
        0x03, 0x00, 0x00, 0x6c, 0x02, 0xf0, 0x80, 0x7f, 0x66, 0x62, 0x0a, 0x01, 0x00, 0x02, 0x01, 0x00,
        0x30, 0x1a, 0x02, 0x01, 0x22, 0x02, 0x01, 0x03, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01, 0x02, 0x01,
        0x00, 0x02, 0x01, 0x01, 0x02, 0x03, 0x00, 0xff, 0xf8, 0x02, 0x01, 0x02, 0x04, 0x3e, 0x00, 0x05,
        0x00, 0x14, 0x7c, 0x00, 0x01, 0x36, 0x14, 0x00, 0x01, 0x01, 0x01, 0x00, 0x01, 0xc0, 0x00, 0x4d,
        0x63, 0x44, 0x6e, 0x28, 0x01, 0x0c, 0x10, 0x00, 0x04, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x08, 0x00, 0x00, 0x00, 0x03, 0x0c, 0x0c, 0x00, 0xeb, 0x03, 0x01, 0x00, 0xec, 0x03, 0x00, 0x00,
        0x02, 0x0c, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    // Same MCS Connect Response with 2 static channels: 1004 (drdynvc) and 1005 (cliprdr).
    private static readonly byte[] McsConnectResponseWithDrdynvcAndCliprdr =
    [
        0x03, 0x00, 0x00, 0x6c, 0x02, 0xf0, 0x80, 0x7f, 0x66, 0x62, 0x0a, 0x01, 0x00, 0x02, 0x01, 0x00,
        0x30, 0x1a, 0x02, 0x01, 0x22, 0x02, 0x01, 0x03, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01, 0x02, 0x01,
        0x00, 0x02, 0x01, 0x01, 0x02, 0x03, 0x00, 0xff, 0xf8, 0x02, 0x01, 0x02, 0x04, 0x3e, 0x00, 0x05,
        0x00, 0x14, 0x7c, 0x00, 0x01, 0x36, 0x14, 0x00, 0x01, 0x01, 0x01, 0x00, 0x01, 0xc0, 0x00, 0x4d,
        0x63, 0x44, 0x6e, 0x28, 0x01, 0x0c, 0x10, 0x00, 0x04, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x08, 0x00, 0x00, 0x00, 0x03, 0x0c, 0x0c, 0x00, 0xeb, 0x03, 0x02, 0x00, 0xec, 0x03, 0xed, 0x03,
        0x02, 0x0c, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    private static readonly byte[] McsAttachUserConfirm =
        [0x03, 0x00, 0x00, 0x0b, 0x02, 0xf0, 0x80, 0x2e, 0x00, 0x00, 0x06];

    private static readonly byte[] LicensingStatusValidClient =
    [
        0x03, 0x00, 0x00, 0x22, 0x02, 0xf0, 0x80, 0x68, 0x00, 0x01, 0x03, 0xeb, 0x70, 0x14, 0x80, 0x00,
        0x00, 0x00, 0xff, 0x03, 0x14, 0x00, 0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x04, 0x00,
        0x00, 0x00,
    ];

    private static readonly byte[] ServerDemandActive =
    [
        0x03, 0x00, 0x00, 0x24, 0x02, 0xf0, 0x80, 0x68, 0x00, 0x01, 0x03, 0xeb, 0x70, 0x16, 0x16, 0x00,
        0x11, 0x00, 0xea, 0x03, 0xea, 0x03, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
    ];

    private static readonly byte[] ServerFontMap =
    [
        0x03, 0x00, 0x00, 0x28, 0x02, 0xf0, 0x80, 0x68, 0x00, 0x01, 0x03, 0xeb, 0x70, 0x1a, 0x1a, 0x00,
        0x17, 0x00, 0xea, 0x03, 0xea, 0x03, 0x01, 0x00, 0x00, 0x02, 0x08, 0x00, 0x28, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
    ];

    internal static IEnumerable<(string Name, System.Action Run)> Cases()
    {
        yield return ("high-level RdpPropertySet stores, validates, and rejects invalid properties", () =>
        {
            using var props = RdpPropertySet.New();
            props.Set("full address", "127.0.0.1:3389")
                .Set("username", "alice")
                .Set("ClearTextPassword", "secret")
                .Set("desktopwidth", 800)
                .Set("desktopheight", 600)
                .Set("redirectclipboard", true);

            True(props.Contains("full address"), "full address present");
            Equal("127.0.0.1:3389", props.GetString("full address"), "full address value");
            Equal(800L, props.GetInt("desktopwidth"), "desktopwidth value");
            Equal(1L, props.GetInt("redirectclipboard"), "bool stored as 1");
            True(props.Remove("redirectclipboard"), "remove existing key returns true");
            True(!props.Contains("redirectclipboard"), "removed key is absent");
            True(props.GetInt("missing") is null, "missing int returns null");
            Throws<IronRdpException>(() => props.GetString("missing"));

            props.Validate(CertificateValidationMode.Strict);

            using var incomplete = RdpPropertySet.New();
            incomplete.Set("username", "alice");
            Throws<IronRdpException>(() => incomplete.Validate(CertificateValidationMode.Strict));
            Throws<IronRdpException>(() => RdpClient.Connect(incomplete, new RecordingClientListener()));

            using var badPort = RdpPropertySet.New();
            badPort.Set("full address", "127.0.0.1")
                .Set("server port", 0)
                .Set("username", "alice")
                .Set("ClearTextPassword", "secret");
            Throws<IronRdpException>(() => badPort.Validate(CertificateValidationMode.Strict));

            using var badScale = RdpPropertySet.New();
            badScale.Set("full address", "127.0.0.1")
                .Set("username", "alice")
                .Set("ClearTextPassword", "secret")
                .Set("devicescalefactor", 123);
            Throws<IronRdpException>(() => badScale.Validate(CertificateValidationMode.Strict));
        });

        yield return ("high-level RdpClient delivers ConnectionFailure via Diplomat trait when peer closes", () =>
        {
            using var tcp = new TcpListener(IPAddress.Loopback, 0);
            tcp.Start();
            int port = ((IPEndPoint)tcp.LocalEndpoint).Port;
            var acceptTask = Task.Run(async () =>
            {
                using var peer = await tcp.AcceptTcpClientAsync();
                peer.Close();
            });

            using var props = BuildLoopbackProps(port, clipboard: false);
            var listener = new RecordingClientListener();
            using var client = RdpClient.Connect(
                props,
                listener,
                certificateValidation: CertificateValidationMode.DangerouslyAcceptInvalidCertificate);

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.ConnectionFailures.Count > 0;
            }, TimeSpan.FromSeconds(10), "ConnectionFailure event");

            True(!string.IsNullOrWhiteSpace(listener.ConnectionFailures[0]), "non-empty failure message");
            WaitUntil(() => !client.IsRunning, TimeSpan.FromSeconds(5), "worker exits after failure");
            acceptTask.GetAwaiter().GetResult();
        });

        yield return ("high-level RdpClient delivers zero-copy dirty-rect frames, pointer bitmaps, and mouse/keyboard input end-to-end", () =>
        {
            using var server = new MockRdpServer(withClipboard: false);
            using var props = BuildLoopbackProps(server.Port, clipboard: false, width: 16, height: 12);
            var listener = new RecordingClientListener();

            using var client = RdpClient.Connect(
                props,
                listener,
                certificateValidation: CertificateValidationMode.DangerouslyAcceptInvalidCertificate);

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.Connected && listener.DesktopSizes.Count > 0;
            }, TimeSpan.FromSeconds(10), "Connected + DesktopSize");

            Equal((16, 12), listener.DesktopSizes[0], "negotiated desktop size");

            // First graphics update for a new framebuffer extent covers the full framebuffer (16x12).
            server.SendPdu(BuildSetSurfaceBits(left: 0, top: 0, width: 1, height: 1, [0x00010203]));
            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.FrameUpdates.Count >= 1;
            }, TimeSpan.FromSeconds(10), "initial full-frame DesktopUpdate");

            var initial = listener.FrameUpdates[0];
            Equal((0, 0, 15, 11), ((int)initial.Update.Left, (int)initial.Update.Top, (int)initial.Update.Right, (int)initial.Update.Bottom), "initial full-frame bounds");
            Equal(16 * 12, initial.Pixels.Length, "initial full-frame pixel count");
            Equal(0x00010203u, initial.Pixels[0], "initial pixel (0, 0)");

            // Subsequent graphics update delivers only the tightly packed 3x2 dirty rectangle at (2, 1).
            var expectedRgb = new uint[]
            {
                0x00112233, 0x00445566, 0x00778899,
                0x00AABBCC, 0x00DDEEFF, 0x00102030,
            };
            server.SendPdu(BuildSetSurfaceBits(left: 2, top: 1, width: 3, height: 2, expectedRgb));

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.FrameUpdates.Any(u =>
                    u.Update.Left == 2 && u.Update.Top == 1 && u.Update.RegionWidth == 3 && u.Update.RegionHeight == 2);
            }, TimeSpan.FromSeconds(10), "dirty-rect DesktopUpdate");

            var dirty = listener.FrameUpdates.Last();
            Equal((2, 1, 4, 2), ((int)dirty.Update.Left, (int)dirty.Update.Top, (int)dirty.Update.Right, (int)dirty.Update.Bottom), "dirty rect bounds");
            Equal((16, 12), ((int)dirty.Update.DesktopWidth, (int)dirty.Update.DesktopHeight), "desktop dimensions");
            True(dirty.Pixels.SequenceEqual(expectedRgb), "packed 0x00RRGGBB pixels match");

            // Verify pointer updates (position, bitmap RGBA span, hidden, default).
            // Pointer appearance events share a LatestOnly slot in ironrdp-client's output_channel,
            // so await each appearance transition before sending the next.
            server.SendPdu(BuildFastPathPointerPosition(7, 9));
            server.SendPdu(BuildFastPathColorPointer2x2(hotspotX: 1, hotspotY: 1));

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.PointerPositions.Count > 0 && listener.PointerBitmaps.Count > 0;
            }, TimeSpan.FromSeconds(10), "pointer position + bitmap");

            Equal((7, 9), listener.PointerPositions[0], "pointer position");
            var ptr = listener.PointerBitmaps[0];
            Equal((2, 2, 1, 1), ((int)ptr.Info.Width, (int)ptr.Info.Height, (int)ptr.Info.HotspotX, (int)ptr.Info.HotspotY), "pointer bitmap info");
            Equal(2 * 2 * 4, ptr.Rgba.Length, "pointer RGBA length");
            // Top-left pixel of 2x2 BGR xor mask was (B=0x30, G=0x20, R=0x10) with AND=0 => RGBA (0x10, 0x20, 0x30, 0xFF).
            True(ptr.Rgba.Take(4).SequenceEqual(new byte[] { 0x10, 0x20, 0x30, 0xFF }), $"pointer top-left pixel: {Convert.ToHexString(ptr.Rgba[..4])}");

            server.SendPdu(BuildFastPathPointerHidden());
            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.PointerHiddenCount > 0;
            }, TimeSpan.FromSeconds(10), "pointer hidden");

            server.SendPdu(BuildFastPathPointerDefault());
            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.PointerDefaultCount > 0;
            }, TimeSpan.FromSeconds(10), "pointer default");

            // Send mouse and keyboard input through RdpClient -> RdpInputSender -> TLS wire.
            client.MoveMouse(10, 20);
            client.MouseDown(MouseButtonType.Left);
            client.MouseUp(MouseButtonType.Left);
            client.ScrollVertical(120);
            client.ScrollHorizontal(-120);
            client.KeyDown(0x1E);
            client.KeyUp(0x1E);
            client.KeyDown(0x48, extended: true);
            client.UnicodeKey('A', pressed: true);
            client.ReleaseAllKeys();

            // Wait until the server has observed the final ReleaseAllKeys PDU (releasing Unicode 'A').
            WaitUntil(
                () => server.ReceivedFastPathInputs.Any(pdu => ContainsSequence(pdu, [0x81, 0x41, 0x00])),
                TimeSpan.FromSeconds(10),
                "server receives all Fast-Path input PDUs through ReleaseAllKeys");

            var allInputBytes = server.ReceivedFastPathInputs.ToArray();
            // Verify mouse move (10, 20): Fast-Path Pointer Event (code 0x20, flags PTRFLAGS_MOVE=0x0800, x=10, y=20).
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x20, 0x00, 0x08, 0x0a, 0x00, 0x14, 0x00])), "server received MoveMouse(10, 20)");
            // Verify left mouse down (PTRFLAGS_DOWN|PTRFLAGS_BUTTON1 = 0x9000) and up (0x1000).
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x20, 0x00, 0x90, 0x0a, 0x00, 0x14, 0x00])), "server received MouseDown(Left)");
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x20, 0x00, 0x10, 0x0a, 0x00, 0x14, 0x00])), "server received MouseUp(Left)");
            // Verify keyboard scancode 0x1E press (header 0x00, code 0x1E) and release (header 0x01, code 0x1E).
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x00, 0x1e])), "server received KeyDown(0x1E)");
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x01, 0x1e])), "server received KeyUp(0x1E)");
            // Verify extended scancode 0x48 press (header 0x02, code 0x48) and release from ReleaseAllKeys (header 0x03, code 0x48).
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x02, 0x48])), "server received extended KeyDown(0x48)");
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x03, 0x48])), "server received extended KeyUp(0x48) via ReleaseAllKeys");
            // Verify Unicode 'A' (0x0041) press (eventCode=4 => 0x80, 0x41, 0x00) and release from ReleaseAllKeys (0x81, 0x41, 0x00).
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x80, 0x41, 0x00])), "server received UnicodeKey('A', true)");
            True(allInputBytes.Any(pdu => ContainsSequence(pdu, [0x81, 0x41, 0x00])), "server received UnicodeKey('A', false) via ReleaseAllKeys");

            // Graceful disconnect -> server sees ShutdownRequest and closes -> OnTerminated delivered.
            client.Disconnect();
            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.Terminated.Count > 0;
            }, TimeSpan.FromSeconds(10), "OnTerminated after Disconnect");
            True(server.SawShutdownRequest, "server received ShutdownRequest PDU");
        });

        yield return ("high-level RdpClient clipboard bridges CliprdrBackend to Diplomat RdpClipboardHandler end-to-end", () =>
        {
            using var server = new MockRdpServer(withClipboard: true);
            using var props = BuildLoopbackProps(server.Port, clipboard: true, width: 16, height: 12);
            var listener = new RecordingClientListener();
            var clipboard = new RecordingClipboardListener();

            using var client = RdpClient.Connect(
                props,
                listener,
                clipboard,
                CertificateValidationMode.DangerouslyAcceptInvalidCertificate);

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.Connected;
            }, TimeSpan.FromSeconds(10), "Connected");

            // 1. MS-RDPECLIP initialization: server sends CB_CLIP_CAPS + CB_MONITOR_READY -> OnRequestFormatList.
            server.SendCliprdrPdu(msgType: 0x0007, msgFlags: 0x0000, [
                0x01, 0x00, 0x00, 0x00, // cCapabilitiesSets=1, pad=0
                0x01, 0x00, 0x0c, 0x00, // CAPSTYPE_GENERAL, length=12
                0x02, 0x00, 0x00, 0x00, // CB_CAPS_VERSION_2
                0x02, 0x00, 0x00, 0x00, // CB_USE_LONG_FORMAT_NAMES
            ]);
            server.SendCliprdrPdu(msgType: 0x0001, msgFlags: 0x0000, []);

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return clipboard.RequestFormatListCount > 0;
            }, TimeSpan.FromSeconds(10), "clipboard RequestFormatList");

            // Client answers MonitorReady with its initial FormatList -> server replies FormatListResponse(OK) -> OnReady.
            client.Clipboard.CopyText();
            WaitUntil(() => server.ReceivedCliprdrPdus.Any(p => p.MsgType == 0x0002), TimeSpan.FromSeconds(10), "server sees initial CB_FORMAT_LIST");
            server.SendCliprdrPdu(msgType: 0x0003, msgFlags: 0x0001, []);

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return clipboard.ReadyCount > 0 && clipboard.FormatListResponses.Count > 0;
            }, TimeSpan.FromSeconds(10), "clipboard Ready + FormatListResponse");
            True(clipboard.FormatListResponses[0], "remote accepted initial format list");

            // 2. Server requests our advertised CF_UNICODETEXT -> OnFormatDataRequest -> .NET submits UTF-16LE text.
            server.SendCliprdrPdu(msgType: 0x0004, msgFlags: 0x0000, [0x0d, 0x00, 0x00, 0x00]);
            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return clipboard.FormatDataRequests.Count > 0;
            }, TimeSpan.FromSeconds(10), "OnFormatDataRequest");
            Equal(RdpClipboardFormats.UnicodeText, clipboard.FormatDataRequests[0], "remote requested CF_UNICODETEXT");

            client.Clipboard.SubmitText("Hello from .NET!");
            WaitUntil(() => server.ReceivedCliprdrPdus.Any(p => p.MsgType == 0x0005), TimeSpan.FromSeconds(10), "server sees client CB_FORMAT_DATA_RESPONSE");
            var clientDataResp = server.ReceivedCliprdrPdus.First(p => p.MsgType == 0x0005);
            Equal((ushort)0x0001, clientDataResp.MsgFlags, "CB_RESPONSE_OK");
            Equal("Hello from .NET!", RdpClientClipboard.DecodeUnicodeText(clientDataResp.Data), "server received exact UTF-16LE text");

            // 3. Server advertises CF_UNICODETEXT (13) + custom named format 0xC001 ("HTML Format").
            var htmlNameBytes = Encoding.Unicode.GetBytes("HTML Format\0");
            var formatListPayload = new List<byte>();
            formatListPayload.AddRange([0x0d, 0x00, 0x00, 0x00, 0x00, 0x00]); // id=13, empty UTF-16 name
            formatListPayload.AddRange([0x01, 0xc0, 0x00, 0x00]); // id=0xC001
            formatListPayload.AddRange(htmlNameBytes);
            server.SendCliprdrPdu(msgType: 0x0002, msgFlags: 0x0000, formatListPayload.ToArray());

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return clipboard.RemoteCopies.Count > 0;
            }, TimeSpan.FromSeconds(10), "OnRemoteCopy");

            var formats = clipboard.RemoteCopies[0];
            Equal(2, formats.Count, "remote format count");
            Equal(new RdpClipboardFormat(RdpClipboardFormats.UnicodeText, null), formats[0], "CF_UNICODETEXT format");
            Equal(new RdpClipboardFormat(0xC001u, "HTML Format"), formats[1], "named HTML format");

            // 4. .NET requests remote CF_UNICODETEXT -> server replies with UTF-16LE text -> OnFormatDataResponse.
            client.Clipboard.RequestText();
            WaitUntil(() => server.ReceivedCliprdrPdus.Any(p => p.MsgType == 0x0004), TimeSpan.FromSeconds(10), "server sees CB_FORMAT_DATA_REQUEST");
            var dataReq = server.ReceivedCliprdrPdus.First(p => p.MsgType == 0x0004);
            Equal(RdpClipboardFormats.UnicodeText, BinaryPrimitives.ReadUInt32LittleEndian(dataReq.Data), "requested format ID");

            server.SendCliprdrPdu(msgType: 0x0005, msgFlags: 0x0001, RdpClientClipboard.EncodeUnicodeText("Hello from remote RDP!"));
            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return clipboard.FormatDataResponses.Count > 0;
            }, TimeSpan.FromSeconds(10), "OnFormatDataResponse");

            var resp = clipboard.FormatDataResponses[0];
            True(!resp.IsError, "response is not error");
            Equal("Hello from remote RDP!", RdpClientClipboard.DecodeUnicodeText(resp.Data), "decoded remote clipboard text");
        });

        yield return ("high-level RdpClient propagates CallbackError variants and traps CLR exceptions across Diplomat trait", () =>
        {
            using var server = new MockRdpServer(withClipboard: false);
            using var props = BuildLoopbackProps(server.Port, clipboard: false, width: 16, height: 12);
            var listener = new RecordingClientListener();

            using var client = RdpClient.Connect(
                props,
                listener,
                certificateValidation: CertificateValidationMode.DangerouslyAcceptInvalidCertificate);

            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.Connected;
            }, TimeSpan.FromSeconds(10), "Connected");

            // 1. Expected CallbackError.Cancelled propagates exact enum variant.
            listener.ThrowOnPointerPosition = () => throw new CallbackException(CallbackError.Cancelled);
            server.SendPdu(BuildFastPathPointerPosition(1, 2));
            CallbackException? cancelled = null;
            WaitUntil(() =>
            {
                try
                {
                    client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                    return false;
                }
                catch (CallbackException ex)
                {
                    cancelled = ex;
                    return true;
                }
            }, TimeSpan.FromSeconds(10), "CallbackError.Cancelled");
            Equal(CallbackError.Cancelled, cancelled!.Inner, "Cancelled error variant");
            listener.ThrowOnPointerPosition = null;

            // 2. Expected CallbackError.Failed propagates exact enum variant.
            listener.ThrowOnPointerDefault = () => throw new CallbackException(CallbackError.Failed);
            server.SendPdu(BuildFastPathPointerDefault());
            CallbackException? failed = null;
            WaitUntil(() =>
            {
                try
                {
                    client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                    return false;
                }
                catch (CallbackException ex)
                {
                    failed = ex;
                    return true;
                }
            }, TimeSpan.FromSeconds(10), "CallbackError.Failed");
            Equal(CallbackError.Failed, failed!.Inner, "Failed error variant");
            listener.ThrowOnPointerDefault = null;

            // 3. Unexpected CLR exception is caught at the FFI boundary and converted to CallbackError.Ffi.
            listener.ThrowOnPointerHidden = () => throw new InvalidOperationException("unexpected managed boom");
            server.SendPdu(BuildFastPathPointerHidden());
            CallbackException? ffi = null;
            WaitUntil(() =>
            {
                try
                {
                    client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                    return false;
                }
                catch (CallbackException ex)
                {
                    ffi = ex;
                    return true;
                }
            }, TimeSpan.FromSeconds(10), "CallbackError.Ffi");
            Equal(CallbackError.Ffi, ffi!.Inner, "unexpected exception mapped to CallbackError.Ffi");
            listener.ThrowOnPointerHidden = null;

            // Session remains healthy after callback errors and delivers subsequent events.
            server.SendPdu(BuildFastPathPointerPosition(3, 4));
            WaitUntil(() =>
            {
                client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                return listener.PointerPositions.Contains((3, 4));
            }, TimeSpan.FromSeconds(10), "subsequent event after callback error");
        });

        if (OperatingSystem.IsWindows())
        {
            // Regression test: WinClipboard uses a bounded sync_channel(8) drained by WM_CLIPRDR_BACKEND_EVENT
            // on a dedicated STA Win32 message loop. Pumping >16 events must never block the Tokio thread or Dispose().
            yield return ("high-level RdpClient native Windows clipboard pumps >16 events without deadlocking and disposes promptly", () =>
            {
                using var server = new MockRdpServer(withClipboard: true);
                using var props = BuildLoopbackProps(server.Port, clipboard: true, width: 16, height: 12);
                var listener = new RecordingClientListener();

                var client = RdpClient.Connect(
                    props,
                    listener,
                    clipboardListener: null,
                    CertificateValidationMode.DangerouslyAcceptInvalidCertificate);

                try
                {
                    WaitUntil(() =>
                    {
                        client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                        return listener.Connected;
                    }, TimeSpan.FromSeconds(10), "Connected with native Windows clipboard");

                    // Initialize CLIPRDR channel.
                    server.SendCliprdrPdu(msgType: 0x0007, msgFlags: 0x0000, [
                        0x01, 0x00, 0x00, 0x00,
                        0x01, 0x00, 0x0c, 0x00,
                        0x02, 0x00, 0x00, 0x00,
                        0x02, 0x00, 0x00, 0x00,
                    ]);
                    server.SendCliprdrPdu(msgType: 0x0001, msgFlags: 0x0000, []);

                    // Flood 18 CB_FORMAT_LIST updates (>2x WinClipboard's sync_channel(8) capacity).
                    byte[] unicodeTextFormatList = [0x0d, 0x00, 0x00, 0x00, 0x00, 0x00];
                    for (int i = 0; i < 18; i++)
                    {
                        server.SendCliprdrPdu(msgType: 0x0002, msgFlags: 0x0000, unicodeTextFormatList);
                    }

                    // Follow with a Fast-Path pointer update: only arrives if the Tokio thread did not deadlock on WinClipboard.
                    server.SendPdu(BuildFastPathPointerPosition(42, 43));
                    WaitUntil(() =>
                    {
                        client.WaitAndPollEvents(TimeSpan.FromMilliseconds(50));
                        return listener.PointerPositions.Contains((42, 43));
                    }, TimeSpan.FromSeconds(10), "pointer update after >16 native clipboard events");
                }
                finally
                {
                    var disposeTimer = Stopwatch.StartNew();
                    client.Dispose();
                    disposeTimer.Stop();
                    True(disposeTimer.Elapsed < TimeSpan.FromSeconds(2), $"Dispose took {disposeTimer.Elapsed.TotalMilliseconds:F0} ms");
                }
            });
        }
    }

    private static RdpPropertySet BuildLoopbackProps(int port, bool clipboard, int width = 16, int height = 12)
    {
        return RdpPropertySet.New()
            .Set("full address", $"127.0.0.1:{port}")
            .Set("username", "user")
            .Set("ClearTextPassword", "password")
            .Set("desktopwidth", width)
            .Set("desktopheight", height)
            .Set("enablecredsspsupport", false)
            .Set("ironrdp_egfx", 0)
            .Set("redirectclipboard", clipboard);
    }

    private static byte[] BuildSetSurfaceBits(ushort left, ushort top, ushort width, ushort height, uint[] rgbPixels)
    {
        int dataLength = width * height * 4;
        var frame = new byte[28 + dataLength];
        int right = left + width;
        int bottom = top + height;
        new byte[]
        {
            0x00, (byte)(0x80 | (frame.Length >> 8)), (byte)frame.Length, 0x04,
            (byte)(22 + dataLength), (byte)((22 + dataLength) >> 8),
            0x01, 0x00,
            (byte)left, (byte)(left >> 8), (byte)top, (byte)(top >> 8),
            (byte)right, (byte)(right >> 8), (byte)bottom, (byte)(bottom >> 8),
            0x20, 0x00, 0x00, 0x00,
            (byte)width, (byte)(width >> 8), (byte)height, (byte)(height >> 8),
            (byte)dataLength, (byte)(dataLength >> 8), (byte)(dataLength >> 16), (byte)(dataLength >> 24),
        }.CopyTo(frame, 0);

        // CODEC_ID_NONE 32bpp rows are bottom-up BGRA on the wire.
        for (int y = 0; y < height; y++)
        {
            for (int x = 0; x < width; x++)
            {
                uint rgb = rgbPixels[y * width + x];
                int dst = 28 + ((height - 1 - y) * width + x) * 4;
                frame[dst + 0] = (byte)(rgb & 0xFF);         // B
                frame[dst + 1] = (byte)((rgb >> 8) & 0xFF);  // G
                frame[dst + 2] = (byte)((rgb >> 16) & 0xFF); // R
                frame[dst + 3] = 0xFF;                       // X/A
            }
        }

        return frame;
    }

    private static byte[] BuildFastPathPointerPosition(ushort x, ushort y) =>
    [
        0x00, 0x09, // fast-path header, total length = 9
        0x08,       // UpdateCode::PositionPointer
        0x04, 0x00, // size = 4
        (byte)x, (byte)(x >> 8),
        (byte)y, (byte)(y >> 8),
    ];

    private static byte[] BuildFastPathPointerHidden() =>
    [
        0x00, 0x05, // fast-path header, total length = 5
        0x05,       // UpdateCode::HiddenPointer
        0x00, 0x00, // size = 0
    ];

    private static byte[] BuildFastPathPointerDefault() =>
    [
        0x00, 0x05, // fast-path header, total length = 5
        0x06,       // UpdateCode::DefaultPointer
        0x00, 0x00, // size = 0
    ];

    private static byte[] BuildFastPathColorPointer2x2(ushort hotspotX, ushort hotspotY)
    {
        // ColorPointerAttribute: 2x2, 24bpp BGR bottom-up (row = 6 bytes, 2 rows = 12 bytes), AND mask = 2 rows * 2 bytes = 4 bytes.
        var xorMask = new byte[12];
        // Bottom row (y=1): 2 pixels
        xorMask[0] = 0x01; xorMask[1] = 0x02; xorMask[2] = 0x03;
        xorMask[3] = 0x04; xorMask[4] = 0x05; xorMask[5] = 0x06;
        // Top row (y=0): top-left pixel (B=0x30, G=0x20, R=0x10)
        xorMask[6] = 0x30; xorMask[7] = 0x20; xorMask[8] = 0x10;
        xorMask[9] = 0x40; xorMask[10] = 0x50; xorMask[11] = 0x60;
        var andMask = new byte[4]; // all 0 => opaque

        int payloadLen = 14 + xorMask.Length + andMask.Length;
        int totalLen = 5 + payloadLen;
        var frame = new byte[totalLen];
        frame[0] = 0x00;
        frame[1] = (byte)totalLen;
        frame[2] = 0x09; // UpdateCode::ColorPointer
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(3, 2), (ushort)payloadLen);
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(5, 2), 0); // cacheIndex
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(7, 2), hotspotX);
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(9, 2), hotspotY);
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(11, 2), 2); // width
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(13, 2), 2); // height
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(15, 2), (ushort)andMask.Length);
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(17, 2), (ushort)xorMask.Length);
        xorMask.CopyTo(frame, 19);
        andMask.CopyTo(frame, 19 + xorMask.Length);
        return frame;
    }

    // Wraps a CLIPRDR PDU in TPKT + X.224 + MCS Send Data Indication on `channelId` + Channel PDU Header.
    private static byte[] BuildCliprdrServerPdu(ushort channelId, ushort msgType, ushort msgFlags, byte[] data)
    {
        int clipLen = 8 + data.Length;
        int svcLen = 8 + clipLen;
        bool twoBytePer = svcLen >= 0x80;
        int headerLen = 4 + 3 + 6 + (twoBytePer ? 2 : 1);
        int totalLen = headerLen + svcLen;

        var frame = new byte[totalLen];
        // TPKT
        frame[0] = 0x03;
        frame[1] = 0x00;
        frame[2] = (byte)(totalLen >> 8);
        frame[3] = (byte)totalLen;
        // X.224 Data
        frame[4] = 0x02;
        frame[5] = 0xf0;
        frame[6] = 0x80;
        // MCS Send Data Indication from initiator 1001 (offset 1) to channelId
        frame[7] = 0x68;
        frame[8] = 0x00;
        frame[9] = 0x01;
        BinaryPrimitives.WriteUInt16BigEndian(frame.AsSpan(10, 2), channelId);
        frame[12] = 0x70;
        int pos = 13;
        if (twoBytePer)
        {
            frame[pos++] = (byte)(0x80 | (svcLen >> 8));
            frame[pos++] = (byte)svcLen;
        }
        else
        {
            frame[pos++] = (byte)svcLen;
        }
        // Channel PDU Header: length + CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST
        BinaryPrimitives.WriteUInt32LittleEndian(frame.AsSpan(pos, 4), (uint)clipLen);
        BinaryPrimitives.WriteUInt32LittleEndian(frame.AsSpan(pos + 4, 4), 0x00000003u);
        pos += 8;
        // CLIPRDR Header
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(pos, 2), msgType);
        BinaryPrimitives.WriteUInt16LittleEndian(frame.AsSpan(pos + 2, 2), msgFlags);
        BinaryPrimitives.WriteUInt32LittleEndian(frame.AsSpan(pos + 4, 4), (uint)data.Length);
        pos += 8;
        data.CopyTo(frame, pos);
        return frame;
    }

    private sealed class RecordingClientListener : IRdpClientListener
    {
        public bool Connected;
        public readonly List<(int Width, int Height)> DesktopSizes = [];
        public readonly List<(DesktopFrameUpdate Update, uint[] Pixels)> FrameUpdates = [];
        public readonly List<(int X, int Y)> PointerPositions = [];
        public readonly List<(PointerBitmapInfo Info, byte[] Rgba)> PointerBitmaps = [];
        public int PointerDefaultCount;
        public int PointerHiddenCount;
        public readonly List<string> ConnectionFailures = [];
        public readonly List<(DisconnectReasonKind Kind, string Message)> Terminated = [];

        public System.Action? ThrowOnPointerPosition;
        public System.Action? ThrowOnPointerDefault;
        public System.Action? ThrowOnPointerHidden;

        public void OnConnected() => Connected = true;
        public void OnDesktopSize(ushort width, ushort height) => DesktopSizes.Add((width, height));
        public void OnDesktopUpdate(DesktopFrameUpdate update, ReadOnlySpan<uint> pixels) =>
            FrameUpdates.Add((update, pixels.ToArray()));
        public void OnPointerDefault()
        {
            ThrowOnPointerDefault?.Invoke();
            PointerDefaultCount++;
        }
        public void OnPointerHidden()
        {
            ThrowOnPointerHidden?.Invoke();
            PointerHiddenCount++;
        }
        public void OnPointerPosition(ushort x, ushort y)
        {
            ThrowOnPointerPosition?.Invoke();
            PointerPositions.Add((x, y));
        }
        public void OnPointerBitmap(PointerBitmapInfo info, ReadOnlySpan<byte> rgba) =>
            PointerBitmaps.Add((info, rgba.ToArray()));
        public void OnConnectionFailure(string message) => ConnectionFailures.Add(message);
        public void OnTerminated(DisconnectReasonKind kind, string message) => Terminated.Add((kind, message));
    }

    private sealed class RecordingClipboardListener : IRdpClipboardListener
    {
        public int ReadyCount;
        public int RequestFormatListCount;
        public readonly List<bool> FormatListResponses = [];
        public readonly List<IReadOnlyList<RdpClipboardFormat>> RemoteCopies = [];
        public readonly List<uint> FormatDataRequests = [];
        public readonly List<(bool IsError, byte[] Data)> FormatDataResponses = [];

        public void OnReady() => ReadyCount++;
        public void OnRequestFormatList() => RequestFormatListCount++;
        public void OnFormatListResponse(bool accepted) => FormatListResponses.Add(accepted);
        public void OnRemoteCopy(IReadOnlyList<RdpClipboardFormat> formats) => RemoteCopies.Add(formats);
        public void OnFormatDataRequest(uint formatId) => FormatDataRequests.Add(formatId);
        public void OnFormatDataResponse(bool isError, ReadOnlySpan<byte> data) =>
            FormatDataResponses.Add((isError, data.ToArray()));
    }

    private readonly record struct CliprdrPduRecord(ushort MsgType, ushort MsgFlags, byte[] Data);

    /// <summary>
    /// Minimal in-process loopback TLS mock RDP server used to drive the real Rust
    /// <c>ironrdp-client::RdpClient</c> end-to-end without a remote VM.
    /// </summary>
    private sealed class MockRdpServer : IDisposable
    {
        private readonly TcpListener _listener;
        private readonly X509Certificate2 _cert;
        private readonly CancellationTokenSource _cts = new();
        private readonly BlockingCollection<byte[]> _outbound = new();
        private readonly Task _serverTask;

        public int Port { get; }
        public ushort CliprdrChannelId { get; private set; } = 1005;
        public ConcurrentQueue<byte[]> ReceivedFastPathInputs { get; } = new();
        public ConcurrentQueue<CliprdrPduRecord> ReceivedCliprdrPdus { get; } = new();
        public volatile bool SawShutdownRequest;

        public MockRdpServer(bool withClipboard)
        {
            _cert = CreateSelfSignedCert();
            _listener = new TcpListener(IPAddress.Loopback, 0);
            _listener.Start();
            Port = ((IPEndPoint)_listener.LocalEndpoint).Port;
            _serverTask = Task.Run(() => RunAsync(withClipboard, _cts.Token));
        }

        public void SendPdu(byte[] pdu) => _outbound.Add(pdu);

        public void SendCliprdrPdu(ushort msgType, ushort msgFlags, byte[] data) =>
            _outbound.Add(BuildCliprdrServerPdu(CliprdrChannelId, msgType, msgFlags, data));

        private async Task RunAsync(bool withClipboard, CancellationToken ct)
        {
            try
            {
                using var tcp = await _listener.AcceptTcpClientAsync(ct);
                var rawStream = tcp.GetStream();

                // 1. X.224 Connection Request -> X.224 Connection Confirm (TLS).
                _ = await ReadPduAsync(rawStream, ct);
                await rawStream.WriteAsync(TpktX224ConfirmSelectingTls, ct);

                // 2. TLS upgrade.
                using var tls = new SslStream(rawStream, leaveInnerStreamOpen: false);
                await tls.AuthenticateAsServerAsync(new SslServerAuthenticationOptions
                {
                    ServerCertificate = _cert,
                    ClientCertificateRequired = false,
                }, ct);

                // 3. MCS Connect Initial -> MCS Connect Response.
                var mcsConnectInitial = await ReadPduAsync(tls, ct);
                if (withClipboard)
                {
                    int clipIdx = mcsConnectInitial.AsSpan().IndexOf("cliprdr\0"u8);
                    int dvcIdx = mcsConnectInitial.AsSpan().IndexOf("drdynvc\0"u8);
                    if (clipIdx >= 0 && (dvcIdx < 0 || clipIdx < dvcIdx))
                    {
                        CliprdrChannelId = 1004;
                    }
                    else
                    {
                        CliprdrChannelId = 1005;
                    }
                }
                await tls.WriteAsync(withClipboard ? McsConnectResponseWithDrdynvcAndCliprdr : McsConnectResponseWithDrdynvc, ct);

                // 4. MCS Erect Domain + MCS Attach User Request -> MCS Attach User Confirm.
                _ = await ReadPduAsync(tls, ct);
                _ = await ReadPduAsync(tls, ct);
                await tls.WriteAsync(McsAttachUserConfirm, ct);

                // 5. Client Info PDU -> Licensing STATUS_VALID_CLIENT + Server Demand Active.
                _ = await ReadPduAsync(tls, ct);
                await tls.WriteAsync(LicensingStatusValidClient, ct);
                await tls.WriteAsync(ServerDemandActive, ct);

                // 6. Client Confirm Active + Synchronize + Control Cooperate + Control Request Control + Font List -> Server Font Map.
                for (int i = 0; i < 5; i++)
                {
                    _ = await ReadPduAsync(tls, ct);
                }
                await tls.WriteAsync(ServerFontMap, ct);

                // 7. Active session: forward queued outbound PDUs and record inbound PDUs.
                var writeLock = new SemaphoreSlim(1, 1);
                var writerTask = Task.Run(async () =>
                {
                    try
                    {
                        foreach (var pdu in _outbound.GetConsumingEnumerable(ct))
                        {
                            await writeLock.WaitAsync(ct);
                            try
                            {
                                await tls.WriteAsync(pdu, ct);
                            }
                            finally
                            {
                                writeLock.Release();
                            }
                        }
                    }
                    catch (OperationCanceledException) { }
                    catch (IOException) { }
                }, ct);

                while (!ct.IsCancellationRequested)
                {
                    var pdu = await ReadPduAsync(tls, ct);
                    if (pdu.Length == 0)
                    {
                        break;
                    }

                    // Fast-Path Input PDU: action bits (byte 0 & 0x03) == 0.
                    if ((pdu[0] & 0x03) == 0)
                    {
                        ReceivedFastPathInputs.Enqueue(pdu);
                        continue;
                    }

                    // TPKT + X.224 Data + MCS Send Data Request (0x64).
                    if (pdu.Length >= 15 && pdu[0] == 0x03 && pdu[7] == 0x64)
                    {
                        ushort channelId = BinaryPrimitives.ReadUInt16BigEndian(pdu.AsSpan(10, 2));
                        int payloadOffset = 13 + ((pdu[13] & 0x80) != 0 ? 2 : 1);

                        // I/O channel (1003): check for Shutdown Request (PDUTYPE2_SHUTDOWN_REQUEST = 0x24).
                        if (channelId == 1003 && payloadOffset + 14 <= pdu.Length)
                        {
                            // ShareControlHeader (6) + ShareDataHeader (shareId:4, pad:1, streamId:1, uncompressedLen:2, pduType2:1)
                            byte pduType2 = pdu[payloadOffset + 6 + 8];
                            if (pduType2 == 0x24)
                            {
                                SawShutdownRequest = true;
                                break;
                            }
                        }

                        // CLIPRDR static channel.
                        if (withClipboard && channelId == CliprdrChannelId && payloadOffset + 16 <= pdu.Length)
                        {
                            int clipOffset = payloadOffset + 8; // skip Channel PDU Header
                            ushort msgType = BinaryPrimitives.ReadUInt16LittleEndian(pdu.AsSpan(clipOffset, 2));
                            ushort msgFlags = BinaryPrimitives.ReadUInt16LittleEndian(pdu.AsSpan(clipOffset + 2, 2));
                            uint dataLen = BinaryPrimitives.ReadUInt32LittleEndian(pdu.AsSpan(clipOffset + 4, 4));
                            int available = Math.Min((int)dataLen, pdu.Length - (clipOffset + 8));
                            var data = pdu.AsSpan(clipOffset + 8, available).ToArray();
                            ReceivedCliprdrPdus.Enqueue(new CliprdrPduRecord(msgType, msgFlags, data));
                        }
                    }
                }

                _outbound.CompleteAdding();
                await writerTask;
            }
            catch (OperationCanceledException) { }
            catch (IOException) { }
        }

        private static async Task<byte[]> ReadPduAsync(Stream stream, CancellationToken ct)
        {
            var head = new byte[2];
            int n = await ReadExactOrEofAsync(stream, head, ct);
            if (n == 0)
            {
                return [];
            }

            if (head[0] == 0x03)
            {
                // TPKT: 4-byte header, big-endian length in bytes 2..4.
                var lenBytes = new byte[2];
                await stream.ReadExactlyAsync(lenBytes, ct);
                int totalLen = BinaryPrimitives.ReadUInt16BigEndian(lenBytes);
                var pdu = new byte[totalLen];
                head.CopyTo(pdu, 0);
                lenBytes.CopyTo(pdu, 2);
                await stream.ReadExactlyAsync(pdu.AsMemory(4), ct);
                return pdu;
            }

            // Fast-Path Input PDU: 1- or 2-byte length starting at byte 1.
            int fpTotalLen;
            int headerLen;
            byte extraLenByte = 0;
            if ((head[1] & 0x80) != 0)
            {
                var b2 = new byte[1];
                await stream.ReadExactlyAsync(b2, ct);
                extraLenByte = b2[0];
                fpTotalLen = ((head[1] & 0x7F) << 8) | extraLenByte;
                headerLen = 3;
            }
            else
            {
                fpTotalLen = head[1];
                headerLen = 2;
            }

            var fp = new byte[fpTotalLen];
            fp[0] = head[0];
            fp[1] = head[1];
            if (headerLen == 3)
            {
                fp[2] = extraLenByte;
            }
            await stream.ReadExactlyAsync(fp.AsMemory(headerLen), ct);
            return fp;
        }

        private static async Task<int> ReadExactOrEofAsync(Stream stream, byte[] buffer, CancellationToken ct)
        {
            int offset = 0;
            while (offset < buffer.Length)
            {
                int read = await stream.ReadAsync(buffer.AsMemory(offset), ct);
                if (read == 0)
                {
                    if (offset == 0)
                    {
                        return 0;
                    }
                    throw new EndOfStreamException();
                }
                offset += read;
            }
            return offset;
        }

        private static X509Certificate2 CreateSelfSignedCert()
        {
            using var rsa = RSA.Create(2048);
            var req = new CertificateRequest("CN=localhost", rsa, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
            using var ephemeral = req.CreateSelfSigned(DateTimeOffset.UtcNow.AddDays(-1), DateTimeOffset.UtcNow.AddDays(1));
            var pfx = ephemeral.Export(X509ContentType.Pfx);
            return X509CertificateLoader.LoadPkcs12(pfx, null);
        }

        public void Dispose()
        {
            _cts.Cancel();
            _outbound.CompleteAdding();
            _listener.Stop();
            try
            {
                _serverTask.Wait(TimeSpan.FromSeconds(5));
            }
            catch { }
            _cert.Dispose();
            _outbound.Dispose();
            _cts.Dispose();
        }
    }

    private static void WaitUntil(Func<bool> condition, TimeSpan timeout, string what)
    {
        var sw = Stopwatch.StartNew();
        while (!condition())
        {
            if (sw.Elapsed >= timeout)
            {
                throw new TimeoutException($"Timed out waiting for: {what}");
            }
            Thread.Sleep(5);
        }
    }

    private static bool ContainsSequence(byte[] haystack, byte[] needle) =>
        haystack.AsSpan().IndexOf(needle) >= 0;

    private static T Throws<T>(System.Action action) where T : Exception
    {
        try
        {
            action();
        }
        catch (T error)
        {
            return error;
        }

        throw new InvalidOperationException($"expected {typeof(T).Name}");
    }

    private static void True(bool condition, string what)
    {
        if (!condition)
            throw new InvalidOperationException($"{what}: expected true");
    }

    private static void Equal<T>(T expected, T actual, string what)
    {
        if (!EqualityComparer<T>.Default.Equals(expected, actual))
            throw new InvalidOperationException($"{what}: expected {expected}, got {actual}");
    }
}
