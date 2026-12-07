# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cfg-v0.3.0...ironrdp-cfg-v0.4.0)] - 2026-12-07

### <!-- 0 -->Security

- Connect over Hyper-V sockets ([#2584](https://github.com/Devolutions/IronRDP/issues/2584)) ([27b2082e3d](https://github.com/Devolutions/IronRDP/commit/27b2082e3ddfa118bc6fe16042f8ca0835763ea3)) 

  WSLg's RDP server listens on `AF_VSOCK` inside the WSL VM, and msrdc
  reaches it over a Hyper-V socket (`msrdc /v:{VMId}
  /hvsocketserviceid:{ServiceId}`). IronRDP clients had no such transport,
  so they could not connect to WSLg.
  
  ## Changes
  
  - New `Transport::HvSocket` and `TransportKind::HvSocket` (Windows
  only), which connect with `socket2` to a service ID inside the VM that
  the server address names by its VM ID.
  - New `.rdp` keys `hvsocketenabled` and `hvsocketserviceid`, with typed
  accessors in `ironrdp-cfg`. WSLg's own `wslg.rdp` sets
  `hvsocketenabled`. The VM ID and the service ID must both be GUIDs.
  - Like the named-pipe transport, it negotiates standard RDP security
  with no encryption (`PROTOCOL_RDP` / `ENCRYPTION_LEVEL_NONE`), which is
  what the WSLg server accepts over vsock. The connection stays on the
  local machine.
  - It needs no credentials, since WSLGd launches msrdc without any.
  - Server redirection is refused over it, and the ActiveX host rejects
  it.
  - Signed `.rdp` files must cover both keys in `signscope`.
  - `ironrdp-agent connect --hvsocket-service-id GUID` selects it.
  
  ## Tests
  
  In `ironrdp-testsuite-extra/tests/client/config.rs`, starting from
  WSLg's `wslg.rdp` plus the `/v:` and `/hvsocketserviceid:` arguments
  WSLGd adds:
  - the settings select the Hyper-V socket transport to the VM;
  - the Connection Request offers only standard RDP security;
  - no user name or password is required;
  - `hvsocketenabled` without a service ID, and a server address that is
  not a VM ID, are rejected;
  - selecting another transport drops the Hyper-V socket properties;
  - server redirection is rejected.
  
  In `cloud.rs`: a signed `.rdp` file that sets either key outside
  `signscope` is rejected.
  
  Also checked by hand: `ironrdp-agent` connected over a Hyper-V socket to
  WSLg's compositor in the WSL system distro.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------

### <!-- 1 -->Features

- Support AVD gateway orchestration, WAM, and OAuth2 auth ([#2247](https://github.com/Devolutions/IronRDP/issues/2247)) ([c58f568711](https://github.com/Devolutions/IronRDP/commit/c58f568711ea30c719812a42607ac978c7513a45)) 

  Azure Virtual Desktop connections using `gatewaybrokeringtype:i:1`
  negotiate session placement and gateway routing through an HTTPS
  orchestration endpoint (`/api/v2/connections` or
  `/api/arm/v2/connections`) before upgrading to a WebSocket gateway
  transport and authenticating the target session host with Entra RDS AAD
  Proof-of-Possession tokens.
  
  Add AVD gateway orchestration, `WWW-Authenticate: Claims:...` challenge
  parsing, Windows Web Account Manager (`WebAuthenticationCoreManager`)
  silent and interactive token acquisition, and a cross-platform
  `OAuthAvdTokenProvider` supporting silent refresh-token exchange,
  loopback PKCE browser login, OAuth2 device-code fallback, persistent
  per-user refresh-token caching, and refresh-to-PoP host token minting.
  Decode `redirectedServerCert` and `redirectedAuthBlob` payloads, wire
  Shortpath UDP peer endpoints (`GatewayConnectionInfo::udp_peer`),
  preserve `load_balance_info` and `target_certificate` across mid-session
  AVD redirections, and add companion `<rdp_file>.json` `UserName` lookup
  and `--prop KEY:TYPE:VALUE` overrides in `ironrdp-daemon`,
  `ironrdp-agent`, and `ironrdp-viewer`.

- Support Remote Credential Guard over RDPEAR ([#2256](https://github.com/Devolutions/IronRDP/issues/2256)) ([376eb8f566](https://github.com/Devolutions/IronRDP/commit/376eb8f56634e5c92d7137886e62ddeb6bbb280f)) 

  Remote Credential Guard redirects Kerberos and NTLMv2 operations over
  the `Microsoft::Windows::RDS::AuthRedirection` dynamic virtual channel
  (MS-RDPEAR) so TGT keys and password hashes remain client-owned instead
  of delegating credentials through CredSSP `TSTicketCreds`.
  
  Add `ironrdp-rdpear` with `no_std`/`alloc` outer envelope framing,
  strict ASN.1 DER `TSRemoteGuardInnerPacket` codecs, and portable NDR32
  type-serialization codecs for all 23 MS-RDPEAR Kerberos and NTLM
  request/response calls under both the published IDL profile and the
  Windows-native wire profile. Bound inbound static and dynamic channel
  reassembly before fragment retention via
  `SvcProcessor::max_message_size`, `DvcProcessor::max_message_size`, and
  `DrdynvcClient::with_max_transport_message_size`.
  
  Wire the opt-in `remote-guard` feature through `ironrdp-connector`, the
  async/blocking/Tokio drivers, `ironrdp-cfg`, `ironrdp-client`,
  `ironrdp-daemon`, and `ironrdp-agent` (`--remote-guard` and
  `ironrdp_remote_guard` with `Disabled`, `Negotiate`, `Ntlm`, and
  `Kerberos` modes) backed by `sspi` 0.23.1. RCG requires `HYBRID` or
  `HYBRID_EX` with `REDIRECTED_AUTHENTICATION_MODE_SUPPORTED`, strict TLS
  validation, and a completed CredSSP context handoff, and omits
  passwords, smart-card PINs, and auto-reconnect cookies from Client Info.

- Present WSLg windows from shared memory ([#2586](https://github.com/Devolutions/IronRDP/issues/2586)) ([49d466eee3](https://github.com/Devolutions/IronRDP/commit/49d466eee357628762abfb5b2863eca1d5f0e3f3)) 

  WSLg's compositor draws each Linux window into a shared memory buffer
  and presents it over the RemoteApp graphics redirection channel
  (`ironrdp-gfxredir`, added in #2579). msrdc maps those buffers by
  section name inside the object directory WSLGd passes as
  `/wslgsharedmemorypath:`. When that shared memory is set up, the
  compositor waits for the channel before it shows any window, so a client
  without the channel shows no Linux windows at all.
  
  ## Changes
  
  - New `wslgsharedmemorypath` property, with typed accessors in
  `ironrdp-cfg`.
  - New `wslg` feature of `ironrdp-client` (Windows only, included in
  `all`; `ironrdp-gfxredir` is a Windows-only dependency). A RemoteApp
  session that sets the property opens the graphics redirection channel.
  - `SharedMemoryPresenter` maps each pool's section read-only with
  `OpenFileMappingW` and presents window content as
  `RdpOutputEvent::WindowSurfaceUpdates`, the event that surface-mapped
  RemoteApp windows already use. Each update goes to the session loop's
  deferred output flush, because a presentation is acknowledged at once
  and an idle window sends nothing more: a full output queue must not drop
  it.
  - Signed `.rdp` files must cover `wslgsharedmemorypath` in `signscope`.
  - `ironrdp-agent connect --wslg-shared-memory-path DIRECTORY` sets the
  property, and the Windows daemon is built with `wslg`.
  
  ## Tests
  
  - `cloud.rs`: a signed `.rdp` file that sets `wslgsharedmemorypath`
  outside `signscope` is rejected.
  - The channel itself is covered by the `ironrdp-gfxredir` tests from
  #2579, including server input that must not crash the client.
  - Mapping real sections needs a WSLg VM, so the presenter has no
  automated test.
  
  Also checked by hand: with this flag, WSLg's compositor presented Linux
  windows to `ironrdp-agent` from shared memory. Without it, the
  compositor presented none. Daemon screenshots show these windows,
  composed like other RemoteApp window surfaces since #2588.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------

- Support Restricted Admin Mode ([#2594](https://github.com/Devolutions/IronRDP/issues/2594)) ([3b38869f57](https://github.com/Devolutions/IronRDP/commit/3b38869f57eea47266fad71dd3343729b62a347a)) 

  Adds client support for Restricted Admin Mode ([MS-RDPBCGR] 2.2.1.1.1,
  [MS-CSSP] 2.2.1.2.1): CredSSP authenticates the user, but no reusable
  credential is delegated, so the remote session logs on as the target
  computer's network identity.
  
  ## What changed
  
  - **Connector**: `ClientConnector::with_restricted_admin()` requests
  `RESTRICTED_ADMIN_MODE_REQUIRED` with HYBRID/HYBRID_EX only. The
  connection fails unless the server confirms
  `RESTRICTED_ADMIN_MODE_SUPPORTED` with CredSSP, so a server without RA
  support never receives delegated credentials as a fallback.
  - **CredSSP**: `CredsspSequence::init_for_connector` selects sspi's
  `CredSspMode::CredentialLess` (empty `TSPasswordCreds`) when the
  connector requires RA. `complete_credssp` rejects a sequence whose mode
  does not match the connector. NTLM and Kerberos are both allowed, unlike
  Remote Credential Guard.
  - **Client Info PDU**: no password, `PASSWORD_IS_SC_PIN` flag or
  redirection password cookie, as with RCG.
  - **Exclusions**: RA cannot be combined with Remote Credential Guard,
  RDS AAD authentication or RDSTLS redirection; enabling one after the
  other is caught at negotiation.
  - **Configuration**: new `ironrdp_restricted_admin` property (Windows
  `.rdp` files have no key for this; mstsc only has `/restrictedAdmin`),
  `ConfigBuilder::with_restricted_admin(bool)` in ironrdp-client (requires
  TLS + CredSSP, rejects RCG and VMConnect), and `--restricted-admin` in
  ironrdp-agent (daemon backend only; conflicts with `--remote-guard`).
  
  ## Testing
  
  - New connector tests in
  `ironrdp-testsuite-core/tests/connector/restricted_admin.rs`:
  negotiation flags, fail-closed confirm handling, exclusions, CredSSP
  mode selection, and a Client Info PDU check that the secret never
  appears on the wire.
  - Agent CLI tests for the flag, the RCG conflict and the ActiveX
  rejection.
  - Workspace clippy clean with and without `remote-guard`; existing RCG
  and testsuite-extra tests pass.
  - Live: `ironrdp-agent connect --restricted-admin` to a Windows host
  with RA enabled negotiated `RESTRICTED_ADMIN_MODE_SUPPORTED` over
  HYBRID_EX, completed NTLM CredSSP with empty delegated credentials, and
  reached the desktop with no password in the Client Info PDU.
  
  ## Not included
  
  The ActiveX `RestrictedLogon` extended property remains unsupported.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------

- Load client add-ins by name ([#2585](https://github.com/Devolutions/IronRDP/issues/2585)) ([441669d2c1](https://github.com/Devolutions/IronRDP/commit/441669d2c1472816436be9c6c489e0d151353eec)) 

  `mstsc /plugin:NAME` and `msrdc /plugin:NAME` load a dynamic virtual
  channel add-in by name. The name is a registry key under
  `Software\Microsoft\Terminal Server Client\Default\OptionalAddIns` whose
  `Name` value is the DLL path. WSLg loads its start-menu plugin this way,
  as `WSLDVC_PACKAGE`. IronRDP clients could only take DLL paths
  (`ironrdp_dvcplugin`).
  
  ## Changes
  
  - New `ironrdp_optionaladdin` property: comma-separated add-in names,
  with typed accessors in `ironrdp-cfg`.
  - `ironrdp_client::addins::resolve_optional_addin` (Windows,
  `dvc-com-plugin` feature) reads the key's `Name` value for the current
  user, then for the machine. It rejects names that contain a backslash,
  which would reach a different key.
  - The client configuration loads each resolved add-in the same way as an
  `ironrdp_dvcplugin` path, and skips unregistered names with a warning.
  - Signed `.rdp` files must cover `ironrdp_optionaladdin` in `signscope`,
  like `ironrdp_dvcplugin`.
  - `ironrdp-agent connect --plugin NAME` (repeatable) adds names to the
  property.
  - The `dvc-com-plugin` feature now enables the `windows` dependency it
  needs, with `Win32_System_Registry`.
  
  ## Tests
  
  - `ironrdp-testsuite-core/tests/cfg.rs`: the property splits on commas
  and skips empty names.
  - `ironrdp-testsuite-extra/tests/client/addins.rs` (Windows): a name
  with a backslash is rejected, and the error for an unregistered name
  includes that name.
  - `cloud.rs`: a signed `.rdp` file that sets `ironrdp_optionaladdin`
  outside `signscope` is rejected.
  
  Also checked by hand: `ironrdp-agent connect --plugin WSLDVC_PACKAGE`
  loaded WSLg's start-menu plugin from its registry entry.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------

- Report the keyboard layout and accept the local input method ([#2599](https://github.com/Devolutions/IronRDP/issues/2599)) ([3b4c78679d](https://github.com/Devolutions/IronRDP/commit/3b4c78679dbff556f0574a15492ea10448c7a1d0)) 

  Key events carry scan codes, which name keys by their position, so the
  server needs the client's keyboard layout to turn them into characters.
  The viewer advertised layout 0, which leaves servers to guess. WSLg's
  compositor fell back to US English whatever layout the user typed with.
  
  ## Changes
  
  - **Keyboard layout.** On Windows, the viewer advertises the active
  keyboard layout's ID in Client Core Data, as mstsc does. In RemoteApp
  mode, it reports later layout switches in a Language Profile Information
  PDU. It checks for a switch when one of its windows gets focus and
  before each key. RemoteApp sessions advertise
  `TS_RAIL_LEVEL_LANGUAGE_IME_SYNC_SUPPORTED`, which that PDU needs from
  both endpoints ([MS-RDPERP] 2.2.2.10.1).
  - **Local input method.** With the new `ironrdp_localime` property
  (`ironrdp-cfg`: `local_ime`, `set_local_ime`, `clear_local_ime`),
  RemoteApp windows accept the local input method. Its committed text goes
  to the server as Unicode keyboard events, and the keys the input method
  consumes are not sent. Committed text that finds the session input queue
  full waits for room and goes out before any later key. This is for
  servers without an input method of their own, such as WSLg's.
  
  ## Tests
  
  `viewer_remote_app_advertises_language_sync` checks that a RemoteApp
  configuration advertises language sync.
  
  The rest has no automated test: it reads the live keyboard layout and
  winit IME events. To check by hand with WSLg: switch the Windows layout
  (to French AZERTY, for example) and type in a Linux app. Then set
  `ironrdp_localime:i:1` in the .rdp file and type with a Windows IME,
  such as Japanese.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------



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
