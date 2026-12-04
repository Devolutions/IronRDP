# High-level client experiment

This opt-in experiment runs `ironrdp-client` beside the existing low-level bindings.
It is not a supported API or a replacement for them.
It opens a direct connection, emits desktop and cursor updates, accepts input and resize requests, and supports graceful shutdown or cancellation.

## Try it

Build the native library with `cargo build -p ffi --features high-level-devices`.
Use `high-level-prototype` instead for a smaller build without device redirection.
Copy the result to a path named `libDevolutionsIronRdp.dylib` on macOS, `libDevolutionsIronRdp.so` on Linux, or `DevolutionsIronRdp.dll` on Windows.
Pass its absolute path as `NativeDllPath`:

```sh
dotnet run --project ffi/dotnet/Devolutions.IronRdp.HighLevelExample -p:NativeDllPath=/absolute/path/to/libDevolutionsIronRdp.dylib -- --self-test
```

For a real server, set `IRONRDP_SERVER`, `IRONRDP_USERNAME`, and `IRONRDP_PASSWORD`, optionally set `IRONRDP_PORT`, and omit `--self-test`.
By default, the server certificate must chain to a platform trust root and match `IRONRDP_SERVER`.
The example saves the first image as `desktop.ppm`, sends a mouse move, and exits on Ctrl+C.
Protect the image and avoid putting credentials in shell history.
Optional environment variables grant the remote session access to local resources:

- `IRONRDP_AUDIO=1` enables audio playback; `IRONRDP_MICROPHONE=1` enables capture.
- `IRONRDP_CAMERAS=1` selects all cameras, including cameras attached during the session, on Windows.
- `IRONRDP_WEBAUTHN=1` enables Windows WebAuthn redirection.
- `IRONRDP_DRIVE_PATH` shares the selected Windows directory as a read-only drive.
- `IRONRDP_CERTIFICATE_PROMPT=1` offers a one-handshake exception for a certificate that fails validation.
- `IRONRDP_DIRTY_UPDATES=1` copies changed regions into a .NET-owned framebuffer.
- `IRONRDP_RAW_TRANSPORT=1` opens the TCP socket in .NET and pumps its bytes to the client.
- `IRONRDP_KDC_PROXY_URL` forwards KDC proxy requests to exactly this HTTP(S) URL.

Microphone and camera capture need operating-system permission.
Enable devices only for a trusted remote session.

The generated types are present in the .NET assembly even when the native feature is off.
They require the feature-enabled native library; the ordinary build does not export their symbols.
The low-level bindings remain available in either build.

## Shape and responsibilities

This example enables Windows devices; omit those options on other platforms.

```csharp
using var options = HighLevelOptions.New();
options.Audio(playback: true, capture: false, outputDevice: "", inputDevice: "");
options.AddDrive("Documents", @"C:\Users\Alice\Documents", readOnly: true);
options.Cameras(true);
options.Webauthn(true, parentHwnd: 0);
using var session = HighLevelSession.ConnectWithOptions(host, port, user, password, 1024, 768, options);
var input = InputDatabase.New();
using var evt = session.Poll(100);
if (evt?.EventType == HighLevelEventType.Connected)
    session.SendInput(input.Apply(MousePosition.New(10, 10).AsMoveOperation()));
session.Resize(1280, 720, 100);
session.RequestGracefulClose();
// Keep polling for Terminated; call Close if a host-defined deadline expires.
```

`Connect` starts a worker and returns before negotiation completes.
Poll for connection failure, termination and images; `null` means a timeout.
Each image is an owned full-frame snapshot of `0x00RRGGBB` pixels, copied with `CopyImage`.
Intermediate images can be replaced when the host is slow.
Alternatively, `DesktopUpdates(true)` delivers ordered dirty regions instead of images.
Allocate a framebuffer using each update's desktop width and height, and use `CopyDesktopUpdate` with its row stride in pixels.
Allocate a new framebuffer when the dimensions change; the first update for an extent contains the complete desktop.
The bounded queue backpressures the worker rather than dropping dirty regions, so slow consumers can delay the session.
Native code borrows the managed array only during the copy and retains no pointer to it.
For example, a 100 x 100 update copies 40,000 bytes rather than the 8,294,400 bytes in a 1920 x 1080 full frame; these are payload sizes, not benchmark timings.
Dispose each event and the session.
Input uses the existing `InputDatabase`; `SendInput` reports a full or closed queue instead of waiting.
`RequestGracefulClose` queues a shutdown request even during connection negotiation.
Continue polling for `Terminated` and call `Close` to cancel immediately if a deadline expires.
`Close` waits for the worker and is not a graceful shutdown.

The worker owns the connection, authentication and session loop.
The host still owns its UI, rendering, input translation, event polling and application lifetime.
Poll on a worker, copy pixels before disposing the event, and marshal them to the UI thread.
Do not overlap calls on one session: the generated borrow checks reject a `Poll` that overlaps `SendInput` or `Close`.
Prompt polling matters because unconsumed control events are bounded and can backpressure the runtime.

The low-level API instead gives the host the connector, transport framing, TLS and CredSSP steps, active-stage loop, response writes and image buffer.
It permits more integration control, but the host must serialize state access and writes and implement cancellation and channel polling correctly.
The high-level path removes much of that orchestration at the cost of crossing the FFI for events and copying full frames.
Pointer appearance and position have separate latest-value slots; obtain an owned `DecodedPointer` from a bitmap event and dispose it after copying its RGBA data.
`Resize` queues a request, not confirmation; `ResizeFallback` identifies why the client reconnects instead, and `MonitorLayoutRejected` reports a server capability rejection.
The host still needs to update its own UI, screen dimensions and pointer on the correct UI thread.
`Connected`, `LoginComplete`, remote session ID, redirection, connection failure and termination are distinguished; other client events are `Other` without their payload.
Automatic reconnect decisions and production-grade error classification are not exposed.

## Transport, authentication and devices

The prototype accepts a host, port and username/password.
The host can instead open a raw TCP connection, supply its local address with `RawTransport`, and move bytes with `TransportRead`, `TransportWrite`, and `TransportEndInput`.
The .NET example uses an asynchronous socket reader and a bounded queue; the session thread serializes all native calls and retains bytes not yet accepted by the client.
Each native transport direction buffers at most 64 KiB, and the example uses a one-element queue and 16 KiB network reads.
Transport reads and writes return `-1` on timeout, reads return zero on EOF, and writes can be partial.
`TransportEndInput` signals socket EOF, and disposing the session and pump cancels pending work.
Rust still performs TLS and verifies the configured server identity; do not pass an already encrypted stream.
This single-use stream cannot follow redirection, resize reconnect or retry, and those paths fail rather than opening a different socket.
The pump is illustrative, not optimized for throughput.
`KdcForwarding(true)` forwards Rust SSPI network requests to the host without exposing the full CredSSP exchange.
Poll for requests, authorize their protocol and URL, then deliver opaque response bytes, an error, or cancellation by request ID.
The host must enforce its own deadline, destination policy and cancellation of in-flight operations.
The example allows only HTTP(S) to the exact configured URL, disables redirects, cookies and proxies, and limits response size and request time.
Use HTTPS outside a controlled loopback test: HTTP exposes authentication traffic.
TCP and UDP KDC requests are rejected by the example; Entra, AVD brokering and native current-user VMConnect do not support this forwarding path.
Native current-user authentication outside this client seam can bypass Rust SSPI.
Full CredSSP and KDC interoperability, including redirected connections, remain unverified.
Customizing the complete CredSSP exchange would require another runtime seam and a cross-language ownership and cancellation boundary.
The existing low-level connector and `Framed<T>` let a host drive its own stream and CredSSP sequence.
The client also has built-in gateway and RDCleanPath transports and optional Entra and Remote Credential Guard paths, but this experiment does not expose them.

All device redirection is off by default and requires the `high-level-devices` build.
`Audio` selects playback and capture independently; empty device names follow the operating-system default.
`AddDrive` selects a fixed Windows directory, validates the path, and accepts an explicit read-only flag.
The root is opened when requested by the server, not at configuration time.
`Cameras(true)` selects all Windows cameras; the client watches for attachments and removals.
`Webauthn(true, hwnd)` enables Windows WebAuthn, preferring the system plugin with the native backend as a fallback.
Use a real window handle for the native prompt when available.
Camera, WebAuthn and drives are rejected on other platforms.
There is no .NET-supplied device backend or drive hotplug in this experiment.
Device initialization, watcher and many backend failures are reported through Rust tracing, not typed events, and enabling a device does not guarantee it will open.
The low-level FFI exposes its own native audio and Windows drives; those objects are not automatically attached to this session.

Strict certificate validation is selected explicitly here, unlike the permissive default of `ironrdp-client` and the existing convenience `Connection.Connect` TLS callback.
An application can opt in to exceptions with `options.CertificateTrust(timeoutMs)`, then poll `session.PollCertificateRequest()` alongside `session.Poll()`.
The request contains its ID, endpoint, validation failure and leaf certificate DER, which the caller must inspect before calling `session.RespondCertificate(id, approve)`.
The example shows the leaf SHA-256 fingerprint and requires the user to type `YES`; verify that fingerprint through an independent trusted channel before approving.
An approval applies only to the waiting handshake, not later connections.
Closing, disposing, requesting graceful shutdown or letting the deadline expire rejects a pending request.
The host must keep polling and must not overlap calls on the session; a dropped request receives no implicit approval.
This direct-connection experiment does not expose Entra authentication.
Errors during configuration throw `IronRdpException` synchronously; connection and session failures arrive as events with an `IronRdpErrorKind` and diagnostic text.
Unclassified failures use `Generic`; a termination event distinguishes user, server, other and error.
Credentials are passed as managed strings and copied into native configuration, without a zeroization guarantee.
Treat diagnostic text as potentially sensitive.

The loopback self-test checks cancellation during negotiation, input and resize enqueueing, device configuration and connection-failure delivery.
It also tests an untrusted TLS certificate with default rejection, explicit approval and rejection, timeout, graceful shutdown, close and disposal.
It pumps raw negotiation bytes through a .NET-owned loopback socket and tests KDC HTTP success, failure and cancellation without a KDC.
It has been run on macOS.
The native tests check framebuffer copying, event variants, resize and platform rejection.
No live server, platform-trusted TLS handshake, rendered desktop, actual remote input, Windows build or device redirection has been verified for this experiment.
