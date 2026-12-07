# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [Unreleased]

## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeai-v0.2.0...ironrdp-rdpeai-v0.3.0)] - 2026-12-07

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

- Add validity-guarded clipboard and audio server events ([#2443](https://github.com/Devolutions/IronRDP/issues/2443)) ([865b2aa3b3](https://github.com/Devolutions/IronRDP/commit/865b2aa3b37ec9ec48abc38b2cbed69b68b9e38d)) 

  Allow clipboard, audio output, and audio input producers to attach a
  nonblocking validity predicate to queued server events so events that go
  stale behind earlier transport writes do not mutate channel state,
  consume `WAVE_KEEP` slots, or write to the connection.
  
  Add channel-targeted `RdpeaiServerMessage::OpenOnChannel` and
  `ChangeFormatOnChannel` variants so runtime-created `AUDIO_INPUT`
  dynamic channels can be driven by channel ID.

- Add native microphone capture ([#2481](https://github.com/Devolutions/IronRDP/issues/2481)) ([8232d12c55](https://github.com/Devolutions/IronRDP/commit/8232d12c55fc2d2db5786ea22f7e746ca24c0575)) 

  Capture microphone audio through the RDPEAI dynamic channel and queue
  outgoing packets with ordered control replies.
  
  Expose polling and shutdown through the native audio session, and stop
  capture if the bounded uplink overflows.

### <!-- 6 -->Documentation

- Fix broken MS-RDPEAI spec link in rdpeai README ([#2631](https://github.com/Devolutions/IronRDP/issues/2631)) ([1a9b9d3358](https://github.com/Devolutions/IronRDP/commit/1a9b9d33582af418c6de7f5ed63deffea57dd918)) 

  Reference `[1]` points at a page ID that Microsoft Learn no longer
  serves (404). The spec's root URL resolves to its current landing page.
  
  -
  `https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5`
  →
  `https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/`
  
  Docs-only change; each new link was checked and loads (HTTP 200).



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeai-v0.1.0...ironrdp-rdpeai-v0.2.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-rdpsnd` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10
