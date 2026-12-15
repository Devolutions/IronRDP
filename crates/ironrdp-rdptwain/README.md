# ironrdp-rdptwain

`ironrdp-rdptwain` implements the client side of `Microsoft::Windows::RDS::TWAINRedirection`, the dynamic virtual channel that lets TWAIN applications in the remote session scan with scanners attached to the client.

No Microsoft Open Specification documents the channel.
The PDU layouts and the client behavior follow the Windows App 2.0.1747.0 client and its `RdpTwainProxy.exe` helper.
`PROTOCOL.md`, next to this README in the repository, describes them.

The server forwards TWAIN `DSM_Entry` calls, one triplet at a time: scanner identity and selection, capability negotiation, the user interface, and native, memory, and file image transfers.
The `pdu` module codes the channel PDUs, the `twain` module codes the requests and responses they carry, and `TwainClient` is the `DvcProcessor`.

The crate performs no I/O and loads no data source manager.
The integrating client runs each request on a local TWAIN data source manager through the `TwainHandler` trait, either answering at once or later with `encode_response` when the request waits for the user.
On Windows the TWAIN data source manager `twain_32.dll` is 32-bit, so a 64-bit client hosts it in a helper process, as Windows App does.
Windows App opens the channel only when the `fTWAINRedirectionEnableMode` policy enables it, so a client registers the processor only on request.
