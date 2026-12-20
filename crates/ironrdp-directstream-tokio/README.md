# ironrdp-directstream-tokio

`ironrdp-directstream-tokio` runs a DirectStream connection with tokio.

`connect_session` drives the `ironrdp-directstream` state machine through a `Signaling` implementation:

1. It acquires a token, logs in, and gathers ICE candidates, using the STUN and TURN servers it is given.
2. It sends an SDP offer for the `m=x-data` data channel and receives the answer.
3. It connects ICE, then runs a DTLS 1.2 handshake whose peer must present the certificate pinned through orchestration and the fingerprint of the answer.
4. It opens the data channel in the protocol the answer selects, which reads and writes RDP bytes like a TCP stream: the `main-channel` SCTP data channel, which pauses writes while too much data is in flight, or the RTP data mode, which asks for lost packets and retransmits them.

`Ic3Signaling` implements `Signaling` with the Microsoft calling service: a Trouter WebSocket for callbacks and an HTTP conversation request that carries the offer.
It reconnects a dropped Trouter WebSocket on the schedule of Windows App, and reports the call's `end` and `conversationEnd` callbacks as the end of the session.
`spawn_video_receiver` decrypts SRTP video from the same DTLS association and hands H.264 access units to a caller-supplied decoder, whose frames reach `MediaChannels`.
`establish`, `open_data_channel` and `open_rtp_data_channel` run the DTLS handshake and the data channel alone, for callers that manage signalling themselves.

DTLS comes from the `dimpl` crate, ICE from `ironrdp-rdpeudp-tokio`, and SCTP and the data channel protocol from the `webrtc-sctp` and `webrtc-data` crates.

The calling service paths are not tested against the Microsoft service.
`PROTOCOL.md` in `ironrdp-directstream` describes what is known and what is not.
