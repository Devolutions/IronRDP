# Graphics pipeline beyond MS-RDPEGFX

[MS-RDPEGFX] defines capability sets up to version 10.7 (`0x000A0701`).
Its product behavior note on section 3.2.5.19 names versions `0x000B0101`, `0x000B0200`, and `0x000B0300` only to say which servers echo them, and no section defines a version 11 or 12 set.
This note records what Windows App 2.0.1747.0 (`rdclientax.dll`, image base `0x180000000`) sends and expects beyond the specification, so that the `oracle: reference` markers in the tests have one place to point to.
Function names come from the client's trace strings; addresses are those of that build.

All binary fields are little-endian.

[MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0

## Extended capability sets

### Placement

The client sends the version 12 sets after the capability sets that `capsSetCount` counts, up to the end of the `RDPGFX_CAPS_ADVERTISE_PDU`.
`capsSetCount` does not count them and `pduLength` covers them.

- The advertise encoder (`0x180755240`) writes `capsSetCount` from the number of counted set objects (`mov [rcx], r15w` at `0x1807554b8`), writes those sets, then copies a separate byte buffer after them (`0x18075559b`), and passes the sum of both sizes to the header encoder.
- `RdpGfxProtocolClientDecoder::StartIO` (`0x18071E390`) builds that buffer by concatenating the sets of `ClientGrfxCapsManager`, each written as `version`, `capsDataLength`, and data, the same layout as `RDPGFX_CAPSET`.

A server that reads `capsSetCount` sets and stops never sees them.

### Versions

| Version | `capsDataLength` | Sent |
| --- | --- | --- |
| 12.1, `0x000C0100` | 32 | always, see [What turns them on](#what-turns-them-on) |
| 12.2, `0x000C0200` | 32 | always, after 12.1 |
| 12.3, `0x000C0301` | 60 + challenge length | after 12.2, with display protection only |

The decoder constructor (`0x180719F30`) creates the 12.1 and 12.2 sets with zero data, as the 64-bit constants `0x20000C0100` and `0x20000C0200` (`version` in the low half, `capsDataLength` 32 in the high half).
The manager holds at most ten sets.

### 12.1 and 12.2 data

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 16 | `EncoderGlobalContext`, a GUID |
| 16 | 16 | `EncoderLocalContext`, a GUID |

The sets carry no flags.
`ClientGrfxCapsManager::PrepareV12_1` (`0x180743100`) reads the two string properties, parses each with the map at `0x180925F08`, and copies the results to data offsets 0 and 16 of every set whose version is `0x000C0100` or later.
The map reads the string `{` then bytes 3, 2, 1, 0, `-`, 5, 4, `-`, 7, 6, `-`, 8, 9, `-`, 10 to 15, `}`, so each GUID travels in the layout of the Windows `GUID` structure: `Data1`, `Data2`, and `Data3` little-endian, then `Data4`.
A context that is missing or does not parse fails `PrepareCaps`, and with it the start of the graphics pipeline.

### 12.3 data

`PrepareV12_3` (`0x1807435A0`) adds this set when the core properties `EnableClientDisplayProtection` and `DisplayProtectionCapable` are both true and a DRM license challenge factory is available.
`PrepareCaps` runs it before `PrepareV12_1`, which then fills the first 32 bytes.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 16 | `EncoderGlobalContext` |
| 16 | 16 | `EncoderLocalContext` |
| 32 | 4 | `8 + n`, the size of the entry that follows |
| 36 | 16 | zero |
| 52 | 4 | entry type `0x011000A1` |
| 56 | 4 | `n` |
| 60 | `n` | DRM license challenge |

### Contexts

The core property table lists `EncoderGlobalContext` (entry at `0x180c1ace0`) as a string of at most 39 characters whose default is `{69754bc2-6052-4a43-9261-bc80310fa829}`, and `EncoderLocalContext` (entry at `0x180c1ad20`) with an empty default.

- `msrdc.exe` reads its own `EncoderGlobalContext` and `EncoderLocalContext` string settings, empty by default, and passes each to the control with `IMsRdpExtendedSettings::put_Property` (in `msrdc.exe` at `0x1400284A0`).
  The control ignores an empty value, so the global context keeps its default.
- The connection's `StartConnection` (`0x1804E9CC0`) calls `SetGfxCapsAdvertiseProperties` (`0x1804EC240`) unconditionally.
  It sets `EnableExtendedCaps` (`TS_PROP_CORE_ENABLE_EXTENDEDCAPS`) to true and, when no local context is set yet, sets `EncoderLocalContext` to `{fa655af7-3bcb-4415-8259-22466f561e99}`.
- After logging in to DirectStream, the transport Azure Virtual Desktop can select instead of the RD Gateway, the client sets the local context to `{1b2ac62b-8902-4341-9f34-c72c0ab8993e}`, unless `FeatureFlags\DisableDirectStreamMedia` is set.
- Setting a non-empty `EncoderLocalContext` through `put_Property` also sets `EnableExtendedCaps`.

### What turns them on

`InitializeInstance` (`0x180721AB0`) reads `EnableExtendedCaps`, and `StartIO` calls `PrepareCaps` and appends the extended sets only when it is true.
Since `StartConnection` always sets it, this build advertises 12.1 and 12.2 on every connection; only the local context varies, and 12.3 depends on display protection.
The client checks no server version before advertising them; the server chooses.

### Confirmation

`DecodeCapsConfirm` (`0x180720230`) splits on the confirmed version.

- Below `0x000C0000`, it looks the version up in the counted-set table described below and applies the set's codec flags.
- From `0x000C0000`, it sets `DecodeHEVCKeyFrameHeader`, then calls `ClientGrfxCapsManager::ProcessConfirm` (`0x180743BD0`).
  Its `ParseConfirm` (`0x1807366C0`) accepts only a version the client sent as an extended set, with a `capsDataLength` at least as large as the one it sent; anything else fails the confirmation.
  The client then sets the flag the table path sets for every version except 8.0, 8.1, 10.0, 10.1, and 10.2, and, from `0x000C0100`, calls its codec negotiation callback with AVC on and HEVC off.
  It reads no codec flag from the set and does not set the `RdpGfxCapsVersion` or `GraphicsCapsVersion` properties.
- For 12.3, `ProcessConfirmV12_3` (`0x180743DE0`) walks entries of `type`, `length`, and data from data offset 52, takes the first of type `0x012000A1` with a non-zero length as the license response, and stores the result in `DrmProtectionLicense`.

Graphics commands are decoded once the confirmed extended version is `0x000C0100` or later (the decode gate in `0x18071B8E0`).

## Counted version 11 sets

The table at `0x1809D1F90` drives the counted sets.
Each 84-byte row starts with an identifier, the version, `capsDataLength`, and the complement of the flags the client may set; the remaining fields map client properties to flags and were not decoded.
`StartIO` advertises the rows in table order, from 8.0 to 11.5, and skips 10.1 unless the `ForceCapsVersion` property selects it.
It drops 10.7 when DWM composition is unavailable, or for RemoteApp before Windows build 22526; it drops 11.1 when `dcomp.dll` does not load, and 11.4 without display protection.

| Version | `capsDataLength` | Flags the client may set |
| --- | --- | --- |
| 10.7, `0x000A0701` | 4 | `0x000000E2` |
| 11.1, `0x000B0101` | 4 | `0x000001E2` |
| 11.2, `0x000B0200` | 4 | `0x000007E2` |
| 11.3, `0x000B0300` | 4 | `0x00000FE2` |
| 11.4, `0x000B0400` | 8 | `0x00001300` |
| 11.5, `0x000B0500` | 4 | `0x00002FE2` |

The bits up to `0x80` are those of `RDPGFX_CAPSET_VERSION107`.
A confirmed version from 11.3 sets `DecodeHEVCKeyFrameHeader`, and the confirmation reads HEVC properties for these versions, but which bit means what was not established.

## What IronRDP implements

- `CapabilitiesAdvertisePdu` holds the counted sets in its first field and the extended sets in its second, encodes them in that order with `capsSetCount` counting the first only, and decodes the extended sets up to the end of the PDU; `GfxPdu` bounds the PDU by `pduLength`.
- `CapabilitySet::V12_1` and `CapabilitySet::V12_2` carry the two contexts as `Guid`s.
  Version 12.3 and the version 11 sets decode as `RawCapabilitySet` only.
- `GraphicsPipelineClient::with_extended_capabilities` adds extended sets, filtered like the counted ones; none are sent by default.
  A confirmed 12.1 or 12.2 turns AVC420 and AVC444 on and keeps the regular cache size.
- The server never prefers a version 12 set; if it falls back to one, it assumes no AVC and the small cache.
- `ironrdp-client` does not advertise them yet.

## Not recovered

- What a server does differently for 12.1 and 12.2, and which graphics it sends on this channel after confirming one.
- What the encoder global context selects, and what the local contexts mean beyond when the client sets them.
- The meaning of the 12.3 field at data offset 32 beyond its value, the 16 bytes after it, and the license challenge format.
- The flag bits above `0x80` in the version 11 sets, and the 8-byte data of 11.4.
- The bitmap cache size a server uses after confirming a version 12 set.
