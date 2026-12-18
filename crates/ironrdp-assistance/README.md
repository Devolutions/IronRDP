# ironrdp-assistance

`ironrdp-assistance` implements the parts of Windows Remote Assistance that an RDP client or server needs beyond the core protocol.

The crate provides:

- `remdesk`: the session initialization part of the Remote Assistance Protocol defined by [MS-RA], carried over the `remdesk` static virtual channel.
  It has codecs for every `RC_CTL` control message and passes through packets addressed to the other Remote Assistance channels.
  Its expert-side (client) processor answers the novice's announcement with the version 1 or version 2 handshake and reports the outcome through a handler.
  Its novice-side (server) processor announces itself, asks a handler to judge the expert's credentials and requests, and sends back the verdict.
- `encomsp`: the Multiparty Virtual Channel Extension defined by [MS-RDPEMC], carried over the `encomsp` static virtual channel, which Remote Assistance uses to hand over control.
  It has codecs for every order, a client processor that reports the sharing manager's application, window, participant and graphics stream notifications, and a server processor that receives control level change requests.
  The client processor remembers only the participant ID the sharing manager assigned to it, so that control level requests name the right participant.
- `invitation`: the Remote Assistance invitations defined by [MS-RAI].
  It parses `.msrcincident` invitations and bare connection strings 2, decrypts `LHTICKET`, encrypts and decrypts the PassStub, and builds and parses expert blobs, following FreeRDP's implementation.

The crate performs no I/O and keeps no application, window or participant lists of its own.
Reading invitation files, connecting to the novice's machine, registering the channels and delivering the returned channel messages belong to the integrating application.
It does not implement the chat (`70`), share control (`71`) or file transfer channels, nor the version 3 authorization token computation.

[MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
[MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/
[MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
