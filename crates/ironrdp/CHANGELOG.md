# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.19.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.18.0...ironrdp-v0.19.0)] - 2026-12-19

### <!-- 1 -->Features

- Add the `client-rail-dvc` feature, which carries RemoteApp over dynamic channels ([#2731](https://github.com/Devolutions/IronRDP/issues/2731)) ([8eb753d4aa](https://github.com/Devolutions/IronRDP/commit/8eb753d4aa5e9fa9a8dbcca35707e92777788373))

- Add the `client-remote-assistance` feature, which answers Windows Remote Assistance invitations ([#2756](https://github.com/Devolutions/IronRDP/issues/2756)) ([a316635b78](https://github.com/Devolutions/IronRDP/commit/a316635b78bc37b92fe0e9ddfab9e6310d71b068))

- Add the `client-teams-webrtc`, `client-teams-webrtc-audio`, `client-teams-webview` and `client-teams-slimcore` features, which offer the Microsoft Teams media optimization channels ([#2785](https://github.com/Devolutions/IronRDP/issues/2785)) ([59c25aeb59](https://github.com/Devolutions/IronRDP/commit/59c25aeb594761a33041601f6b54f283379233c3))

### <!-- 6 -->Documentation

- The `screenshot` example can connect with Standard RDP Security, with RC4 only when asked ([#2105](https://github.com/Devolutions/IronRDP/issues/2105)) ([0b6e29b62a](https://github.com/Devolutions/IronRDP/commit/0b6e29b62ab7f2fdd06ca5bfcc0eb067a1a4b307))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-client` public dependency to 0.3

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12

- [**breaking**] Update `ironrdp-cliprdr` public dependency to 0.10

- [**breaking**] Update `ironrdp-connector` public dependency to 0.14

- [**breaking**] Update `ironrdp-acceptor` public dependency to 0.14

- [**breaking**] Update `ironrdp-session` public dependency to 0.15

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.12

- [**breaking**] Update `ironrdp-input` public dependency to 0.10

- [**breaking**] Update `ironrdp-server` public dependency to 0.15

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-rdpdr` public dependency to 0.10

- [**breaking**] Update `ironrdp-rdpsnd` public dependency to 0.12

- [**breaking**] Update `ironrdp-displaycontrol` public dependency to 0.12

- [**breaking**] Update `ironrdp-rdpei` public dependency to 0.4

- [**breaking**] Update `ironrdp-echo` public dependency to 0.7

- [**breaking**] Update `ironrdp-vmconnect` public dependency to 0.3

- Update `ironrdp-mstsgu` public dependency to 0.1.2



## [[0.18.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.17.0...ironrdp-v0.18.0)] - 2026-12-11

### <!-- 1 -->Features

- Add the `vmconnect` feature, which re-exports `ironrdp-vmconnect` as `ironrdp::vmconnect`, and `client-vmconnect`, which enables Hyper-V VMConnect connections in `ironrdp-client` ([#1503](https://github.com/Devolutions/IronRDP/issues/1503)) ([a7cc067d50](https://github.com/Devolutions/IronRDP/commit/a7cc067d5069cbbcb13bae3e0561c0611da3bcf6))

- Add the `rdpei` feature, which re-exports `ironrdp-rdpei` (MS-RDPEI multi-touch input) as `ironrdp::rdpei` ([#1647](https://github.com/Devolutions/IronRDP/issues/1647)) ([a912e19bd2](https://github.com/Devolutions/IronRDP/commit/a912e19bd2bb31f403fd7c35c8efd729a5ab5f6f))

- Add the `remote-guard` feature, which enables Remote Credential Guard in `ironrdp-connector` and, with `client`, in `ironrdp-client`; it also turns on `connector` and `dvc` ([#2256](https://github.com/Devolutions/IronRDP/issues/2256)) ([376eb8f566](https://github.com/Devolutions/IronRDP/commit/376eb8f56634e5c92d7137886e62ddeb6bbb280f))

- Add the `client-location` feature for location redirection (MS-RDPEL) in `ironrdp-client` ([#1778](https://github.com/Devolutions/IronRDP/issues/1778)) ([1cee7a8613](https://github.com/Devolutions/IronRDP/commit/1cee7a86135a0556c01965d0406233bd7df367a9))

- Add the `client-camera` feature for camera redirection (MS-RDPECAM) in `ironrdp-client`, with capture through Media Foundation on Windows ([#2184](https://github.com/Devolutions/IronRDP/issues/2184)) ([0f735b174a](https://github.com/Devolutions/IronRDP/commit/0f735b174a9f48e71c6857d80f30d6c3ca60555b))

- Add the `client-video` feature for video optimized remoting (MS-RDPEVOR) with geometry tracking (MS-RDPEGT), and `client-openh264` to decode H.264 with the bundled OpenH264 instead of Media Foundation ([#2185](https://github.com/Devolutions/IronRDP/issues/2185)) ([ed65759d4a](https://github.com/Devolutions/IronRDP/commit/ed65759d4ac670f661fbacfb5e15d14ea98d9b38))

- Add the `client-usb` feature for USB device redirection (MS-RDPEUSB) in `ironrdp-client` ([#2181](https://github.com/Devolutions/IronRDP/issues/2181)) ([35247071a3](https://github.com/Devolutions/IronRDP/commit/35247071a32a718094fc4df1de60e220e3730f4b))

- Add the `client-entra-auth` feature for Entra ID (RDS AAD) authentication in `ironrdp-client` ([#2248](https://github.com/Devolutions/IronRDP/issues/2248)) ([c790e6d4f2](https://github.com/Devolutions/IronRDP/commit/c790e6d4f2f8bf15ae66b2c29bffeca14ec19ff1))

- Add the `client-cloud` feature for Windows 365 Cloud PC and Azure Virtual Desktop feed discovery and signed .rdp file validation in `ironrdp-client` ([#2246](https://github.com/Devolutions/IronRDP/issues/2246)) ([fb86cf204e](https://github.com/Devolutions/IronRDP/commit/fb86cf204e75e339762dbd0efd4fc384784976ac))

- Add the `client-w365` feature for the Windows 365 desktop switch, battery status, power request and screen capture channels in `ironrdp-client` ([#2292](https://github.com/Devolutions/IronRDP/issues/2292)) ([24ecb8ee30](https://github.com/Devolutions/IronRDP/commit/24ecb8ee30933cd1b7292c4068ec5f2cb2b6c5c6))

- Add the `client-multipoint` feature for the Windows MultiPoint audio level and drive letter persistence channels (MS-RDPADRV) in `ironrdp-client` ([#2322](https://github.com/Devolutions/IronRDP/issues/2322)) ([8301ee04d3](https://github.com/Devolutions/IronRDP/commit/8301ee04d32f580f9d7582267a063de1812e1afb))

- Add the `qoiz-zrip` feature, which uses the pure-Rust `zrip` zstd implementation for QOIZ so that no C toolchain is needed (for example on WASM), and `qoiz-zstd`, which uses `zstd-safe`; `qoiz` now enables `qoiz-zstd`, so its behavior is unchanged ([#2477](https://github.com/Devolutions/IronRDP/issues/2477)) ([1e52787582](https://github.com/Devolutions/IronRDP/commit/1e52787582c0c812e66e49997ee2962d39f456db))

- Add `--autologon`, `--tls-enabled`, `--credssp-enabled`, `--no-graphics-timeout-seconds` and `--after-first-graphics-seconds` to the `screenshot` example, which now also validates the server certificate against the platform store instead of accepting any certificate ([#2311](https://github.com/Devolutions/IronRDP/issues/2311)) ([af6df0c82e](https://github.com/Devolutions/IronRDP/commit/af6df0c82ea296d83f7927a7fb2877dbcce9aad0))

### <!-- 2 -->Improvements

- [**breaking**] `ironrdp::server` no longer re-exports `tokio` and `tokio_rustls`; depend on them directly ([#1796](https://github.com/Devolutions/IronRDP/issues/1796)) ([cac7bd6f37](https://github.com/Devolutions/IronRDP/commit/cac7bd6f37120711570b0156dd87c8ce6145fad6))

### <!-- 7 -->Build

- [**breaking**] Update the `sspi` crate that `ironrdp::connector::sspi` re-exports to 0.24 (from 0.21), and `picky` to 7.0.0-rc.31 ([#2080](https://github.com/Devolutions/IronRDP/issues/2080)) ([62246b364a](https://github.com/Devolutions/IronRDP/commit/62246b364a0282bab85087f658a81fe4207b6b31)) ([#2699](https://github.com/Devolutions/IronRDP/issues/2699)) ([64e7e5af29](https://github.com/Devolutions/IronRDP/commit/64e7e5af293e117e352512a9243f2941d90226b9))

- [**breaking**] Update `ironrdp-acceptor` public dependency to 0.13

- [**breaking**] Update `ironrdp-cliprdr` public dependency to 0.9

- [**breaking**] Update `ironrdp-client` public dependency to 0.2

- [**breaking**] Update `ironrdp-connector` public dependency to 0.13

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-displaycontrol` public dependency to 0.11

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-echo` public dependency to 0.6

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.11

- [**breaking**] Update `ironrdp-input` public dependency to 0.9

- [**breaking**] Update `ironrdp-mstsgu` public dependency to 0.1

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-rdpdr` public dependency to 0.9

- [**breaking**] Update `ironrdp-rdpsnd` public dependency to 0.11

- [**breaking**] Update `ironrdp-server` public dependency to 0.14

- [**breaking**] Update `ironrdp-session` public dependency to 0.14

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.17.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.16.0...ironrdp-v0.17.0)] - 2026-07-10

### <!-- 0 -->Security

- [**breaking**] Send NetworkAutoDetect over the MCS message channel ([#1348](https://github.com/Devolutions/IronRDP/issues/1348)) ([8a1fd0118e](https://github.com/Devolutions/IronRDP/commit/8a1fd0118e0bac214c9050b6ca6b36a040046dd3)) 

  Corrects Network Auto-Detect framing and routing to match MS-RDPBCGR by
  moving it off the I/O channel slow-path Share Data PDUs and onto the MCS
  message channel with the required Basic Security Header
  (SEC_AUTODETECT_REQ / SEC_AUTODETECT_RSP). This aligns IronRDP with
  mstsc/xfreerdp behavior and enables both connect-time and continuous
  auto-detection to actually function.

### <!-- 1 -->Features

- Gate native backends behind Cargo features ([#1338](https://github.com/Devolutions/IronRDP/issues/1338)) ([f7e6106e0f](https://github.com/Devolutions/IronRDP/commit/f7e6106e0f293c1e0f8129be82aa2d86737ba92a)) 

  - Added:    client, client-all, client-sound, client-clipboard,
              client-rdpdr, client-smartcard, client-gateway,
              client-dvc-pipe-proxy, client-dvc-com-plugin, and
              top-level rustls / native-tls (forwarded to ironrdp-client)
  - Modified: qoi, qoiz now also gate ironrdp-client's codec

- [**breaking**] Misuse-resistant format negotiation for RdpsndServerHandler ([#1359](https://github.com/Devolutions/IronRDP/issues/1359)) ([2d3bdef1a7](https://github.com/Devolutions/IronRDP/commit/2d3bdef1a7167d2acdc478a92917cbb2f018960b)) 

  Move the negotiation into the crate and split selection from lifecycle:
  
  ```rust
  fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat>;
  fn start(&mut self, format: &NegotiatedFormat);
  ```

### <!-- 4 -->Bug Fixes

- [**breaking**] Remove ironrdp-connector dependency ([#1435](https://github.com/Devolutions/IronRDP/issues/1435)) ([c6a0286dcb](https://github.com/Devolutions/IronRDP/commit/c6a0286dcb49d9ac54c65c4f9325b41e05d541b8)) 

  Removes the last ironrdp-connector coupling from ironrdp-session by
  turning Deactivate-All handling into a bare signal and shifting ownership
  of the Deactivation-Reactivation activation sequence back to each consumer.
  It introduces a ConnectionActivationFactory (fresh sequence per reactivation)
  and an ActiveStageBuilder so session construction no longer depends on
  ConnectionResult.



## [[0.16.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.15.0...ironrdp-v0.16.0)] - 2026-06-05

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-displaycontrol`, `ironrdp-dvc`, `ironrdp-echo`, `ironrdp-server`, and `ironrdp-session` public dependencies



## [[0.15.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.14.0...ironrdp-v0.15.0)] - 2026-05-27

### Build

- Update dependencies

## [[0.14.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.13.0...ironrdp-v0.14.0)] - 2025-12-18

### <!-- 7 -->Build

- Bump picky and sspi ([#1028](https://github.com/Devolutions/IronRDP/issues/1028)) ([5bd319126d](https://github.com/Devolutions/IronRDP/commit/5bd319126d32fbd8e505508e27ab2b1a18a83d04)) 

  This fixes build issues with some dependencies.

## [[0.13.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.12.0...ironrdp-v0.13.0)] - 2025-09-24

### Build

- Update dependencies

## [[0.12.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.11.0...ironrdp-v0.12.0)] - 2025-08-29

### Build

- Update dependencies

## [[0.11.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.10.0...ironrdp-v0.11.0)] - 2025-07-08

### Build

- Update dependencies

## [[0.9.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.9.0...ironrdp-v0.9.1)] - 2025-03-13

### <!-- 6 -->Documentation

- Fix documentation build (#700) ([0705840aa5](https://github.com/Devolutions/IronRDP/commit/0705840aa51bc920e76f0cf1fce06b29733c6e2d)) 

## [[0.9.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.8.0...ironrdp-v0.9.0)] - 2025-03-12

### <!-- 7 -->Build

- Bump ironrdp-pdu

## [[0.8.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.7.4...ironrdp-v0.8.0)] - 2025-03-12

### <!-- 7 -->Build

- Update dependencies (#695) ([c21fa44fd6](https://github.com/Devolutions/IronRDP/commit/c21fa44fd6f3c6a6b74788ff68e83133c1314caa)) 

## [[0.7.4](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.7.3...ironrdp-v0.7.4)] - 2025-01-28

### Build

- Update dependencies

### <!-- 6 -->Documentation

- Use CDN URLs instead of the blob storage URLs for Devolutions logo (#631) ([dd249909a8](https://github.com/Devolutions/IronRDP/commit/dd249909a894004d4f728d30b3a4aa77a0f8193b)) 

- Extend server example to demonstrate Opus audio codec support (#643) ([fa353765af](https://github.com/Devolutions/IronRDP/commit/fa353765af016734c07e31fff44d19dabfdd4199)) 


## [[0.7.3](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.7.2...ironrdp-v0.7.3)] - 2024-12-16

### <!-- 6 -->Documentation

- Inline documentation for re-exported items (#619) ([cff5c1a59c](https://github.com/Devolutions/IronRDP/commit/cff5c1a59cdc2da73cabcb675fcf2d85dc81fd68)) 


## [[0.7.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.7.1...ironrdp-v0.7.2)] - 2024-12-15

### <!-- 6 -->Documentation

- Fix server example ([#616](https://github.com/Devolutions/IronRDP/pull/616)) ([02c6fd5dfe](https://github.com/Devolutions/IronRDP/commit/02c6fd5dfe142b7cc6f15cb17292504657818498)) 

  The rt-multi-thread feature of tokio is not enabled when compiling the
  example alone (without feature unification from other crates of the
  workspace).


## [[0.7.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-v0.7.0...ironrdp-v0.7.1)] - 2024-12-14

### Other

- Symlinks to license files in packages ([#604](https://github.com/Devolutions/IronRDP/pull/604)) ([6c2de344c2](https://github.com/Devolutions/IronRDP/commit/6c2de344c2dd93ce9621834e0497ed7c3bfaf91a)) 
