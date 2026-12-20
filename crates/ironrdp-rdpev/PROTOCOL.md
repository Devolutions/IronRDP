# TSMF client behavior

[MS-RDPEV] specifies the message layouts but leaves most client decisions open.
This note records the rules IronRDP implements for them, following the Windows App 2.0.1747.0 client (`rdclientax.dll`), and the places where that client or this crate departs from the specification, so the `oracle: reference` markers in the tests have one place to point to.

All binary fields are little-endian.

## Interface manipulation

The server opens each `TSMF` channel with an Interface Manipulation Exchange Capabilities Request (interface 2, mask `STREAM_ID_NONE`, function `0x100`).
The client answers with `RIM_CAPABILITY_VERSION_01` and `S_OK` whatever version the server announced.

The client exposes no interface beyond the three the specification fixes, so it answers a Query Interface Request (MS-RDPEV 2.2.2, which uses [MS-RDPEXPS] 2.2.2.1.1) with the failure form of the response: the header alone, without `NewInterfaceId`.
An Interface Release is one-way and gets no answer.
A request with a function ID the interface does not define gets a response made of the `InterfaceId` (with mask `STREAM_ID_STUB`) and `MessageId` alone, as MS-RDPEV 3.1.5.1 requires by applying the shared header rules of [MS-RDPEXPS] 3.1.5.1.

## Capabilities

### Client capabilities

Windows App sends four capabilities, each with a 4-byte value, in this order:

| Type | Name | Value |
| --- | --- | --- |
| 1 | Version | 3 |
| 2 | Platform | `MMREDIR_CAPABILITY_PLATFORM_MF` (1) when Media Foundation is available, ORed with `MMREDIR_CAPABILITY_PLATFORM_DSHOW` (2) when DirectShow is |
| 3 | Audio support | `MMREDIR_CAPABILITY_AUDIO_SUPPORTED` (1) when an audio playback device is active, otherwise `MMREDIR_CAPABILITY_AUDIO_NO_DEVICE` (2); also 2 when the connection plays audio nowhere |
| 4 | Latency | half the auto-detected network round-trip time, in milliseconds, or 0 when it is unknown |

`ClientCapabilities::to_capabilities` produces the same list; the embedder supplies the platforms, audio support, and latency.

### Server capabilities

Windows App checks the Exchange Capabilities Request before answering:

- the request carries at least one capability;
- a version (type 1) or platform (type 2) capability carries exactly 4 bytes of data.

Other capability types are skipped.
When a check fails, the response carries no capability and `Result` `E_INVALIDARG` (`0x80070057`).
Otherwise it carries the client capabilities and `S_OK`.

## Format support

For a Check Format Support Request, Windows App tries the platform the server prefers first: DirectShow when `PlatformCookie` is `TSMM_PLATFORM_COOKIE_DSHOW` (2), Media Foundation for any other value.
Unless `NoRolloverFlags` is 1, it then tries the other platform.
It skips a platform it did not advertise.
The response reports the first platform that plays the format, as `PlatformCookie` 1 or 2, with `FormatSupported` 1; when none does, `FormatSupported` and `PlatformCookie` are 0.
`Result` is `S_OK` either way.

Windows App also reads a registry value, `dwOverridenPlatformCookie`, that replaces the server's preference and disables rollover.
This crate has no equivalent.

## Presentation lifecycle

These rules are choices of this crate; the specification leaves them open.

- A New Presentation for a presentation that is already open is ignored.
- A failure to set up the player, or to add a stream, makes the next Set Topology Response report `TopologyReady` 0 with `S_OK`.
- A Set Topology Request for a presentation that is not open is answered with `TopologyReady` 0 and `E_FAIL` (`0x80004005`).
- A Shut Down Presentation Request is always answered with `S_OK`, even for a presentation that is not open.
- Closing the control channel of a presentation, the one Set Channel Parameters bound to stream 0, shuts that presentation down.
- Messages for a presentation that is not open, and stream messages for a stream that was not added, are dropped.

## Samples

The stub that decodes On Sample reads the fields in the order of [MS-RDPEV] 2.2.5.4.3 and 2.2.8.
The specification's example (4.1.4) sets `numSample` to `cbData + 36`, the size of TS_MM_DATA_SAMPLE.
The Media Foundation source in Windows App compares a length it receives from the stub with `cbData + 37` and rejects the sample with `E_INVALIDARG` when they differ; which length that is was not recovered.
This crate encodes `numSample` as `cbData + 36` and accepts any `numSample` whose bytes hold the whole sample.

A TS_AM_MEDIA_TYPE is likewise accepted when `numMediaType` covers its 64-byte fixed part and `cbFormat` bytes; bytes after the format are ignored.

## Playback rate

The specification's On Playback Rate Changed example (4.1.3) carries a `StreamId` between `PresentationId` and `NewRate`, which 2.2.5.3.5 does not define.
The Windows App stub reads `NewRate` right after `PresentationId`, as 2.2.5.3.5 lays it out, and this crate does the same.

## Geometry

The specification's Update Geometry Information example (4.1.5) sets `numGeometryInfo` to 44, without the optional `Padding` field.
Windows App rejects any `numGeometryInfo` other than 48, and any `cbVisibleRect` that is not a multiple of 16.
This crate accepts both 44 and 48, keeps `Padding` when it is present, and also rejects a `cbVisibleRect` that is not a multiple of 16.

## Source video rectangle

The client honors Set Source Video Rectangle only when its version capability is above 2 ([MS-RDPEV] 3.3.5.3.2.10).
Windows App advertises version 3 and decodes the message as `PresentationId` followed by four 32-bit floats.

## Client notifications

Playback Acknowledgment and Client Event Notification messages are requests the client originates.
This crate sends them with `MessageId` 0, as the specification's examples (4.2) do.
A Playback Acknowledgment goes on the channel bound to the sample's presentation and stream.
A Client Event Notification goes on the stream's channel, or on the presentation's control channel when no channel carries the stream.

## Not verified

This note comes from the Windows App binary and the specification, not from captured traffic.
In particular, how Windows App times its acknowledgments, which formats its players accept, and how it reacts to messages that arrive out of order were not examined.

[MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
[MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
