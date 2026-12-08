# IronRDP RAIL

Direction-agnostic wire codec for the `RAIL` static virtual channel specified by [MS-RDPERP] section 2.2.2, and the client side of the channel.

The default `std` feature integrates encoded PDUs with `ironrdp-svc` and provides `client::RailClient`, the client's static channel processor: it answers the server's handshake, queues launches and window commands until the server is ready for them, and reports the server's RAIL messages as events.
It performs no I/O, so native and WebAssembly clients share it.
The `alloc` feature supports `no_std` consumers with heap allocation.

The `dvc` module also covers the `Microsoft::Windows::RDS::RAIL` and `Microsoft::Windows::RDS::RAILV2` dynamic virtual channels, which [PROTOCOL.md](PROTOCOL.md) describes.
The `dvc` feature adds client processors for them on `ironrdp-dvc`.

[MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
