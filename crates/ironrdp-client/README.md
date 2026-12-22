# IronRDP client

Reusable RDP client engine library built on top of the IronRDP crates suite.

This crate is **library-only**: it exposes the `Config`, the `RdpClient`
runtime, input/output event types, the WebSocket transport, and the session driver. It is
consumed by `ironrdp-viewer` (the portable GUI client binary) and by any other embedder
(for example, a headless agent).

Like Windows App, the client gives each connection 900 seconds from the moment its transport connects to complete the connection sequence, and fails it with an error naming the step still running when they elapse.
Unlike Windows App, it does not bound name resolution, TCP connects or the gateway setup by default.
The error's source is an `rdp::ConnectionTimeout` carrying 264, the disconnect reason Windows App reports; an embedder that wants that reason reads it from the source.
`ConfigBuilder::with_connection_timeout` changes the timeout, and `PROTOCOL.md`, next to this README in the repository, records the Windows App behavior it follows.

By default, direct TCP connections dial the server named by `ConfigBuilder::with_destination`.
Use `ConfigBuilder::with_initial_tcp_destination` to dial a different host and port without changing the server name TLS and CredSSP authenticate.
A token-only redirect keeps the current route and identity.
A redirect with replacement hosts changes the route and uses the target name for authentication when supplied.
Automatic reconnect keeps that route unless a one-use RDSTLS password requires returning to the original broker.

The optional `udp` feature enables reliable RDP-UDP2 multitransport for direct enhanced-security connections.
Opt in with `ConfigBuilder::with_udp_transport(true)`.

The optional `nano` feature runs a direct connection over the UDP side of a Nano TCP/UDP channel bridge named by the `ironrdp_nano_bridge:s:<host>:<port>` property, falling back to TCP when the bridge does not open.
With the `avd-nano` feature, `ironrdp_nano_transport:i:1` advertises the Nano transport capability during Azure Virtual Desktop orchestration and repeats the orchestration without it if the service selects it.
The `nano-side` feature, opted into with `ironrdp_nano_side_transport:i:1`, opens an MS-RDPEMT tunnel over the AVD Nano side transport beside a gateway connection when the session host's multitransport request carries an ICE description.
Both properties are experimental: they follow a reading of the Windows App and session host binaries, and no Azure Virtual Desktop session host or service was reached with them.
The side transport may spend up to 30 seconds per step in the background before the session stays on the gateway.
None of these paths are tested against a Microsoft session host or bridge.
The client negotiates Soft-Sync and routes only selected dynamic channels over reliable UDP.
Bootstrap failures and sideband loss before channel migration disable UDP and continue over TCP.
After Soft-Sync migrates a channel, sideband loss ends the connection so automatic reconnect can create fresh security, cookie, correlation, and socket state.
Gateway, RDCleanPath, named-pipe, Hyper-V VM Connect, and standard RDP security transports are TCP-only; `prefer_direct` may use UDP only for its direct attempt.
Legacy RDP-UDP v1/v2 data transfer and lossy RDP-UDP-L are not supported.

The library is winit-agnostic. Output events are emitted on a bounded
`tokio::sync::mpsc::Sender<RdpOutputEvent>` channel: the embedder is responsible
for consuming them and dispatching them to whatever event loop or runtime it wishes.

Enable `parallel-graphics` to decode large RemoteFX Progressive updates on the session thread and up to two reusable workers.
Sessions in the same process share the workers.
Use `ConfigBuilder::with_parallel_graphics(false)` to keep a particular session on its own thread.
When startup fails or only one CPU is available, the next large update after 30 seconds can try again.
Small updates and batches that find the workers busy run on the session thread, as do updates when the pool cannot start.
The decoder reports the first failing block in wire order, but with an executor the other tiles in that region can advance even when one block fails.

The optional `entra-auth` feature provides an experimental implementation of the [MS-RDPBCGR] RDS AAD authorization-code and proof-of-possession flow.
Call `EntraAuthorization::begin(client_id, redirect_uri, resource)` with an application client ID you are authorized to use and its registered redirect URI; there are no first-party registration defaults.
The method returns a browser URL; the embedder must capture the `form_post` response at its redirect URI and pass the authorization code and state to `complete`.
An app registration and redirect URI alone do not establish permission to obtain RDP resource tokens; third-party registration acceptance has not been verified.
Attach the resulting `EntraAuthSession` with `ConfigBuilder::with_entra_auth` to authenticate the RDP session using RDS AAD over strictly validated TLS, without a CredSSP or password fallback.
The high-level client supports direct and RDS Gateway transports for Entra authentication; it rejects RDCleanPath because that path does not validate the RDP server's TLS certificate.
Entra authentication also rejects certificate-validation override callbacks.
Certificate validation uses platform trust and the server's DNS name; Entra P2P certificate validation using tenant roots and a device ID is not implemented.
The embedder owns browser UI and must choose the target host name or device ID that matches the RDP server.

With `entra-auth`, `ConfigBuilder::with_interactive_entra_auth` or the `.rdp` property `redirectwebsignin` also enables web sign-in redirection, the undocumented `Microsoft::Windows::RDS::WebSignInRedirection` dynamic channel that Windows App 2.0.1485.0 named `Microsoft::Windows::RDS::InteractiveEntraAuth`, which Windows App leaves off by default.
Like the other channel setters, `with_interactive_entra_auth` writes the property it stands for, so `Config::properties` reports `redirectwebsignin` as set.
Through it, the session host asks for a fresh Entra sign-in during the session: the client runs TLS inside the channel, reads the host's Entra device ID from its certificate's common name, and raises `RdpOutputEvent::InteractiveEntraAuthRequested`.
The embedder answers with an `EntraAuthSession` for that device and the tenant's DER-encoded Entra P2P root certificates; the host certificate must be issued by one of those roots before the RDS AAD exchange runs inside the channel.
The interactive Entra authentication section of `crates/ironrdp-w365/PROTOCOL.md` describes the exchange.
The channel follows the Windows App 2.0.1485.0 and 2.0.1747.0 clients and has not been verified against a live session host.
This flow uses Microsoft's documented public-cloud authority and requires a new authorization flow after the access token expires.
When combined with `gateway`, `gatewaybrokeringtype:i:1` enables Azure Virtual Desktop orchestration over WebSocket, acquiring gateway and session-host PoP tokens through Windows Web Account Manager on Windows, `OAuthAvdTokenProvider` (loopback PKCE, device code, and refresh-token cache) across platforms, or a custom `AvdTokenProvider` set with `ConfigBuilder::with_avd_token_provider`.
Live Entra host interoperability has not been verified.

With the `avd-directstream` feature, `ironrdp_avd_directstream:i:1` advertises DirectStream during Azure Virtual Desktop orchestration, with a fresh DTLS certificate the service pins.
When the service selects it, the client signals the session through the Microsoft calling service, opens a data channel over ICE and pinned DTLS, and runs RDP over it.
By default any DirectStream failure falls back to the gateway, which Windows App does not do.
`ConfigBuilder::with_direct_stream_gateway_fallback(false)` ends the connection instead, as Windows App does, with an error whose source is the `ironrdp_directstream_tokio::ConnectFailure` carrying the Windows App disconnect reason: 516 when the 180-second connection timeout runs out, 527 when the connect budget does, and the mapping of the call end's result when the calling service ends the call.
When the calling service ends the call or its conversation after the data channel opened, including after a reconnection of the Trouter WebSocket, the session ends without reconnecting, with an error whose source is the `ironrdp_directstream_tokio::SessionTerminated` carrying the disconnect reason, as Windows App ends it.
The optional `dsgfx` feature receives the video of such a session, selected with `ConfigBuilder::with_direct_stream_graphics` or the `.rdp` property `ironrdp_avd_directstream_media:i:1`.
It registers the `Microsoft::Windows::RDS::DsGfx` channel, decodes the H.264 video with the configured H.264 decoder, and paints each stream's latest picture into the session image at the rectangle the server gives it.
Both follow a reading of the Windows App client, described in `crates/ironrdp-directstream/PROTOCOL.md`, and have not been verified against the calling service or a live session host.

TLS peer-certificate validation remains disabled by default for compatibility with
existing deployments. `ConfigBuilder` exposes an explicit
`CertificateValidation::Strict` policy for callers that require platform-root and
server-name validation.

Cloud PC, AVD feed, and Entra HTTP requests use platform-root validation and the client's selected TLS backend.

The experimental `remote-guard` feature forwards [Remote Credential Guard][rcg-build] through the Tokio and async drivers.
Select `ConfigBuilder::with_remote_guard_mode` with `RemoteGuardMode::Negotiate`, `Ntlm`, or `Kerberos` from `ironrdp_client::config`, and explicitly select strict TLS validation.
All modes require Kerberos for initial authentication; the mode mirrors CredSSP package selection, with `Negotiate` permitting both Kerberos and outbound NTLMv2 redirection and the other two restricting redirection to one package.
The client retains the CredSSP context and registers MS-RDPEAR on its existing DRDYNVC carrier.
Without an explicit Kerberos configuration, RCG enables DNS KDC discovery using the configured client computer name.
The account realm must be DNS-resolvable; SAM/NetBIOS identities require an explicit KDC URL.
Unsupported builds, invalid policies, insecure transports, RDCleanPath, VMConnect, and automatic reconnect fail rather than downgrading authentication.
The feature is off by default and is not included in `all`.

On Windows, enable `native-sspi` to make Windows SSPI the default for CredSSP and RD Gateway authentication.
Otherwise the client uses the `sspi` crate.
The feature is off by default and is not included in `all`.
To override the default per connection, pass `SspiBackend::Sspi` or `SspiBackend::Windows` to `ConfigBuilder::with_sspi_backend`.
Windows uses its own NTLM and Kerberos implementations and locates the KDC itself, ignoring KDC URLs, KDC proxy settings and IAKerb.
Smart cards require a Windows minidriver.
Use `SspiBackend::Sspi` for emulated smart cards or Remote Credential Guard.

HTTP RD Gateway authentication carries the channel binding of the gateway's TLS certificate.
Call `ConfigBuilder::with_gateway_channel_binding(false)` only when a proxy terminates TLS with its own certificate in front of the gateway; the gateway must then accept a sign-in without a binding.

The optional `camera` feature enables MS-RDPECAM camera redirection, selected with `ConfigBuilder::with_cameras` or the `camerastoredirect` `.rdp` property.
Capture uses Media Foundation and is only available on Windows; cameras attached or removed during the session are advertised or withdrawn as they come and go.
Raw camera frames are encoded to H.264 unless the camera produces H.264 or MJPEG itself or `CameraConfig::encode_video` is off.

The graphics pipeline (MS-RDPEGFX) and video optimized remoting share one H.264 decoder: on Windows the one shipped with Windows, through Media Foundation; the `openh264` feature switches the default to a decoder built from the bundled OpenH264 sources, which is the only default elsewhere. `ConfigBuilder::with_h264_decoder` replaces it, or removes it with `None`. The graphics pipeline's decoder starts during the connection sequence and is awaited when the graphics channel opens, so a slow decoder start does not delay connecting; if it fails, no AVC capability set is advertised.
Each further surface sending H.264 gets its own decoder when its first update arrives, created on the thread processing the channel.
With a decoder, the graphics pipeline is advertised by default with capability versions 10.7 down to 10 (AVC444 and AVC444v2), 8.1 (AVC420) and 8; `ConfigBuilder::with_graphics_pipeline(false)` or the `ironrdp_egfx:i:0` `.rdp` property opts out, as mstsc has no `.rdp` key for it. Without a decoder the graphics pipeline is off unless enabled the same way, and then only offers the codecs that need no H.264 decoder.

The Client Info PDU carries the local time zone, so a server with time zone redirection enabled shows the local time in the session.
On Windows it comes from `GetDynamicTimeZoneInformation`; elsewhere from `TZ` or `/etc/localtime`, mapped to the Windows time zone through the Unicode CLDR table.
The Windows time zone key name is sent too when the server supports Dynamic DST.
`ConfigBuilder::with_time_zone` sets another time zone, and `ConfigBuilder::with_local_time_zone(false)` or the `ironrdp_timezone_redirection:i:0` `.rdp` property sends UTC instead.

The optional `video` feature accepts MS-RDPEVOR video optimized remoting and MS-RDPEGT geometry tracking when the H.264 decoder is available. Without a decoder, or with `videoplaybackmode:i:0` as in mstsc, the client keeps declining these channels.
Windows servers only keep the video channels open when the graphics pipeline is enabled.
Decoded pictures are shown at their presentation time, scaled and clipped to the tracked geometry, and composited into the framebuffer like graphics pipeline updates.

The optional `telemetry` feature answers the MS-RDPET telemetry channel with one report per connection: the milliseconds from initiating the connection to opening the graphics pipeline channel and to receiving its first message.
It is off by default; `ConfigBuilder::with_telemetry(true)` enables it.

When the `gateway` feature is enabled, `Transport::Gateway` uses the MS-TSGU HTTPS WebSocket transport and falls back to legacy dual-channel HTTP when necessary.
It handles `HTTP_REAUTH_MESSAGE` through a short-lived background reauthentication transport without disrupting the active data transport.
Select `TransportKind::GatewayRpch` explicitly to use the authenticated MS-RPCH v2 and TS Proxy stream.
RPCH verifies RPC packet integrity independently of TLS and HTTP authentication; the legacy gateway selection remains the default, and neither transport falls back to unsigned RPC.
The RPCH stream recycles IN and OUT channels, keeps load-balancer cookies and watches the IN channel for gateway errors.
It accepts gateway consent messages, logs service messages and answers reauthentication on a separate authenticated connection.
Gateway UDP/DTLS remains unsupported.
An RPCH session through one Windows RD Gateway has been tested, including IN-channel recycling with a reduced channel lifetime.
Dedicated TCP-channel tests through that gateway also verified OUT-channel recycling, consent and service messages, and repeated reauthentication during a 1.25 GiB transfer.

The optional `usb` feature redirects local USB devices over MS-RDPEUSB (URBDRC) with the nusb backend from [`ironrdp-rdpeusb-native`](../ironrdp-rdpeusb-native).
Select devices with `ConfigBuilder::with_usb_redirection` or the `.rdp` `usbdevicestoredirect` property.
On Windows, only devices bound to the WinUSB driver can be redirected; see that crate for the coverage limits on each platform.
Through an RD Gateway, USB redirection follows the gateway's Plug and Play device-redirection policy.

The optional `pnp` feature redirects Plug and Play devices over MS-RDPEPNP with [`ironrdp-rdpepnp`](../ironrdp-rdpepnp).
No native backend exists: the embedder passes the device descriptions and a `PnpBackend` factory to `ConfigBuilder::with_pnp_redirection`.

The optional `audio-endpoints` feature registers the audio endpoint redirection channels (`RDPAUDIO_DEVICE_ENUMERATOR`, `RDPAUDIO_OUTPUT_DATA` and `RDPAUDIO_INPUT_DATA`) from [`ironrdp-rdpaudio`](../ironrdp-rdpaudio), through which the server plays and records on several local devices at once.
It is off by default; `ConfigBuilder::with_audio_endpoint_redirection` or the `ironrdp_redirectmultipleaudiodevices:i:1` `.rdp` property enables it, and `with_sync_server_default_audio_device` or `ironrdp_syncserverdefaultaudiodevice:i:1` remembers the default device the server picks.
Each data channel gets its own playback or capture backend from [`ironrdp-rdpsnd-native`](../ironrdp-rdpsnd-native), which switches to the device the server selects.
The optional `twain` feature redirects a TWAIN scanner over `Microsoft::Windows::RDS::TWAINRedirection` with [`ironrdp-rdptwain-native`](../ironrdp-rdptwain-native), turned on with `ConfigBuilder::with_twain_redirection`.
Windows App has no `.rdp` property for it, only a group policy, so neither does this client.

The optional `tsmf` and `mmr` features decode redirected media on this computer with [`ironrdp-rdpev-native`](../ironrdp-rdpev-native): `tsmf` the MS-RDPEV TSMF video redirection channel, and `mmr` Azure Virtual Desktop multimedia redirection (`com.microsoft.rdc.dvc.mmr.1`).
Both are off by default; `ConfigBuilder::with_tsmf` and `with_multimedia_redirection`, or the `ironrdp_tsmf:i:1` and `ironrdp_multimediaredirection:i:1` `.rdp` properties, enable them.
Media Foundation decodes on Windows, and the pictures are composited into the framebuffer like video optimized remoting's. Elsewhere the channels are not offered, so the server renders the media itself.
WebRTC redirection, which shares the multimedia redirection channel, is answered as unsupported.

The optional `easy-print` feature prints on the redirected printers with Easy Print (MS-RDPEXPS), turned on with `ConfigBuilder::with_easy_print`.
The printers are announced in XPS mode, and each one gets a `TSVCTKT` and an `XPSRD` channel answered by the local driver through the handlers of [`ironrdp-rdpdr-native`](../ironrdp-rdpdr-native).
It works only on Windows, with the printers and RDPDR backend of `WindowsRdpdrBackendFactory`, which prints the XPS jobs.

The optional `rdsext` and `rdsredir` features register Windows App's own RDS channels from [`ironrdp-rdsext`](../ironrdp-rdsext), each off until the configuration turns it on.
With `rdsext`, `ConfigBuilder::with_uia_notify` lets the client tell the session when the user moves to its own controls, `with_named_pipes` shares local pipes with the session, and `with_monitor_configuration` describes the local monitors next to display control; the `.rdp` properties `enablemonitorincrementalupdates`, `enablemonitoredid` and `enablemonitorhdr` set its options.
With `rdsredir`, `with_uri_redirection` or the `.rdp` properties `uriredirection`, `uriallowliststate` and `uriallowlist` let the session host open URIs on this computer within an allow-list, raising `RdpOutputEvent::UriRedirectionRequested`, and `with_remoteapp_aux_redirection` lets a RemoteApp session raise the priority of desktop composition, raising `RdpOutputEvent::PresentationPriorityChanged`.
The optional `teams-webrtc`, `teams-webview` and `teams-slimcore` features offer the Microsoft Teams media optimization channels with [`ironrdp-teamsredir-native`](../ironrdp-teamsredir-native), each enabled with `ConfigBuilder::with_teams`; Windows App has no `.rdp` property for them.
`teams-webrtc` runs the session's Teams calls on this computer with the webrtc-rs stack: media and ICE traffic leave the endpoint directly, and remote video is decoded with the configured H.264 decoder and raised as `RdpOutputEvent::TeamsVideo` events, placed by the MS-RDPEGT geometry tracking channel.
It offers calls no audio devices; the `teams-webrtc-audio` feature adds the local microphones and speakers, through the sound devices.
`teams-webview` hosts the call remoting page in a hidden WebView2 (Windows only), and `teams-slimcore` answers the SlimCore handshake by declining to load SlimCore.
None of the channels has been verified against a live session host.

For the end-user RDP client binary, see [`ironrdp-viewer`](../ironrdp-viewer).

## Cloud discovery and browser handoff

The optional `cloud` feature exposes `cloud::CloudPcClient` for [Graph Cloud PC discovery], [Graph launch details], direct-launch URL builders for [Windows App], AVD RDWeb feed discovery, and PKCS#7 `.rdp` signature verification.
The module does not implement broker allocation, reverse-connect/WebSocket service transport, device bootstrap, or session authentication.

Acquire a delegated Microsoft Graph token with `CloudPC.Read.All` permission through your identity provider, then call `list_page(&token, None)` to discover Cloud PCs attributed to that user.
For a Windows 365 Cloud PC, call `retrieve_launch_detail(&token, &cloud_pc.id)` and open its service-provided `launch_url()` in a supported browser.
The API also reports whether the Cloud PC supports Windows 365 Switch.
The returned URL is browser connection state, not an RDP target or reverse-connect endpoint.
Alternatively, call `cloud_pc.launch_url(tenant_id)` to construct the documented direct-launch URL.
Direct launch requires a provisioned Windows 365 Enterprise or Flex Dedicated Cloud PC.
For AVD desktops and RemoteApps, call `avd_launch_url` with the workspace and resource **object IDs**, obtainable through Azure PowerShell as described in the Windows App documentation.
The resource must be assigned to the user; supply the hosting tenant ID for external identities.

For AVD RDWeb feeds, build the discovery URL with `AvdCloudEnvironment::feed_discovery_url`, call `discover_avd_feeds` and `fetch_avd_workspace_feed` with an RDWeb bearer token, and call `download_avd_rdp_file` or `verify_rdp_signature` to validate the detached PKCS#7 signature and `signscope` sensitive-setting coverage on signed `.rdp` files.
Signature verification loads platform trust anchors through `rustls-native-certs` independently of the HTTP client's selected TLS backend, and skips platform root entries that cannot be decoded as X.509 DER certificates.

Discovery and launch-detail retrieval use only the global Graph endpoint and return one page or launch result per call.
Pass the previous page's `next_link` to request another page, with a fresh token if necessary; callers control cancellation and page limits.
Requests validate TLS against platform roots, reject redirects and off-collection continuations, time out after 30 seconds, and limit each response to 1 MiB.
HTTP errors, including authentication failures and throttling, are returned without automatic retries.
The Graph bearer token is never stored or added to returned launch URLs, and it is **not** an RDP session credential.
Browser authentication is independent of the discovery token.
Live cloud interoperability still requires a licensed tenant, consent, assigned resources, and service access; offline tests do not establish those prerequisites.

[Graph Cloud PC discovery]: https://learn.microsoft.com/graph/api/user-list-cloudpcs?view=graph-rest-1.0
[Graph launch details]: https://learn.microsoft.com/graph/api/cloudpc-retrievecloudpclaunchdetail?view=graph-rest-1.0
[Windows App]: https://learn.microsoft.com/windows-app/direct-launch-urls

This crate is part of the [IronRDP] project.

[IronRDP]: https://github.com/Devolutions/IronRDP
[MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
[rcg-build]: https://docs.rs/ironrdp-connector#experimental-remote-credential-guard
