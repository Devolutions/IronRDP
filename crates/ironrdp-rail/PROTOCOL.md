# RAIL dynamic virtual channel wire formats

No Microsoft Open Specification documents the `Microsoft::Windows::RDS::RAIL` and `Microsoft::Windows::RDS::RAILV2` dynamic virtual channels.
This note describes the layouts and rules IronRDP implements for them, following the Windows App 2.0.1747.0 client, so the `oracle: reference` markers in their tests have one place to point to.

All binary fields are little-endian.
Each DVC message carries exactly one PDU; the DVC layer ([MS-RDPEDYC]) splits and reassembles messages.

## Capability set

Both channels exchange one capability set in each direction.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `signature`: `0x53504143`, the ASCII bytes `CAPS` |
| 4 | 4 | `version` |
| 8 | 4 | `length`: the whole set |
| 12 | 2 | `maxPduType`: the highest PDU type the sender understands |
| 14 | 2 | `reserved`: meaning not recovered |
| 16 | 4 | `flags` |

The client always writes 20-byte sets.

## RAIL

`Microsoft::Windows::RDS::RAIL` carries [MS-RDPERP] RAIL PDUs after a capability exchange that takes the place of the static channel's handshake.
The client listens for it whenever its RemoteApp plugin loads; no capability announces it.

PDUs start with the [MS-RDPERP] 2.2.2.1 `TS_RAIL_PDU_HEADER`: `orderType` u16 and `orderLength` u16.
The client drops a message shorter than 4 bytes.

### Capability advertisement

Client to server, order type `0x0028`, sent as soon as the channel opens.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `orderType`: `0x0028` |
| 2 | 2 | `orderLength`: 28, the whole PDU |
| 4 | 4 | `clientStatusFlags` |
| 8 | 20 | capability set: `version` 1, `length` 20, `maxPduType` `0x0029`, `reserved` 0, `flags` 0 |

`clientStatusFlags` are the [MS-RDPERP] 2.2.2.2.2 Client Information PDU flags the client would send on the static channel, with `0x000001F4` cleared:
`ZORDER_SYNC`, `WINDOW_RESIZE_MARGIN_SUPPORTED`, `HIGH_DPI_ICONS_SUPPORTED`, `APPBAR_REMOTING_SUPPORTED`, `POWER_DISPLAY_REQUEST_SUPPORTED`, and `GET_APPID_RESPONSE_EX_SUPPORTED`.

### Capability confirmation

Server to client, order type `0x0029`.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `orderType`: `0x0029` |
| 2 | 2 | `orderLength`: not checked |
| 4 | 4 | not read |
| 8 | variable | capability set |

The client reads only the first capability set and fails the negotiation unless:

- it has the `CAPS` signature,
- its `length` is non-zero and fits the message,
- its `version` is one the client advertised, which is 1, and
- its `length` is at least that of the advertised set, 20.

When the set is exactly 20 bytes long, the client takes `maxPduType`, capped at `0x0029`, and `flags`; otherwise it keeps the values already in force, initially 0.
On failure the client closes the channel.

The confirmation plays the role of the static channel's server handshake: the client then continues as after a handshake, without sending a handshake or a client information PDU, since the advertisement carried its flags.
A later confirmation is processed again.

The client acts on two confirmation flags:

- `0x00000001`: the client clears `WINDOW_RESIZE_MARGIN_SUPPORTED` and `BIDIRECTIONAL_CLOAK_SUPPORTED` from its client status flags and turns off further behavior this note does not identify.
- `0x00000002`: when the client has RemoteApp V2 enabled, it keeps it enabled; without this flag it turns it off.

### RAIL PDUs

Before the capability confirmation, the client rejects every other PDU.
After it, every other message is an [MS-RDPERP] RAIL PDU, handled as on the `RAIL` static channel, and the client sends its RAIL PDUs on this channel.

## RAIL V2

`Microsoft::Windows::RDS::RAILV2` carries a second-generation RemoteApp protocol.
The client listens for it only when its `EnableRemoteAppV2Client` property is set and the operating system's `user32.dll` exports `ConvertToInterceptWindow`.

The client drops a message shorter than 4 bytes.
It takes the PDU type from the first 16 bits; its own PDUs carry their length in the next 16 bits.

### Capability exchange

The client sends a 24-byte advertisement as soon as the channel opens:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `pduType`: 0 |
| 2 | 2 | `pduLength`: 24 |
| 4 | 20 | capability set: `version` 2, `length` 20, `maxPduType` 25, `reserved` `0x0032`, `flags` |

The client sets at most bit `0x00000001` in `flags`; its meaning was not recovered.

The server answers with PDU type 1, at least 24 bytes long.
The client reads `maxPduType` from offset 16 and `flags` from offset 20, without checking the signature, version, or length before them.
Before this confirmation the client rejects every other PDU.

### Server PDU types

After the capability exchange the client dispatches these server PDU types, named after its traces.
Their layouts were not recovered.

| Type | Name |
| --- | --- |
| 2 | `RAIL_PDU_SC_SYNC_STATE` |
| 3 | `RAIL_PDU_SC_WINDOW_UPDATE` |
| 4 | `RAIL_PDU_SC_WINDOW_DELETE` |
| 5 | `RAIL_PDU_SC_WINDOW_ICON` |
| 6 | `RAIL_PDU_SC_WINDOW_APP_INFO` |
| 7 | `RAIL_PDU_SC_WINDOW_APPBAR_INFO` |
| 8 | `RAIL_PDU_SC_WINDOW_TASKBAR_UPDATE` |
| 9 | `RAIL_PDU_SC_WINDOW_RESYNC_REQUEST` |
| 10 | `RAIL_PDU_SC_WINDOW_MOVESIZE_INTERCEPT` |
| 11 | `RAIL_PDU_SC_NOTIFYICON_UPDATE` |
| 12 | `RAIL_PDU_SC_NOTIFYICON_MESSAGE` |
| 13 | `RAIL_PDU_SC_NOTIFYICON_DELETE` |
| 15 | `RAIL_PDU_SC_EXEC_RESULT` |
| 16 | `RAIL_PDU_SETTINGS_SYNC` |
| 25 | `RAIL_PDU_SC_WINDOW_MINMAX_INFO` |

The client-to-server PDUs were not recovered.

## Sources

The rules above were read from these functions of Windows App 2.0.1747.0's `rdclientax.dll`.
Addresses assume its preferred image base, `0x180000000`.

| Address | Function | Sections |
| --- | --- | --- |
| `0x180779B10` | Plugin initialization in `RailVcClientDVCPlugin.cpp`: listens for both channels, gated by `EnableRemoteAppV2Client` | [RAIL](#rail), [RAIL V2](#rail-v2) |
| `0x1802291E0` | Looks up `ConvertToInterceptWindow` in `user32.dll` | [RAIL V2](#rail-v2) |
| `0x180473B20` | Reads a capability set: signature, `length`, and a matching advertised `version` | [Capability confirmation](#capability-confirmation) |
| `0x18077BB90` | Builds the RAIL capability advertisement | [Capability advertisement](#capability-advertisement) |
| `0x18077B2D0` | `OnDataReceivedInternal` on the RAIL channel: the 4-byte minimum and the rejection before confirmation | [RAIL](#rail), [RAIL PDUs](#rail-pdus) |
| `0x18077C030` | `HandleCapsConfirmPdu`: takes `maxPduType` and `flags` from a 20-byte version 1 set | [Capability confirmation](#capability-confirmation) |
| `0x18077C3E0` | Caps `maxPduType` at `0x0029` | [Capability confirmation](#capability-confirmation) |
| `0x18077CF70` | Builds the RAIL V2 capability advertisement | [Capability exchange](#capability-exchange) |
| `0x18077CC50` | Receives on the RAIL V2 channel: the 4- and 24-byte minimums and the confirmation offsets | [RAIL V2](#rail-v2), [Capability exchange](#capability-exchange) |
| `0x1802C9AC0` | Names the RAIL V2 server PDU types in traces | [Server PDU types](#server-pdu-types) |

[MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/
[MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
