# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.11.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.11.0...ironrdp-rdpsnd-v0.11.1)] - 2026-12-11

### <!-- 1 -->Features

- Bound dynamic channel messages and report RDPSND backpressure ([#2441](https://github.com/Devolutions/IronRDP/issues/2441)) ([e05f890d0a](https://github.com/Devolutions/IronRDP/commit/e05f890d0a6db5121eda2767cb4ca812242461e8)) 

  Cap inbound dynamic virtual channel message reassembly to 64 KiB on
  `RdpeiServer` and 256 KiB on `GraphicsPipelineServer`, `GfxDvcBridge`,
  and `RdpeaiServer`, and forward RDPEI channel teardown to
  `RdpeiHandler::close`.
  
  Bound `TouchFrame`, `TouchEventPdu`, `PenFrame`, and `PenEventPdu`
  preallocation against the remaining payload bytes so a 2-byte count
  header cannot preallocate more items than the buffer can hold.
  
  Add `RdpsndServerHandler::unconfirmed_waves_changed` and invoke it on
  wave transmission and on the first timestamp-valid `WaveConfirm` so
  audio producers can track in-flight unconfirmed waves.

- Serve audio output over AUDIO_PLAYBACK_DVC ([#2610](https://github.com/Devolutions/IronRDP/issues/2610)) ([fc998f1c62](https://github.com/Devolutions/IronRDP/commit/fc998f1c621d099c385479fdc2000681f98f989a)) 

  The server sent audio only on the RDPSND static channel. Windows servers
  try the AUDIO_PLAYBACK_DVC dynamic channel first and fall back to RDPSND
  when the client cannot create it ([MS-RDPEA] 3.1.3, product behavior
  note 11), and WSLg's FreeRDP-based server prefers the dynamic channel
  unless `WESTON_RDP_DISABLE_AUDIO_PLAYBACK_DYNAMIC_VIRTUAL_CHANNEL` is
  set. A server built on IronRDP could not honour that setting.
  
  ## Changes
  
  - **Shared stream.** `RdpsndServer::new_dynamic` returns the static
  processor and a new `RdpsndDvcServer` for AUDIO_PLAYBACK_DVC. They share
  one protocol core and one handler, since the negotiation, training and
  Wave PDUs are the same on both channels ([MS-RDPEA] 2.1). The static
  processor defers its start while the dynamic channel is on offer, and
  `start_deferred` opens the exchange on RDPSND once the client declines
  it. Each processor sends only while the negotiation runs on its own
  channel, so a call on the other one fails instead of advancing the
  stream's block number.
  - **Transport choice.** `SoundServerFactory::transport` returns
  `RdpsndTransport::Static` (the default, unchanged behavior) or
  `RdpsndTransport::Dynamic`. With `Dynamic`, `ironrdp-server`:
  - registers the DVC, and routes `ServerEvent::Rdpsnd` to whichever
  channel negotiated;
  - falls back to RDPSND when the client declines the DVC, and starts
  RDPSND right away for a client that did not join DRDYNVC;
  - withdraws the DVC before offering it to a client that asked for no
  audio.
  - **Close events.** The server drops a Close event until RDPSND has
  negotiated, as it already did for waves and volume changes. Before, a
  Close could precede the Server Audio Formats and Version PDU, or end the
  connection for a client that never joined RDPSND.
  
  AUDIO_PLAYBACK_LOSSY_DVC is not served: Windows uses it only over a UDP
  transport with AAC, and the server never moves dynamic channels onto a
  lossy tunnel. A client that never answers the DVC Create Request gets no
  audio.
  
  ## Tests
  
  - End-to-end, an `RdpServer` with a sound factory against IronRDP's
  client: audio and its Wave Confirm over AUDIO_PLAYBACK_DVC, fallback to
  RDPSND when the client declines the DVC, RDPSND for a client without
  DRDYNVC, and RDPSND by default.
  - Core: the deferred static start, the static channel staying silent
  once the DVC opens, the handler stopped once when the DVC closes, sends
  refused on the channel without the stream, and Close dropped before
  negotiation.

- Decode GSM 6.10 audio ([#2679](https://github.com/Devolutions/IronRDP/issues/2679)) ([d60396edc0](https://github.com/Devolutions/IronRDP/commit/d60396edc089256e4d0c5e9d3358e6bc92f08190)) 

  Windows servers can send redirected audio as GSM 6.10 ([MS-RDPEA]
  Appendix A lists it among the codecs Windows ships), but
  `ironrdp-rdpsnd` had no decoder for it, so a client could not accept the
  format.
  
  This change:
  
  - adds a GSM 06.10 full-rate decoder for `WAVE_FORMAT_GSM610` in the
  Microsoft "WAV49" packing: 65-byte blocks holding two 160-sample frames.
  It follows the fixed-point algorithm of ETSI EN 300 961. Frames continue
  the synthesis filter state of the previous frame, so the decoder keeps
  that state from one wave PDU to the next;
  - accepts the format only as Windows lays it out: one channel, 65-byte
  blocks and, when the extra bytes are present, 320 samples per block. GSM
  6.10 is decode-only, so `AudioEncoder` refuses it;
  - adds `codec::gsm610_format` and has the cpal playback backend offer
  GSM 6.10 at 8 kHz;
  - updates the two crate READMEs.
  
  Tests in `ironrdp-testsuite-core` decode a GSM 6.10 WAV file and compare
  the output sample for sample with libgsm's decoding of it, checked in
  next to it. They also cover the format checks, partial blocks, filter
  state carried across calls, and deterministic output on arbitrary
  blocks. The `capture_helpers` test in `ironrdp-testsuite-extra` lists
  the new format. The existing `rdpsnd_codec_decode` fuzz oracle picks the
  codec from the fuzzed format, so it already covers the decoder.

### <!-- 4 -->Bug Fixes

- Echo the server's wPackSize in the Training Confirm ([#2294](https://github.com/Devolutions/IronRDP/issues/2294)) ([f86e3c49f3](https://github.com/Devolutions/IronRDP/commit/f86e3c49f349127b7e7f3c737ca10de49cc20f8d)) 

  GNOME Remote Desktop sends IronRDP no audio, because the client's
  Training Confirm carries the wrong wPackSize.
  
  The Training Confirm must echo the Training PDU's wPackSize, the size of
  the whole PDU ([MS-RDPEA] 2.2.3.2). The client sent the length of the
  data after the fields instead, 8 bytes short. The FreeRDP server library
  hands the value to its TrainingConfirm callback, and GNOME Remote
  Desktop's rejects it.



## [[0.11.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.10.0...ironrdp-rdpsnd-v0.11.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.10.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.9.0...ironrdp-rdpsnd-v0.10.0)] - 2026-10-23

### <!-- 1 -->Features

- [**breaking**] Play pre-v8 Wave PDUs: `WavePdu` now holds the WaveInfo fields, gaining `data_prefix` and `audio_length`, and `WaveDataPdu` replaces `SndWavePdu` for the wave payload that follows ([#1648](https://github.com/Devolutions/IronRDP/issues/1648)) ([2d9a9bf114](https://github.com/Devolutions/IronRDP/commit/2d9a9bf114dcf41a1ddc7343f564bc2e8d1d06db))

- [**breaking**] Pass the negotiated `AudioFormat` to `RdpsndClientHandler::wave` instead of a format index ([#1648](https://github.com/Devolutions/IronRDP/issues/1648)) ([2d9a9bf114](https://github.com/Devolutions/IronRDP/commit/2d9a9bf114dcf41a1ddc7343f564bc2e8d1d06db))

- Add `AudioFormat::matches_for_negotiation` to compare formats the way negotiation does ([#1645](https://github.com/Devolutions/IronRDP/issues/1645)) ([50fa88b29e](https://github.com/Devolutions/IronRDP/commit/50fa88b29e5d57c5c6353229bda8aa786a9906fd))

- Add `Rdpsnd::with_quality_mode` to choose the quality mode sent to the server ([#1781](https://github.com/Devolutions/IronRDP/issues/1781)) ([14ef4fd49f](https://github.com/Devolutions/IronRDP/commit/14ef4fd49fcf950169806866ee67db0c49662cfc))

- Receive audio over the `AUDIO_PLAYBACK_DVC` and `AUDIO_PLAYBACK_LOSSY_DVC` dynamic channels with `RdpsndDvc` and `RdpsndDvcState`, and over UDP with `Rdpsnd::with_datagram_port`, `Rdpsnd::process_datagram` and the UDP wave PDUs ([#2203](https://github.com/Devolutions/IronRDP/issues/2203)) ([45b67591e9](https://github.com/Devolutions/IronRDP/commit/45b67591e92930a8c2159c3e70a0ed228a8f7483))

- Add the `codec` module, with PCM, G.711 and ADPCM decoders and encoders, and the `playout` jitter-buffer module ([#2203](https://github.com/Devolutions/IronRDP/issues/2203)) ([45b67591e9](https://github.com/Devolutions/IronRDP/commit/45b67591e92930a8c2159c3e70a0ed228a8f7483))

- Add `RdpsndClientHandler::choose_formats` and `pdu::retain_offered` so handlers pick the formats to advertise from the server's list ([#2203](https://github.com/Devolutions/IronRDP/issues/2203)) ([45b67591e9](https://github.com/Devolutions/IronRDP/commit/45b67591e92930a8c2159c3e70a0ed228a8f7483))

- Report the hold time plus `RdpsndClientHandler::playback_latency` in Wave Confirm PDUs instead of echoing the server timestamp, and add `Rdpsnd::with_clock` ([#2203](https://github.com/Devolutions/IronRDP/issues/2203)) ([45b67591e9](https://github.com/Devolutions/IronRDP/commit/45b67591e92930a8c2159c3e70a0ed228a8f7483))

- Send the capture time in the `wTimeStamp` of server waves instead of zero, and add `RdpsndServerHandler::wave_confirm` to receive the client's Wave Confirm PDUs ([#1720](https://github.com/Devolutions/IronRDP/issues/1720)) ([160752fcf3](https://github.com/Devolutions/IronRDP/commit/160752fcf3293889f1ce1bdd3d2e7afc790a9cd2))

- Add `RdpsndServer::is_ready` to tell whether negotiation finished with an accepted format ([#1990](https://github.com/Devolutions/IronRDP/issues/1990)) ([2e872b085b](https://github.com/Devolutions/IronRDP/commit/2e872b085b504cf3b9ce9994237270f71a35d13a))

- Add `RdpsndServer::stats` and `StreamStats` to count sent waves and their confirms ([#1991](https://github.com/Devolutions/IronRDP/issues/1991)) ([966a842f7e](https://github.com/Devolutions/IronRDP/commit/966a842f7e4ca6ff045a860a9fec68eb9206615b))

- Report byte offsets in RDPSND PDU decode and encode errors ([#1275](https://github.com/Devolutions/IronRDP/issues/1275)) ([8607ac5d1c](https://github.com/Devolutions/IronRDP/commit/8607ac5d1c2ea14efcac02921e54d951ab1045ec))

### <!-- 4 -->Bug Fixes

- Ignore malformed RDPSND PDUs instead of failing the client channel ([#1514](https://github.com/Devolutions/IronRDP/issues/1514)) ([c87ab68e9c](https://github.com/Devolutions/IronRDP/commit/c87ab68e9c6adbf524cb0b2783ff4bd61178fb9b))

- Resolve `wFormatNo` against the formats the client advertised, in the order it advertised them, instead of the server list ([#1648](https://github.com/Devolutions/IronRDP/issues/1648)) ([2d9a9bf114](https://github.com/Devolutions/IronRDP/commit/2d9a9bf114dcf41a1ddc7343f564bc2e8d1d06db))

### <!-- 7 -->Build

- Raise the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.9

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.10

- [**breaking**] Update `ironrdp-svc` public dependency to 0.9



## [[0.9.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.8.1...ironrdp-rdpsnd-v0.9.0)] - 2026-07-10

### <!-- 1 -->Features

- [**breaking**] Misuse-resistant format negotiation for RdpsndServerHandler ([#1359](https://github.com/Devolutions/IronRDP/issues/1359)) ([2d3bdef1a7](https://github.com/Devolutions/IronRDP/commit/2d3bdef1a7167d2acdc478a92917cbb2f018960b)) 

  Move the negotiation into the crate and split selection from lifecycle:
  
  ```rust
  fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat>;
  fn start(&mut self, format: &NegotiatedFormat);
  ```



## [[0.8.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.8.0...ironrdp-rdpsnd-v0.8.1)] - 2026-06-05

### <!-- 6 -->Documentation

- Document RdpsndServerHandler::start wFormatNo contract ([#1343](https://github.com/Devolutions/IronRDP/issues/1343)) ([7894d9f093](https://github.com/Devolutions/IronRDP/commit/7894d9f093db3c80f7358af8e0d8beb18964ce45)) 

  Adds Rustdoc documentation to `RdpsndServerHandler`, focusing on the contract for `start()`’s `Option<u16>` return value so implementers correctly compute `wFormatNo` for Wave/Wave2 PDUs.



## [[0.8.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.7.0...ironrdp-rdpsnd-v0.8.0)] - 2026-05-27

### <!-- 4 -->Bug Fixes

- Replace all from_bits_truncate with from_bits_retain ([#1144](https://github.com/Devolutions/IronRDP/issues/1144)) ([353e30ddfd](https://github.com/Devolutions/IronRDP/commit/353e30ddfdaafc897db10b8663e364ef7775a7fd)) 

  from_bits_truncate silently discards unknown bits, which breaks the
  encode/decode round-trip property. This matters for fuzzing because a
  PDU that decodes and re-encodes should produce identical bytes.
  from_bits_retain preserves all bits, including those not yet defined in
  our bitflags types, so the round-trip property holds.

- Handle AudioFormat renegotiation in Ready state ([#1164](https://github.com/Devolutions/IronRDP/issues/1164)) ([2fe6fd0424](https://github.com/Devolutions/IronRDP/commit/2fe6fd04244a7031a19af5a321bdf44308f6df2d)) 

  Sometimes Windows Server re-sends `SNDC_FORMATS` during Ready state
  (e.g., after mute/unmute in remote browser). Previously this hit the
  wildcard branch, entering Stop and permanently killing audio.
    
  Add an `AudioFormat` arm in Ready state to close the current stream and
  restart negotiation.

### <!-- 7 -->Build

- Bump the patch group across 1 directory with 2 updates ([#1222](https://github.com/Devolutions/IronRDP/issues/1222)) ([3fe6d157e0](https://github.com/Devolutions/IronRDP/commit/3fe6d157e0b55bddfdac20af290a6cfa6e550576)) 


## [[0.5.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.4.0...ironrdp-rdpsnd-v0.5.0)] - 2025-05-27

### <!-- 1 -->Features

- Add support for client custom flags ([7bd92c0ce5](https://github.com/Devolutions/IronRDP/commit/7bd92c0ce5c686fe18c062b7edfeed46a709fc23)) 

  Client can support various flags, but always set ALIVE.

### <!-- 4 -->Bug Fixes

- Correct TrainingPdu wPackSize field ([abcc42e01f](https://github.com/Devolutions/IronRDP/commit/abcc42e01fda3ce9c8e1739524e0fc73b8778d83)) 

- Reply to TrainingPdu ([5dcc526f51](https://github.com/Devolutions/IronRDP/commit/5dcc526f513e8083ff335cad3cc80d2effeb7265)) 

- Lookup the associated format from the client list ([3d7bc28b97](https://github.com/Devolutions/IronRDP/commit/3d7bc28b9764b1f37b038bb2fbb676ec464ee5ee)) 

- Send client formats that match server (#742) ([a8b9614323](https://github.com/Devolutions/IronRDP/commit/a8b96143236ad457b5241f6a2f8acfaf969472b6)) 

  Windows seems to be confused if the client replies with more formats, or unknown formats (opus).

### Refactor

- [**breaking**] Pass format_no instead of AudioFormat ([4172571e8e](https://github.com/Devolutions/IronRDP/commit/4172571e8e061a6a120643393881b5e37f1e61ab)) 

## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.3.1...ironrdp-rdpsnd-v0.4.0)] - 2025-03-12

### <!-- 7 -->Build

- Bump ironrdp-pdu

## [[0.3.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.3.0...ironrdp-rdpsnd-v0.3.1)] - 2025-03-12

### <!-- 7 -->Build

- Update dependencies (#695) ([c21fa44fd6](https://github.com/Devolutions/IronRDP/commit/c21fa44fd6f3c6a6b74788ff68e83133c1314caa)) 


## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.2.0...ironrdp-rdpsnd-v0.3.0)] - 2025-02-05

### <!-- 1 -->Features

- New required method `get_formats` for the `RdpsndClientHandler` trait (#661) ([ccf6348270](https://github.com/Devolutions/IronRDP/commit/ccf63482706ecfbbdc6038028ea2ee086d0e3640)) 


## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.1.1...ironrdp-rdpsnd-v0.2.0)] - 2025-01-28

### <!-- 1 -->Features

- Support for volume setting (#641) ([a6c36511f6](https://github.com/Devolutions/IronRDP/commit/a6c36511f6584f67b8c6e795c34d5007ec2b24a4)) 

  Add server messages and API to support setting client volume.

### <!-- 6 -->Documentation

- Use CDN URLs instead of the blob storage URLs for Devolutions logo (#631) ([dd249909a8](https://github.com/Devolutions/IronRDP/commit/dd249909a894004d4f728d30b3a4aa77a0f8193b)) 


## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpsnd-v0.1.0...ironrdp-rdpsnd-v0.1.1)] - 2024-12-14

### Other

- Symlinks to license files in packages ([#604](https://github.com/Devolutions/IronRDP/pull/604)) ([6c2de344c2](https://github.com/Devolutions/IronRDP/commit/6c2de344c2dd93ce9621834e0497ed7c3bfaf91a)) 
