# Changelog

All notable changes to this project will be documented in this file.

## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpewa-v0.3.0...ironrdp-rdpewa-v0.4.0)] - 2026-12-18

### <!-- 1 -->Features

- Add `CTAPCBOR_RPC_COMMAND_GET_CREDENTIALS`: the server lists a client's passkeys with `get_credentials` and decodes them as `CredentialMetadata`, and client handlers answer through `get_credentials`, which defaults to `E_NOTIMPL` ([#2838](https://github.com/Devolutions/IronRDP/issues/2838)) ([1c55a1859f](https://github.com/Devolutions/IronRDP/commit/1c55a1859ff2c643e917d7b79789198f08595c53))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpewa-v0.2.0...ironrdp-rdpewa-v0.3.0)] - 2026-12-11

### <!-- 0 -->Security

- Limit an inbound `RdpewaServer` message to 256 KiB ([#2444](https://github.com/Devolutions/IronRDP/issues/2444)) ([e6b323657e](https://github.com/Devolutions/IronRDP/commit/e6b323657ef8da22cd74ba051e51da54cd436e82))

### <!-- 1 -->Features

- Add `RdpewaServerRpc` and `RdpewaWebAuthnRequest`, which send `IUVPAA`, `WEB_AUTHN` and `CANCEL_CUR_OP` requests from the server and fail an unanswered one with `E_ABORT` when the channel closes or cannot be created, and the `CTAPCLT_UV_*` flag constants ([#2444](https://github.com/Devolutions/IronRDP/issues/2444)) ([e6b323657e](https://github.com/Devolutions/IronRDP/commit/e6b323657ef8da22cd74ba051e51da54cd436e82))

### <!-- 4 -->Bug Fixes

- [**breaking**] Encode `WebAuthnPara` with the `[MS-RDPEWA]` key names `requireResident` and `attestationPreference`, and read and write `preferResident` through the new `WebAuthnPara::prefer_resident_key` field ([#2444](https://github.com/Devolutions/IronRDP/issues/2444)) ([e6b323657e](https://github.com/Devolutions/IronRDP/commit/e6b323657ef8da22cd74ba051e51da54cd436e82))

  A `WebAuthnPara` struct literal must set `prefer_resident_key` or end with `..Default::default()`.

- Order `CborKey` canonically for CTAP2, by major type, then encoded length, then encoded bytes ([#2444](https://github.com/Devolutions/IronRDP/issues/2444)) ([e6b323657e](https://github.com/Devolutions/IronRDP/commit/e6b323657ef8da22cd74ba051e51da54cd436e82))

- Read lowercase `manufacturer` and `product` keys in `DeviceInfo`, and the cancellation id of a `CancelCurOp` request from its request bytes in `RdpewaClient` ([#2444](https://github.com/Devolutions/IronRDP/issues/2444)) ([e6b323657e](https://github.com/Devolutions/IronRDP/commit/e6b323657ef8da22cd74ba051e51da54cd436e82))



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rdpewa-v0.1.0...ironrdp-rdpewa-v0.2.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-rdpewa-v0.1.0)] - 2026-10-23

### Added

- Initial MS-RDPEWA protocol crate with CBOR PDU codec, client processor, and server skeleton.
