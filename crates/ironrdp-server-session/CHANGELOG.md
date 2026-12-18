# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-server-session-v0.1.0...ironrdp-server-session-v0.2.0)] - 2026-12-18

### <!-- 1 -->Features

- Send audio over the UDP tunnel with EGFX: add `encode_egfx_messages_with_udp_channels` and `encode_dvc_messages` ([#2869](https://github.com/Devolutions/IronRDP/issues/2869)) ([90682dca16](https://github.com/Devolutions/IronRDP/commit/90682dca169c97ebdf6f3ed7edc7c778dde74c8f))

- Pace the redraws a client asks for with Refresh Rect PDUs, at most once per `redraw_interval`, set with `with_redraw_interval` ([#2788](https://github.com/Devolutions/IronRDP/issues/2788)) ([d3e863d746](https://github.com/Devolutions/IronRDP/commit/d3e863d7461be26813a8f5c6943e44bcb1ec1ed1))

### <!-- 4 -->Bug Fixes

- Bound the messages reassembled on ainput, displaycontrol and rdpsnd ([#2720](https://github.com/Devolutions/IronRDP/issues/2720)) ([29c3b593da](https://github.com/Devolutions/IronRDP/commit/29c3b593da9eaafa82cf99f45ce54f77177ee7a8))

- Log QoE events and unhandled client GFX PDUs at debug instead of warn ([#2721](https://github.com/Devolutions/IronRDP/issues/2721)) ([92fc4d4688](https://github.com/Devolutions/IronRDP/commit/92fc4d4688ca02b275d7b15fb3f478957f19d019))

- Build server redirection PDUs from the UTF-16 strings of `ironrdp-pdu` 0.12 ([#2821](https://github.com/Devolutions/IronRDP/issues/2821)) ([50d8b04758](https://github.com/Devolutions/IronRDP/commit/50d8b047583ae66841e104e42e1395b1ab0c40d6))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-ainput` public dependency to 0.11

- [**breaking**] Update `ironrdp-displaycontrol` public dependency to 0.12

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12



## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-server-session-v0.1.0)] - 2026-12-11

### <!-- 1 -->Features

- Initial release
