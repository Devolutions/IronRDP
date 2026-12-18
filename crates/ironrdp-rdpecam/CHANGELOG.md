# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpecam-v0.2.1...ironrdp-rdpecam-v0.3.0)] - 2026-12-18

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11



## [[0.2.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpecam-v0.2.0...ironrdp-rdpecam-v0.2.1)] - 2026-12-11

### <!-- 1 -->Features

- Add the `server` module with `EnumerationServer`, `DeviceServer` and `DesiredCameraFormat`, which let an RDP server negotiate the protocol version, track the cameras a client announces and stream from them over per-device channels ([#2445](https://github.com/Devolutions/IronRDP/issues/2445)) ([b456259eaa](https://github.com/Devolutions/IronRDP/commit/b456259eaa4af861d1105bdfb635c46c88daa773))

- Add `DeviceServer::with_outstanding_sample_requests` to keep several Sample Requests in flight, so the frame rate is no longer limited to one sample per round trip ([#2660](https://github.com/Devolutions/IronRDP/issues/2660)) ([47a45de4e8](https://github.com/Devolutions/IronRDP/commit/47a45de4e8560cebd9bab9776de8b09051ee1d06))



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpecam-v0.1.0...ironrdp-rdpecam-v0.2.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10
