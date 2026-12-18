# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-vmconnect-v0.2.0...ironrdp-vmconnect-v0.3.0)] - 2026-12-18

### <!-- 4 -->Bug Fixes

- Send the preconnection payload as the `CchString` of `ironrdp-pdu` 0.12 ([#2823](https://github.com/Devolutions/IronRDP/issues/2823)) ([2e30213448](https://github.com/Devolutions/IronRDP/commit/2e302134484f9fdadac49a9a93a03e3ad7f3bb2c))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-async` public dependency to 0.14

- [**breaking**] Update `ironrdp-connector` public dependency to 0.14

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-vmconnect-v0.1.0...ironrdp-vmconnect-v0.2.0)] - 2026-12-11

### <!-- 1 -->Features

- Report whether CredSSP authenticated with Kerberos: `connect_front` and `connect_front_with_current_user` now pass it to the connector, so the connection result tells Kerberos from NTLM sign-in ([#2618](https://github.com/Devolutions/IronRDP/issues/2618)) ([58288e1d8b](https://github.com/Devolutions/IronRDP/commit/58288e1d8be7ebfa78c5b4050c6d9cd7102df3a3))

### <!-- 2 -->Improvements

- `prepare_connector`, and so `connect_front` and `connect_front_with_current_user`, refuse a connector with Restricted Admin Mode or Remote Credential Guard enabled, because CredSSP before X.224 would delegate reusable credentials ([#2594](https://github.com/Devolutions/IronRDP/issues/2594)) ([3b38869f57](https://github.com/Devolutions/IronRDP/commit/3b38869f57eea47266fad71dd3343729b62a347a))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-async` public dependency to 0.13

- [**breaking**] Update `ironrdp-connector` public dependency to 0.13

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11
