# ironrdp-directstream

`ironrdp-directstream` implements the client side of DirectStream, the transport Azure Virtual Desktop can select to carry an RDP connection through the Microsoft calling stack instead of the RD Gateway.

No Microsoft Open Specification documents DirectStream or the DsGfx channel.
The fields and rules follow the Windows App 2.0.1747.0 client.
`PROTOCOL.md`, next to this README in the repository, describes them and lists what is not known.

The crate provides:

- `orchestration`: the `DirectStream` capabilities a client adds to its AVD orchestration request, and the parsing and selection rules for the service's answer.
- `pin`: the DTLS certificate pin exchanged through orchestration, and its SHA-256 fingerprint in SDP format.
- `ic3`: the token claims hint and ring choice for the calling service login.
- `session`: a connection state machine that turns login, session start, certificate checks, channel events, and the connect budget into actions.
- `media`: media channel bookkeeping that tells a DsGfx client which media channels exist and routes decoded frames to the sink of each open channel.
- `trouter`: the push channel's connect request, Socket.IO frames, connection event, and callback requests and responses.
- `ngc`: the conversation request that carries the SDP offer, and the search for the SDP answer.
- `sdp`: the `m=x-data` offer and the parsing of the answer.
- `rtp`: H.264 depacketization of the video media channel.
- `srtp`: a re-export of [`ironrdp-srtp`](../ironrdp-srtp), the SRTP and SRTCP contexts keyed from the DTLS-SRTP exporter.
- `xdata`: the RTP data mode of the data channel: the media stack's data packets, generic NACKs and retransmissions.
- `dsgfx`: the client side of `Microsoft::Windows::RDS::DsGfx`, the dynamic virtual channel that signals the graphics streams whose video arrives over a media channel. `DsGfxClient` is a `DvcProcessor` that advertises the capabilities Windows App advertises and turns the server's capability confirmation, stream create, start, stop, and destroy, and geometry PDUs into calls on a `DsGfxHandler`; the embedder reports available media channels through `DsGfxClient::media_channel_available` and runs the stream timeouts the server negotiates.

The crate performs no I/O.
`ironrdp-directstream-tokio` drives it with tokio.
