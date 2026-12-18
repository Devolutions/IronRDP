# ironrdp-teamsredir-native

`ironrdp-teamsredir-native` supplies the endpoint side of the Microsoft Teams media optimization channels that [`ironrdp-teamsredir`](https://docs.rs/ironrdp-teamsredir) decodes.
Each backend implements one of that crate's handler traits and comes with a dynamic channel listener, so a client registers a channel with one call and forwards the messages the backend produces later through its session transport.

- `webrtc` (feature `webrtc`): `WebRtcBackend` runs the WebRTC calls of `com.microsoft.rdc.dvc.webrtc.1` on the pure Rust [webrtc-rs](https://webrtc.rs) stack.
  It maps the session's peer connections, descriptions, ICE candidates, data channels, transceivers, senders, receivers, tracks, streams, video elements, and device enumeration onto that stack, and reports its capabilities in the `sessioninfo` event.
  Media and ICE traffic leave the endpoint directly.
  A `MediaPlatform` supplies the devices: `NativeMedia` decodes remote video with a decoder the client supplies, and with the `audio` feature it also captures the microphone and plays remote audio through `ironrdp-rdpsnd-native`, with Opus; without that feature it lists no devices.
  Remote H.264 video is decoded by a decoder the client supplies and handed to a `VideoRenderer` per video element.
  The session places each video element through MS-RDPEGT geometry tracking; the client feeds that channel's mapping updates to a `VideoGeometry`, and each element's state then carries its rectangle and visible region in session desktop pixels.
  No camera source is connected yet, so calls send no video.
  Screen sharing, HID devices, remote control, and background effects are reported as disabled.
  webrtc-rs is pinned because its 0.21 API is still moving.
  It was chosen over bindings to Google's libwebrtc because it builds with Cargo alone, runs on `tokio` with the `aws-lc-rs` cryptography the rest of the workspace uses, and keeps the network-facing media path in Rust; the libwebrtc bindings download prebuilt native libraries at build time or need a C++ toolchain, and the lighter libdatachannel bindings have no media engine.
- `slimcore`: `DecliningSlimCore` answers `com.microsoft.rdc.dvc.cpc.1` without ever downloading or running SlimCore, Microsoft's proprietary media engine: every load request is reported as failed.
- `webview` (feature `webview`, Windows only): `WebView2Host` loads the allow-listed calling page of `com.microsoft.rdc.dvc.wvr.1` in a hidden WebView2 and relays messages between the page and the session.
