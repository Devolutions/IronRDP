# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [Unreleased]

## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-v0.1.0...ironrdp-rdpeudp-v0.1.1)] - 2026-12-08

### <!-- 4 -->Bug Fixes

- Wrap ChannelSeqNum from 65535 to 1, never 0 ([#2582](https://github.com/Devolutions/IronRDP/issues/2582)) ([4779ac43b2](https://github.com/Devolutions/IronRDP/commit/4779ac43b227a683d9fd54888f409c16a76a903d)) 

  The MS-RDPEUDP2 ChannelSeqNum was the low 16 bits of the channel
  sequence number, so after 65535 the next data packet went out numbered
  0.
  
  Windows never sends a ChannelSeqNum of 0: it wraps from 65535 to 1, and
  its receiver (the sequencer of rdpnanoTransport) takes a packet numbered
  0 as an FEC packet and drops it. The bytes that packet carried never
  reach the stream above, whose TLS then fails to decrypt: Windows App and
  mstsc disconnect (0xC06) after about 65000 packets, a few minutes of
  video.
  
  ChannelSeqNum now cycles through 1 to 65535, and received ones are
  reconstructed on the same cycle; a data packet numbered 0 is dropped.

- Follow the peer's receive window ([#2415](https://github.com/Devolutions/IronRDP/issues/2415)) ([404c5fb781](https://github.com/Devolutions/IronRDP/commit/404c5fb78103ad6f6488f17c951c7d0029b3a9bf)) 

  The send window was sized from the local log_window_size only, so the
  sender kept up to 64 packets outstanding by default whatever the peer
  advertised in uReceiveWindowSize. MS-RDPEUDP 3.1.1.7 binds the sender
  to the window the receiver advertises, and the receiver discards what
  falls outside it: a peer advertising less could be sent datagrams it
  drops, and a peer advertising more was held to 64 packets. mstsc
  advertises 1024 once connected; held to 64, a 24 ms path topped out
  near 25 Mb/s and large graphics writes kept the caller waiting on the
  window.
  
  The window advertised in the handshake datagram that completes it
  (SYN+ACK for the client, final ACK for the server) now sizes the send
  window when the connection is established, and every later datagram on
  the MS-RDPEUDP wire updates it. A smaller window does not recall packets
  already in flight; new ones wait until it drains. A window of zero lets
  no new packet out until a later datagram advertises room.
  The send buffer keeps its local bound. MS-RDPEUDP2, which has
  no such header field, is unchanged.


