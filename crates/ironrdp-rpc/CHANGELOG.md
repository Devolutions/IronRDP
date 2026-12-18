# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rpc-v0.3.0...ironrdp-rpc-v0.4.0)] - 2026-12-18

### <!-- 1 -->Features

- Add `RailWindows` and `RailWindowControl` requests, which list and control the RemoteApp windows a server announced ([#2864](https://github.com/Devolutions/IronRDP/issues/2864)) ([7167db69c8](https://github.com/Devolutions/IronRDP/commit/7167db69c864825075e1d7739aa83c916b08623d))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-rdpei` public dependency to 0.4

- [**breaking**] Update `ironrdp-input` public dependency to 0.10



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rpc-v0.2.0...ironrdp-rpc-v0.3.0)] - 2026-12-11

### <!-- 0 -->Security

- `connect` fails unless the IPC endpoint belongs to the current user, so no request reaches an endpoint another local user created first; on Windows, the listener makes the current user the pipe's owner ([#2483](https://github.com/Devolutions/IronRDP/issues/2483)) ([63d442e8dd](https://github.com/Devolutions/IronRDP/commit/63d442e8dd2baa3ae2ee048f19ba116d40fd813a))

### <!-- 1 -->Features

- [**breaking**] Add `Request::Logoff`, which logs the user off the remote session ([#2308](https://github.com/Devolutions/IronRDP/issues/2308)) ([d5e70f02b6](https://github.com/Devolutions/IronRDP/commit/d5e70f02b670dbe79ad7ef47203bfa82d32c16f4))

  Exhaustive matches on `Request` must handle the new variant.

- [**breaking**] Add `Request::WaitFrame`, which waits for a frame newer than `after_frame`, and `StatusInfo::frame_number`, the number of the most recent frame ([#2418](https://github.com/Devolutions/IronRDP/issues/2418)) ([aa969ce6a7](https://github.com/Devolutions/IronRDP/commit/aa969ce6a7970cf5ec51d81228de6d5527255c3e))

  Exhaustive matches on `Request` must handle the new variant, and `StatusInfo` literals must set `frame_number`.

- [**breaking**] Add `Request::SessionInfo`, answered with `Payload::SessionInfo`: the new `SessionInfo` holds the server-reported session ID, logon status or error, network characteristics and monitor layout ([#2437](https://github.com/Devolutions/IronRDP/issues/2437)) ([555f872f0f](https://github.com/Devolutions/IronRDP/commit/555f872f0ff4413c64f4b03bf7c3f4d333e20461)) ([#2447](https://github.com/Devolutions/IronRDP/issues/2447)) ([c759493afa](https://github.com/Devolutions/IronRDP/commit/c759493afaee87659baa5b8d9010c2545d4845b3)) ([#2460](https://github.com/Devolutions/IronRDP/issues/2460)) ([6457c5fd28](https://github.com/Devolutions/IronRDP/commit/6457c5fd28259182a151aeffb892fdc3b24b3f24))

  Exhaustive matches on `Request` and `Payload` must handle the new variants.

- [**breaking**] Add `StatusInfo::session_id`, which numbers each session the daemon starts; replies from older daemons still decode, with `None` ([#2587](https://github.com/Devolutions/IronRDP/issues/2587)) ([55dd4ec0a5](https://github.com/Devolutions/IronRDP/commit/55dd4ec0a59522699910a0c3d04eb406af2aabd0))

  `StatusInfo` literals must set `session_id`.



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rpc-v0.1.0...ironrdp-rpc-v0.2.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-input` public dependency to 0.9

- [**breaking**] Update `ironrdp-rdpei` public dependency to 0.3
