# ironrdp-rdpexps

`ironrdp-rdpexps` implements the client side of the XPS Print Virtual Channel Extension ([MS-RDPEXPS]), which lets the server's Easy Print driver use the client's own printer driver:

- `TSVCTKT` carries the Printer Ticket Interface: print ticket and DEVMODE conversion, print capabilities, and print ticket validation.
- `XPSRD` carries the Printer Driver Interface: device capabilities, DEVMODE conversion, and the printer and document properties dialogs.

Both channels pair with a printer redirected over the device redirection channel ([MS-RDPEFS], `ironrdp-rdpdr`): the server opens one channel of each kind per printer and names the printer by the DeviceId it was announced with.
A client therefore registers each processor with `DrdynvcClient::with_dynamic_channel_factory`, which creates a fresh processor, and a fresh handler, for every channel the server opens.

The crate provides the PDU codecs, `PrintTicketClient` and `PrinterDriverClient`, and the `PrintTicketHandler` and `PrinterDriverHandler` traits.
It performs no I/O and talks to no printer driver: the integrating client answers each request through the handler, shows any properties dialog itself, and reports a closed asynchronous dialog through the processor, which returns the channel messages to send.
DEVMODEs, print tickets, and capability buffers are carried as opaque bytes.

The specification leaves some layouts and replies open, and Windows App defines two FunctionIds it does not list.
`PROTOCOL.md`, next to this README in the repository, records what this crate takes from the Windows App 2.0.1747.0 client.

Known limitations:

- The specification has the client drop a channel on a malformed message or a protocol violation, but a `DvcProcessor` cannot close its own channel.
  The processor instead ignores every later message and reports `failed()`, so the client can close the channel with `DrdynvcClient::close_channel`.
- The crate has no clock, so it does not run the 60-second reply timer of [MS-RDPEXPS 3.1.2].
  `PrinterDriverClient::callbacks_awaited` names the callback interfaces whose request the server has not answered, for the client to time each one.

[MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
[MS-RDPEFS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/
