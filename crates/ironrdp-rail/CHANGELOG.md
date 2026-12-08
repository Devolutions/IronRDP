# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [Unreleased]

## [[0.3.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.3.0...ironrdp-rail-v0.3.1)] - 2026-12-08

### <!-- 4 -->Bug Fixes

- Accept RAIL PDUs from msrdc and WSLg ([#2571](https://github.com/Devolutions/IronRDP/issues/2571)) ([a91ffa5539](https://github.com/Devolutions/IronRDP/commit/a91ffa5539e1f03edc938da58e72288c815b231c)) 

  The decoder rejected RemoteApp PDUs that real peers send, which ended
  the session.
  
  The WSLg compositor echoes the requested program in the Server Execute
  Result with its null terminator. Drop one trailing terminator from
  ExeOrFile and keep rejecting an embedded null or a program name that is
  empty without it.
  
  msrdc 1.2.7214 sends a Client Information PDU with flags 0x3F5, which
  includes GET_APPID_RESPONSE_EX (0x100), a flag the MS-RDPERP 2.2.2.2.2
  table omits. It also sends Toggle Keys and High Contrast system
  parameters carrying Windows TKF_/HCF_ bits that the specification does
  not list. Following STYLE.md, the advertisement masks (client status,
  handshake ex) and the Windows SPI state flags (high contrast, filter
  keys, toggle keys, sticky keys, accent color fields) now keep unknown
  bits on decode and encode, so re-encoding reproduces the wire bytes.
  Execute, language bar and IME fields stay strict.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.2.0...ironrdp-rail-v0.3.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.1.0...ironrdp-rail-v0.2.0)] - 2026-10-23

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-svc` public dependency to 0.9
