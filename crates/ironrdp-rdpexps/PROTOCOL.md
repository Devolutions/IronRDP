# XPS print channel behavior beyond MS-RDPEXPS

[MS-RDPEXPS] documents the `TSVCTKT` and `XPSRD` channels, but leaves some layouts and replies open and omits two FunctionIds.
This note records what IronRDP implements in those places, following the Windows App 2.0.1747.0 client, so the `oracle: reference` markers in the tests have one place to point to.
Where this note is silent, the crate follows the specification.

All binary fields are little-endian.

## Marshaling

Windows App marshals every message with a generic remote interface library, so all fields of one kind share a layout:

| Kind | Layout |
| --- | --- |
| Optional field (`is_null_flag`) | one byte; any nonzero value means the field is absent and nothing follows |
| Wide string | UTF-16LE including its NUL terminator; a string without a terminator is rejected |
| Interface | `count` u32 (0 for none, 1 for one), then `count` InterfaceIds; a count greater than 1 is rejected |
| XML document or byte buffer | `cb` u32, then `cb` bytes |

The client reads fields in order and ignores bytes after the last one.

## Interface manipulation

Windows App answers QI_REQ with the interface layout above followed by an HRESULT, not with the bare optional `NewInterfaceId` of [MS-RDPEXPS 2.2.2.1.2].
The crate implements no further interfaces, so its reply is always a count of 0 and `E_NOINTERFACE` (`0x80004002`):

```text
InterfaceId MessageId | 00000000 | 02400080
```

A request with a FunctionId the interface does not define gets the header-only failure response of [MS-RDPEXPS 3.1.5.1].
A message that names an unknown InterfaceId, or whose payload does not parse, tears down the channel.

## Asynchronous properties dialogs

ASYNC_DOC_PROPS_REQ and ASYNC_PRINTER_PROPS_REQ end with an interface: the 32-bit field the specification calls Reserved and sets to 1 is the interface count, and the next field is the callback InterfaceId.
Windows App answers a request without a callback with `E_INVALIDARG` (`0x80070057`).

Windows App sends the ASYNC response as soon as the dialog thread starts.
When the dialog closes, it sends PRINTER_PROPS_CALLBACK_REQ or DOC_PROPS_CALLBACK_REQ on the callback interface with MessageId 0.
It reads the 32-bit field of the server's callback response, which the specification calls Reserved, as an HRESULT, then releases the callback interface with an IFACE_RELEASE that also carries MessageId 0.

CANCEL_ASYNC_DOC_PROPS_REQ and CANCEL_ASYNC_PRINTER_PROPS_REQ close the dialog, which then completes and calls back as usual; Windows App answers both with `S_OK`.
Windows App also answers MOVE_DOC_PROPERTIES_REQ with `S_OK` whatever the outcome.

## FunctionIds the specification does not list

The Printer Driver Interface stub of Windows App dispatches two more FunctionIds.

| FunctionId | Request payload | Response payload |
| --- | --- | --- |
| `0x103` | none | `cb` u32, `cb` bytes, `Result` u32 |
| `0x108` | `Flags` u32, `hServerWindow` u64 | `ReturnValue` u32, `ErrorCode` u32, `Result` u32 |

Windows App implements `0x103` as a stub that answers `cb` 0 and `E_NOTIMPL` (`0x80004001`); its name and the meaning of its bytes are not known, so the crate keeps them opaque and answers the same way.

`0x108` is a synchronous `PrinterProperties`: the client opens the printer with administrative rights unless `Flags` has bit 0 set, shows the printer properties dialog, and answers once it closes with the `BOOL` return value and Win32 error of `PrinterProperties`.

## Choices of this crate

These rules are not Windows App behavior; they fill gaps the specification and the reference client leave.

- A capability or dialog request before a successful INIT_PRINTER_REQ violates [MS-RDPEXPS 3.2.5.3.1]; the processor answers nothing more on the channel. The undocumented FunctionIds count as such requests.
- A callback with InterfaceId 0 cannot be told apart from the driver interface, so it is refused with `E_INVALIDARG` like a missing one.
- A second asynchronous dialog of a kind already open is refused with `HRESULT_FROM_WIN32(ERROR_BUSY)` (`0x800700AA`), since the cancel and move requests name no dialog.
- Both processors accept messages of at most 16 MiB (`MAX_MESSAGE_SIZE`); the dynamic channel drops a larger one before reassembling it.
- When an asynchronous dialog does not start, the processor sends the failure response and then releases the callback interface, which the client will never call ([MS-RDPEXPS 3.1.5.2.2.1]).

[MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
