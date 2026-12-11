# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-v0.1.0...ironrdp-rdpeudp-v0.1.1)] - 2026-12-11

### <!-- 4 -->Bug Fixes

- `ChannelSeqNum` wraps from 65535 to 1, never 0, as Windows expects, and the new `seq::channel_seq_to_wire` and `seq::channel_seq_from_wire` convert it; Windows peers no longer disconnect after about 65000 packets ([#2582](https://github.com/Devolutions/IronRDP/issues/2582)) ([4779ac43b2](https://github.com/Devolutions/IronRDP/commit/4779ac43b227a683d9fd54888f409c16a76a903d))

- The send window follows the receive window the peer advertises instead of only the local `log_window_size` ([#2415](https://github.com/Devolutions/IronRDP/issues/2415)) ([404c5fb781](https://github.com/Devolutions/IronRDP/commit/404c5fb78103ad6f6488f17c951c7d0029b3a9bf))

- The server completes the handshake only on an ACK of its SYN+ACK, and ignores an ACK of any other sequence number ([#2663](https://github.com/Devolutions/IronRDP/issues/2663)) ([e84778127a](https://github.com/Devolutions/IronRDP/commit/e84778127a4b07430b4a127c1eb39a75bf4f8eb1))
