# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.2.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-str-v0.2.1...ironrdp-str-v0.2.2)] - 2026-12-18

### <!-- 1 -->Features

- Add the `arbitrary` feature, which implements `Arbitrary` for the typed strings by generating UTF-16 code units directly, unpaired surrogates included, within each field width, prefix capacity and MULTI_SZ termination ([#2798](https://github.com/Devolutions/IronRDP/issues/2798)) ([bda9cb15c1](https://github.com/Devolutions/IronRDP/commit/bda9cb15c1abbf80df2ea3a902c63917b43754c9))



## [[0.2.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-str-v0.2.0...ironrdp-str-v0.2.1)] - 2026-10-27

### <!-- 7 -->Build

- Declare `ironrdp-core` as a public dependency, since the string types implement its `Encode` and `DecodeOwned` traits ([#2213](https://github.com/Devolutions/IronRDP/issues/2213)) ([405e6576ba](https://github.com/Devolutions/IronRDP/commit/405e6576bac7c64b04efc8a0d00beeecdc648356))



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-str-v0.1.1...ironrdp-str-v0.2.0)] - 2026-10-23

### <!-- 1 -->Features

- Report the byte offset at which string decoding or encoding failed in the returned error ([#1275](https://github.com/Devolutions/IronRDP/issues/1275)) ([8607ac5d1c](https://github.com/Devolutions/IronRDP/commit/8607ac5d1c2ea14efcac02921e54d951ab1045ec))

### <!-- 7 -->Build

- [**breaking**] Update the `ironrdp-core` dependency to 0.3, whose `Encode` and `DecodeOwned` traits the string types implement

- Raise the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-str-v0.1.0...ironrdp-str-v0.1.1)] - 2026-05-27

### <!-- 7 -->Build

- Update dependencies.
