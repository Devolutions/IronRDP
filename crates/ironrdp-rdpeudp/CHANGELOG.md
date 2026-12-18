# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.1.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-v0.1.1...ironrdp-rdpeudp-v0.1.2)] - 2026-12-18

### <!-- 4 -->Bug Fixes

- A reliable MS-RDPEUDP stream no longer stalls after a lost acknowledgment: the receiver acknowledges packets until the sender confirms them, and acknowledges duplicates without delivering them again ([#2759](https://github.com/Devolutions/IronRDP/issues/2759)) ([72ff6936ed](https://github.com/Devolutions/IronRDP/commit/72ff6936edf922fd31044716979a5942de79bede))

- An RDPEUDP2 connection closes after 16 seconds without a datagram from its peer, as MS-RDPEUDP2 3.1.1.3 sets, instead of 65 seconds ([#2808](https://github.com/Devolutions/IronRDP/issues/2808)) ([de26389acd](https://github.com/Devolutions/IronRDP/commit/de26389acd5b3f77cd969f37cf6039af8f0a8903))

- Build without `std` again: `tracing` no longer enables its default features, and the `std` feature enables `tracing/std` ([#2797](https://github.com/Devolutions/IronRDP/issues/2797)) ([0b0e5ac639](https://github.com/Devolutions/IronRDP/commit/0b0e5ac639a61ac392e7efabf5c45ef2fc900480))



## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-v0.1.0...ironrdp-rdpeudp-v0.1.1)] - 2026-12-11

### <!-- 4 -->Bug Fixes

- `ChannelSeqNum` wraps from 65535 to 1, never 0, as Windows expects, and the new `seq::channel_seq_to_wire` and `seq::channel_seq_from_wire` convert it; Windows peers no longer disconnect after about 65000 packets ([#2582](https://github.com/Devolutions/IronRDP/issues/2582)) ([4779ac43b2](https://github.com/Devolutions/IronRDP/commit/4779ac43b227a683d9fd54888f409c16a76a903d))

- The send window follows the receive window the peer advertises instead of only the local `log_window_size` ([#2415](https://github.com/Devolutions/IronRDP/issues/2415)) ([404c5fb781](https://github.com/Devolutions/IronRDP/commit/404c5fb78103ad6f6488f17c951c7d0029b3a9bf))

- The server completes the handshake only on an ACK of its SYN+ACK, and ignores an ACK of any other sequence number ([#2663](https://github.com/Devolutions/IronRDP/issues/2663)) ([e84778127a](https://github.com/Devolutions/IronRDP/commit/e84778127a4b07430b4a127c1eb39a75bf4f8eb1))
