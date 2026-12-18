# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.5.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cfg-v0.4.0...ironrdp-cfg-v0.5.0)] - 2026-12-18

### <!-- 1 -->Features

- [**breaking**] `PropertySetExt` gains `redirect_web_sign_in`, `set_redirect_web_sign_in` and `clear_redirect_web_sign_in` for the `redirectwebsignin` property ([#2792](https://github.com/Devolutions/IronRDP/issues/2792)) ([af34c45c0f](https://github.com/Devolutions/IronRDP/commit/af34c45c0ffe05185dc8f88de30cec4ced356f0d))



## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cfg-v0.3.0...ironrdp-cfg-v0.4.0)] - 2026-12-11

### <!-- 0 -->Security

- `is_secret_key` reports the AVD orchestration tokens `ironrdp_avd_gateway_token` and `ironrdp_avd_sso_logon_token` as secrets ([#2247](https://github.com/Devolutions/IronRDP/issues/2247)) ([c58f568711](https://github.com/Devolutions/IronRDP/commit/c58f568711ea30c719812a42607ac978c7513a45))

### <!-- 1 -->Features

- [**breaking**] Add the required `PropertySetExt` accessors for `ironrdp_remote_guard` (`remote_guard_mode`), typed as the new `RemoteGuardMode` with `InvalidRemoteGuardMode` for invalid values ([#2256](https://github.com/Devolutions/IronRDP/issues/2256)) ([376eb8f566](https://github.com/Devolutions/IronRDP/commit/376eb8f56634e5c92d7137886e62ddeb6bbb280f))

  Implementations of `PropertySetExt` outside this crate must add the new methods.

- [**breaking**] Add the required `PropertySetExt` accessors for `hvsocketenabled` and `hvsocketserviceid` (`hvsocket_enabled`, `hvsocket_service_id`), which select a Hyper-V socket transport ([#2584](https://github.com/Devolutions/IronRDP/issues/2584)) ([27b2082e3d](https://github.com/Devolutions/IronRDP/commit/27b2082e3ddfa118bc6fe16042f8ca0835763ea3))

  Implementations of `PropertySetExt` outside this crate must add the new methods.

- [**breaking**] Add the required `PropertySetExt` accessors for `wslgsharedmemorypath` (`wslg_shared_memory_path`) ([#2586](https://github.com/Devolutions/IronRDP/issues/2586)) ([49d466eee3](https://github.com/Devolutions/IronRDP/commit/49d466eee357628762abfb5b2863eca1d5f0e3f3))

  Implementations of `PropertySetExt` outside this crate must add the new methods.

- [**breaking**] Add the required `PropertySetExt` accessors for `ironrdp_restricted_admin` (`restricted_admin`), which requires Restricted Admin Mode ([#2594](https://github.com/Devolutions/IronRDP/issues/2594)) ([3b38869f57](https://github.com/Devolutions/IronRDP/commit/3b38869f57eea47266fad71dd3343729b62a347a))

  Implementations of `PropertySetExt` outside this crate must add the new methods.

- [**breaking**] Add the required `PropertySetExt` accessors for `ironrdp_optionaladdin` (`optional_addins`), the comma-separated names of client add-ins to load ([#2585](https://github.com/Devolutions/IronRDP/issues/2585)) ([441669d2c1](https://github.com/Devolutions/IronRDP/commit/441669d2c1472816436be9c6c489e0d151353eec))

  Implementations of `PropertySetExt` outside this crate must add the new methods.

- [**breaking**] Add the required `PropertySetExt` accessors for `ironrdp_localime` (`local_ime`), which lets RemoteApp windows use the local input method ([#2599](https://github.com/Devolutions/IronRDP/issues/2599)) ([3b4c78679d](https://github.com/Devolutions/IronRDP/commit/3b4c78679dbff556f0574a15492ea10448c7a1d0))

  Implementations of `PropertySetExt` outside this crate must add the new methods.



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cfg-v0.2.0...ironrdp-cfg-v0.3.0)] - 2026-10-27

### <!-- 1 -->Features

- Add `PropertySetExt::usb_devices_to_redirect`, `set_usb_devices_to_redirect` and `clear_usb_devices_to_redirect` for the `usbdevicestoredirect` property ([#2181](https://github.com/Devolutions/IronRDP/issues/2181)) ([35247071a3](https://github.com/Devolutions/IronRDP/commit/35247071a32a718094fc4df1de60e220e3730f4b))



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cfg-v0.1.0...ironrdp-cfg-v0.2.0)] - 2026-10-23

### <!-- 1 -->Features

- [**breaking**] Add the required `PropertySetExt` accessors for `ironrdp_named_pipe` and `ironrdp_sandbox_id` (`named_pipe`, `sandbox_id`) ([#1580](https://github.com/Devolutions/IronRDP/issues/1580)) ([39b020343d](https://github.com/Devolutions/IronRDP/commit/39b020343d962962bfbefc89939be64d5c716196))

- [**breaking**] Add the required `PropertySetExt` accessors for `remoteapplicationmode` (`remote_application_mode`) ([#1637](https://github.com/Devolutions/IronRDP/issues/1637)) ([ab48c6cb8c](https://github.com/Devolutions/IronRDP/commit/ab48c6cb8c017504f8a92799aeb91b821c50a13a))

- [**breaking**] Add the required `PropertySetExt` accessors for `audiocapturemode` (`audio_capture_mode`), typed as the new `AudioCaptureMode` with `UnknownAudioCaptureMode` for unrecognized values ([#1642](https://github.com/Devolutions/IronRDP/issues/1642)) ([205fe038cc](https://github.com/Devolutions/IronRDP/commit/205fe038cc693598adf803fe181526b789b2ec3d))

- [**breaking**] Add the required `PropertySetExt` accessors for `redirectwebauthn` (`redirect_webauthn`) ([#1644](https://github.com/Devolutions/IronRDP/issues/1644)) ([66da78bc4e](https://github.com/Devolutions/IronRDP/commit/66da78bc4e6b37a7780dbf9f333234be63d96afb))

- [**breaking**] Add the required `PropertySetExt` accessors for `ironrdp_vmconnect`, `ironrdp_vmconnect_basic` and `ironrdp_vmconnect_current_user` (`vmconnect_id`, `vmconnect_basic`, `vmconnect_current_user`) ([#1768](https://github.com/Devolutions/IronRDP/issues/1768)) ([cf9bdef764](https://github.com/Devolutions/IronRDP/commit/cf9bdef764da6b9aff33b436662441e1503dc93a))

- [**breaking**] Add the required `PropertySetExt` accessors for `redirectprinters` (`redirect_printers`) ([#2156](https://github.com/Devolutions/IronRDP/issues/2156)) ([408b86ea91](https://github.com/Devolutions/IronRDP/commit/408b86ea91dc6b953778278ee2ffbd99756688f5))

- [**breaking**] Add the required `PropertySetExt` accessors for `redirectcomports` (`redirect_com_ports`) ([#2187](https://github.com/Devolutions/IronRDP/issues/2187)) ([850839f475](https://github.com/Devolutions/IronRDP/commit/850839f4756f4efb486a47abb89a93b3b4694a40))

- [**breaking**] Add the required `PropertySetExt` accessors for `drivestoredirect` and `redirectdrives` (`drives_to_redirect`, `redirect_drives`), plus `drive_redirection` and `set_drive_redirection`, which resolve both keys into the new `DriveRedirection` (mstsc `drivestoredirect` syntax: `*`, `DynamicDrives`, drive letters) ([#2178](https://github.com/Devolutions/IronRDP/issues/2178)) ([1de38a2ee5](https://github.com/Devolutions/IronRDP/commit/1de38a2ee55346a577ec28f3706c81dd3f7e8316))

### <!-- 7 -->Build

- Raise the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))



## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-cfg-v0.1.0)] - 2026-07-10

Initial release.
