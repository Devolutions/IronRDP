# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [Unreleased]

## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-v0.1.0...ironrdp-rdpeudp-v0.1.1)] - 2026-12-04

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


