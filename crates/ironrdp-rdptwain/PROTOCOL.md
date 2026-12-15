# TWAIN redirection wire format

No Microsoft Open Specification documents the `Microsoft::Windows::RDS::TWAINRedirection` dynamic virtual channel.
This note describes the layouts and rules IronRDP implements, following the Windows App 2.0.1747.0 client (`rdclientax.dll`) and the 32-bit `RdpTwainProxy.exe` helper it ships, so the `oracle: reference` markers in the tests have one place to point to.

All binary fields are little-endian.
TWAIN structures are sent in their packed (2-byte aligned) 32-bit layout from `twain.h`, field by field, with pointers and handles replaced as described per operation.

## Architecture of the Windows client

The client accepts the channel only when the DWORD policy value `fTWAINRedirectionEnableMode` under `HKLM\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services\Client` is non-zero, so the redirection is off by default.
The DVC callback parses the channel PDUs on a dedicated thread, one PDU at a time.
TWAIN requests are not executed in `rdclientax.dll`: the client starts `RdpTwainProxy.exe`, a 32-bit process that loads `%WINDIR%\twain_32.dll` and calls `DSM_Entry`, and relays each request to it over a named pipe.
The proxy's answer is sent back to the server unchanged.
The proxy owns the scanner catalog, the scanner selection, the open data source, and the transfer files.

## Channel PDUs

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `pduType` |
| 2 | 8 | `pduLength`: the whole PDU, header included |

The client drops, with a trace, a buffer shorter than 10 bytes, a `pduLength` below 10, and a `pduLength` greater than the buffer.
Bytes past `pduLength` are ignored.

| Type | Name | Direction | Length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Server ready | server to client | at least 18 | `protocolVersion` u32, `protocolFlags` u32 |
| 2 | Client ready | client to server | 18 | `protocolVersion` `0x00010000`, `protocolFlags` 0 |
| 3 | TWAIN message | both | at least 18 | `payloadLength` u64, then `payloadLength` bytes |

The client only traces the server's version and flags and always answers a server ready PDU with a client ready PDU carrying version `0x00010000` and flags 0.
The client drops a TWAIN message whose `payloadLength` is not exactly `pduLength - 18`, and traces and ignores any other PDU type.
No state gates TWAIN messages: the client handles one even before a server ready PDU.

The payload of a TWAIN message is one data-plane frame.
A server-to-client TWAIN message carries a request, and the client answers it with a client-to-server TWAIN message that carries the response.
When the client cannot obtain a response, it sends nothing.

## Data-plane frames

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `operation` |
| 2 | 2 | `value`: the TWAIN message (`MSG_*`) in a request, the TWAIN return code (`TWRC_*`) in a response |
| 4 | 4 | `frameLength`: the whole frame, header included |

The client drops a request shorter than 8 bytes, longer than `0xFFFFFFF3` bytes, or whose `frameLength` differs from the payload length, and a request whose operation is not one of the request operations below.
The response operation is the request operation plus one.

### Operations

| Request | Response | Triplet |
| --- | --- | --- |
| `0x01` | `0x02` | `DG_CONTROL` / `DAT_IDENTITY` |
| `0x03` | `0x04` | `DG_CONTROL` / `DAT_CAPABILITY` |
| `0x05` | `0x06` | `DG_CONTROL` / `DAT_USERINTERFACE` |
| `0x07` | `0x08` | `DG_CONTROL` / `DAT_SETUPMEMXFER` |
| `0x09` | `0x0A` | `DG_CONTROL` / `DAT_STATUS` |
| `0x0B` | `0x0C` | `DG_CONTROL` / `DAT_PENDINGXFERS` |
| `0x0D` | `0x0E` | `DG_CONTROL` / `DAT_XFERGROUP` |
| `0x0F` | `0x10` | `DG_CONTROL` / `DAT_CUSTOMDSDATA` |
| `0x11` | `0x12` | `DG_IMAGE` / `DAT_IMAGEINFO` |
| `0x13` | `0x14` | `DG_IMAGE` / `DAT_IMAGENATIVEXFER` |
| `0x15` | `0x16` | `DG_IMAGE` / `DAT_IMAGEMEMXFER` |
| `0x17` | `0x18` | `DG_IMAGE` / `DAT_IMAGELAYOUT` |
| `0x20` | `0x21` | `DG_CONTROL` / `DAT_SETUPFILEXFER` |
| `0x22` | `0x23` | `DG_IMAGE` / `DAT_IMAGEFILEXFER` |

The proxy calls `DSM_Entry` with its own application identity as the origin and, as the destination, the open data source, or the selected scanner when no source is open.
When it has no destination, or `twain_32.dll` fails to load, the response carries `TWRC_FAILURE` (1) and zeroed data.

### Bodies

Each body follows the 8-byte header.

| Operation | Request body | Response body |
| --- | --- | --- |
| Identity | `TW_IDENTITY` (156 bytes) | `TW_IDENTITY` (156 bytes) |
| Capability | serialized capability | serialized capability |
| User interface | `ShowUI` u16, `ModalUI` u16 | none |
| Setup memory transfer | none read | `MinBufSize` u32, `MaxBufSize` u32, `Preferred` u32 |
| Status | none read | `ConditionCode` u16, `Data` u16 |
| Pending transfers | none read | `Count` u16, `EOJ` u32 |
| Transfer group | `TW_UINT32` group | `TW_UINT32` group |
| Custom data source data | `InfoLength` u32, then exactly `InfoLength` bytes | `InfoLength` u32, then `InfoLength` bytes |
| Image info | none read | image info (42 bytes) |
| Native image transfer | none read | the DIB |
| Memory image transfer | memory transfer fields (34 bytes) | memory transfer fields (34 bytes), then the buffer |
| Image layout | `TW_IMAGELAYOUT` (28 bytes) | `TW_IMAGELAYOUT` (28 bytes) |
| Setup file transfer | `TW_SETUPFILEXFER` (260 bytes) | `TW_SETUPFILEXFER` (260 bytes) |
| Image file transfer | optional `Offset` u32 | `TotalSize` u32, `Offset` u32, `ChunkLength` u32, then `ChunkLength` bytes |

The proxy reads the fixed request bodies without checking the frame length.
IronRDP requires them to be present and answers a request whose body it cannot decode with `TWRC_FAILURE` and zeroed data, which is what the proxy answers when the capability or custom data cannot be deserialized.

#### Identity

`TW_IDENTITY` is `Id` u32, `Version` (`MajorNum` u16, `MinorNum` u16, `Language` u16, `Country` u16, `Info` 34 bytes), `ProtocolMajor` u16, `ProtocolMinor` u16, `SupportedGroups` u32, `Manufacturer`, `ProductFamily`, and `ProductName` of 34 bytes each.
Strings are NUL-terminated in the ANSI code page.

- `MSG_GET` (1) returns the selected scanner's identity, with `DF_DS2` (`0x40000000`) cleared from `SupportedGroups`; the request body is not read.
  The Windows client logs the returned manufacturer and product name as the redirected scanner.
- `MSG_OPENDS` (`0x401`) opens the selected scanner and returns a zeroed identity.
  The Windows client logs the request identity's manufacturer and product name as the scanner application.
- `MSG_CLOSEDS` (`0x402`) closes the open source and returns a zeroed identity.
- The proxy sends no response for any other message.

When `fTWAINRedirectionEnableMode` is 2, `MSG_GET` returns a generic identity instead: `Id` 0, `Version` 1.0 with `Language` 13, `Country` 1, and `Info` `"1.0"`, protocol 1.7, groups `DG_CONTROL | DG_IMAGE`, `"Microsoft Corporation"`, `"Remote Desktop Services"`, `"Redirected TWAIN Scanner"`.

#### Capability

| Field | Size |
| --- | --- |
| `Cap` | 2 |
| `ConType` | 2 |
| container | depends on `ConType` |

| `ConType` | Container |
| --- | --- |
| `TWON_ARRAY` (3) | `ItemType` u16, `NumItems` u32, then `NumItems` items |
| `TWON_ENUMERATION` (4) | `ItemType` u16, `NumItems` u32, `CurrentIndex` u32, `DefaultIndex` u32, then `NumItems` items |
| `TWON_ONEVALUE` (5) | `ItemType` u16, then one item |
| `TWON_RANGE` (6) | `ItemType` u16, `MinValue`, `MaxValue`, `StepSize`, `DefaultValue`, `CurrentValue` u32 |
| any other | nothing |

Items are packed with the size of their `ItemType`:

| `ItemType` | Size |
| --- | --- |
| `TWTY_INT8` (0), `TWTY_UINT8` (3) | 1 |
| `TWTY_INT16` (1), `TWTY_UINT16` (4), `TWTY_BOOL` (6) | 2 |
| `TWTY_INT32` (2), `TWTY_UINT32` (5), `TWTY_FIX32` (7) | 4 |
| `TWTY_FRAME` (8) | 16 |
| `TWTY_STR32` (9) | 34 |
| `TWTY_STR64` (10) | 66 |
| `TWTY_STR128` (11) | 130 |
| `TWTY_STR255` (12) | 256 |
| any other | 0 |

The proxy rejects an array, enumeration, or one-value request whose item size is 0 or whose `NumItems` items do not fit the frame.
It answers a rejected or truncated capability with `TWRC_FAILURE` and a capability of `Cap` 0 and `ConType` 0.
The response carries the capability as the data source left it, so `MSG_GET` returns the source's container.

#### User interface

The proxy substitutes its own window for `hParent`.
For `MSG_ENABLEDS` (`0x502`) that succeeds, the proxy pumps window messages through `DAT_EVENT` / `MSG_PROCESSEVENT` until the source posts `MSG_XFERREADY` (`0x101`), `MSG_CLOSEDSREQ` (`0x102`), or `MSG_CLOSEDSOK` (`0x103`), and returns that message in the response's `value` field instead of a return code.
The Windows client shows a "New Scan initiated" notification for `MSG_ENABLEDS`.

#### Image info

`XResolution` and `YResolution` (`TW_FIX32`: `Whole` i16, `Frac` u16), `ImageWidth` i32, `ImageLength` i32, `SamplesPerPixel` i16, `BitsPerPixel` i16, `BitsPerSample` eight i16, `Planar` u16, `PixelType` i16, `Compression` u16.
Unlike `TW_IMAGEINFO`, `BitsPerPixel` comes before `BitsPerSample`.

#### Native image transfer

The body is the packed DIB the source returned: the 40-byte `BITMAPINFOHEADER`, the palette, and `biSizeImage` bytes of pixels.
The palette has `biClrUsed` entries, or `1 << biBitCount` when `biClrUsed` is 0, of 4 bytes each, and only when `biBitCount` is at most 8.
A DIB whose `biSizeImage` is 0 is sent without pixels.

#### Memory image transfer

The fields are `Compression` u16, `BytesPerRow` u32, `Columns` u32, `Rows` u32, `XOffset` u32, `YOffset` u32, `BytesWritten` u32, `Memory.Flags` u32, and `Memory.Length` u32.
The proxy allocates a `Memory.Length`-byte buffer for the request and returns the whole buffer after the response fields, not only `BytesWritten` bytes.

#### Image layout

`Frame` (`Left`, `Top`, `Right`, `Bottom` as `TW_FIX32`), `DocumentNumber` u32, `PageNumber` u32, `FrameNumber` u32.

#### Setup file transfer

`FileName` 256 bytes, `Format` u16, `VRefNum` i16.
On `MSG_SET` (6) the proxy passes the source a fresh file in the local temporary directory, named `TWN*.tif`, `.bmp`, `.jpg`, or `.tmp` for `TWFF_TIFF` (0), `TWFF_BMP` (2), `TWFF_JFIF` (4), and other formats, and echoes the server's structure in the response.

#### Image file transfer

The server reads the transferred file in chunks.
Every request needs a file set up by the last `MSG_SET`.
A request without an `Offset`, or with `Offset` 0 before a transfer started, runs `DG_IMAGE` / `DAT_IMAGEFILEXFER`.
When that returns `TWRC_XFERDONE` (6), the proxy starts serving the file; any other return code is answered with zeroed fields.
Each response carries the file size, the requested offset, and up to 1 MiB read from it, with `TWRC_XFERDONE`.
After the chunk that reaches the end of the file, the proxy deletes the file.
An offset past the end, or a non-zero offset without a started transfer, gets `TWRC_FAILURE` and zeroed fields.

## Proxy pipe

The pipe between `rdclientax.dll` and `RdpTwainProxy.exe` is local to the client and never crosses the channel.
It is recorded here because the client's request checks come from it.

The pipe is `\\.\pipe\TWAIN_REDIRECTOR_<session ID>` in message mode, one connection per exchange.
The client starts the proxy with its own process ID on the command line, then attaches with operation `0x1C` carrying its process ID and gets operation `0x1D` carrying a proxy instance cookie and an attachment ID.
Before forwarding a request, the client appends a 12-byte trailer of `"TWN1"`, the cookie, and the attachment ID, and adds 12 to `frameLength`; the proxy strips it and rejects requests from unknown attachments.
Operation `0x1E` pings the proxy and `0x1F` answers it, `0x1B` detaches, `0x19` lists scanner names, `0x1A` selects one by name, and `0x24` clears the selection.
These operations are not in the channel's request list, so the server cannot reach them.
