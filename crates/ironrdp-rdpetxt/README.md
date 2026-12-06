# IronRDP RDPETXT

`ironrdp-rdpetxt` implements the Remote Desktop Protocol: Text Input Virtual Channel Extension ([MS-RDPETXT]).

Windows 11 and Windows Server 2025 hosts use it to connect input methods on the client, such as IMEs, to edit controls of remote applications.
The server sends on `TextInput_ServerToClientDVC` and the client sends on `TextInput_ClientToServerDVC`.

The `pdu` module encodes and decodes every RDPTXT PDU and builds without `std`.
Fields a minor version adds inside a structure, such as the **bcpTag** of `CoreInputProfile`, are on the wire only when both peers announced that version, so the PDUs encode and decode under a `PduLayout`.
With the default `std` feature, `client` and `server` each provide a processor per channel around one shared state, because a reply never travels on the channel its request arrived on.
The session sends the PDUs that state queues through `pending_messages` on the processor of the sending channel.
Windows, as relayed by msrdc, precedes each PDU with its length, a field the specification does not document.
Both sides recognize that `Framing` from the first message the peer sends and answer in it.

`client::TextInputClient` answers the version exchange and the acknowledgements the specification asks of a client, tracks the focused remote edit control, and inserts committed text into it.
It hosts no input method, so it neither composes text nor undoes and replays pending key events after an update collision.
`server::TextInputServer` announces the server version and hands client PDUs to a `TextInputServerHandler`.
While the client keeps remote integration off, as msrdc does, the server sends nothing and hands the handler only the PDUs that turn it on or off.

The crate performs no I/O.

[MS-RDPETXT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpetxt/
