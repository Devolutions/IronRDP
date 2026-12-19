# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-client-v0.2.0...ironrdp-client-v0.3.0)] - 2026-12-19

### <!-- 0 -->Security

- Add `with_local_transport_enhanced_security`, which negotiates NLA over named pipes and Hyper-V sockets for a server that requires it ([#2844](https://github.com/Devolutions/IronRDP/issues/2844)) ([c2e68391fc](https://github.com/Devolutions/IronRDP/commit/c2e68391fc79454b75ba61ef175864941ebe304a))

### <!-- 1 -->Features

- [**breaking**] Send the local time zone in the Client Info PDU instead of an empty UTC zone, and add `with_time_zone` and `with_local_time_zone` to choose another zone or turn it off ([#2716](https://github.com/Devolutions/IronRDP/issues/2716)) ([088d9747aa](https://github.com/Devolutions/IronRDP/commit/088d9747aa074eed9cd0c73d9c9e6c65ab4ee473))

- Add `with_clipboard_dvc`, `with_rdpdr_dvc` and `with_rail_dvc`, which carry the clipboard, device redirection and RemoteApp over dynamic channels as Windows App can ([#2731](https://github.com/Devolutions/IronRDP/issues/2731)) ([8eb753d4aa](https://github.com/Devolutions/IronRDP/commit/8eb753d4aa5e9fa9a8dbcca35707e92777788373))

- Add `RemoteAssistance`, behind the `remote-assistance` feature, which connects as the expert to a Windows Remote Assistance invitation ([#2756](https://github.com/Devolutions/IronRDP/issues/2756)) ([a316635b78](https://github.com/Devolutions/IronRDP/commit/a316635b78bc37b92fe0e9ddfab9e6310d71b068))

- Add `with_easy_print`, which prints with Easy Print (MS-RDPEXPS) ([#2754](https://github.com/Devolutions/IronRDP/issues/2754)) ([5505178ba6](https://github.com/Devolutions/IronRDP/commit/5505178ba62f46bd930b844191d2e4cfd70e8bbc))

- Add `AudioEndpointsConfig`, which redirects several local audio devices at once over the audio endpoint channels ([#2767](https://github.com/Devolutions/IronRDP/issues/2767)) ([0fcfde2f08](https://github.com/Devolutions/IronRDP/commit/0fcfde2f08824cee90ca02ce69128fbc2ef892fb)) ([#2773](https://github.com/Devolutions/IronRDP/issues/2773)) ([9b1f82d8ee](https://github.com/Devolutions/IronRDP/commit/9b1f82d8ee385e6919430a8104e4c0f85df631b6))

- Add `with_twain_redirection`, which redirects TWAIN scanners ([#2766](https://github.com/Devolutions/IronRDP/issues/2766)) ([7457c449ea](https://github.com/Devolutions/IronRDP/commit/7457c449ea17bdd44bf077d0e350460998f682d1))

- Add `CloudPcLaunchMode`, which applies the Windows 365 Boot and Switch launch modes and the Switch mode redirection policy ([#2768](https://github.com/Devolutions/IronRDP/issues/2768)) ([e94d6cadd4](https://github.com/Devolutions/IronRDP/commit/e94d6cadd4b705439aa173fc0c1521b7443fc012))

- Add the URI redirection, RemoteApp auxiliary, UI Automation notification, named pipe and monitor configuration channels that Windows App opens ([#2774](https://github.com/Devolutions/IronRDP/issues/2774)) ([c8d9089574](https://github.com/Devolutions/IronRDP/commit/c8d9089574ac7dd12720c0cbf5f11a0c2c0b4244))

- Add `with_tsmf`, which redirects TSMF video (MS-RDPEV) ([#2775](https://github.com/Devolutions/IronRDP/issues/2775)) ([a81923df46](https://github.com/Devolutions/IronRDP/commit/a81923df463d67ff29716023389b2fc96caabfae))

- Add the AVD Nano transport, an RTP-framed UDP transport and a side transport beside a gateway connection ([#2786](https://github.com/Devolutions/IronRDP/issues/2786)) ([87e3b738c4](https://github.com/Devolutions/IronRDP/commit/87e3b738c48ab6e37fbe1a773ca045cd50b66470))

- Add the `teams` module and `with_teams`, which offer the Microsoft Teams media optimization channels ([#2785](https://github.com/Devolutions/IronRDP/issues/2785)) ([59c25aeb59](https://github.com/Devolutions/IronRDP/commit/59c25aeb594761a33041601f6b54f283379233c3))

- Add `with_multimedia_redirection`, which redirects the media of web pages in Azure Virtual Desktop (MMR) ([#2791](https://github.com/Devolutions/IronRDP/issues/2791)) ([6914473363](https://github.com/Devolutions/IronRDP/commit/6914473363bf0b220d4e9caba5a0ac5f767d34ad))

- Answer web sign-in redirection on `Microsoft::Windows::RDS::WebSignInRedirection`, the channel name newer Windows App versions use ([#2792](https://github.com/Devolutions/IronRDP/issues/2792)) ([af34c45c0f](https://github.com/Devolutions/IronRDP/commit/af34c45c0ffe05185dc8f88de30cec4ced356f0d))

- Add the AVD DirectStream transport and its DsGfx graphics channel: `DirectStreamOffer` and `DirectStreamPlan` ([#2795](https://github.com/Devolutions/IronRDP/issues/2795)) ([6b7a97c3ce](https://github.com/Devolutions/IronRDP/commit/6b7a97c3ce3fba0e2da1007887dad1d870eac495))

- Set the audio endpoint redirection flag in the Client Info PDU when audio endpoint redirection is on, as Windows App does ([#2856](https://github.com/Devolutions/IronRDP/issues/2856)) ([d14eb16788](https://github.com/Devolutions/IronRDP/commit/d14eb16788384a785c5c13ca8fd1834a4bd0693b))

- Add `with_connection_timeout`, which bounds the whole connection sequence after the transport connects, and report a timeout as `ConnectionTimeout` ([#2855](https://github.com/Devolutions/IronRDP/issues/2855)) ([c5d4bf5f98](https://github.com/Devolutions/IronRDP/commit/c5d4bf5f9866b89eea9af492de4cc4dc08e8f126)) ([#2870](https://github.com/Devolutions/IronRDP/issues/2870)) ([63362a2937](https://github.com/Devolutions/IronRDP/commit/63362a2937fc444bee13c5a2e74f142c2ae52b01))

- Add `ic3_token_source`, which ends a DirectStream session when the calling service ends the call, across Trouter reconnections ([#2854](https://github.com/Devolutions/IronRDP/issues/2854)) ([987d9b7eb8](https://github.com/Devolutions/IronRDP/commit/987d9b7eb8f1e5b94b379e2cdf692ca651324098))

- Add `with_direct_stream_gateway_fallback`, which falls back to the gateway when DirectStream fails ([#2853](https://github.com/Devolutions/IronRDP/issues/2853)) ([e75c7d7a59](https://github.com/Devolutions/IronRDP/commit/e75c7d7a5962cc4578dd93487f156333bbf973d9))

- Add `with_initial_tcp_destination`, which connects to one address while keeping the server name for TLS ([#2872](https://github.com/Devolutions/IronRDP/issues/2872)) ([4c68d34d97](https://github.com/Devolutions/IronRDP/commit/4c68d34d97afd64ec4e58bd6bb7b3b7d6816e3b3))

- Add `with_server_error_info_handler`, which reports the Set Error Info code the server sends ([#2744](https://github.com/Devolutions/IronRDP/issues/2744)) ([7244c251a0](https://github.com/Devolutions/IronRDP/commit/7244c251a03396bdc94a29c8714974ed2b5ec2a9))

### <!-- 4 -->Bug Fixes

- A graphics reset completes a resize on graphics pipeline connections, instead of timing out and reconnecting ([#2743](https://github.com/Devolutions/IronRDP/issues/2743)) ([f7d8a4dccf](https://github.com/Devolutions/IronRDP/commit/f7d8a4dccf82c115c342644a818405b560a7e5ae))

- Send a shutdown request before reconnecting when a resize falls back to reconnection, so slow servers accept the new connection ([#1804](https://github.com/Devolutions/IronRDP/issues/1804)) ([c3f2293a9c](https://github.com/Devolutions/IronRDP/commit/c3f2293a9c46e97a200f5ead80c0ee58bcdf60a6))

- A DsGfx media channel belongs to the stream that opened it, and a failed DirectStream connection reports the disconnect reasons Windows App reports ([#2853](https://github.com/Devolutions/IronRDP/issues/2853)) ([e75c7d7a59](https://github.com/Devolutions/IronRDP/commit/e75c7d7a5962cc4578dd93487f156333bbf973d9))

- Bound the media sources and renderers that multimedia redirection keeps, and follow the renderer lifecycle of Windows App ([#2807](https://github.com/Devolutions/IronRDP/issues/2807)) ([1f3c110619](https://github.com/Devolutions/IronRDP/commit/1f3c110619e23e64de03681a1960f746310c2525)) ([#2852](https://github.com/Devolutions/IronRDP/issues/2852)) ([5539f619fc](https://github.com/Devolutions/IronRDP/commit/5539f619fcfd348d2211bd002641e17dba828ca5))

- RemoteApp input is released only once the desktop synchronization is complete ([#2867](https://github.com/Devolutions/IronRDP/issues/2867)) ([e74d25e38a](https://github.com/Devolutions/IronRDP/commit/e74d25e38a4a7e8f98b72ef9b44878b308ba65b4))

- Read the server redirection strings as UTF-16, so unpaired surrogates no longer fail a redirection ([#2821](https://github.com/Devolutions/IronRDP/issues/2821)) ([50d8b04758](https://github.com/Devolutions/IronRDP/commit/50d8b047583ae66841e104e42e1395b1ab0c40d6))

- Build without lint failures when only some features are enabled ([#2794](https://github.com/Devolutions/IronRDP/issues/2794)) ([6b5bc8ff07](https://github.com/Devolutions/IronRDP/commit/6b5bc8ff077fb2217822fd30b72f3cd42fd07795))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-connector` public dependency to 0.14

- [**breaking**] Update `ironrdp-session` public dependency to 0.15

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.12

- [**breaking**] Update `ironrdp-egfx` public dependency to 0.6

- [**breaking**] Update `ironrdp-rdpei` public dependency to 0.4

- [**breaking**] Update `ironrdp-cfg` public dependency to 0.5

- [**breaking**] Update `ironrdp-cliprdr` public dependency to 0.10

- [**breaking**] Update `ironrdp-rdpdr` public dependency to 0.10

- [**breaking**] Update `ironrdp-rdpet` public dependency to 0.2

- [**breaking**] Update `ironrdp-rdpadrv` public dependency to 0.2

- [**breaking**] Update `ironrdp-w365` public dependency to 0.2

- [**breaking**] Update `ironrdp-rdpepnp` public dependency to 0.2

- [**breaking**] Update `ironrdp-rdpsnd-native` public dependency to 0.10

- [**breaking**] Update `ironrdp-rdpeusb-native` public dependency to 0.2

- Add `ironrdp-rail` as a public dependency

- Add `ironrdp-assistance` as a public dependency

- Add `ironrdp-rdpeudp-tokio` as a public dependency

- Add `ironrdp-directstream` as a public dependency

- Add `ironrdp-directstream-tokio` as a public dependency

- Add `ironrdp-rdptwain-native` as a public dependency

- Add `ironrdp-teamsredir-native` as a public dependency

- Add `ironrdp-rdsext` as a public dependency

- Add `ironrdp-rdsext-native` as a public dependency

- Add `ironrdp-rdpev-native` as a public dependency



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-client-v0.1.0...ironrdp-client-v0.2.0)] - 2026-12-11

### <!-- 1 -->Features

- [**breaking**] Add `RdpOutputEvent::Connected`, `LoginComplete` and `DisplayResizeFallback`, a bounded `RdpInputSender` input queue, and `ConfigBuilder` options for the keyboard layout, connection type, lossy compression, alternate shell, working directory, performance flags, audio mode and per-connection static channel factories (`with_static_channel_instances`) ([#1522](https://github.com/Devolutions/IronRDP/issues/1522)) ([57b1366650](https://github.com/Devolutions/IronRDP/commit/57b13666506dc40c15b4c4702d35150beee99133))

- [**breaking**] Add `RdpInputEvent::SendStaticChannelData` and the `RdpOutputEvent::PostLogonDisplayRedraw` and `MalformedBitmapDisplayRedraw` events used by the ActiveX control ([#1523](https://github.com/Devolutions/IronRDP/issues/1523)) ([ee58b7c5f2](https://github.com/Devolutions/IronRDP/commit/ee58b7c5f283ef64be93a8483242f49070c6cdc9))

- [**breaking**] Connect to Windows Sandbox over its local named pipe with `Transport::NamedPipe` and `TransportKind::NamedPipe`, which use standard RDP security without TLS or CredSSP ([#1580](https://github.com/Devolutions/IronRDP/issues/1580)) ([39b020343d](https://github.com/Devolutions/IronRDP/commit/39b020343d962962bfbefc89939be64d5c716196))

- [**breaking**] Add RemoteApp support: `ConfigBuilder::with_remote_application_mode` and `with_rail_support_level`, the `rail` module with `RailClient`, `RdpInputEvent::RailExecute` and `Rail`, and `RdpOutputEvent` variants for the RAIL handshake, desktop synchronization, execute results and server control events ([#1637](https://github.com/Devolutions/IronRDP/issues/1637)) ([ab48c6cb8c](https://github.com/Devolutions/IronRDP/commit/ab48c6cb8c017504f8a92799aeb91b821c50a13a))

- [**breaking**] Forward the server's RemoteApp windowing orders as `RdpOutputEvent::WindowingOrders` and add `ConfigBuilder::with_rail_client_status_flags` ([#1641](https://github.com/Devolutions/IronRDP/issues/1641)) ([f5554f40dc](https://github.com/Devolutions/IronRDP/commit/f5554f40dc280d93506ea8352e3992e641d58e96))

- [**breaking**] Add `RdpOutputEvent::RailExecuteFailed`, reported when a RemoteApp launch fails locally without ending the session ([#1646](https://github.com/Devolutions/IronRDP/issues/1646)) ([77759dca03](https://github.com/Devolutions/IronRDP/commit/77759dca032eb829b5be54a3c44d9be92252cf41))

- [**breaking**] Register the MS-RDPEI input dynamic channel and add `RdpInputEvent::Touch` and `DismissHoveringTouchContact` for multi-touch input ([#1647](https://github.com/Devolutions/IronRDP/issues/1647)) ([a912e19bd2](https://github.com/Devolutions/IronRDP/commit/a912e19bd2bb31f403fd7c35c8efd729a5ab5f6f))

- [**breaking**] Add `RdpInputEvent::Pen` to send MS-RDPEI pen frames ([#1652](https://github.com/Devolutions/IronRDP/issues/1652)) ([51f8738ea1](https://github.com/Devolutions/IronRDP/commit/51f8738ea156daeea292c63bba09d9137791af57))

- [**breaking**] Redirect the local microphone over MS-RDPEAI with `ChannelConfig::audio_capture` and `ConfigBuilder::with_audio_capture` ([#1642](https://github.com/Devolutions/IronRDP/issues/1642)) ([205fe038cc](https://github.com/Devolutions/IronRDP/commit/205fe038cc693598adf803fe181526b789b2ec3d))

- [**breaking**] Add WebAuthn redirection over MS-RDPEWA behind the `webauthn` feature, with `ChannelConfig::webauthn`, `ConfigBuilder::with_webauthn` and `with_webauthn_parent_hwnd`, also enabled by the `redirectwebauthn` property ([#1644](https://github.com/Devolutions/IronRDP/issues/1644)) ([66da78bc4e](https://github.com/Devolutions/IronRDP/commit/66da78bc4e6b37a7780dbf9f333234be63d96afb))

- [**breaking**] Reconnect automatically after a transport loss with `RdpClient::with_auto_reconnect`, which retries only when the server has sent an auto-reconnect cookie, reporting `RdpOutputEvent::AutoReconnecting` and `AutoReconnected` ([#1662](https://github.com/Devolutions/IronRDP/issues/1662)) ([34d7b31dc5](https://github.com/Devolutions/IronRDP/commit/34d7b31dc5039273dc5502d0ca3301f256eb6154))

- [**breaking**] Negotiate the client monitor layout with `ConfigBuilder::with_monitor_layout` and report the layout the server confirms as `RdpOutputEvent::MonitorLayout` ([#1675](https://github.com/Devolutions/IronRDP/issues/1675)) ([063efcdc30](https://github.com/Devolutions/IronRDP/commit/063efcdc3088d8f44e423cc322077d40bf9aadf2))

- [**breaking**] Try a direct connection first and fall back to the RD Gateway when `GatewayConfig::prefer_direct` is set ([#1713](https://github.com/Devolutions/IronRDP/issues/1713)) ([a67dbf47e4](https://github.com/Devolutions/IronRDP/commit/a67dbf47e429a73b29e2b36966b6dc5b870625cd))

- [**breaking**] Add `RdpInputEvent::AddRdpdrDrive` and `RemoveRdpdrDrive` to announce and remove drives on the live RDPDR channel ([#1780](https://github.com/Devolutions/IronRDP/issues/1780)) ([5e05637f06](https://github.com/Devolutions/IronRDP/commit/5e05637f0659d460d6e02b5567bb728f1d04585a))

- [**breaking**] Add location redirection over MS-RDPEL with `ChannelConfig::location`, `ConfigBuilder::with_location_redirection` and `RdpInputEvent::Location` ([#1778](https://github.com/Devolutions/IronRDP/issues/1778)) ([1cee7a8613](https://github.com/Devolutions/IronRDP/commit/1cee7a86135a0556c01965d0406233bd7df367a9))

- [**breaking**] Send `RdpOutputEvent`s through the new `output_channel::OutputEventSender`, which classifies each event by `DropPolicy` so that a full queue replaces stale frame and pointer updates while lifecycle events are never dropped; `RdpClient::new` takes this sender instead of an `mpsc::Sender` ([#1815](https://github.com/Devolutions/IronRDP/issues/1815)) ([b0d5ca88a8](https://github.com/Devolutions/IronRDP/commit/b0d5ca88a8c77dc8b49dbde9392d36a989a5a990))

- [**breaking**] Deliver changed regions as `RdpOutputEvent::DesktopUpdate` instead of full image snapshots when the client is built with `RdpClient::with_desktop_updates` ([#1874](https://github.com/Devolutions/IronRDP/issues/1874)) ([2b44c62bdb](https://github.com/Devolutions/IronRDP/commit/2b44c62bdbd997f4aa33bdbaf4749ac4ecc85140))

- [**breaking**] Send complete multi-monitor layouts with orientation and DPI during the session through `RdpInputEvent::MonitorLayout`; `RdpOutputEvent::MonitorLayoutRejected` reports a layout that does not fit the server's Display Control capabilities ([#2182](https://github.com/Devolutions/IronRDP/issues/2182)) ([0784fceca8](https://github.com/Devolutions/IronRDP/commit/0784fceca8d1c29cdceda2c74339e13311f0b857))

- [**breaking**] Redirect cameras over MS-RDPECAM on Windows behind the `camera` feature, with `ChannelConfig::cameras` (`CameraConfig`), the `camerastoredirect` property and camera hotplug through `RdpInputEvent::Camera` ([#2184](https://github.com/Devolutions/IronRDP/issues/2184)) ([0f735b174a](https://github.com/Devolutions/IronRDP/commit/0f735b174a9f48e71c6857d80f30d6c3ca60555b))

- [**breaking**] Play MS-RDPEVOR video optimized remoting with MS-RDPEGT geometry tracking behind the new `video` feature, with `ChannelConfig::video` and an `openh264` feature for the OpenH264 decoder ([#2185](https://github.com/Devolutions/IronRDP/issues/2185)) ([ed65759d4a](https://github.com/Devolutions/IronRDP/commit/ed65759d4ac670f661fbacfb5e15d14ea98d9b38))

- [**breaking**] Redirect serial and parallel ports over MS-RDPESP with `RdpdrConfig::ports` and `ConfigBuilder::with_ports`, mapped from the `redirectcomports` property and subject to the RD Gateway's port redirection policy ([#2187](https://github.com/Devolutions/IronRDP/issues/2187)) ([850839f475](https://github.com/Devolutions/IronRDP/commit/850839f4756f4efb486a47abb89a93b3b4694a40))

- [**breaking**] Select the drives to redirect with `RdpdrConfig::drives` (`DriveRedirection`) and `ConfigBuilder::with_drive_redirection`, filled from the `drivestoredirect` and `redirectdrives` properties ([#2178](https://github.com/Devolutions/IronRDP/issues/2178)) ([1de38a2ee5](https://github.com/Devolutions/IronRDP/commit/1de38a2ee55346a577ec28f3706c81dd3f7e8316))

- [**breaking**] Add `RdpOutputEvent::RdpeiInputState`, which reports whether the server currently accepts touch and pen input, and advertise RDPEI V300 with multipen injection ([#2198](https://github.com/Devolutions/IronRDP/issues/2198)) ([637f838ea0](https://github.com/Devolutions/IronRDP/commit/637f838ea0e2adcfbfddc94b147958ec672898ff))

- [**breaking**] Announce every printer of the RDPDR backend product, with its cached server-side settings, and add `RdpdrConfig::printers` and `ConfigBuilder::with_printers`, mirroring the `redirectprinters` property ([#2177](https://github.com/Devolutions/IronRDP/issues/2177)) ([8575afc308](https://github.com/Devolutions/IronRDP/commit/8575afc308ba7f67fced0b0f61ce07fa4aca5995))

- [**breaking**] Play audio sent over the AUDIO_PLAYBACK_DVC and AUDIO_PLAYBACK_LOSSY_DVC dynamic channels, compressed formats included, and add `ChannelConfig::audio` (`audio::AudioConfig`) to choose the output and input devices and the playback latency, also read from the `ironrdp_audiooutputdevice`, `ironrdp_audioinputdevice` and `ironrdp_audiolatency` properties ([#2203](https://github.com/Devolutions/IronRDP/issues/2203)) ([45b67591e9](https://github.com/Devolutions/IronRDP/commit/45b67591e92930a8c2159c3e70a0ed228a8f7483))

- [**breaking**] Use H.264 and AVC444 graphics by default: `H264DecoderFactory` moves to the new `h264` module and is held by `ChannelConfig::h264_decoder`, the graphics pipeline is advertised whenever a decoder is configured (`with_graphics_pipeline(false)` or `ironrdp_egfx:i:0` turn it off), `VideoConfig` keeps only an `enabled` flag, and the `openh264` feature no longer implies `video` ([#2199](https://github.com/Devolutions/IronRDP/issues/2199)) ([a0c8c0dc1e](https://github.com/Devolutions/IronRDP/commit/a0c8c0dc1e1296f428092d3158585cfc7d395efb))

- [**breaking**] Handle the remaining RAIL client messages: Min Max Info, Local Move/Size and Taskbar Info events, window move, snap and cloak input, and host system parameters through `ConfigBuilder::with_rail_system_parameters` and `RdpInputEvent::RailSystemParameters` ([#2196](https://github.com/Devolutions/IronRDP/issues/2196)) ([8779004483](https://github.com/Devolutions/IronRDP/commit/877900448368a9b30fd55de11a48ec35b407ef00))

- [**breaking**] Add `RdpOutputEvent::WindowSurfaceUpdates`, carrying the graphics pipeline surfaces the server maps to RemoteApp windows ([#2197](https://github.com/Devolutions/IronRDP/issues/2197)) ([6e54d5e9ec](https://github.com/Devolutions/IronRDP/commit/6e54d5e9ec58c69debaff96fa49bed4343348d3e))

- [**breaking**] Add `RdpOutputEvent::ServerInputFlags`, `RemoteSessionId`, `LogonError` and `NetworkCharacteristics`, `ChannelConfig::max_touch_contacts`, and `ConfigBuilder` options for the extended monitor layout, device scale factor, physical size, orientation, TCP connect timeout and relative mouse input ([#2211](https://github.com/Devolutions/IronRDP/issues/2211)) ([98413f16cc](https://github.com/Devolutions/IronRDP/commit/98413f16cc3792a3debe14ef4a2956374957a615))

- [**breaking**] Follow Server Redirection PDUs from an RD Connection Broker: the client reconnects to the target host with the redirection's routing token, session ID, password cookie and user name, and reports `RdpOutputEvent::ServerRedirected`; `ConfigBuilder::with_use_redirection_server_name` tries the target names before its addresses ([#2208](https://github.com/Devolutions/IronRDP/issues/2208)) ([485657a6ec](https://github.com/Devolutions/IronRDP/commit/485657a6eca682a0356e100a9fda229342861fd7))

- [**breaking**] Add the authenticated RD Gateway RPC-over-HTTP transport as `Transport::GatewayRpch`, selected by the `ironrdp_gatewayrpch:i:1` property ([#2202](https://github.com/Devolutions/IronRDP/issues/2202)) ([57fa394306](https://github.com/Devolutions/IronRDP/commit/57fa39430616e4d6a846dd6801861ef22818e20f))

- [**breaking**] Add the Windows 365 virtual desktop switch, battery status, power request and screen capture channels behind the `w365` feature, and interactive Entra sign-in during the session with `ConfigBuilder::with_interactive_entra_auth`, each with its `ChannelConfig` switch and new `RdpInputEvent` and `RdpOutputEvent` variants ([#2292](https://github.com/Devolutions/IronRDP/issues/2292)) ([24ecb8ee30](https://github.com/Devolutions/IronRDP/commit/24ecb8ee30933cd1b7292c4068ec5f2cb2b6c5c6))

- [**breaking**] Add the MultiPoint audio level and drive letter persistence channels (MS-RDPADRV) behind the `multipoint` feature: `ChannelConfig::multipoint` takes a shared `MultipointSettings` restored on each connection, and `RdpOutputEvent::MultipointSettingsChanged` reports changes to save ([#2322](https://github.com/Devolutions/IronRDP/issues/2322)) ([8301ee04d3](https://github.com/Devolutions/IronRDP/commit/8301ee04d32f580f9d7582267a063de1812e1afb))

- [**breaking**] Add the MS-RDPETXT text input channels behind the `text-input` feature, with `ChannelConfig::text_input`, `ConfigBuilder::with_text_input` and `RdpInputEvent::CommitText` ([#2317](https://github.com/Devolutions/IronRDP/issues/2317)) ([35066e86bb](https://github.com/Devolutions/IronRDP/commit/35066e86bb8b46d0d19c3c70691ea52c5c79ed76))

- [**breaking**] Add the MS-RDPEMSC mouse cursor dynamic channel, off by default, with `ChannelConfig::mouse_cursor` and `ConfigBuilder::with_mouse_cursor_channel` ([#2321](https://github.com/Devolutions/IronRDP/issues/2321)) ([bbd1b879ce](https://github.com/Devolutions/IronRDP/commit/bbd1b879cead8fbb8333f94fdebe337d0c0105e5))

- [**breaking**] Add the MS-RDPET telemetry channel behind the `telemetry` feature: with `ChannelConfig::telemetry` set, the client reports its graphics pipeline connection timing to the server once per connection ([#2320](https://github.com/Devolutions/IronRDP/issues/2320)) ([5dd64fb8d0](https://github.com/Devolutions/IronRDP/commit/5dd64fb8d0bfa638a401ddf91e38560cd366c212))

- [**breaking**] Add the MS-RDPECI core input channel behind the `core-input` feature: with `ChannelConfig::core_input` set, keyboard and mouse input go over it once the server selects version 1.0 ([#2319](https://github.com/Devolutions/IronRDP/issues/2319)) ([fbf2599863](https://github.com/Devolutions/IronRDP/commit/fbf25998630e1692dbea5479e33820cf0bd70acb))

- [**breaking**] Add MS-RDPEPNP Plug and Play device redirection behind the `pnp` feature, with `ConfigBuilder::with_pnp_redirection` (`pnp::PnpConfig`), an embedder-supplied backend and `RdpInputEvent::Pnp` ([#2318](https://github.com/Devolutions/IronRDP/issues/2318)) ([b9bd944276](https://github.com/Devolutions/IronRDP/commit/b9bd944276a258ecca686bb7cd7c8114114466c0))

- [**breaking**] Redirect USB devices over URBDRC behind the `usb` feature, with `ChannelConfig::usb`, `ConfigBuilder::with_usb_redirection`, the `usbdevicestoredirect` property and `RdpInputEvent::Urbdrc`; the backend crate is re-exported as `ironrdp_client::usb` ([#2181](https://github.com/Devolutions/IronRDP/issues/2181)) ([35247071a3](https://github.com/Devolutions/IronRDP/commit/35247071a32a718094fc4df1de60e220e3730f4b))

- [**breaking**] Add `ConfigBuilder::with_rdp_version` to choose the RDP version announced in the Client Core Data, `RdpVersion::V5_PLUS` by default ([#2115](https://github.com/Devolutions/IronRDP/issues/2115)) ([ab029ff7d1](https://github.com/Devolutions/IronRDP/commit/ab029ff7d1c3597c52c3fac743a30b9fa0f712fa))

- [**breaking**] Add `RdpOutputEvent::DesktopSize`, sent after every connection and every Deactivation-Reactivation Sequence ([#2588](https://github.com/Devolutions/IronRDP/issues/2588)) ([7f557bf798](https://github.com/Devolutions/IronRDP/commit/7f557bf79854d9013f365e1aefc3c514a11038ff))

- [**breaking**] Add `RdpOutputEvent::TextInputArea` (`TextInputArea`), which reports the caret or selection bounds of the focused RemoteApp control so a local input method can be placed there ([#2612](https://github.com/Devolutions/IronRDP/issues/2612)) ([e559e69b5a](https://github.com/Devolutions/IronRDP/commit/e559e69b5a536405e5384214cd51d2fd19393ed5))

- [**breaking**] Add `RdpOutputEvent::KeyboardIndicators`, `KeyboardImeStatus`, `PlaySound` and `ServerStatus` for the server notification PDUs that previously ended the session or were dropped ([#2673](https://github.com/Devolutions/IronRDP/issues/2673)) ([db11a07872](https://github.com/Devolutions/IronRDP/commit/db11a07872d4e5bd41cef241361ce87d00e02c32))

- [**breaking**] Sign in with a Windows smart card through the Smart Card Key Storage Provider using `ConfigBuilder::with_credentials`, and report the authentication a connection used as `RdpOutputEvent::Authentication` ([#2618](https://github.com/Devolutions/IronRDP/issues/2618)) ([58288e1d8b](https://github.com/Devolutions/IronRDP/commit/58288e1d8be7ebfa78c5b4050c6d9cd7102df3a3))

- [**breaking**] Add `ConfigBuilder::with_drawing_orders` to advertise and render MS-RDPEGDI drawing orders for servers that do not use the graphics pipeline, off by default ([#2697](https://github.com/Devolutions/IronRDP/issues/2697)) ([06cbafbc45](https://github.com/Devolutions/IronRDP/commit/06cbafbc45684bf7fb8d5b0aaee120a2905678e7))

- [**breaking**] Connect to WSLg over Hyper-V sockets on Windows with `Transport::HvSocket` and `TransportKind::HvSocket`, selected by the `hvsocketenabled` and `hvsocketserviceid` properties ([#2584](https://github.com/Devolutions/IronRDP/issues/2584)) ([27b2082e3d](https://github.com/Devolutions/IronRDP/commit/27b2082e3ddfa118bc6fe16042f8ca0835763ea3))

- [**breaking**] Sign in to the RD Gateway with a smart card through `GatewayConfig::smart_card` and `ConfigBuilder::with_gateway_smart_card`; smart-card Kerberos no longer pins an empty KDC URL when `SSPI_KDC_URL` is unset ([#2617](https://github.com/Devolutions/IronRDP/issues/2617)) ([b07461fd06](https://github.com/Devolutions/IronRDP/commit/b07461fd0687a0d6e3765f9ddb78ae9478e348a9))

- [**breaking**] Keep the graphics pipeline bitmap cache across sessions in an mstsc-compatible cache file with `ChannelConfig::egfx_persistent_cache`, `ConfigBuilder::with_egfx_persistent_cache` and `egfx_cache::FilePersistentCache`, also selected by `bitmapcachepersistenable:i:1` ([#2194](https://github.com/Devolutions/IronRDP/issues/2194)) ([52476f3cee](https://github.com/Devolutions/IronRDP/commit/52476f3cee6015ddb04a62e0377b17b33ba78e19))

- Add Hyper-V VMConnect support behind the `vmconnect` feature with `ConfigBuilder::with_vmconnect` and `with_vmconnect_mode` (`VmConnectMode`), using Enhanced Session by default ([#1503](https://github.com/Devolutions/IronRDP/issues/1503)) ([a7cc067d50](https://github.com/Devolutions/IronRDP/commit/a7cc067d5069cbbcb13bae3e0561c0611da3bcf6))

- Support the Hyper-V connection ordering (PCB, TLS, CredSSP, then X.224) through RDCleanPath ([#1505](https://github.com/Devolutions/IronRDP/issues/1505)) ([5c1816244e](https://github.com/Devolutions/IronRDP/commit/5c1816244e83187a04249e9d9c240d096cb78f55))

- Make certificate validation explicit with `ConfigBuilder::with_certificate_validation` (`CertificateValidation::Strict`) and `with_certificate_validation_callback`; the default stays permissive for self-signed servers ([#1520](https://github.com/Devolutions/IronRDP/issues/1520)) ([f1d53c78d3](https://github.com/Devolutions/IronRDP/commit/f1d53c78d390de1c6778773cdc859d59901466f0))

- Attach RDPDR backends from `ConfigBuilder::with_rdpdr_backend_factory`, building a fresh backend product for every connection attempt ([#1600](https://github.com/Devolutions/IronRDP/issues/1600)) ([1fbc9bab0b](https://github.com/Devolutions/IronRDP/commit/1fbc9bab0bc26d8fe0789d5215005d7ea22e2a54))

- Redirect smart cards through RDPDR backends, including smart-card-only products without drives ([#1656](https://github.com/Devolutions/IronRDP/issues/1656)) ([66831bbbba](https://github.com/Devolutions/IronRDP/commit/66831bbbbabe3bf36bedff769c3e62819f60d46b))

- Resolve RD Gateway credentials from the `gatewaycredentialssource` property: `UseServerCredentials` reuses the RDP account, qualified with the configured domain, and an unavailable source is an error instead of silently using other credentials ([#1740](https://github.com/Devolutions/IronRDP/issues/1740)) ([64375e78cc](https://github.com/Devolutions/IronRDP/commit/64375e78ccd796117e2a300a096f9b75ea6e01db))

- Turn off clipboard and drive redirection when the RD Gateway's redirection policy disables them ([#1760](https://github.com/Devolutions/IronRDP/issues/1760)) ([9a3617f46c](https://github.com/Devolutions/IronRDP/commit/9a3617f46c9190f86cf79814a37b77dc84497f70))

- Apply the configured certificate validation policy and callback to RD Gateway HTTPS connections ([#1775](https://github.com/Devolutions/IronRDP/issues/1775)) ([312d4466e7](https://github.com/Devolutions/IronRDP/commit/312d4466e7cae15d45c73a4ffcb4ae730d5e6a30))

- Add `ConfigBuilder::with_vmconnect_current_user` for local VMConnect sessions that authenticate the current Windows user without a password, and attach Hyper-V framebuffer redirection to eligible local sessions ([#1768](https://github.com/Devolutions/IronRDP/issues/1768)) ([cf9bdef764](https://github.com/Devolutions/IronRDP/commit/cf9bdef764da6b9aff33b436662441e1503dc93a))

- Add `ConfigBuilder::with_administrative_session`, `with_load_balance_info` and `with_audio_quality_mode` (`AudioQualityMode`) ([#1781](https://github.com/Devolutions/IronRDP/issues/1781)) ([14ef4fd49f](https://github.com/Devolutions/IronRDP/commit/14ef4fd49fcf950169806866ee67db0c49662cfc))

- Add `ConfigBuilder::with_input_send_interval` and `with_input_keepalive_interval` to batch mouse-only input and send keepalive input at the given intervals ([#1872](https://github.com/Devolutions/IronRDP/issues/1872)) ([ffb921c211](https://github.com/Devolutions/IronRDP/commit/ffb921c211477c6b77cccaf98eb500d627513374))

- Add opt-in reliable RDP-UDP multitransport with `ConfigBuilder::with_udp_transport`, falling back to TCP when the UDP setup fails ([#1869](https://github.com/Devolutions/IronRDP/issues/1869)) ([0024c8284a](https://github.com/Devolutions/IronRDP/commit/0024c8284ae48da3c2dd659fd2776fb6e838d76a))

- Register the graphics pipeline dynamic virtual channel ([#1462](https://github.com/Devolutions/IronRDP/issues/1462)) ([f7b07e6e55](https://github.com/Devolutions/IronRDP/commit/f7b07e6e55cda7063bfa3153549f69f40424fe91))

- Redirect the default Windows printer through the RDPDR backend factory ([#1876](https://github.com/Devolutions/IronRDP/issues/1876)) ([eaadd650c9](https://github.com/Devolutions/IronRDP/commit/eaadd650c9e2be98b57274b72095bf41da6ac3dd))

- Add `ConfigBuilder::with_graphics_pipeline` and `with_udp_offer_version` (`UdpVersion`, V3 by default) ([#2013](https://github.com/Devolutions/IronRDP/issues/2013)) ([47b7393400](https://github.com/Devolutions/IronRDP/commit/47b739340059d24b8205f051646047c5a9406ac8))

- Use the native Linux clipboard (Wayland data-control, or X11) with the `clipboard` feature ([#2016](https://github.com/Devolutions/IronRDP/issues/2016)) ([aed5ce8ba2](https://github.com/Devolutions/IronRDP/commit/aed5ce8ba225c6d2b17ab39b0d12b3fc65e565bd))

- Transfer files through the Windows clipboard in both directions ([#2179](https://github.com/Devolutions/IronRDP/issues/2179)) ([b9d1400033](https://github.com/Devolutions/IronRDP/commit/b9d140003323f3ae3cd22f91be556e58ed43322e))

- Add Cloud PC and Azure Virtual Desktop discovery behind the `cloud` feature: `cloud::CloudPcClient`, RDWeb feed discovery and `verify_rdp_signature` for signed `.rdp` files ([#2246](https://github.com/Devolutions/IronRDP/issues/2246)) ([fb86cf204e](https://github.com/Devolutions/IronRDP/commit/fb86cf204e75e339762dbd0efd4fc384784976ac))

- Add Entra ID (RDS AAD) authentication behind the `entra-auth` feature: the `entra` module acquires proof-of-possession tokens and `ConfigBuilder::with_entra_auth` uses them, with strict TLS validation and no CredSSP ([#2248](https://github.com/Devolutions/IronRDP/issues/2248)) ([c790e6d4f2](https://github.com/Devolutions/IronRDP/commit/c790e6d4f2f8bf15ae66b2c29bffeca14ec19ff1))

- Support Azure Virtual Desktop gateway orchestration (`gatewaybrokeringtype:i:1`) with Windows Web Account Manager and OAuth2 token providers (`avd::AvdTokenProvider`, `OAuthAvdTokenProvider`) ([#2247](https://github.com/Devolutions/IronRDP/issues/2247)) ([c58f568711](https://github.com/Devolutions/IronRDP/commit/c58f568711ea30c719812a42607ac978c7513a45))

- Add Remote Credential Guard behind the `remote-guard` feature, with `ConfigBuilder::with_remote_guard_mode` (`RemoteGuardMode`) and the `ironrdp_remote_guard` property ([#2256](https://github.com/Devolutions/IronRDP/issues/2256)) ([376eb8f566](https://github.com/Devolutions/IronRDP/commit/376eb8f56634e5c92d7137886e62ddeb6bbb280f))

- Report the server's connect-time network characteristics as `RdpOutputEvent::NetworkCharacteristics` ([#2437](https://github.com/Devolutions/IronRDP/issues/2437)) ([555f872f0f](https://github.com/Devolutions/IronRDP/commit/555f872f0ff4413c64f4b03bf7c3f4d333e20461))

- Add the `qoiz-zstd` and `qoiz-zrip` features to choose the QOIZ zstd backend; `qoiz` still selects `qoiz-zstd` ([#2477](https://github.com/Devolutions/IronRDP/issues/2477)) ([1e52787582](https://github.com/Devolutions/IronRDP/commit/1e52787582c0c812e66e49997ee2962d39f456db))

- Follow server redirections whose password is encrypted for the target server by reconnecting to it through RDSTLS ([#2498](https://github.com/Devolutions/IronRDP/issues/2498)) ([90d07834c6](https://github.com/Devolutions/IronRDP/commit/90d07834c674981cb35b50ad3e8634cf978825cb))

- Send Language Profile Information PDUs through `RailInputEvent::LanguageImeInfo` when both endpoints support language and IME sync ([#2574](https://github.com/Devolutions/IronRDP/issues/2574)) ([1e2c37e652](https://github.com/Devolutions/IronRDP/commit/1e2c37e652ac1bdebcf7522fe31eaad7938e06b7))

- Present WSLg windows from shared memory behind the Windows-only `wslg` feature when the `wslgsharedmemorypath` property is set ([#2586](https://github.com/Devolutions/IronRDP/issues/2586)) ([49d466eee3](https://github.com/Devolutions/IronRDP/commit/49d466eee357628762abfb5b2863eca1d5f0e3f3))

- Add Restricted Admin Mode with `ConfigBuilder::with_restricted_admin` and the `ironrdp_restricted_admin` property; it requires TLS and CredSSP and rejects Remote Credential Guard and VMConnect ([#2594](https://github.com/Devolutions/IronRDP/issues/2594)) ([3b38869f57](https://github.com/Devolutions/IronRDP/commit/3b38869f57eea47266fad71dd3343729b62a347a))

- Load DVC add-ins by registry name from the `ironrdp_optionaladdin` property, resolved by `addins::resolve_optional_addin` (Windows, `dvc-com-plugin` feature) ([#2585](https://github.com/Devolutions/IronRDP/issues/2585)) ([441669d2c1](https://github.com/Devolutions/IronRDP/commit/441669d2c1472816436be9c6c489e0d151353eec))

- Add `ConfigBuilder::with_vmconnect_framebuffer_redirection` and `with_dvc_plugin_class` ([#2615](https://github.com/Devolutions/IronRDP/issues/2615)) ([1d3503ef1e](https://github.com/Devolutions/IronRDP/commit/1d3503ef1e61dc7ff7d0a9acfb7b179eb9d8c8f7))

### <!-- 2 -->Improvements

- [**breaking**] `RdpOutputEvent::WindowingOrders` carries decoded `ironrdp_pdu::window::WindowingOrder` values instead of raw bytes ([#2195](https://github.com/Devolutions/IronRDP/issues/2195)) ([2bc793ef3f](https://github.com/Devolutions/IronRDP/commit/2bc793ef3f5bb21b4a219175e653a2f65d6f5dac))

- [**breaking**] `ConfigBuilder::with_dvc` takes factories that return a `DvcClientProcessor` instead of a `DvcProcessor` ([#1377](https://github.com/Devolutions/IronRDP/issues/1377)) ([d43ecf9a54](https://github.com/Devolutions/IronRDP/commit/d43ecf9a54363d37e0c485a1e9e73da0d47ae540))

- Use the static virtual channel chunk size the server sends again after a reactivation ([#1622](https://github.com/Devolutions/IronRDP/issues/1622)) ([4e3903fbbe](https://github.com/Devolutions/IronRDP/commit/4e3903fbbef2904505f35e3437a7106807ac5987))

- The `audiomode` property turns local audio playback on for `RedirectToClient` and off for `PlayOnServer` and `Disabled`, and Windows playback handles Wave PDUs from servers older than version 8 ([#1648](https://github.com/Devolutions/IronRDP/issues/1648)) ([2d9a9bf114](https://github.com/Devolutions/IronRDP/commit/2d9a9bf114dcf41a1ddc7343f564bc2e8d1d06db))

- `RailClient` and its event types move to `ironrdp_rail::client`; `ironrdp_client::rail` re-exports them, so existing paths keep working ([#2640](https://github.com/Devolutions/IronRDP/issues/2640)) ([c55dd57dbf](https://github.com/Devolutions/IronRDP/commit/c55dd57dbf5168701a1917bd3dba6da1fd78c90b))

### <!-- 4 -->Bug Fixes

- [**breaking**] Answer dynamic channel requests received on the reliable UDP tunnel on that tunnel, so the graphics pipeline works once Soft-Sync moves it there ([#2008](https://github.com/Devolutions/IronRDP/issues/2008)) ([bfd16a2e55](https://github.com/Devolutions/IronRDP/commit/bfd16a2e5573d4cd6617dd71b2802b4e7b944a59))

- [**breaking**] `AudioMode::PlayOnServer` now plays audio on the remote computer instead of disabling it ([#2527](https://github.com/Devolutions/IronRDP/issues/2527)) ([5eb8c371ba](https://github.com/Devolutions/IronRDP/commit/5eb8c371baf0cd5db9943c1109efa703c6aacce4))

- Fix sessions failing after a Deactivation-Reactivation Sequence when bulk compression is on ([#1474](https://github.com/Devolutions/IronRDP/issues/1474)) ([8fcffb9e8f](https://github.com/Devolutions/IronRDP/commit/8fcffb9e8f1a2c468321c05a56ec96144316c90a))

- Recover from malformed bitmap updates by requesting a full redraw instead of ending the session ([#1521](https://github.com/Devolutions/IronRDP/issues/1521)) ([20e2d414e5](https://github.com/Devolutions/IronRDP/commit/20e2d414e5ac060db25a100ed219f417e19f79b2))

- Send the target port to the RD Gateway instead of always 3389, so non-default ports and VMConnect work through it ([#1710](https://github.com/Devolutions/IronRDP/issues/1710)) ([f43966cade](https://github.com/Devolutions/IronRDP/commit/f43966cadeb460b3bb02625532143d45447ca14a))

- Attach the RDPDR channel with a no-op backend again when no backend factory is available, which restores audio playback on non-Windows clients ([#1791](https://github.com/Devolutions/IronRDP/issues/1791)) ([eb75febca7](https://github.com/Devolutions/IronRDP/commit/eb75febca77946943f2250fe56efb98f4b301dec))

- Create a new AUDIO_INPUT processor each time the server opens the channel, so the microphone keeps working after it is closed and reopened ([#1797](https://github.com/Devolutions/IronRDP/issues/1797)) ([8811eadd17](https://github.com/Devolutions/IronRDP/commit/8811eadd17652082d8d52f3435649c3b7401c89a))

- Don't send a RAIL display change during the handshake, which restarted the server's RemoteApp shell, and handle a server that repeats the RAIL handshake ([#2264](https://github.com/Devolutions/IronRDP/issues/2264)) ([2045dbf70e](https://github.com/Devolutions/IronRDP/commit/2045dbf70ec5cdaff8d330045abf5e64e385505f))

- Honor the RD Gateway's printer redirection policy (`HTTP_TUNNEL_REDIR_DISABLE_PRINTER`) ([#2156](https://github.com/Devolutions/IronRDP/issues/2156)) ([408b86ea91](https://github.com/Devolutions/IronRDP/commit/408b86ea91dc6b953778278ee2ffbd99756688f5))

- DVC pipe proxies accept a channel the server opens again and no longer drop data when the input queue is full ([#2275](https://github.com/Devolutions/IronRDP/issues/2275)) ([a28a57e4f1](https://github.com/Devolutions/IronRDP/commit/a28a57e4f1989ac16bb3d9d9296f1a7bb85147b0))

- Give each graphics pipeline surface its own H.264 decoder from the `H264DecoderFactory` ([#2365](https://github.com/Devolutions/IronRDP/issues/2365)) ([e427425707](https://github.com/Devolutions/IronRDP/commit/e427425707d84c6ce83ae362a84ab65da3881eeb))

- Treat the server closing the connection after a client ShutdownRequest as a graceful disconnect instead of a transport error that started an automatic reconnect ([#2451](https://github.com/Devolutions/IronRDP/issues/2451)) ([7ebc617f4a](https://github.com/Devolutions/IronRDP/commit/7ebc617f4a584b68244d02b4264a276bc37c8a7c))

- Keep audio playback enabled when an embedder attaches its own `rdpsnd` static channel while the built-in `sound` channel is off ([#2449](https://github.com/Devolutions/IronRDP/issues/2449)) ([a3537440fa](https://github.com/Devolutions/IronRDP/commit/a3537440fa387f92e4250c79762d72e28e70b5a8))

- Turning sound off at runtime now sets the audio playback mode to `Disabled`, and `ConfigBuilder::build` always sets `audio_playback_mode` ([#2543](https://github.com/Devolutions/IronRDP/issues/2543)) ([a929f92b13](https://github.com/Devolutions/IronRDP/commit/a929f92b134889739da1365ef83c4a3a9edcead0))

- Don't deliver a pointer update queued before a connection boundary (connection, redirection, resize fallback or termination) after that boundary's event ([#2558](https://github.com/Devolutions/IronRDP/issues/2558)) ([0cba136fa7](https://github.com/Devolutions/IronRDP/commit/0cba136fa7f2fc8b57d64ce733a12fb6b011c924))

- Stop requesting session 0 on Azure Virtual Desktop connections, which the session host refused for non-administrators ([#2701](https://github.com/Devolutions/IronRDP/issues/2701)) ([8cc9adedcf](https://github.com/Devolutions/IronRDP/commit/8cc9adedcfe3afe9ed3a5a12df7b678d8c67e5bc))

### <!-- 6 -->Documentation

- Document the RD Gateway's legacy HTTP fallback and background reauthentication ([#1820](https://github.com/Devolutions/IronRDP/issues/1820)) ([5c7d30e156](https://github.com/Devolutions/IronRDP/commit/5c7d30e15623adf5d6ecadd1ae6433b5a963457b))

### <!-- 7 -->Build

- [**breaking**] Update `reqwest` public dependency to 0.13 ([#2637](https://github.com/Devolutions/IronRDP/issues/2637)) ([2afa8b1421](https://github.com/Devolutions/IronRDP/commit/2afa8b14219f1554fbfbdc12c7a91d54cdc4002e))

- [**breaking**] Update `sspi`, which `ironrdp-connector` re-exports, to 0.24 and `picky` to 7.0.0-rc.31 ([#2699](https://github.com/Devolutions/IronRDP/issues/2699)) ([64e7e5af29](https://github.com/Devolutions/IronRDP/commit/64e7e5af293e117e352512a9243f2941d90226b9))

- [**breaking**] Update `ironrdp-connector` public dependency to 0.13

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-session` public dependency to 0.14

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.11

- [**breaking**] Update `ironrdp-cliprdr` public dependency to 0.9

- Update `ironrdp-rdpeudp-tokio` dependency to 0.3

- Update `ironrdp-tokio` dependency to 0.13



## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-client-v0.1.0)] - 2026-07-10

Initial release.
