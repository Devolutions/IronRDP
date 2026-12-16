# RDS extension channel wire formats

No Microsoft Open Specification documents the named pipe redirection, UI Automation notify, monitor configuration, ShellExecute redirection, or RemoteApp auxiliary redirection channels.
This note describes the layouts and rules IronRDP implements for them, so the `oracle: reference` markers in their tests have one place to point to:

- Named pipe redirection, UI Automation notify, monitor configuration and ShellExecute redirection follow the Windows App 2.0.1747.0 client (`rdclientax.dll`).
- RemoteApp auxiliary redirection follows the Windows 11 Remote Desktop client (`mstscax.dll`, Windows 10.0.26200) and the server side in `rdsdwmdr.dll`.
  Windows App 2.0.1747.0 configures the channel but registers no listener for it, so it declines the channel.

The record was read from those binaries: the parsers and builders of each channel were disassembled and decompiled.
No packet capture or session host source was available, so the binaries, at the versions named above, are the only way to re-check it.
The [Not verified](#not-verified) section lists what the binaries did not settle.

Fields marked "not known" are ones the client copies or ignores without revealing their meaning; IronRDP keeps them as raw values.

All binary fields are little-endian.

## Named pipe redirection

`Microsoft::Windows::RDS::NamedPipe`.

The client shares a named pipe that a process on the client machine hosts; the session gets a pipe of the same name.
When a session process connects, the server reports it and the client opens its local end of the pipe as a client of the local pipe server; from then on each pipe message travels in a message PDU.
Windows App uses the channel to carry cross-machine UI Automation, which the initialize PDU sets up.

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `pduType` |
| 2 | 4 | `pduLength`: the whole PDU, header included |

The client rejects a buffer shorter than 6 bytes and a `pduLength` different from the received buffer size, then checks each type against a minimum `pduLength`.

### PDUs

| Type | Name | Direction | Length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Server ready | server to client | at least 14 | `version` u32, `flags` u32 |
| 2 | Client ready | client to server | 14 | `version` u32, `flags` u32 |
| 3 | Initialize | client to server | 38 | a 16-byte value, `machineId` (16 bytes) |
| 4 | Open pipe | client to server | 14 + 2 × `pipeNameLength` | `pipeId` u16, `targetProcessId` u32, `pipeNameLength` u16, `pipeName` |
| 5 | Open pipe result | server to client | at least 12 | `pipeId` u16, `hresult` u32 |
| 6 | Close pipe | client to server | 8 | `pipeId` u16 |
| 7 | Connected | server to client | at least 8 | `pipeId` u16 |
| 8 | Disconnected | server to client | at least 8 | `pipeId` u16 |
| 9 | Message | both | at least 11 | `pipeId` u16, `messageSize` u16, `messageSize` bytes |

- `pipeName` is UTF-16 without a terminator, `pipeNameLength` code units long, at most 256 units, and without the `\\.\pipe\` prefix.
- The 16-byte value of the initialize PDU is always `EA E2 AA 33 B3 08 F2 44 85 E3 D8 C4 70 F5 03 93` (the GUID `{33AAE2EA-08B3-44F2-85E3-D8C470F50393}` in memory order); its meaning is not known.
  `machineId` is a GUID the client creates with `CoCreateGuid` once per connection when it sets up UI Automation for RemoteApp, in memory order; the client's trace names it `MachineId`.
- Windows App passes `targetProcessId` from its caller; its trace names the field `TargetProcessId`.
- A received message PDU must hold `messageSize` bytes after its fixed fields; bytes past them are ignored.
  The client sends messages of at most 65,535 bytes.
- The client trace names the ready PDU fields `Version` and `Flags`; no flag value is known.

### Client behavior

- On channel open the client waits for a server ready PDU; it sends nothing first.
- A server ready PDU with version 0 disables the channel, whatever state it arrives in.
  Any other version is accepted only while waiting for it: the client answers with a client ready PDU carrying the lower of the server version and 1, and flags 0 (the bitwise AND of the server flags and the client's own, which are empty), and the channel becomes ready.
- Every other server PDU is rejected until the channel is ready.
- Sharing a pipe needs a ready channel and a name not already shared.
  The client assigns the lowest identifier not in use, sends an open pipe PDU, and waits up to 20 seconds for the open pipe result.
  A failure HRESULT, or the wait timing out, removes the pipe locally without a close pipe PDU.
  An open pipe result for an unknown pipe, or a second one for the same pipe, is ignored.
- A connected PDU makes the client open its local end of the pipe.
- A disconnected PDU removes the pipe; the client sends no close pipe PDU.
- When the client stops sharing a pipe or its local end breaks, it removes the pipe locally and, if the channel is ready, sends a close pipe PDU even for an identifier it no longer knows.
- Connected, disconnected, and message PDUs for unknown pipes are ignored.
- When the channel closes, every shared pipe and pending open is dropped.

Windows App also has a restricted mode for sessions in Hyper-V isolated containers, where it accepts only the server ready PDU from the server and offers only UI Automation; IronRDP does not implement it.

## UI Automation notify

`Microsoft::Windows::RDS::Notify`.

The channel carries one message: an empty one, sent by the client.
Windows App sends it when the user presses Ctrl+Alt+Home, the shortcut that activates its connection bar, right after handling the shortcut locally.
The client ignores any data the server sends, as its trace says, because the channel is unidirectional.

## Monitor configuration

`Microsoft::Windows::RDS::MonitorConfiguration`.

Windows App registers this channel next to `Microsoft::Windows::RDS::DisplayControl` (MS-RDPEDISP) with the same configuration object, but the two are independent: display control asks the server to resize the session layout, while monitor configuration describes the physical client monitors.

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `pduLength`: the whole PDU, header included |
| 4 | 4 | `cmdId` |

The client rejects a buffer shorter than 8 bytes and a `pduLength` greater than the buffer, then checks each command against a minimum `pduLength`.
It ignores commands it does not know.

### PDUs

| Command | Name | Direction | Length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Caps advertise | client to server | 8 + the sets | capability sets |
| 2 | Caps confirm | server to client | at least 20 | one capability set |
| 3 | Set monitor configuration | client to server | 16 + the records | `sequenceNumber` u32, `incremental` u32, monitor records |
| 4 | Notify monitor configuration | server to client | at least 32 | not known |
| 5 | Request monitor configuration | server to client | at least 12 | not known |

The client only logs the two 32-bit values at offsets 8 and 12 of a notify monitor configuration PDU, and does not read the body of a request.

### Capability sets

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `signature`: `CAPS` (`0x53504143`) |
| 4 | 4 | `version` |
| 8 | 4 | `length`: the whole set |
| 12 | `length` − 12 | data |

The client advertises two sets without data, version `0x00000001` and then version `0x00010100`.
It accepts a confirm whose set has the `CAPS` signature, a nonzero `length` that fits the PDU, and the version of an advertised set at least as long as that set.
A confirm it cannot accept fails, and the client keeps waiting; a second confirm after an accepted one fails too.

### Set monitor configuration

`sequenceNumber` counts the set monitor configuration PDUs on the channel, starting at 1.
`incremental` is 1 when the records describe changes since the previous PDU and 0 when they describe every monitor.

Each monitor record:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `size`: the whole record |
| 4 | 4 | `kind`: 1 added, 2 changed, 3 removed |
| 8 | 4 | target adapter LUID, low part |
| 12 | 4 | target adapter LUID, high part |
| 16 | 4 | target identifier |
| 20 | 4 | source identifier |
| 24 | `size` − 24 | properties |

The adapter LUID and the target and source identifiers come from the Windows display path (`DISPLAYCONFIG_PATH_INFO`) and identify the monitor across updates.
A full update lists every monitor as kind 1 with all its properties.
An incremental update lists new monitors as kind 1, monitors whose properties changed as kind 2 with only the changed properties, and monitors that went away as kind 3 with no properties (a 24-byte record).

### Monitor properties

Each property is `size` u32 (the whole property), `kind` u32, then its payload.

| Kind | Size | Payload |
| --- | --- | --- |
| 1 | 32 | one supported mode: width u32, height u32, refresh rate numerator u32 and denominator u32, then 8 bytes not known; one property per mode |
| 2 | 48 | the current display mode, including position and rotation; layout not known |
| 3 | 16 | effective DPI as a percentage of 96 (`(100 × dpiX + 48) / 96`) u32, device scale factor percentage u32 |
| 4 | 16 | physical width u32 and height u32 in millimeters |
| 5 | 60 | written with kinds 2 and 6 from the display path; layout not known |
| 6 | 12 | SDR white level in nits u32 |
| 7 | 12 + EDID | a u32 the client sets to 1, then the EDID blob from the monitor's registry key (at most 32,768 bytes) |

The client also has a 32-byte property whose kind was not recovered.
Under capability version `0x00010100` the client includes the EDID and HDR properties only when the `EnableMonitorEdid` and `EnableMonitorHdr` connection properties are set.

### Client behavior

- On channel open the client sends a caps advertise PDU.
- When it accepts a caps confirm, the channel is initialized and the client sends a full update.
  Under version `0x00010100` it reads `EnableMonitorIncrementalUpdates`, `EnableMonitorEdid`, and `EnableMonitorHdr`; under version 1 every update is full.
- A request monitor configuration PDU, or a change of the local display configuration, makes the client send a full update.
- When its window size changes, the client sends an incremental update if incremental updates are enabled and a full update has succeeded since initialization; otherwise a full one.
- The client sends no PDU when it has no record to send.
- Notify and request PDUs received before initialization fail and are otherwise ignored.

## ShellExecute redirection

`Microsoft::Windows::RDS::ShellExecuteRedirection`, through which a session host asks the client to open a URI on the local device.

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `pduType` |
| 2 | 2 | written as 0; the client never reads it |
| 4 | 4 | `pduLength`: the whole PDU, header included |

The client drops, without answering, a buffer shorter than 8 bytes and a `pduLength` below 8 or greater than the buffer.
It ignores PDU types other than 1 and 3.

### PDUs

| Type | Name | Direction | Length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Server ready | server to client | at least 16 | `protocolVersion` u32, `protocolFlags` u32 |
| 2 | Client ready | client to server | 16 | `protocolVersion` `0x00010000`, `protocolFlags` 0 |
| 3 | URI request | server to client | `cbUri` + 16 | `requestId` u32, `cbUri` u32, `uri` |
| 4 | URI response | client to server | 16 | `requestId` u32, `status` u16, `reason` u16 |

The meaning of `protocolFlags` was not determined; the client only logs the server's value.

### Server ready

The client accepts only `protocolVersion` `0x00010000`.
It answers a supported server ready PDU with a client ready PDU and from then on accepts URI requests.
It answers an unsupported version with nothing and keeps refusing URI requests.
A server ready PDU shorter than 16 bytes is ignored.

### URI request

`uri` is `cbUri` bytes of UTF-16 with no terminating NUL.
The client refuses a request as malformed when:

- `requestId` is 0,
- `cbUri` is 0, odd, or greater than `0xFFFE`,
- `pduLength` is not `cbUri + 16`, or
- `uri` contains a NUL code unit.

It echoes `requestId` in the response to a malformed request when the received data holds at least 16 bytes, and 0 otherwise.
IronRDP also refuses as malformed a `uri` that is not valid UTF-16.

### URI response

`status` is 0 when the client accepted the request and 1 when it refused it.
`reason` is 0 for an accepted request; a refused request carries:

| `reason` | Cause |
| --- | --- |
| 0 | The client could not schedule the launch. |
| 2 | No allow-list rule covers the URI, the URI fails the allow-list's structural validation, or the URI is longer than `0x7FFF` characters once prepared for launch. |
| 3 | The request is malformed, or it arrived before a supported server ready PDU. |
| 4 | 16 launches are already outstanding, or the queued launches would take more than 256 KiB. |

The client answers once it has queued the launch, before the shell runs, so a launch that fails is not reported.
It opens the URI on a worker thread with `ShellExecuteW`, the `open` verb, no parameters, the system directory as working directory, and `SW_SHOWNORMAL`.

### Allow-list

The client accepts the channel only when ShellExecute redirection is enabled and its allow-list holds at least one rule; otherwise it declines the channel, as it declines a second channel while one is open.
The client's settings select the source of the rules:

- the `UriRedirection` setting enables the channel;
- `UriAllowListState` 1 takes the rules from the `UriAllowList` setting, separated by `|`;
- `UriAllowListState` 2 takes them from a JSON array of strings, skipping other elements; Windows App reads that array from `shellExecuteRedirectionClientSettings.uriAllowList` in the broker's orchestration response.

A rule longer than `0x7FFF` characters is skipped.
The matcher compares the scheme, the host, which a rule can widen with `*` labels, the port, and the path, which a rule can end with `*` to match as a prefix; a rule of `*` alone covers every URI.
IronRDP does not reproduce the matcher: the embedder's handler decides which URIs it opens.
The allow-list in `ironrdp-rdsext-native` follows the rules above and covers no URI that a browser could read as another one: a URI with a backslash, a percent-encoded host, or a `.` or `..` path segment, written as is or percent-encoded.
A rule with an exact path also fixes the query and fragment, so that it covers only the URI it spells out.

## RemoteApp auxiliary redirection

`Microsoft::Windows::RDS::RemoteAppAuxRedirection`, a companion of `Microsoft::Windows::RDS::RemoteAppGraphicsRedirection` for RemoteApp windows whose graphics are redirected.

### Acceptance

The Windows client accepts the channel only in a RemoteApp session whose high-definition RemoteApp mode is 2 or 3.
The server opens it only when the `RemoteAppAuxRedirectionEnabled` value under `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations` is nonzero.

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `pduType` |
| 4 | 4 | `pduLength`: the whole PDU, header included |

Both sides reject a buffer shorter than 8 bytes and a `pduLength` greater than the buffer, then check each type against a minimum `pduLength`.

### PDUs

| Type | Name | Direction | Length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Caps | client to server | 10 | `version` u16, 1 |
| 2 | Error | server to client | 12 | `errorCode` u32, an HRESULT |
| 3 | Create super wet ink | server to client | 72 | `window` u64, 56 bytes of parameters |
| 4 | Destroy super wet ink | server to client | 16 | `window` u64 |
| 5 | Composition window DPI | server to client | 20 | `window` u64, `dpi` u32 |
| 6 | Enable MMCSS | server to client | 12 | `enable` u32 |

`window` is the server's handle of a redirected window.
The parameters of type 3 are, in order, a GUID, three u32 values, a GUID, and three u32 values; their meanings were not determined, so IronRDP keeps them as bytes.

### Client behavior

The client sends a caps PDU with version 1 when the channel opens.
The server rejects any other version and a second caps PDU, and sends nothing before the caps PDU.

The client handles only enable MMCSS: it calls `DwmEnableMMCSS` with `TRUE` when `enable` is 1 and `FALSE` otherwise, and calls it with `FALSE` when the channel closes after a successful enable.
On any other PDU type, and on a malformed PDU, the Windows client drops the connection; IronRDP ignores the PDU instead.

## Not verified

- No channel has been exercised against a live session host: the layouts and acceptance rules come from the client binaries alone.
- What the ShellExecute redirection server does with a refusal `reason` was not determined.
- The exact URI preparation and allow-list matching rules of Windows App were not reproduced.
- The meanings of the create super wet ink parameters were not determined.
