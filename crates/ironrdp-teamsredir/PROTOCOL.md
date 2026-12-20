# Teams media optimization channels

No Microsoft Open Specification documents these channels.
This document describes them following the Windows App 2.0.1747.0 client (`MicrosoftCorporationII.Windows365_2.0.1747.0_x64`), which ships three plugins for them:

| Plugin | Version | Dynamic channel | Purpose |
|---|---|---|---|
| `MsRdcWebRTCAddIn.dll` (WebRTC Redirector) | 3.1.2609.30001 | `com.microsoft.rdc.dvc.webrtc.1` | Classic Teams media optimization: the session drives a WebRTC stack on the endpoint |
| `MsTeamsPluginAvd.dll` (SlimCore plugin) | 2026.42.01.9 | `com.microsoft.rdc.dvc.cpc.1` | New Teams media optimization: the endpoint loads the Teams media engine (SlimCore) |
| `CallRemoting.dll` (WebView call remoting) | | `com.microsoft.rdc.dvc.wvr.1` | A Microsoft-hosted calling page runs in a hidden WebView2 on the endpoint |

Each plugin is a standard dynamic channel plugin: `VirtualChannelGetInstance` returns an `IWTSPlugin` whose `Initialize` creates a listener for its channel name, and the channel callback's `OnDataReceived` handles server messages.
All three channels carry one UTF-8 JSON text per dynamic channel message; dynamic channel fragmentation and reassembly are the only framing.
The WebRTC and WebView clients send nothing when their channel opens, and no open-time message was found in the SlimCore plugin: the server speaks first.

## WebRTC redirection

### Registration

The plugin reads its settings from `HKCU\Software\Microsoft\Terminal Server Client\Default\AddIns\WebRTC Redirector`, including `MaxSimulcastLayers`, `MaxOutgoingResolution`, `UseHardwareEncoding`, and `clipRectMode`.

### Framing

Each message is one JSON object.
The client copies a received message and appends a NUL before parsing, so a server message may or may not end with a NUL.
Every client message ends with a NUL terminator, which the length of the dynamic channel message includes.

The client's JSON writer emits compact JSON (no whitespace) and formats numbers with `%.15f` before trimming trailing zeros and the decimal point, so integers appear as plain integers.
It reads numbers as doubles and converts IDs with `GetNumberValueAsInteger`, so `7.0` reads as 7.
A member that is missing reads as its default: zero for a number, an empty string, or no arguments.
A member of another JSON type is converted rather than ignored, by the JSON reader the plugin links (`JSON::Field`, `MsRdcWebRTCAddIn.dll` 3.1.2609.30001):

- `GetNumberValueAsInteger` (`0x18001833E`, conversion at `0x18001907C`) truncates a number toward zero to an unsigned 64-bit integer, the way the MSVC `double` to `unsigned __int64` conversion does: `7.9` reads as 7, `-0.5` as 0, a negative number down to -2^63 as its two's complement (`-1` reads as `0xFFFFFFFFFFFFFFFF`), and a number below -2^63 or from 2^64 up as `0x8000000000000000`.
  An infinite or NaN number reads as the default.
- It reads a boolean as 1 or 0, and a string with `swscanf` and the format `%I64u` (`0x180019002`), so `"12"` reads as 12, `"12abc"` as 12, and a string `swscanf` cannot convert as the default.
- `GetNumberValue` (`0x1800182FE`, conversion at `0x180018F6A`) reads a boolean as 1.0 or 0.0 and a string with `%lf`.
- `GetBoolValue` (`0x180019134`) reads a string as true when it equals `true` without regard to case or equals `1`, and a number as true when it is not zero.
- `GetStringValueAsUtf8` (`0x180018EFC`) reads any member that is not a string as an empty string.

These conversions handle only fields tagged string (1), number (2) and boolean (3), so a member of any other JSON type, such as null, an object or an array, reads as the default.

IronRDP converts this way only the envelope's `rpcCallId` and `rpcObjectId` and the two arguments of `notifyVisibilityChanged`.
It reads the members of other arguments only when they have the expected JSON type, so `{"muted":1}` or an argument's `rpcObjectId` written as a string reads as its default there, where Windows App converts it.
Receivers parse the JSON, so member order carries no meaning; IronRDP writes members in the order listed below.

### Request (server to client)

```json
{"rpcCallId":7,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"createOffer","rpcArgs":[{"offerToReceiveAudio":true}]}
```

| Member | Type | Meaning |
|---|---|---|
| `rpcCallId` | number | Correlates the response; 0 means the client sends no response |
| `rpcObjectType` | string | Remote object type, see [Object types and methods](#object-types-and-methods) |
| `rpcObjectId` | number | Object ID the session assigned; 0 for constructors and the redirector |
| `rpcName` | string | Method name |
| `rpcArgs` | array | Positional arguments |

`setVersionInfo` also carries top-level `session` and `features` objects (see [Handshake](#handshake)).

The client dispatches on `rpcObjectType` and then `rpcName`.
An unknown object type fails with `hr` `0x80070032` (`HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`).
Asynchronous methods, such as `createOffer`, respond when the operation completes.

### Response (client to server)

```json
{"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"createOffer","rpcCallId":7,"hr":0,"result":{"desc":{"type":"offer","sdp":"v=0..."}}}
```

The client copies `rpcObjectType`, `rpcObjectId` (omitted when 0), and `rpcName` from the request, then sets `rpcCallId` and `hr`, a signed 32-bit HRESULT.
`result` carries the method's return value when it has one.
Failures add a top-level `errorDetails` string, which the client truncates to 255 characters; WebRTC errors add `result.RtcError` (number) and `result.RtcErrorDetails` (string).
A request with `rpcCallId` 0 gets no response.

### Event (client to server)

```json
{"rpcEventTarget":{"rpcObjectType":"RTCPeerConnection","rpcObjectId":3},"rpcEventName":"icecandidate","hr":0,"rpcEventArgs":{"candidate":{"candidate":"candidate:1 1 udp ...","sdp_mid":"0","sdp_mline_index":0}}}
```

`rpcEventTarget.rpcObjectId` is omitted when 0.

### Handshake

The session opens the redirector by calling `RDWebRTCRedirector.setVersionInfo` (object ID 0).
The client sends no response; it answers with the `sessioninfo` event on `RDWebRTCRedirector` (object ID 0):

| Member of `rpcEventArgs` | Content in Windows App |
|---|---|
| `display.width`, `display.height` | Display size; 1920 by 1080 when unknown |
| `version.clientOSName`, `clientOSVersionDetail`, `clientOS`, `clientPlatform`, `clientOSProductSKU` (number), `clientAppName`, `clientAppVersion` | Endpoint identification |
| `version.webRTC` | `M133 (02.10.25) (cd3e295)`, the libwebrtc build |
| `version.webRTCRedirector` | `3.1.2609.30001` |
| `version.oobClient` | Present when the out-of-band client is available |
| `session.vdiMode` | 1 when the request's `session.remoteApp` is true, else 0 |
| `session.endpointId`, `session.activityId` | Endpoint ID, and the connection's activity GUID in braced form |
| `features.clipRectMode` | `clipRegion` when the `clipRectMode` registry setting is enabled (the default), else `disabled` |
| `features.screenshare`, `multimonitorscreenshare` | `enabled` |
| `features.appshare` | `enabled` in RemoteApp sessions, else follows the request's `features.appshareServiceSupport` |
| `features.givecontrolv2` | Follows the request's `features.givecontrolv2ServiceSupport` |
| `features.appshareClientSupport`, `givecontrol`, `microphone`, `hid`, `datachannel`, `unifiedplan`, `e911info`, `sharesystemaudio`, `secondaryringer`, `mirrormyselfvideo`, `backgroundeffects` | `enabled` or `disabled` |
| `features.maxSimulcastLayers`, `maxOutgoingResolution` | Numbers from the registry settings |

IronRDP reports only what its backends serve, so it differs from Windows App here.
It reports `screenshare`, `multimonitorscreenshare`, `appshare`, `appshareClientSupport`, `givecontrol`, `givecontrolv2`, `hid`, `e911info`, `sharesystemaudio`, `secondaryringer` and `backgroundeffects` as `disabled`, as its backends capture no screen, window or system audio and take no remote control.
It reports `microphone` as `enabled` only when the media platform lists a microphone, and `mirrormyselfvideo` only when a video renderer is set.
It reports `maxSimulcastLayers` as 1 and `maxOutgoingResolution` as the integrator's value, 720 by default; the defaults of Windows App's registry settings were not recovered.

### Object types and methods

| Object type | Methods |
|---|---|
| `RTCPeerConnection` | `createPeerConnection`, `createOffer`, `createAnswer`, `setLocalDescription`, `setRemoteDescription`, `addIceCandidate`, `setConfiguration`, `close`, `addTrack`, `removeTrack`, `addTransceiver`, `getStats`, `createDataChannel` |
| `RTCDataChannel` | `close`, `send` |
| `RTCRtpTransceiver` | `setDirection`, `setCodecPreferences` |
| `RTCRtpSender` | `replaceTrack`, `setStreams`, `setParameters`, `getParameters`, `getStats` |
| `RTCRtpReceiver` | `getStats` |
| `RTCDTMFSender` | `insertDTMF` |
| `MediaStream` | `createMediaStream` |
| `MediaStreamTrack` | `createMediaStreamTrack`, `stop`, `applyConstraints`, `onEnabledAttributeChanged`, `notifyHostSessionAppShareOcclusions`, `notifyHostSessionAppShareWindowClosed` |
| `MediaElement` | `createMediaElement`, `setAttribute`, `play`, `pause`, `setSinkId`, `notifyVisibilityChanged`, `notifyObjectFitChanged`, `notifyTransformChanged`, `shutdown` |
| `MediaDevices` | `enumerateDevices`, `getScreensAsync`, `getWindowsAsync`, `notifyWindowsSourcesFromHost`, `setScreenSharePanelId` |
| `ScreenCaptureSource` | `getPreviewAsync`, `getIcon` |
| `AudioContext` | `close` |
| `AudioNode` | `connect`, `disconnect` |
| `HidManager` | `startWithDeviceFilter`, `stop`, `enumerateDevices` |
| `HidDevice` | `property`, `open`, `close`, `setValue`, `setFeatureReport`, `readFeatureReport`, `setOutputReport`, `allElements` |
| `ControlInjector` | `createControlInjector`, `setAvatar`, `showVirtualCursor`, `injectMouseEvent`, `injectKeyboardEvent`, `injectClipboardText`, `dispose` (RemoteApp only, after a user consent prompt) |
| `RDWebRTCRedirector` | `setVersionInfo`, `notifyClipRectChanged`, `playNotifyAudio`, `pauseNotifyAudio`, `getE911Info`, `setTeamsAppVolume`, `EnableEffects`, `DisableEffects`, `processHotkeyInput`, `sendBRBLogs`, `setTeamsCallInfo` |

Argument and result members the client reads or writes, by method:

- `createPeerConnection`: `rpcArgs[0]` is the `RTCConfiguration` (`iceServers[].urls`, `username`, `credential`; `bundlePolicy` `max-bundle`, `balanced`, or `max-compat`; `sdpSemantics` `plan-b` or `unified-plan`; `iceTransportPolicy` `relay` or `all`; `rtcpMuxPolicy` `require` or `negotiate`; `audioPortRange`, `videoPortRange`, `disableProxy`), and `rpcArgs[1].optional[0]` may set `ice_inactive_timeout` and `googCpuOveruseDetection`.
  The result carries `sendCapabilities.audio`, `sendCapabilities.video`, `recvCapabilities.audio`, and `recvCapabilities.video`.
- `createOffer`, `createAnswer`: options `offerToReceiveVideo`, `offerToReceiveAudio`, `voiceActivityDetection`, `iceRestart`, `useRtpMux`, `numSimulcastLayers`; result `desc.type`, `desc.sdp`.
- `setLocalDescription`, `setRemoteDescription`: `rpcArgs[0].type`, `rpcArgs[0].sdp`.
- `addIceCandidate`: `rpcArgs[0].candidate`, `sdp_mid`, `sdp_mlineindex`.
- `addTrack`: `trackRpcObjectId`, `senderRpcObjectId`, `streamRpcObjectIds`, `reuseSender`.
- `addTransceiver`: `transceiverRpcObjectId`, `senderRpcObjectId`, `receiverRpcObjectId`, `kind`, `direction`, `sendEncodings`, `streams`.
- `RTCDataChannel.send`: `rpcArgs[0].data` or `rpcArgs[0].base64MessageData`.
- `setDirection`: `direction` (`sendrecv`, `sendonly`, `recvonly`, `inactive`, `stopped`); `setCodecPreferences`: `codecs[].mimeType`, `clockRate`, `sdpFmtpLine`.
- `replaceTrack`: `trackRpcObjectId`, `renderHintId`, `hostWindowElevated`; `setStreams`: `streams[].id`.
- `setParameters`, `getParameters`: `encodings[].active`, `rid`, `maxBitrate`, `maxFramerate`, `scaleResolutionDownBy`; `codecs`; `headerExtensions[].uri`, `id`, `encrypted`; `rtcp.cname`, `rtcp.reducedSize`; `transactionId`.
- `createMediaStream`: `rpcArgs[0].id`, and constraints `video.mandatory.minWidth`, `minHeight`, `maxWidth`, `maxHeight`, `maxFrameRate`, `sourceId`, and `audio.deviceId`.
- `notifyHostSessionAppShareOcclusions`: `skipCapturing`, `controlInjectionEnabled`, `desktopWindowRect`, `clientWindowRect`, `occlusionRects[]` (`left`, `top`, `right`, `bottom`).
- `createMediaElement`: `rpcArgs[0]` is the element kind; `video` marks a video element, see [Video element placement](#video-element-placement).
- `MediaElement.notifyVisibilityChanged`: `rpcArgs[0]` is a boolean, and for video elements `rpcArgs[1]` is the `renderHintId` string, see [Video element placement](#video-element-placement).
- `MediaElement.setAttribute`: `srcObject` (`{"rpcObjectType":"MediaStream","rpcObjectId":N}`), `autoplay`, `muted`, `loop`, `data-vdi_videoid`; `notifyObjectFitChanged`: `fill`, `contain`, or `cover`; `notifyTransformChanged`: `scaleX(-1)`.
- `RDWebRTCRedirector.notifyClipRectChanged`: the client reads no argument and completes the call.
- `setScreenSharePanelId`: `sourceId`, `sharingSourceType`, `description`, `width`, `height`, `boundsRect`.
- `getIcon`: `width`, `height`, `sourceId`; result `base64PNGData`.
- `insertDTMF`: `tones`, `duration`, `gap`.
- `AudioNode.connect`, `disconnect`: `track`, `kind` (`audio` or `systemaudio`).
- `injectMouseEvent`: `ctrlMouseData` (`type`, `buttonType`, `buttonDown`, `wheelButtonDown`, `xPos`, `yPos`, `wheelRotation`); `injectKeyboardEvent`: `ctrlKbdData` (`codeType`, `keyUp`, `repeat`, `extended`, `extended1`, `code`); `injectClipboardText`: `ctrlClipboardData` (`size`, `data`).
- `HidDevice.setValue`: `usagePage`, `usage`, `value`; `setOutputReport`: `reportId`, `data`.
- `playNotifyAudio`, `pauseNotifyAudio`: `audioId`, `uri`, `loop`, `sinkId`; `setTeamsAppVolume`: `sessionVolume`.

### Events

| Target | Event | `rpcEventArgs` |
|---|---|---|
| `RTCPeerConnection` | `icecandidate` | `candidate` (`candidate`, `sdp_mid`, `sdp_mline_index`, `foundation`, `component` `rtp` or `rtcp`, `protocol`, `tcpType`, `priority`, `address`, `port`, `type`, `relatedAddress`, `relatedPort`, `usernameFragment`) |
| `RTCPeerConnection` | `negotiationneeded` | |
| `RTCPeerConnection` | `signalingstatechange`, `iceconnectionstatechange`, `connectionstatechange`, `icegatheringstatechange` | `state` (`stable`, `have-local-offer`, ..., `new`, `checking`, `connected`, `completed`, `failed`, `disconnected`, `closed`, `gathering`, `complete`) |
| `RTCPeerConnection` | `track` | `receiver` (`rpcObjectId`, `id`, `kind`), `track` (`rpcObjectId`, `id`), `stream` (`rpcObjectId`, `id`); the client allocates these object IDs |
| `RTCPeerConnection` | `removetrack`, `removestream` | |
| `RTCPeerConnection` | `datachannel` | `datachannel` (`rpcObjectId`, `label`, `id`, `negotiated`, `ordered`, `maxPacketLifeTime`, `maxRetransmits`, `protocol`, `state`) |
| `RTCDataChannel` | `message`, `state` | |
| `RTCDTMFSender` | `tonechange` | |
| `MediaDevices` | `devicechange` | |
| `HidManager` | `device-attached`, `device-detached` | |
| `HidDevice` | `input-report` | |
| `RDWebRTCRedirector` | `sessioninfo` | See [Handshake](#handshake) |
| `RDWebRTCRedirector` | `vdiCallConstraintsChanged` | `callConstraints` (`maxSimulcastLayers`, `maxOutgoingResolution`) |
| | `vdiScreenTopologyChanged`, `screenCaptureStateChanged`, `vdiE911InfoChanged` | |

### Video element placement

No WebRTC channel message carries an element's position, size, or clip region.
The session names, for each video element, a geometry mapping of the Geometry Tracking Virtual Channel Extension ([MS-RDPEGT]), and the endpoint draws the element where that mapping's geometry updates place it:

1. `createMediaElement` with `rpcArgs[0]` equal to `video` creates a video element; other kinds never get a mapping.
2. `notifyVisibilityChanged` on a video element carries the mapping ID in `rpcArgs[1]`, the `renderHintId`, as a string of decimal digits.
   The client reads it on every call, so a later call can rebind or unbind the element; 0 means no mapping.
3. The client asks the RDP client core for a renderer bound to that mapping ID through `IWTSBitmapRenderService::GetMappedRenderer`, obtained as the `RDCLIENT_BITMAP_RENDER_SERVICE` (`{e4cc08cb-942e-4b19-8504-bd5a89a747f5}`) plugin service.
4. The RDP client's geometry tracking plugin implements that service, keyed by the MS-RDPEGT `MappingId`: each `MAPPED_GEOMETRY_PACKET` for the mapping sets the renderer's position from the top-level and tracked rectangles, its size from the tracked rectangle, and its clip region from the packet's region rectangles.
5. The renderer reports the target rectangle back through `IWTSBitmapRendererCallback::OnTargetSizeChanged`, and the client scales its pictures to that size, applying the element's object fit and mirroring.

Positions are therefore session virtual desktop pixels, the coordinates of MS-RDPEGT: the tracked rectangle relative to the top-level rectangle, which is relative to the virtual desktop.
No DPI scaling applies on the session side; the endpoint scales the result with the rest of the session image.
Clipping comes from the MS-RDPEGT region, not from `notifyClipRectChanged`, whose arguments the client never reads: whatever the session puts in them, a client that clips to the MS-RDPEGT region draws what Windows App draws.
An element without a mapping has no renderer and is not drawn.
No timer was found that retires an element whose video stopped arriving.
`features.clipRectMode` = `clipRegion` in `sessioninfo` advertises this clipping; Windows App reports it when the `clipRectMode` registry setting is 1, its default (`0x180C31AA1`).

Evidence in `MsRdcWebRTCAddIn.dll` 3.1.2609.30001 (image base `0x180000000`):

- The `MediaElement` dispatcher at `0x180C235FA` compares `rpcArgs[0]` of `createMediaElement` (`L"rpcArgs[0]"` at `0x180E4B424`) with `L"video"` (`0x180E55CCA`) and records the result in the element.
- For `notifyVisibilityChanged` (`L"notifyVisibilityChanged"` at `0x180E5239E`, compared at `0x180C23786`) it reads `rpcArgs[0]` with `JSON::Field::GetBoolValue(L"rpcArgs[0]", false)` (call at `0x180C23BA0`), so a missing or unconvertible value reads as false, and, for video elements only, reads `L"rpcArgs[1]"` (`0x180E4C57E`, at `0x180C23CA0`) as a string, converts it with `wcstoull(…, 10)`, and stores it before calling the video sink update at `0x180C39658`.
- That update copies the ID into the `RtcVideoRendererSink`, logging `RtcVideoRendererSink::SetVisible - renderHintId changed` (`0x180F0B830`).
- `RtcVideoRendererSink::CreateBitmapRenderer` (`0x180CAF7B8`, log string at `0x180F0BBC7`) returns without a renderer when the ID is 0, and otherwise calls slot 3 of the render service, `GetMappedRenderer(mappingId, callback, &renderer)`.
- The service GUID `{e4cc08cb-942e-4b19-8504-bd5a89a747f5}` is at `0x180D1C060`, loaded at `0x180BFEACC`.
- Slot 3 of the `RtcVideoRendererSink::BitmapRendererCallback` vtable (`0x180E594E8`) is `OnTargetSizeChanged` at `0x180CAD380`; it treats a rectangle narrower or shorter than 3 pixels as empty, and sizes the video processor output to the rectangle's width and height.
- The `RDWebRTCRedirector` dispatcher at `0x180C2F4A8` matches `L"notifyClipRectChanged"` (`0x180E52BC4`) at `0x180C2F5CF` and completes it without reading `rpcArgs`: the branch only marks the call handled and completed.
  That comparison is the string's only reference, so no other part of the client reads the message.
- `RtcVideoRendererSink` drops a picture when the element is hidden, has no mapping, no renderer, or an empty target rectangle (`RtcVideoRendererSink::OnFrame - no window mapping; dropping frame`, `0x180F0B23D`), and drops a late picture (`RtcVideoRendererSink::RenderSample - dropping stale frame`, `0x180F0C012`).
  None of its trace strings names a timeout or an expiry; those about letting a renderer go are `RtcVideoRendererSink::Shutdown` (`0x180F0BA6B`) and `RtcVideoRendererSink::ShutdownBitmapRenderer - removing mapped renderer for Media Element` (`0x180F0BCF0`).

Evidence in `rdclientax.dll` 1.2.7544.0, whose symbols name the functions:

- `CGeometryPlugin`, the `Microsoft::Windows::RDS::Geometry::v08.01` plugin, implements `CGeometryPlugin::GetMappedRenderer(unsigned __int64, IWTSBitmapRendererCallback *, IWTSBitmapRenderer **)` at `0x180673CD0`.
- Its packet handler at `0x180675D30` looks the mapping up by the packet's `MappingId`, then calls the mapped renderer's `SetPosition` with the top-level and tracked rectangle origins, `SetSize` with the tracked rectangle's width and height, and `SetClipRegion` with the region rectangles (log strings `spMappedRenderer->SetPosition() failed`, `spMappedRenderer->SetSize() failed`, `spMappedRenderer->SetClipRegion`).

[MS-RDPEGT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegt/

### Network I/O

Media and ICE traffic leave the endpoint directly; nothing is tunneled over the channel.
`RtcPacketSocketFactory` derives from libwebrtc's `BasicPacketSocketFactory` and only overrides `CreateClientTcpSocket` to apply the endpoint's proxy settings (unless the configuration sets `disableProxy`).

### Not recovered

- Arguments of events marked without arguments above.
- The `VdiWebRtc.OpCompletionStats` telemetry, which the plugin aggregates every 180 seconds into an `rpc` data sink; whether and how it crosses the channel is unknown.
- The exact `errorDetails` texts.
- The arguments of `notifyClipRectChanged`, which no client reads, and what the session does differently when `clipRectMode` is `disabled`.
- Whether the session opens the MS-RDPEGT channel only for clients that report `clipRegion`.
- How `swscanf` with `%I64u` reads a string with leading white space, a sign, or more digits than 64 bits hold; IronRDP reads such a string as 0, where a C library that follows the standard reads `"-1"` as `0xFFFFFFFFFFFFFFFF`.

## SlimCore

### Registration

The plugin (`AvdWinPlugin`, SlimCorePIE) loads SlimCore from the `Microsoft.Teams.SlimCoreVdi`, `SlimCoreVdiFwk`, and `SlimCoreVdiHost` MSIX packages, either in process (`SlimCoreVdi.dll`) or out of process (`MsTeamsVdi.exe`, reached over local RPC).
It reads `AllowedPublisherId` and `MsixUrlBase` from `HKCU\Software\Microsoft\Teams\MsTeamsPlugin`.

### Framing

Each message is one JSON object, without a NUL terminator.
The plugin's own messages start with `contentType` `scpie` and `messageName`, in that order and without whitespace, because the client recognizes them by these literal prefixes:

- `{"contentType":"scpie","messageName":"VMHello"`
- `{"contentType":"scpie","messageName":"Ping"`
- `{"contentType":"scpie","messageName":"VMGoodbye"`

Every other message belongs to SlimCore: the client hands it to the loaded engine unchanged, or logs it as unhandled when none is loaded.

### Server messages

`VMHello` asks the client to load SlimCore.
It needs a 32-bit unsigned `requestId` and a string `version`; a `VMHello` without them is treated as a SlimCore message.
Optional members: `supportsClientQueueOverflow`, `loadTimeoutMs`, `watchdogTimeoutMs`, `slimCoreStopTimeoutMs`, `rpcConnectionTimeoutMs`, `suspendedProcessTerminationTimeoutMs`, `cloudId`, `optimizedScreenShare`, `msixAdvancedDeployment`, `advancedMsixDeploymentMinVersion`, `msixDeploymentSecurityStrategy`, `backwardCompatibleReleases`, `relevantReleases`, `vmHidKillSwitch`, `scConfigJson`, `allowBrowserRedirection`, `enableEndpointPreventScreenCapture`, `watchdogReconnectAttempt`, `enableLateOptimizationAfterTimeout`, `enableExtendedNoProgressTimeout`, and package URL lists (the binary names `fwkUrls`, `hostUrls`, `bundleUrls`, and `urlsEx`).

`Ping` carries an integer `timestamp`; the client answers `Pong`.
A `Ping` whose `messageName` is not exactly `Ping` or whose `timestamp` is not an integer is ignored.

`VMGoodbye` unloads SlimCore; the client parses nothing else in it.

### Client messages

`Pong`: `{"contentType":"scpie","messageName":"Pong","timestamp":<echoed>,"state":<n>}`, where `state` is:

| Value | Meaning |
|---|---|
| 0 | SlimCore is not loaded and no load is in progress |
| 1 | SlimCore is loaded |
| 2 | A load is in progress and a check on the client's loader object returned true (the check was not identified) |
| 3 | A load is in progress |

`ClientHello` answers `VMHello` once loading has finished or failed, with members in this order:

| Member | Type | Presence |
|---|---|---|
| `requestId` | number | Always, from `VMHello` |
| `platform` | string | Always |
| `vdiVendor` | number | Always |
| `load_errc`, `install_errc` | number | When nonzero |
| `rdClientVersion`, `rdClientProcuctName` (sic), `rdClientProcessName` | string | When not empty |
| `rdClientSandboxed` | boolean | Always |
| `clientOsVersion` | string | When not empty |
| `node_id` | number | When nonzero |
| `version` | string | When not empty |
| `caps.screenShareFallback` | boolean | Only as `false`, when screen share fallback is unavailable |
| `caps.contentProtection`, `caps.contentProtectionEvents` | boolean | Only as `true` |
| `pluginVersion`, `telemetry`, `diagnosticsCorrelationId`, `scPlatform` | string | When not empty |
| `scHostDeploy_errc` | number | When set |
| `scHostVersion`, `systemFamily`, `systemManufacturer`, `systemProductName`, `systemSku` | string | When not empty |
| `isSeamless` | boolean | Always |
| `browser_errc` | number | When set |
| `browserUserAgent`, `browserVersion` | string | When not empty |
| `dsEngaged` | boolean | Only as `true` |

The `*_errc` members pack an error code as `(code << 3) | category`, with categories 0 to 4 and 7 for any other; which error category each index stands for (one of them is named `PluginError`) was not recovered.

IronRDP never loads SlimCore, a path Windows App does not have, so it chose the `load_errc` it reports for the declined load: code 1 in category 7, the category for errors outside the named ones, which packs as 15.

`ClientDownloadingSlimCore`: `{"contentType":"scpie","messageName":"ClientDownloadingSlimCore","requestId":<n>}` while the packages download.

`ClientLog`: `{"contentType":"scpie","messageName":"ClientLog","level":<n>,"line":"..."}`.

### Not recovered

- SlimCore's own messages, which are opaque to the plugin.
- The selection between the two message pipe implementations the plugin chooses from, which does not change the wire format.

## WebView call remoting

### Registration

The plugin reads `HKCU\Software\Microsoft\Terminal Server Client\Default\AddIns\CallRemoting`: `DevToolsEnabled` (DWORD 1 opens the developer tools) and `WebView2Contents` (an HTML test page loaded instead of the server's URL).
When the channel opens, it creates a hidden window with a WebView2 (minimum runtime 142.0.3590.0, `--autoplay-policy=no-user-gesture-required`), which loads nothing yet.

### Server messages

Messages for the client carry a top-level `WebViewRemotingControlChannel` object:

```json
{"WebViewRemotingControlChannel":{"url":"https://teams.microsoft.com/..."}}
```

The client reads `url` (empty when missing or not a string) and checks it: the scheme must be `https`, and the host must equal, or end with a dot followed by, one of `microsoft.com`, `office.com`, `office.net`, `skype.com`, `turn.azure.com`, `static.microsoft`, or `acs-rp.azurewebsites.net`, compared without regard to case.
A control message with a URL that fails the check is dropped and clears the stored URL.
Otherwise the client stores the URL and, if the view loaded a URL when it was created, forwards the whole message to the page; if not, it loads the URL.
When the view is created after a URL arrived, it loads that URL.

Every other message, including text that is not JSON, goes to the page unchanged as a string web message.

### Client messages

After the page finishes loading, or after creating the view fails, the client sends:

```json
{"WebViewRemotingControlChannel":{"initSuccessful":true,"initStatus":0,"rdpActivityId":"0f8fad5b-d9cb-469f-a165-70867728950e"}}
```

`initStatus` is the HRESULT (`-2147467259`, `E_FAIL`, when loading fails), `initSuccessful` is whether it is not negative, and `rdpActivityId`, the connection's activity GUID in lowercase without braces, is omitted when the GUID is nil.

Messages the page posts go to the server unchanged, except those with a `WebViewRemotingControlChannel.log` member, which the client logs instead.
Every client message ends with a NUL terminator.

### Page permissions

The client grants the page's microphone and camera permission requests when the page URL passes the same check, and denies them otherwise.

### Channel close

On close, the client posts `{"WebViewRemotingControlChannel":{"state":"closing"}}` to the page, waits two seconds, and destroys the window.
