# IronRDP Nano transport

Sans-I/O codecs and connection state machine for the Nano transport stack, the RTP-framed, multiplexed UDP transport that Azure Virtual Desktop can select during orchestration.

No Microsoft Open Specification documents the stack, so the crate follows the Windows App client; [`PROTOCOL.md`](./PROTOCOL.md) records the wire format and what was not recovered.

The crate provides:

- codecs for the RTP framing, the connection handshake, keepalive, connection prober, rate controller handshake, URCP header, FEC symbol header, multiplexer control packets, sequencer header, FIN packets, stream integrity header, `CONCTRL` side transport signaling, `CONCTRL` capabilities, Initiate Multitransport Request and channel transfer messages, rendezvous handshake, SMILES V3 header, and the side transport's raw UDP framing and UDP handshake;
- `NanoConnection`, a state machine running the handshake, keepalives, channels, sequenced channel data reordered by dependency, and the FIN close handshake;
- `RateController`, the URCP reliability layer: acknowledgements, acknowledgement vectors, ack-of-acks, loss detection and retransmission;
- `BridgeConnection`, the UDP side of the TCP/UDP bridge: MTU prober, keepalive, URCP and an ordered byte stream, with DTLS left to the driver;
- for the AVD side transport: `SmilesSender` and `SmilesReceiver`, the SMILES V3 rules of an aggregator with a single link; the stream framing of `side_stream`; the security cookie hash of the raw UDP filter; and `SideTransportConnection`, the raw UDP handshake, URCP and stream framing over one link;
- with the `srtp` feature, a re-export of [`ironrdp-srtp`](../ironrdp-srtp) as `srtp`, and the SRTP filter (`srtp_filter`): its resequencing packet layout, replay window and roll-over counter rule, the SRTCP receive path, and `NanoConnection::with_srtp` to run a connection over it with keys the caller supplies;
- the orchestration capability and server capability types, containment switch lookup and client heartbeat policy;
- the headers of the rendezvous request and of the WebSocket upgrade to the gateway it returns.

The RaptorQ code behind FEC, the congestion controller's rate rules, SMILES link switching across several links and the source of SRTP keys are not implemented.
The crate performs no I/O and is `no_std` with `alloc`; [`ironrdp-rdpnano-tokio`](../ironrdp-rdpnano-tokio) drives it over a UDP socket.
