# Iron Remote Desktop RDP

This is implementation of `RemoteDesktopModule` interface from [iron-remote-desktop](../iron-remote-desktop) for RDP connection.

## Development

Make your modification in the source code then use [iron-svelte-client](../iron-svelte-client) to test.

## Build

Run `npm run build`

## Usage

As member of the Devolutions organization, you can import the Web Component from JFrog Artifactory by running the following npm command:

```shell
$ npm install @devolutions/iron-remote-desktop-rdp
```

Otherwise, you can run `npm install` targeting the `dist/` folder directly.

Import the `iron-remote-desktop-rdp.umd.cjs` from `node_modules/` folder.

## Credentials

`credentialsCallback(callback)` is the only way to pass the RDP account credentials.
The session ignores `withUsername`, `withPassword`, and `withServerDomain`.
The callback runs once, before the connection opens, and returns `{ username, password, domain, kdcProxyUrl }` or a promise of it; `domain` and `kdcProxyUrl` are optional.
Rejecting the promise ends the connection, for example when the user dismisses a login dialog.
An empty `username` or `password` ends the connection as a logon failure, and an empty `domain` or `kdcProxyUrl` counts as left out.

```ts
import { ConfigBuilder } from '@devolutions/iron-remote-desktop';
import { credentialsCallback } from '@devolutions/iron-remote-desktop-rdp';

const config = new ConfigBuilder()
  .withDestination('host.example.test:3389')
  .withProxyAddress('wss://example.test/rdp')
  .withAuthToken('token')
  .withExtension(credentialsCallback(() => showLoginDialog()))
  .build();
```

Split a `DOMAIN\user` entry into `username` and `domain` before returning it.
Without CredSSP the session sends both as given in the Client Info PDU, so a qualified `username` would reach the server unsplit.

For Kerberos through a KDC proxy, the callback also returns `kdcProxyUrl`; there is no other way to pass it.
A proxy that authorizes a single realm can be set up in the callback, once the user has entered the domain.

Which credentials the session needs depends on the security protocols it offers:

| Configuration                                                                            | Credentials                                                                                     |
| ---------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| CredSSP offered (the default)                                                            | `credentialsCallback` is required; without it, `connect()` fails before opening the connection. |
| `entraAssertion`                                                                         | None; the server takes the user from the access token. Setting a callback as well is an error.  |
| No CredSSP (`enableCredssp(false)` or `enableStandardRdpSecurity(true)`) with a callback | Sent in the Client Info PDU, and the server logs on with them.                                  |
| No CredSSP without a callback                                                            | None; the user signs in on the Windows logon screen.                                            |

The requirement depends on what the session offers, not on what the server picks: to let the user sign in on the Windows logon screen of a server without Network Level Authentication, call `enableCredssp(false)`.

## Offscreen canvas

`renderCanvas` takes a canvas element, which a session in a worker cannot have.
Pass `offscreenCanvas(canvas)` to the session builder there instead.
The page gets the `OffscreenCanvas` from its canvas element with `transferControlToOffscreen()` and posts it to the worker.

```ts
// On the page
const canvas = element.transferControlToOffscreen();
worker.postMessage({ canvas }, [canvas]);

// In the worker, with the canvas from the message
builder.extension(offscreenCanvas(canvas));
```

When both are set, the offscreen canvas is used, in whichever order they were set.

## Running in a worker

By default a session decodes and draws on the page's main thread, so a busy remote desktop delays the page's own work, input included.
`workerBackend` runs the sessions in a [dedicated worker](https://developer.mozilla.org/docs/Web/API/DedicatedWorkerGlobalScope) instead.
Give it to the component in place of `Backend`, and do not call `init`: the page itself then loads no WASM.
A page that also has a component on `Backend` calls `init` for that one as usual.

```ts
import { workerBackend } from '@devolutions/iron-remote-desktop-rdp';

const backend = workerBackend(
  () => new Worker(new URL('@devolutions/iron-remote-desktop-rdp/worker.js', import.meta.url), { type: 'module' }),
  { logLevel: 'INFO' },
);
element.module = backend;
```

The callback starts the package's `worker.js`, which loads `iron-remote-desktop-rdp.js` from its own folder.
How to name the file depends on the bundler, and a content security policy has to allow it in `worker-src`.
No shared memory is involved, so the page needs no cross-origin isolation headers.

The configuration, input, resizing, the cursor and the clipboard (text, HTML and images) work as with `Backend`.
A session in a worker does not support file transfer, drives, printers, audio, the camera and RemoteApp yet: `connect()` fails and names what it does not support.
`invokeExtension` takes only `displayUpdates` there.

The page hands its canvas over to the worker for good:

- Read the canvas's `width` and `height`, but do not set them.
- The component can connect again after a session ends, and uses the same worker.
- When the worker itself fails, the session ends with an error and the component needs to be created again.
- `backend.dispose()` ends the worker once the component is gone.

## Standard RDP Security

`enableStandardRdpSecurity(true)` opts into `PROTOCOL_RDP` with
`ENCRYPTION_LEVEL_NONE` and disables TLS and CredSSP negotiation. This is
intended only for trusted RDCleanPath deployments where the WebSocket and the
proxy-to-server transport already provide the required security.

```ts
import { ConfigBuilder } from '@devolutions/iron-remote-desktop';
import { enableStandardRdpSecurity } from '@devolutions/iron-remote-desktop-rdp';

const config = new ConfigBuilder()
  .withDestination('localhost:3389')
  .withProxyAddress('wss://example.test/rdp')
  .withAuthToken('token')
  .withExtension(enableStandardRdpSecurity(true))
  .build();
```

## Microsoft Entra ID sign-in

`entraAssertion(sign)` signs in with RDS AAD Auth (`PROTOCOL_RDSAAD`) instead of CredSSP, for Microsoft Entra joined hosts.
The application acquires the RDP access token and the AAD nonce from the Microsoft identity platform; the username and password are not needed.

```ts
import { ConfigBuilder } from '@devolutions/iron-remote-desktop';
import {
  entraAssertion,
  entraReqCnf,
  generateEntraPopKey,
  signEntraAssertion,
} from '@devolutions/iron-remote-desktop-rdp';

const key = await generateEntraPopKey();
// Request the token for `${resourceUri}/user_impersonation` with `req_cnf` set to this value.
const reqCnf = await entraReqCnf(key.publicKey);

const config = new ConfigBuilder()
  .withDestination('host.example.test:3389')
  .withProxyAddress('wss://example.test/rdp')
  .withAuthToken('token')
  .withExtension(
    entraAssertion((serverNonce) => signEntraAssertion({ accessToken, resourceUri, serverNonce, aadNonce, key })),
  )
  .build();
```

`resourceUri` is `ms-device-service://termsrv.wvd.microsoft.com/id/<device ID>` or `.../name/<hostname>`.
Prefer the device ID: device names are not unique in a tenant, and the host rejects a token issued for another device.
The host expects the authentication request in a single TLS record, so the proxy must not split it.

## RDCleanPath errors

When the proxy rejects the connection, the error's `rdcleanpathDetails()` carries the RDCleanPath `errorCode`.
`RDCleanPathErrorCode` names the standard codes; codes 16384 to 32767 are specific to the proxy in use.

```ts
import { RDCleanPathErrorCode } from '@devolutions/iron-remote-desktop-rdp';

if (error.rdcleanpathDetails()?.errorCode === RDCleanPathErrorCode.EXPIRED) {
  // Ask the user to sign in again
}
```

## Audio playback

Register `audioPlayback(callback)` before connecting to receive audio from the remote desktop.
Playback is disabled unless a callback is supplied.
The embedding application owns playback, scheduling, and audio resources.

The callback receives these message shapes.

| Message                                        | Fields                                                                                                                           |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `{ type: 'wave', sampleRate, channels, data }` | `sampleRate` is in Hz; `channels` is the channel count; `data` is a `Uint8Array` of interleaved signed 16-bit little-endian PCM. |
| `{ type: 'volume', left, right }`              | Each number is the corresponding raw SNDVOL channel value divided by 65535, ranging from 0 (silence) to 1 (full volume).         |
| `{ type: 'close' }`                            | Playback closed or format negotiation started, including the initial negotiation before any wave.                                |

The volume numbers preserve the protocol's logarithmic level scale, as specified by [MS-RDPEA §2.2.4.1 Volume PDU] and [§2.2.2.2 Client Audio Formats and Version PDU].
They are not linear amplitude gains; mapping them to a playback API is the embedding application's responsibility.
The extension advertises stereo 16-bit PCM at 48,000, 44,100, and 22,050 Hz in that preference order.

With `audioPlaybackAdpcm(true)`, it takes stereo IMA ADPCM at the first of these rates the server offers it at, and PCM as above when there is none.
IMA ADPCM needs a quarter of the bytes of PCM at the same rate and is lossy.
The client decodes it, so the messages stay the same.

A `close` message can arrive while the application has no active playback and again during renegotiation.
It does not mean the RDP session ended, and subsequent wave messages can resume playback.

[MS-RDPEA §2.2.4.1 Volume PDU]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/d13a7930-00cc-4cdb-a17d-7bda00f6edb7
[§2.2.2.2 Client Audio Formats and Version PDU]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/d58d4d57-cb36-453a-866f-86beacc6d79b

## Camera

Register `camera(callback)` before connecting to redirect one camera to the remote desktop, shown there as `Browser camera` or the name given with `cameraName(name)`.
The device offers MJPEG at 640x480 (30 and 15 fps), 320x240 (15 fps) and 1280x720 (15 fps), in that preference order; with `cameraH264(true)` it offers H.264 at the same sizes ahead of them.
Its current media type is the first offered until the server selects one, and stays the last selected across stops.
The embedding application owns the capture and the encoding.

The callback receives these message shapes.

| Message                                         | Fields                                                                                                                |
| ----------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `{ type: 'start', width, height, fps, format }` | The size the server started the stream in, and its format, `'mjpeg'` or `'h264'`; capture in it until a stop message. |
| `{ type: 'stop' }`                              | The server stopped the stream, deactivated the device or closed its channel.                                          |

A stream restarted in another format gets a stop message before its start message.
No stop message follows the end of the session itself; the session's end is that signal.

After a start message, push each frame, a JPEG or an H.264 access unit, with `session.invokeExtension(cameraSample(frame))`.
The server asks for frames one Sample Request at a time ([MS-RDPECAM §2.2.3.13 Sample Request]).
A frame answers the oldest pending request at once; with no request pending it is held until the next request.
`invokeExtension` returns `true` when a frame went out and none is left held.
It returns `false` when a frame is held, when no stream is running, in which case the frame is dropped, and when the server refused the frame and got a Sample Error Response instead.
An MJPEG frame replaces any held frame.
An H.264 frame queues behind the held frames, because every picture but a key frame depends on the ones before it.
Push H.264 access units in decode order, as the encoder emits them: the queue keeps that order, and a picture whose references were never pushed cannot be told from a good one.
The queue holds 30 frames; a frame pushed when it is full is dropped with the queue, and the callback gets a stop message and a new start message: capture afresh, so that the next frame is a key frame.
A held H.264 frame the server refuses ends the capture the same way, since the frames behind it would decode against a picture the server never got.
Held frames are discarded when the stream stops or restarts, so a new stream never gets a frame of the old size or format.

Before encoding an H.264 frame, ask `session.invokeExtension(cameraWanted())` how many frames to encode: the pending requests no held frame answers, plus one held ready for the next request, so it goes out without an encode in the round trip.

[MS-RDPECAM §2.2.3.13 Sample Request]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpecam/

## RemoteApp

Register `remoteApp({ program, arguments, workingDirectory })` before connecting to start the session in RemoteApp mode ([MS-RDPERP]).
The server runs only the programs it is asked for, and the canvas shows their windows at their places on the server's desktop, over black.
`program` is a path, or `||alias` for a program the server publishes under that alias; `arguments` and `workingDirectory` are optional.
A server that does not support RemoteApp refuses the session, and an invalid value fails `connect`.

A minimized window is not drawn and has no way back on its own.
Register `railWindowsCallback(callback)` to receive the windows a taskbar would show whenever they change, and act on one with `session.invokeExtension(railWindowCommand(id, command))`, where `command` is `'activate'`, `'restore'`, `'minimize'`, `'maximize'` or `'close'`.

| Field    | Meaning                                                  |
| -------- | -------------------------------------------------------- |
| `id`     | The server's window ID, which `railWindowCommand` takes. |
| `title`  | The window's title.                                      |
| `state`  | `'normal'`, `'minimized'` or `'maximized'`.              |
| `active` | Whether the window is the server's active window.        |

`session.invokeExtension(railExecute(app))` starts another program in the session.
Register `railExecuteResultCallback(callback)` to receive the server's answer to each launch, `{ program, result, code }`: `result` is `'ok'`, `'hookNotLoaded'`, `'decodeFailed'`, `'notInAllowList'`, `'fileNotFound'`, `'fail'` or `'sessionLocked'` ([MS-RDPERP §2.2.2.3.2 Server Execute Result PDU]), and `code` the server's raw result.

[MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
[MS-RDPERP §2.2.2.3.2 Server Execute Result PDU]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/

## Session statistics

`session.invokeExtension(stats())` returns the session's figures so far as a plain object.

| Field                        | Meaning                                                                                                                                                                                                                                                               |
| ---------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bytesReceived`, `bytesSent` | Bytes of the frames the session read and wrote after the connection sequence.                                                                                                                                                                                         |
| `framesDrawn`                | Turns of the session loop that drew at least one region on the canvas.                                                                                                                                                                                                |
| `network`                    | `null` until the server sends a Network Characteristics Result ([MS-RDPBCGR §2.2.14.1.5]); then `{ baseRttMs, averageRttMs, bandwidthKbps }` in milliseconds and kilobits per second, with `baseRttMs` and `bandwidthKbps` present once the server has reported them. |

The figures stay readable after the session ends.

[MS-RDPBCGR §2.2.14.1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/228ffc5c-b60c-4d3e-9781-ac613f822fdf

## Virtual Printer

Register `printJobStreamCallbacks` before connecting to enable the browser-side
RDPDR virtual printer. The RDPDR backend forwards write chunks as they arrive
instead of buffering the completed job in Rust.

By default, the web connector follows FreeRDP's macOS heuristic where possible:
browser-reported macOS 14+ uses `Microsoft Print to PDF`, and other clients use
`MS Publisher Imagesetter` for PostScript data. Pass
`printerDriverName(PrinterDriverName.PostScript)` or another explicit driver if
your target host requires a different installed driver. Jobs larger than 128 MiB
are rejected, and queued write chunks are bounded to protect browser memory.

To announce several printers, such as every printer of the local computer, pass
`printers([{ name, driverName?, deviceId?, isDefault?, network? }])` instead of
`printerName`, `printerDeviceId` and `printerDriverName`. Printers without a
`deviceId` get the lowest free ID from 2 up, and printers without a `driverName`
use `printerDriverName` (or the platform default). At most one printer may be
marked `isDefault`; when none is, the first one is the default. An empty list, a
duplicate name or `deviceId`, or a property of the wrong type fails the
connection; leave the extension out to announce the single printer above. `onJobStart(fileId, deviceId)` tells which printer a job
was sent to, and the optional `onPrinterAnnounced(deviceId, accepted, resultCode)`
reports the host's answer to each announcement. A host that lacks the named
driver may still accept the announcement and only log that it could not create
the queue.

## Drive Redirection

A page cannot open local files, so redirected drives are served by the page itself.
Register `driveRequestCallback(request => ...)`, which turns drive redirection on.
Announce drives at connect with `drives([{ deviceId, name }])` (device IDs unique among drives and printers), or during the session with `session.invokeExtension(addDrive({ deviceId, name }))`, and withdraw one with `session.invokeExtension(removeDrive(deviceId))`.
Each filesystem request of the host arrives at the callback as a `DriveRequest`; answer every one with a nonzero `id` through `session.invokeExtension(driveReply({ id, status, ... }))`, in any order.
`status` is an NTSTATUS (0 is success).

The requests are `create` (path relative to the drive root, with the raw MS-SMB2 access, disposition and options; reply with `fileId` and `information`), `close`, `flush` (save what the handle wrote and reply with whether it was saved), `read`, `write`, `stat`, `list` (a `\dir\pattern` query; reply with every matching entry at once, which WASM then enumerates), `volume` (`total` and `free` bytes), `setBasic`, `setSize`, `setDelete` and `rename`.
`announced` reports the host's answer to each drive's announcement, an added drive's included, and `reset` means every handle is gone; neither takes a reply.
A drive that could not be announced, such as one whose device ID is taken, is reported as `announced` with STATUS_UNSUCCESSFUL.
A removed or rejected drive's pending requests are cancelled, and replies to them are ignored.
A removal goes to the host once the drive's cancellations have, and once the host has answered the drive's announcement; until then its device ID cannot be added again.
A rejected drive's device ID can be added again at once.
Removing a device ID that is not a drive the page added does nothing.
Times are Unix milliseconds.
The `close` of a handle that changed nothing has `id` 0 and takes no reply, and its flushes are answered in WASM; a `create` that superseded or overwrote its file counts as a change.
Byte-range locks and device controls are answered in WASM.
A change notification is answered when the host itself changes the directory it watches, with STATUS_NOTIFY_ENUM_DIR, so the watcher lists the directory again; changes made outside the session are not seen.

The page decides what a drive exposes: it must confine paths to the shared folder
itself (the host can send `..` or names of links).
