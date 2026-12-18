# Audio endpoint redirection wire formats

No Microsoft Open Specification documents the `RDPAUDIO_DEVICE_ENUMERATOR`, `RDPAUDIO_OUTPUT_DATA`, and `RDPAUDIO_INPUT_DATA` dynamic virtual channels.
This note describes the layouts and rules IronRDP implements for them, following the Windows App 2.0.1747.0 client, so the `oracle: reference` markers in their tests have one place to point to.

All binary fields are little-endian.
Strings are UTF-16LE and end with a NUL code unit.

## Overview

The channels let a server use several local audio endpoints at once instead of the single playback and capture devices of `AUDIO_PLAYBACK_DVC` and `AUDIO_INPUT`.
The client lists its endpoints on the device enumerator channel, and the server opens one data channel per stream and binds it to a listed endpoint by its device ID.

Windows App registers the channels only when the `RedirectMultipleAudioDevices` setting is on:

- the device enumerator channel always,
- `RDPAUDIO_OUTPUT_DATA` when audio plays on the local computer (`audiomode:i:0`),
- `RDPAUDIO_INPUT_DATA` when microphone redirection is on (`audiocapturemode:i:1`).

The setting does not remove the legacy channels: Windows App creates its `AUDIO_PLAYBACK_DVC` and `AUDIO_PLAYBACK_LOSSY_DVC` listeners whatever its value.
With the setting on, it also sets bit `0x04000000` in the `flags` of the Client Info PDU, a bit [MS-RDPBCGR] 2.2.1.11.1.1 does not define.
The Client Info builder of `rdclientax.dll` (`0x1803AC100`) sets it (`bts r12d, 1Ah` at `0x1803AC9E0`) when the core property `RedirectMultipleAudioDevices` is true, between the code that sets `INFO_AUDIOCAPTURE` (bit 21, `0x1803AC944`) and the code that sets `INFO_VIDEO_DISABLE` (bit 22, `0x1803ACA75`).
The binary has no name for the bit, and no server binary was read, so that the bit tells the server the client handles these channels is inferred from the setting that sets it.
Which channels carry a stream is the server's choice.

It enumerates the endpoints once, when the session starts, with `IMMDeviceEnumerator::EnumAudioEndpoints` for active endpoints, and does not report endpoints that appear or disappear later.

The IronRDP client registers the channels, and sets the bit, only when the setting is on and audio plays on the local computer or the microphone is redirected; with neither, it registers no device enumerator channel, where Windows App does.

## Device enumerator channel

`RDPAUDIO_DEVICE_ENUMERATOR`.

Every PDU starts with an 8-bit `msgType` and has no length field.
The client ignores an empty PDU, a PDU shorter than its type requires, and a type it does not know; it ignores bytes past the fields it reads.

| Type | Name | Direction | Length | Body after `msgType` |
| --- | --- | --- | --- | --- |
| 1 | Capabilities | both | at least 13 | `version` u32, `flags` u32, `reserved` u32 |
| 2 | Device list | client to server | variable | `deviceCount` u32, then `deviceCount` device entries |
| 6 | Set default device | server to client | at least 9 | `deviceType` u32, `deviceId` u32 |

### Capabilities

`flags` bit `0x1` stands for playback endpoints and bit `0x2` for capture endpoints.
The client logs the server's `version` and `reserved` values and does not check them.

The client answers the server's capabilities with:

1. its own capabilities PDU, with `version` 1, `reserved` 0, and the `flags` bits the server set for directions the client enables;
2. a device list.

A direction negotiated by one capabilities exchange stays negotiated: a later exchange can add a direction to the device list but never removes one.

### Device list

The list holds the playback endpoints first, then the capture endpoints, each only when its direction is negotiated.
Each entry is:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `deviceId` |
| 4 | 4 | `deviceType`: 1 for playback, 2 for capture |
| 8 | 4 | `isDefault`: 1 or 0 |
| 12 | variable | `name`, NUL-terminated, at most 259 code units before the NUL |
| variable | variable | `persistentId`, NUL-terminated, at most 255 code units before the NUL |

`deviceId` numbers the enumerated endpoints from 1 in enumeration order, playback endpoints first, with one counter for both directions.
The client keeps the same numbers for the whole session.

`name` is the endpoint's `PKEY_Device_FriendlyName`, or its `PKEY_Device_DeviceDesc` when the friendly name is missing; endpoints with neither are skipped.

`persistentId` is the endpoint property `{9637b4b9-11ee-4c35-b43c-7b2452c993cc},1`, or else the `{GUID}` part of the MMDevice endpoint ID; endpoints with neither are skipped.
The MMDevice endpoint ID itself is never sent.

`isDefault` marks the console-role default endpoint of each direction.
When the `SyncServerDefaultAudioDevice` setting is on and the registry value described below names an enumerated endpoint, that endpoint is marked instead.

### Set default device

`deviceType` 1 means playback and 2 capture; the client ignores any other value.

When `SyncServerDefaultAudioDevice` is off, the client ignores the PDU.
Otherwise, when `deviceId` names a listed endpoint of that type, the client marks it as the default of its type, clears the mark on the others, and writes its endpoint ID to `HKCU\Software\Microsoft\Terminal Server Client\Default\AddIns\AudioDevice`, value `DefaultRemotePlaybackDevice` or `DefaultRemoteCaptureDevice`; it ignores an unknown `deviceId`.
It sends no reply.

## Output data channel

`RDPAUDIO_OUTPUT_DATA`.

The server may open the channel more than once; each instance carries one playback stream.
Apart from the message below, each instance carries the audio output protocol of [MS-RDPEA], which the client passes to its MS-RDPEA controller (`CRdpAudioController`).

The client ignores a PDU shorter than 4 bytes.

### Set playback device

The PDU starts with the MS-RDPEA `SNDPROLOG` header:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `msgType`: `0x0E` |
| 1 | 1 | `bPad`, ignored |
| 2 | 2 | `BodySize`: at least 4, and at most the bytes after the header |
| 4 | 4 | `deviceId`: a playback device from the device list |

The client checks for this type before anything else, including while it waits for the data that follows an MS-RDPEA WaveInfo PDU; that data starts with a zero padding byte.
It ignores the PDU when `BodySize` is too small or too large.
Otherwise it looks `deviceId` up among the listed playback endpoints and switches the instance's playback to that endpoint, or ignores the PDU when the ID is unknown.
It sends no reply.

### Playback device switch

Addresses below are in `rdclientax.dll` 2.0.1747.0, whose only playback implementing the switch is the `waveOut` one, `CRdpWinAudioWaveoutPlayback`.

The PDU handler (`0x1804FB5B0`) passes `deviceId` to `0x1804FBE40`, which looks up the endpoint ID (`0x1804F7D70`) and calls the controller's `SetAudioPlaybackDevice` (`0x180130380`), which forwards it to the `waveOut` playback (`0x1801EB6C0`).
That replaces the stored endpoint ID, keeping no copy of the one before, closes the `waveOut` handle (`0x1801EA1A0`) and opens it again (`0x1801E8D80`).

Opening looks for the `waveOut` device whose `DRV_QUERYFUNCTIONINSTANCEID` equals the stored endpoint ID (`0x1801E9740`, `0x1806FDC80`).
When none does, it opens `WAVE_MAPPER`, which plays on the system default device.

When `waveOutOpen` fails, the instance stays without a handle.
Each later wave block tries to open it again with the same endpoint ID, and drops its audio when that fails too (`0x1801E92A0`).
The client never goes back to the device it played on before the switch.

A failed switch is only logged (`0x1804FBE40`); nothing tells the server which device plays.

While an endpoint ID is stored, a change of the system default device does not reopen the stream (`0x1801E9640`).

`ironrdp-rdpsnd-native` differs: when the selected device does not open, it plays on the device it played on before the switch.

## Input data channel

`RDPAUDIO_INPUT_DATA`.

The server may open the channel more than once; each instance carries one capture stream.
Apart from the message below, each instance carries the audio input protocol of [MS-RDPEAI]: the channel class derives from the `AUDIO_INPUT` channel class and passes every other message to it.

The client ignores an empty PDU.

### Set capture device

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `MessageId`: `0x08` |
| 1 | 4 | `deviceId`: a capture device from the device list |

The client ignores the PDU when it is shorter than 5 bytes.
Otherwise it looks `deviceId` up among the listed capture endpoints and records the endpoint as the instance's capture device, or ignores the PDU when the ID is unknown.
It sends no reply.

## Not implemented

How Windows App maps the recorded capture endpoint to the device it opens, through a `waveIn` device lookup, was not followed further; this crate hands the endpoint to the embedder.

[MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/5073f4ed-1e93-45e1-b039-6e30c385867c
[MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
[MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5
