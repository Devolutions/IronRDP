# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-tokio-v0.3.0...ironrdp-rdpeudp-tokio-v0.4.0)] - 2026-12-18

### <!-- 1 -->Features

- Add `IceConnection` and the `stream_tunnel` module, which carry an MS-RDPEMT tunnel for the AVD Nano transport, and re-export `TunnelConfig` ([#2786](https://github.com/Devolutions/IronRDP/issues/2786)) ([87e3b738c4](https://github.com/Devolutions/IronRDP/commit/87e3b738c48ab6e37fbe1a773ca045cd50b66470))

### <!-- 4 -->Bug Fixes

- Build the rustls configuration with an explicit crypto provider ([#2729](https://github.com/Devolutions/IronRDP/issues/2729)) ([e316fc03b7](https://github.com/Devolutions/IronRDP/commit/e316fc03b71f513472937360e9bd21d26c3edcac))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-async` public dependency to 0.14

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-tokio-v0.2.0...ironrdp-rdpeudp-tokio-v0.3.0)] - 2026-12-11

### <!-- 4 -->Bug Fixes

- The UDP tunnel now answers the RTT and bandwidth measurement auto-detect requests the server sends in tunnel PDU sub-headers, and still forwards the sub-headers to the application. Request types it cannot decode are logged and skipped instead of failing the tunnel ([#2009](https://github.com/Devolutions/IronRDP/issues/2009)) ([9f996140c8](https://github.com/Devolutions/IronRDP/commit/9f996140c81d3704107a69030681791ee2b8b8bc))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-async` public dependency to 0.13



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpeudp-tokio-v0.1.0...ironrdp-rdpeudp-tokio-v0.2.0)] - 2026-10-27

### <!-- 1 -->Features

- Add a STUN Binding probe in the `stun` module ([#2245](https://github.com/Devolutions/IronRDP/issues/2245)) ([79343b26cb](https://github.com/Devolutions/IronRDP/commit/79343b26cb7e57984d9ddfd33f6888adb72345c2))

- Add the optional `ice` feature, with `gather_ice_candidates`, `connect_udp_with_ice`, `accept_udp_with_ice` and `MultitransportBootstrap::connect_with_ice`, including TURN relays ([#2245](https://github.com/Devolutions/IronRDP/issues/2245)) ([79343b26cb](https://github.com/Devolutions/IronRDP/commit/79343b26cb7e57984d9ddfd33f6888adb72345c2))

- Add `connect_udp_with_socket` ([#2245](https://github.com/Devolutions/IronRDP/issues/2245)) ([79343b26cb](https://github.com/Devolutions/IronRDP/commit/79343b26cb7e57984d9ddfd33f6888adb72345c2))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-async` public dependency to 0.12

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11
