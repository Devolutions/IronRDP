# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeai-v0.3.0...ironrdp-rdpeai-v0.4.0)] - 2026-12-18

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-rdpsnd` public dependency to 0.12

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeai-v0.2.0...ironrdp-rdpeai-v0.3.0)] - 2026-12-11

### <!-- 0 -->Security

- `RdpeaiServer` caps inbound message reassembly at 256 KiB ([#2441](https://github.com/Devolutions/IronRDP/issues/2441)) ([e05f890d0a](https://github.com/Devolutions/IronRDP/commit/e05f890d0a6db5121eda2767cb4ca812242461e8))

### <!-- 1 -->Features

- [**breaking**] Add `RdpeaiServerMessage::OpenOnChannel` and `ChangeFormatOnChannel`, which drive a runtime-created `AUDIO_INPUT` channel by its ID ([#2443](https://github.com/Devolutions/IronRDP/issues/2443)) ([865b2aa3b3](https://github.com/Devolutions/IronRDP/commit/865b2aa3b37ec9ec48abc38b2cbed69b68b9e38d))

  Exhaustive matches on `RdpeaiServerMessage` must handle the new variants.

- Add `RdpeaiClient::with_ordered_replies`, which queues control replies in order with capture packets, and `RdpeaiCaptureHandler::set_format_ordered`, which switches formats at the packet boundary; `PduResult` is re-exported from the `client` module ([#2481](https://github.com/Devolutions/IronRDP/issues/2481)) ([8232d12c55](https://github.com/Devolutions/IronRDP/commit/8232d12c55fc2d2db5786ea22f7e746ca24c0575))

### <!-- 6 -->Documentation

- Fix the broken MS-RDPEAI specification link in the README ([#2631](https://github.com/Devolutions/IronRDP/issues/2631)) ([1a9b9d3358](https://github.com/Devolutions/IronRDP/commit/1a9b9d33582af418c6de7f5ed63deffea57dd918))



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeai-v0.1.0...ironrdp-rdpeai-v0.2.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-rdpsnd` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10
