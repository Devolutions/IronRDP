# ironrdp-encomsp

`ironrdp-encomsp` implements the Remote Desktop Protocol: Multiparty Virtual Channel Extension defined by [MS-RDPEMC].
It provides codecs for every order carried on the `encomsp` static virtual channel, a client processor that reports the sharing manager's application, window, participant and graphics stream notifications, and a server processor that receives control level change requests.

The crate performs no I/O and keeps no application, window or participant lists of its own.
The client processor remembers only the participant ID the sharing manager assigned to it, so that control level requests name the right participant.
An integrating application must register the channel before connection, react to the handler callbacks, and deliver the returned channel messages through its session transport.

[MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
