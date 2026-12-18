# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.3.1...ironrdp-rail-v0.4.0)] - 2026-12-18

### <!-- 1 -->Features

- Carry RAIL over the `Microsoft::Windows::RDS::RAIL` and `RAILV2` dynamic channels, with the optional public dependency `ironrdp-dvc` ([#2731](https://github.com/Devolutions/IronRDP/issues/2731)) ([8eb753d4aa](https://github.com/Devolutions/IronRDP/commit/8eb753d4aa5e9fa9a8dbcca35707e92777788373))

### <!-- 4 -->Bug Fixes

- Hold queued launches and window controls until an Actively Monitored Desktop snapshot is complete ([#2867](https://github.com/Devolutions/IronRDP/issues/2867)) ([e74d25e38a](https://github.com/Devolutions/IronRDP/commit/e74d25e38a4a7e8f98b72ef9b44878b308ba65b4))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12



## [[0.3.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.3.0...ironrdp-rail-v0.3.1)] - 2026-12-11

### <!-- 1 -->Features

- Add the `client` module with `RailClient`, the client side of the RAIL static virtual channel, and its `RailEvent`, `RailInputEvent` and `RailControlEvent` types, moved from `ironrdp-client` behind the default `std` feature ([#2640](https://github.com/Devolutions/IronRDP/issues/2640)) ([c55dd57dbf](https://github.com/Devolutions/IronRDP/commit/c55dd57dbf5168701a1917bd3dba6da1fd78c90b))

### <!-- 4 -->Bug Fixes

- Accept RAIL PDUs that msrdc and WSLg send: a Server Execute Result program name may end with one null terminator, and client status, HandshakeEx and system parameter flags keep bits the specification does not list instead of being rejected; add `ClientStatusPdu::GET_APPID_RESPONSE_EX` ([#2571](https://github.com/Devolutions/IronRDP/issues/2571)) ([a91ffa5539](https://github.com/Devolutions/IronRDP/commit/a91ffa5539e1f03edc938da58e72288c815b231c))



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.2.0...ironrdp-rail-v0.3.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.1.0...ironrdp-rail-v0.2.0)] - 2026-10-23

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-svc` public dependency to 0.9
