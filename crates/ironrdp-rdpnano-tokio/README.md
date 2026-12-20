# IronRDP Nano transport for Tokio

Tokio UDP driver for the [`ironrdp-rdpnano`](../ironrdp-rdpnano) connection state machine.

`NanoUdpTransport` owns a `tokio::net::UdpSocket` and a millisecond clock, connects in the client role or accepts in the server role, and exposes channel creation, data and close as async methods.
It is the I/O half of the sans-I/O split, like `ironrdp-rdpeudp-tokio` for `ironrdp-rdpeudp`.
With the `srtp` feature, `connect_with_srtp` and `accept_with_srtp` run the connection over the SRTP filter of `ironrdp-rdpnano` with master keys the caller supplies.
No client setting turns the filter on, because which component gives a Windows App session its SRTP keys is unknown.
The bridge and the side transport stacks have no SRTP layer, so their entry points take no filter.

The `bridge` module runs the UDP side of the TCP/UDP bridge over a socket: `connect_bridge` and `accept_bridge` return a `BridgeStream` (`AsyncRead` and `AsyncWrite`), with optional DTLS through `dimpl` (the `dtls` feature) pinned to the server certificate.
The `side_transport` module runs the AVD side transport over one SMILES link: `connect_side_transport` and `accept_side_transport` return a `SideTransportStream` (`AsyncRead` and `AsyncWrite`) carrying the byte stream the MS-RDPEMT tunnel runs over.
The `ice` module translates the ICE session descriptions exchanged over `CONCTRL` to and from SDP candidate attributes, and parses the orchestration's `iceServersConfig`.
