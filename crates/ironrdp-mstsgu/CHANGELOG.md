# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-mstsgu-v0.1.0...ironrdp-mstsgu-v0.2.0)] - 2026-12-11

### <!-- 1 -->Features

- Use the `KdcResolution` enum instead of KDC url ([#1987](https://github.com/Devolutions/IronRDP/issues/1987)) ([d23348621a](https://github.com/Devolutions/IronRDP/commit/d23348621a05ee4fcc82de9bffd8806df0e3d789)) 

  This PR adds the `KdcResolution` enum, which specifies how Kerberos
  should resolve the KDC, either by using IAKERB proxy or by connecting
  directly to an external KDC specified by URL.

- Support smart-card and ANY RD Gateway sign-in ([#2617](https://github.com/Devolutions/IronRDP/issues/2617)) ([b07461fd06](https://github.com/Devolutions/IronRDP/commit/b07461fd0687a0d6e3765f9ddb78ae9478e348a9)) 

  Hosts such as Remote Desktop Manager configure the gateway through the
  mstscax credential-source properties, but the control only supported
  password sign-in and rejected other values in the setters, so hosts that
  set the properties in sequence skipped every later setter.
  
  `GatewayCredsSource` now stores every value mstscax accepts (0 through
  6). Password mode (0) uses explicit gateway credentials, shares the RDP
  credentials when `GatewayCredSharing` is 1, or prompts when it is 0.
  Smart-card mode (1) shows the Windows smart-card prompt and signs in
  through the native Windows smart-card provider using the certificate's
  UPN and PIN. ANY mode (4) behaves like password mode, but its prompt
  offers every Windows credential provider, so the user can choose a
  password or a smart card. Sources 2, 3, 5 and 6 fail at connect with
  `E_NOTIMPL`. `GatewayProfileUsageMethod` stores 0 and 1 like mstscax,
  but gateway profiles are not read.
  
  `ironrdp-client` passes smart-card gateway credentials to the MS-TSGU
  transport. Gateway smart-card Kerberos no longer pins an empty KDC URL
  when `SSPI_KDC_URL` is unset: sspi now finds the KDC from the
  environment, the Windows Kerberos domain registry, or DNS SRV records.
  
  `GatewayEncryptedAuthCookie`, its size and gateway KDC proxy remain
  unsupported.

### <!-- 5 -->Performance

- Disable Nagle on gateway sockets ([#2302](https://github.com/Devolutions/IronRDP/issues/2302)) ([bc3c09f6d4](https://github.com/Devolutions/IronRDP/commit/bc3c09f6d48541503ecc604bf3f9a72d42a7f809)) 

  Set TCP_NODELAY before TLS and proxy negotiation on gateway sockets so
  small writes are not held by Nagle buffering. Share the connector across
  direct and proxied RPCH/HTTP connections, matching the existing AVD and
  RDCleanPath socket policy.
  
  Propagate socket-option failures. Disabling this buffering can increase
  the number of small TCP packets.
  
  Add a loopback regression for numeric and hostname endpoints, and run it
  from the standard CI test commands.

### <!-- 7 -->Build

- [**breaking**] Update sspi to 0.24 and picky to rc.31 ([#2699](https://github.com/Devolutions/IronRDP/issues/2699)) ([64e7e5af29](https://github.com/Devolutions/IronRDP/commit/64e7e5af293e117e352512a9243f2941d90226b9)) 

  Updates `sspi` from 0.23.1 to 0.24.0 and the dependencies it requires to
  match: `picky` `=7.0.0-rc.31`, `picky-asn1-x509` 0.16 and (transitively)
  `winscard` 0.5.
  
  sspi 0.24.0 redacts secrets from logs, validates KDC certificates during
  smart-card logon, discovers and fails over between multiple KDCs, and
  corrects several Kerberos details to follow RFC 4120. See the [sspi
  0.24.0
  changelog](https://github.com/Devolutions/sspi-rs/blob/sspi-v0.24.0/CHANGELOG.md).
  
  Adapting to its breaking changes:
  
  - Secret-bearing values use `secrecy` 0.10 instead of `sspi::Secret`:
  RCG unwrapping and the native CredSSP decryptor now return
  `SecretSlice<u8>`, and passwords are read through `ExposeSecret`.
  `secrecy` is added where those values are handled (`ironrdp-acceptor`,
  `ironrdp-connector` under `remote-guard`, `ironrdp-termsrv` and the test
  suites).
  - `KerberosConfig` and `NegotiateConfig` are `#[non_exhaustive]`, so
  they are built through their constructors.
  - `SmartCardIdentity` gains `ca_cert`. It is `None` in both the
  connector and the gateway, so sspi checks the KDC certificate against
  the system trust store and logs a warning instead of failing when the
  store does not vouch for it.
  - Credential types no longer implement `PartialEq`, so tests compare the
  username and the exposed password separately.
  
  `ironrdp-connector` re-exports `sspi` publicly, so this is a breaking
  change for its consumers.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)



## [[0.1.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-mstsgu-v0.0.2...ironrdp-mstsgu-v0.1.0)] - 2026-10-27

### <!-- 7 -->Build

- Declare `ironrdp-error` as a public dependency, since the `GwClient` methods return its `Error<GwErrorKind>` ([#2213](https://github.com/Devolutions/IronRDP/issues/2213)) ([405e6576ba](https://github.com/Devolutions/IronRDP/commit/405e6576bac7c64b04efc8a0d00beeecdc648356))



## [[0.0.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-mstsgu-v0.0.1...ironrdp-mstsgu-v0.0.2)] - 2026-10-23

### <!-- 1 -->Features

- Authenticate the gateway HTTP upgrade with Negotiate (Kerberos with NTLM fallback), NTLM or Basic, following the gateway's challenge ([#1715](https://github.com/Devolutions/IronRDP/issues/1715)) ([476b897129](https://github.com/Devolutions/IronRDP/commit/476b897129634c7f39d5679a80265258d506c1d3))

- [**breaking**] Add `GwConnectTarget::smart_card`, `GwSmartCardCredentials` and the `smartcard` feature for Kerberos PKINIT smart-card authentication over HTTP Negotiate ([#1741](https://github.com/Devolutions/IronRDP/issues/1741)) ([761dae12b0](https://github.com/Devolutions/IronRDP/commit/761dae12b0128be0f9bae52ca59eae8a0ba0b02f))

- Negotiate MS-TSGU NTLM extended authentication when the gateway requires it, reauthenticate the session without interrupting application data, and report the method through `GwClient::session_authentication` or, when unsupported, `GwErrorKind::UnsupportedExtendedAuthentication` ([#1802](https://github.com/Devolutions/IronRDP/issues/1802)) ([8649c7c69d](https://github.com/Devolutions/IronRDP/commit/8649c7c69db5279c2ab61116179c1cc3994aed81)) ([#1841](https://github.com/Devolutions/IronRDP/issues/1841)) ([c4533fee9c](https://github.com/Devolutions/IronRDP/commit/c4533fee9c45ce01ee456556857faca9e5e9c698))

- Add RDG-UDP PDU codecs (`ConnectPkt`, `ConnectPktResp`, `DataPkt`, `DiscPkt`, `UdpCorrelationInfo`) with the `fragment_connect_pkt` and `encode_connect_request` helpers, without opening a UDP side channel ([#1718](https://github.com/Devolutions/IronRDP/issues/1718)) ([5c6a28d2a5](https://github.com/Devolutions/IronRDP/commit/5c6a28d2a5e8ad38010998bbe2ce14f9a9f0687e))

- Add `GwTunnelPolicy` and `GwClient::tunnel_policy` to expose the redirection flags, idle timeout and SoH response from tunnel authorization, without enforcing them ([#1730](https://github.com/Devolutions/IronRDP/issues/1730)) ([6d4e78b1af](https://github.com/Devolutions/IronRDP/commit/6d4e78b1afe8a7895f1abd4cfa92f7d232ff7a6b))

- Fall back to the dual HTTP transport when the gateway does not upgrade to WebSocket ([#1752](https://github.com/Devolutions/IronRDP/issues/1752)) ([6e56bd73e4](https://github.com/Devolutions/IronRDP/commit/6e56bd73e45e50a7ef3484187309238ee0747c3a))

- Add `GwClient::connect_with_consent`, `GwClient::connect_with_port_and_consent` and `GwConsentCallback` to accept or decline a gateway consent message, which is otherwise accepted ([#1762](https://github.com/Devolutions/IronRDP/issues/1762)) ([d219ddbe16](https://github.com/Devolutions/IronRDP/commit/d219ddbe1664cf6d60d96a4bbb40d760d09e16c8))

- Report the HRESULT a gateway returns during control setup as `GwErrorKind::GatewayCode` ([#1774](https://github.com/Devolutions/IronRDP/issues/1774)) ([d4369f86db](https://github.com/Devolutions/IronRDP/commit/d4369f86db31a62e4d4457c68e7a9c1acbb391ee))

- Add `GwClient::connect_with_certificate_validation` and `GwClient::connect_with_port_and_certificate_validation` to apply a certificate-validation policy and callback to gateway HTTPS connections, while the other `connect` methods keep accepting any certificate ([#1775](https://github.com/Devolutions/IronRDP/issues/1775)) ([312d4466e7](https://github.com/Devolutions/IronRDP/commit/312d4466e7cae15d45c73a4ffcb4ae730d5e6a30))

- Route gateway HTTPS connections through the HTTP CONNECT or SOCKS5 proxy configured by `HTTPS_PROXY` and `NO_PROXY` ([#1776](https://github.com/Devolutions/IronRDP/issues/1776)) ([4222f49d07](https://github.com/Devolutions/IronRDP/commit/4222f49d07410c52b43d085f504e24b1acbb0bbd))

- Add `RpchStream` and `RpchClient`, an opt-in RPC-over-HTTP gateway transport with NTLM authentication and RPC packet integrity ([#2202](https://github.com/Devolutions/IronRDP/issues/2202)) ([57fa394306](https://github.com/Devolutions/IronRDP/commit/57fa39430616e4d6a846dd6801861ef22818e20f))

### <!-- 4 -->Bug Fixes

- Report end-of-stream when the gateway closes the tunnel, instead of panicking or hanging on the next read ([#1709](https://github.com/Devolutions/IronRDP/issues/1709)) ([8bd50100f5](https://github.com/Devolutions/IronRDP/commit/8bd50100f51d8fe2195e0bd4f2fd3d4f1f4bdfb6))

- Forward target ports other than 3389, such as 2179 for Hyper-V VMConnect, through the new `GwClient::connect_with_port`; `GwClient::connect` keeps presenting port 3389 ([#1710](https://github.com/Devolutions/IronRDP/issues/1710)) ([f43966cade](https://github.com/Devolutions/IronRDP/commit/f43966cadeb460b3bb02625532143d45447ca14a))

- Answer a gateway channel close and end the tunnel instead of ignoring the packet ([#1723](https://github.com/Devolutions/IronRDP/issues/1723)) ([e583e3a1bb](https://github.com/Devolutions/IronRDP/commit/e583e3a1bb59b76624b1c25d7155890b29b0f14f))

- Let `GwClient` write-side shutdown complete even when inbound delivery is blocked ([#1717](https://github.com/Devolutions/IronRDP/issues/1717)) ([01aa50bedf](https://github.com/Devolutions/IronRDP/commit/01aa50bedf60b73ed1c681989f399e81b4469b49))

- Connect to port 443 when the gateway endpoint has no port ([#1823](https://github.com/Devolutions/IronRDP/issues/1823)) ([29c96f221a](https://github.com/Devolutions/IronRDP/commit/29c96f221afeb6e57b18a87d70c9544243d2ff2d))

### <!-- 7 -->Build

- Raise the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-tls` public dependency to 0.3

## [[0.0.1](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-mstsgu-v0.0.1)] - 2026-07-10

Initial release.
