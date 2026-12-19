# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-daemon-v0.1.0...ironrdp-daemon-v0.2.0)] - 2026-12-19

### <!-- 1 -->Features

- Add `teams_config` and `TEAMS_PROPERTY`, which offer the Microsoft Teams media optimization channels, and `TeamsFrames`, which draws the call video into the frames the daemon serves ([#2785](https://github.com/Devolutions/IronRDP/issues/2785)) ([59c25aeb59](https://github.com/Devolutions/IronRDP/commit/59c25aeb594761a33041601f6b54f283379233c3))

- Add `DaemonOptions::with_rdpdr_download_dir`, which announces a download-only drive ([#2843](https://github.com/Devolutions/IronRDP/issues/2843)) ([cbc74d3a1f](https://github.com/Devolutions/IronRDP/commit/cbc74d3a1fedef8c2497a7342d2a1b9a05df9f9b))

- List the RemoteApp windows the server announced, and activate, close, move or resize them ([#2864](https://github.com/Devolutions/IronRDP/issues/2864)) ([7167db69c8](https://github.com/Devolutions/IronRDP/commit/7167db69c864825075e1d7739aa83c916b08623d))

### <!-- 4 -->Bug Fixes

- A session that starts after the viewer window was resized takes the window size, and `current_frame_with_origin` tells which session a frame comes from ([#2858](https://github.com/Devolutions/IronRDP/issues/2858)) ([edfa7f3546](https://github.com/Devolutions/IronRDP/commit/edfa7f35466dec5084b4154d525cca2da42f6eac))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-client` public dependency to 0.3

- [**breaking**] Update `ironrdp-rpc` public dependency to 0.4



## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-daemon-v0.1.0)] - 2026-12-14

### <!-- 1 -->Features

- Initial release
