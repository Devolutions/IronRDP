# ironrdp-teamsredir

`ironrdp-teamsredir` implements the client side of the three dynamic virtual channels that Microsoft Teams uses for media optimization in Azure Virtual Desktop and Windows 365 sessions:

- `com.microsoft.rdc.dvc.webrtc.1` (the `webrtc` module) lets the classic Teams client in the session drive a WebRTC stack on the endpoint through JSON remote procedure calls: peer connections, SDP offers and answers, ICE candidates, tracks, video elements, screen sharing, and devices.
- `com.microsoft.rdc.dvc.cpc.1` (the `slimcore` module) lets the new Teams client ask the endpoint to load SlimCore, the Teams media engine, and then relays SlimCore's own traffic.
- `com.microsoft.rdc.dvc.wvr.1` (the `webview` module) loads a Microsoft-hosted calling page in a hidden browser view on the endpoint and relays messages between the session and the page.

No Microsoft Open Specification documents these channels.
The message shapes and the client behavior follow the Windows App 2.0.1747.0 client.
`PROTOCOL.md`, next to this README in the repository, describes them.

Each module provides the message codecs and a `DvcProcessor`.
The crate performs no I/O: it runs no WebRTC stack, loads no media engine, and opens no browser view.
The integrating client supplies those through handler traits and delivers the returned channel messages through its session transport.
WebRTC media and ICE traffic leave the endpoint directly rather than through the WebRTC channel, so the integrator's WebRTC stack needs ordinary network access.
