# IronRDP FFI

[Diplomat]-based FFI for IronRDP.

Currently, only the .NET target is officially supported.

## How to build

- Install required tools: `cargo xtask ffi install`
  - Install the .NET 10 SDK separately.

- Build the shared library: `cargo xtask ffi build` (alternatively, in release mode: `cargo xtask ffi build --release`)

- Build the bindings: `cargo xtask ffi bindings`

The iOS package targets `net10.0-ios` with a minimum deployment target of iOS 15.
Run `(cd ffi/dotnet && dotnet workload install ios)` and use the matching Xcode version to build it.

At this point, you may build and run the examples for .NET:

- `dotnet run --project Devolutions.IronRdp.ConnectExample`
- `dotnet run --project Devolutions.IronRdp.AvaloniaExample`

## Direct dynamic virtual channels

Register channel names with `DirectDvcConfig` and set `ConfigBuilder.DirectDvc`, or attach it with `ClientConnector.WithDynamicChannelDirect`.
The server can open multiple channels with the same registered name at once; each opening has its own channel and endpoint IDs.
Create its `DirectDvcEventQueue` with a positive event capacity and poll `NextEvent()` for `Opened`, `Data` and `Closed` events.
The capacity limits event count, not aggregate payload bytes.
`NextEvent()` returns null when the queue is empty.
Each event carries the channel name, server channel ID and an endpoint ID unique to that channel opening; call `TakeData()` to transfer a data event's owned bytes into `VecU8`.
Dispose the queue, each returned event and every `VecU8` from `TakeData()` when finished to release native memory promptly.
Pass both IDs to `ActiveStage.SendDirectDvcData` or `CloseDirectDvcChannel`; each method checks that the endpoint is still active when encoding the frame.
After a channel closes or reopens, the previous endpoint ID is rejected.
On queue overflow, `NextEvent()` reports an error immediately, even if events remain queued, and continues to fail on later calls.
Overflow drops an application-level event; it does not corrupt RDP framing or DVC reassembly.
Channels configured with the same event sink share a queue, so overflow stops delivery for each of those channels and later inbound events may fail processing.
Because the application event history is incomplete and the queue cannot recover, stop acting on its events and close the session.
Both methods return an encoded frame for the main RDP connection and fail if the channel was moved to a multitransport tunnel.

Use one serialized pipeline for `ActiveStage.Process`, direct send and close encoding, and the resulting transport writes.
Write the responses from `Process`, including the channel create response, before acting on the resulting DVC events in that pipeline.
Write each encoded direct DVC frame before processing another inbound PDU that could close or reopen its channel; endpoint IDs are checked during encoding, not again when the frame is written.

```csharp
var events = DirectDvcEventQueue.New(256);
var directDvc = DirectDvcConfig.New(events.Sink);
directDvc.AddChannel("my-channel");
builder.DirectDvc = directDvc;
```

## Dynamic resize

`ClientConnector.WithDynamicChannelDisplayControl()` requests the Display Control channel ([MS-RDPEDISP]).
The server opens it and sends its capabilities some time after the connection is established, so `ActiveStage.EncodedResize` returns `null` until then.
Read `ActiveStage.DisplayControlState` after each `Process` call: it moves from `Pending` to `Ready` when the capabilities arrive, which is when to send the first resize.
`Unavailable` means the channel was not requested.
`ActiveStage.DisplayControlCapabilities` exposes the server's monitor count and area limits once `Ready`.

## Drive redirection

Select the directories to redirect on the `ConfigBuilder` before building the configuration.
Each selected directory is announced as a remote drive during RDPDR channel initialization.
Drive selection changes require a new connector and connection.
Replace the example paths and credentials with values for your session.
The connector advertises a silent RDPSND channel for RDPDR compatibility; it does not play audio.
By default, the compatibility channel does not request audio redirection.
Attach native audio separately if playback is needed.

```csharp
var builder = ConfigBuilder.New();
builder.WithUsernameAndPassword("user", "password");
builder.SetDesktopSize(1080, 1920);
builder.ClientName = "IronRdp";
builder.ClientDir = @"C:\";
builder.PerformanceFlags = PerformanceFlags.NewDefault();
if (OperatingSystem.IsWindows())
{
    builder.AddRedirectedDrive("Projects", @"C:\Users\me\Projects", readOnly: true);
    builder.AddRedirectedDrive("Data", @"D:\Data", readOnly: false);
}
else
{
    builder.AddRedirectedDrive("Shared", "/home/me/Shared", readOnly: false);
}
var config = builder.Build();
var connector = ClientConnector.New(config, "127.0.0.1:3389");
```

The path syntax is checked when adding the drive.
The directory must exist and be accessible when the server requests file I/O; it is not opened during configuration.
Drive redirection is supported only on Windows, Linux and macOS; other platforms return an error.

On Windows, the root must be an absolute, normalized drive-letter path.
Relative, parent-directory, UNC, device and verbatim paths are rejected.
Drive names must be distinct after device-name sanitization and Unicode uppercase conversion.
Set `readOnly` to reject remote writes to a drive.
Remote opens do not follow reparse points, so a root reached through a junction, symbolic link or mount point fails when the server requests file I/O; select the resolved directory instead.

On Linux and macOS, only one drive can be selected, its root must be an absolute path, and `readOnly: true` is rejected.
Symbolic links on the path of the root are followed, but the server cannot follow one below the root.

On Windows, call `ActiveStage.PollRdpdrDeferred()` on a short timer, such as every 50 ms, even while the server sends no frames.
Directory notifications and waiting file locks can complete asynchronously, and `Process` drains completions only after incoming frames.
Serialize polling and `Process` with their transport writes, and write all returned response frames in order before the next operation.
Dispose each output iterator, output and response frame after use.

Call `ClientConnector.WithStaticChannelRdpdr(computerName, smartCardDeviceId)` to add smartcard redirection.
That call keeps the drives selected in the configuration.
On Linux and macOS it fails when a drive is selected.
Drive IDs start at one, so choose a smartcard device ID that does not match a selected drive.
Native audio playback can be attached before or after RDPDR without dropping its drive or smartcard configuration.

## Native audio

Attach native playback and, optionally, microphone capture before starting the connector.
Create a new `NativeAudio` for each connection.
Native playback joins RDPDR without redirected devices if it is absent, because Windows servers require the channel to start playback.
An existing RDPDR configuration is preserved.
An existing RDPSND channel prevents native playback from being attached, except for the silent channel installed for RDPDR compatibility.

```csharp
using var audio = NativeAudio.New(
    playback: true, capture: true, outputDevice: "", inputDevice: "", latencyMs: 0);
connector.WithNativeAudio(audio);
```

Empty device selectors follow the system default; otherwise supply a device ID or name.
The latency is in milliseconds; zero selects the native default.
Incoming audio is handled by the normal `ActiveStage.Process` loop.
Device and stream failures are logged through Rust tracing rather than returned as managed status events.

Call `PollAudio(audio)` before and after each incoming PDU and at least every 50 ms while the connection is idle.
Write each returned `ResponseFrame` to the same transport in order and dispose the output iterator and frames.
Each response can contain multiple complete RDP packets.
The bounded queue holds at least 100 ms at up to 48 kHz and two channels, including after a mono-to-stereo format change.
On the next poll, queue overflow, malformed capture PDUs, or a failed ordered format change permanently disable capture for the connection and close its dynamic channel.
An Open failure affects one capture attempt; the server can reopen the channel and retry.
Opening capture or changing its rate or channels waits up to two seconds for device readiness in the serialized session loop.
This pauses session processing, and cleanup can take longer if a driver blocks.
Capture samples received before the Open reply is queued are discarded so they cannot overtake the reply.

Serialize `PollAudio`, `StopAudio`, and `Process` with their transport writes on the same pipeline.
Finish writing each call's returned frames before starting the next call, so capture data cannot overtake a format confirmation.
Stopping audio is permanent for the connection and does not disconnect the desktop.
Stopping audio closes capture before waiting for playback cleanup.
Dispose the stage on disconnect to release device streams.
Keep `NativeAudio` undisposed until the final `PollAudio` or `StopAudio` call.
Disposing `NativeAudio` releases its handle but does not stop an attached stage.

```csharp
async Task SendAudioOutputs(ActiveStageOutputIterator outputs)
{
    using (outputs)
    {
        while (outputs.Next() is { } output)
        {
            using (output)
            using (var frame = output.ResponseFrame)
            {
                var bytes = new byte[frame.Size];
                frame.Fill(bytes);
                await framed.Write(bytes);
            }
        }
    }
}

await SendAudioOutputs(stage.PollAudio(audio));
await SendAudioOutputs(stage.StopAudio(audio));
```

Microphone capture requires operating-system permission.
On iOS and macOS, provide `NSMicrophoneUsageDescription` and request microphone access.
On macOS, applications using the hardened runtime need the `com.apple.security.device.audio-input` entitlement.
Applications using App Sandbox need the `com.apple.security.device.microphone` entitlement.
Linux builds require ALSA development headers.
The native FFI library requires `libasound` at runtime even when audio is disabled.
Android audio is unsupported so that the Android API 21 baseline remains usable.

## Native clipboard

Create the clipboard backend for the current system: `WinCliprdr` on Windows, `LinuxCliprdr` on Linux or `MacCliprdr` on macOS.
On any other system, `New()` throws an `IronRdpException` of kind `WrongOs`.
Pass `BackendFactory()` to `Connection.Connect`, or attach `BackendFactory().BuildCliprdr()` with `ClientConnector.AttachStaticCliprdr`.
Pass each message from `NextClipboardMessage()`, which returns null when none is waiting, to `ActiveStage.SubmitClipboardMessage` and write the returned frame.
Dispose the backend when the session ends.

`LinuxCliprdr` exchanges text and images, not files, over the Wayland data-control protocol or X11.
`New()` throws when neither can be opened, or when the clipboard does not open within 10 seconds.
Its messages come from a thread of its own, so read them on a short timer.

`MacCliprdr` exchanges text, images and files.
Create it, call `Poll()` and dispose it on the main thread; `New()` and `Poll()` throw on any other thread.
Call `Poll()` every few tens of milliseconds, read the messages after each call, and call `ActiveStage.DriveClipboardTimeouts` every few seconds, writing the frame it returns.
Disposed on another thread or left to its finalizer, it leaves the content it published on the clipboard and its staged files on disk.
`Dispose()` waits up to five minutes for Finder to finish copying a pasted file.
Keep one `MacCliprdr` alive at a time: Finder's file reads reach only the one created last, so files pasted from an earlier one are incomplete.

## High-level client (`RdpClientSession`)

`RdpClientSession` runs the whole `ironrdp-client` engine (connection, auto-reconnect, graphics, audio, clipboard, drives,
printers, smart cards, WebAuthn, USB and Plug and Play redirection) on a Tokio runtime of its own, on Windows, Linux and
macOS; `New()` throws `WrongOs` elsewhere.

1. Fill a `ClientConfig`: `SetDestination` or `SetVmconnect`, the credentials (or `SetVmconnectCurrentUser` on Windows),
   the desktop size and monitors, and the redirections (`SetAudioMode`, `AddDriveLetter`/`SetLaterDrives` on Windows,
   `SetSharedFolder` elsewhere, `SetPrinters`, `SetSmartcard`, `SetWebauthn`, `AddUsbDevice`, `AddPnpDevice`, ...).
2. `RdpClientSession.New(config)`, then `Start()`. Input methods (`Key`, `UnicodeKey`, `MouseMove`, `MouseButton`,
   `MouseWheel`, `MouseMoveRelative`, `Resize`, ...) are thread-safe and can be called at any time.
3. Drain the events on a thread of your own with `NextEvent(timeout)` or `ReadEvents(token)` (never from inside a Tokio
   runtime). Dispose each `ClientEvent`. A `Frame` event gives the desktop size and the changed region: copy it with
   `CopyFrameToDesktop` straight into your bitmap (opaque BGRA) or `CopyFrameRegion`. `PointerBitmap` gives RGBA with
   premultiplied alpha through `CopyPointer`. `Ended`, with `End` and `CloseReason`, is always the last event.
4. `Close()` (or `CloseGracefully()`) and dispose the session.

The native clipboard must live on the UI thread: on Windows or macOS, call `AttachNativeClipboard()` on that thread
(the main thread on macOS) before `Start()`, keep the returned `NativeClipboard` until the session ends and dispose it
on that thread; on macOS, call its `Poll()` every few tens of milliseconds. Without it, the clipboard is a stub on
Windows and macOS, and the Linux clipboard is created by the engine. With `SetLaterDrives(true)`, drives plugged in
during the session are redirected as they appear.

`LocalDeviceList.ListUsbDevices()` and `ListPnpDevices()` (Windows MTP and PTP devices) list the instance IDs to pass
to `AddUsbDevice` and `AddPnpDevice`.

## Touch and pen input (MS-RDPEI)

- Attach the channel before connecting: `connector.WithDynamicChannelRdpei(maxTouchContacts, showTouchVisuals)`.
- Feed toolkit touch events to a `TouchFrameBuilder.New(maxTouchContacts)` with `Push(touchId, TouchPhase, x, y)` or `PushWithPressure`, in desktop coordinates.
- Feed pen samples to a `PenFrameBuilder.New()` with `Push(penId, PenPhase, x, y)` or `PushWithAttributes` for buttons, pressure, rotation and tilt; one pen is tracked at a time.
- Once `activeStage.RdpeiInputState.Touch` (or `.Pen`) is true, `activeStage.EncodeRdpeiTouch(builder)` or `EncodeRdpeiPen(builder)` returns the frame to write to the transport, or `null` when nothing is pending.
  It throws while the channel is not ready or the server suspended input, and the frames stay pending.
  One frame carries at most 32767 touch or pen frames, so call again while `HasPendingFrames` is true.
- `activeStage.EncodeRdpeiDismissHovering(contactId)` tells the server to stop tracking a hovering touch contact.
- Call `CancelAll()` when the window loses focus, `Reset()` when the session ends, and dispose the builders with it: a long suspension can leave tens of thousands of frames pending in native memory.

## Migrating from 2026.10.19

- Properties replace the `GetX()` and `SetX()` methods they duplicated.
- These types are `IDisposable`: `ActiveStage`, `ActiveStageOutput`, `ActiveStageOutputIterator`, `ClientConnectorState`, `ClipboardMessage`, `ClipboardSvcMessage`, `ConnectionResult`, `CredsspProcessGenerator`, `CredsspSequence`, `CredsspSequenceInitResult`, `DecodedImage`, `DecodedPointer`, `DirectDvcEvent`, `DirectDvcEventQueue`, `FfiFileContentsResponse`, `FormatDataResponse`, `LinuxCliprdr`, `MacCliprdr`, `NativeAudio`, `PenFrameBuilder`, `TouchFrameBuilder`, `VecU8`, `WinCliprdr` and `WriteBuf`.
  Every other type is released by its finalizer, so drop `using` and `Dispose()` on it.
- Dispose `WinCliprdr` on the thread that created it, because only that thread can remove its window subclass.
- Dispose each `CredsspProcessGenerator` before calling or disposing its `CredsspSequence`.
  Use `using` for the sequence so cancellation and I/O errors release the security context.
- `DecodedImage.Data` is gone: size a buffer with `DataSize` and copy into it with `FillData`.
  `ResponseFrame`, `WindowingOrders` and `DecodedPointer.Data` return a `VecU8` instead of a `BytesSlice`.
- `WindowingOrders` reports an encoding failure as `IronRdpErrorKind.EncodeError` instead of `Generic`.
- A native object rejects overlapping calls with `InvalidOperationException`.
  Serialize access to `ActiveStage` and `DecodedImage` across the PDU loop, input handlers and clipboard, as the Avalonia example does with one lock.
- `FastPathInputEventIterator.Encode()` returns the Fast-Path Input PDUs for the events of one `InputDatabase.Apply` as a `VecU8`, ready for `Framed.Write`.
  It reads no `ActiveStage` or `DecodedImage`, so call it outside that lock and input no longer waits on frame decoding.
  `ActiveStage.ProcessFastpathInput` sends the same bytes; keep it, under the lock, only when `PointerSoftwareRendering` is on, because it also redraws the pointer in the image.
  `InputDatabase` tracks pressed keys and buttons, so keep calling `Apply` from one thread.

[Diplomat]: https://github.com/rust-diplomat/diplomat
[MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp
