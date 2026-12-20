# DirectStream transport

No Microsoft Open Specification documents DirectStream, the transport Azure Virtual Desktop can use instead of the RD Gateway or RDP Shortpath to carry an RDP connection.
This note describes the parts IronRDP implements, following the Windows App 2.0.1747.0 client, so the `oracle: reference` markers in their tests have one place to point to.
It also records what is known of the parts IronRDP does not implement, and says where knowledge stops.

## Components

In the Windows App client, three components take part:

- The RDP client control drives orchestration, owns the connection parameters, and adapts the DirectStream data channel to its RDP byte-stream interface.
- The DirectStream library is the Microsoft calling stack (the same family as the Teams and Skype media stack): Entra ID login to the calling service (IC3), call signalling, ICE, TURN, and media transport.
- A small DTLS library exports a C interface over the `dimpl` Rust crate (version 0.7.4, with a CNG crypto provider) and performs the DTLS handshakes of the media transport.

The control reaches the library through four interfaces: a stack (`Start`, `Stop`, `CreateSessionHandler`, `GetClock`, `GenerateDtlsCertificate`), a session handler (`UpdateToken`, `CreateSession`, `SubmitReport`, `RequestReport`, `SetLocalDtlsCertificate`, `UpdateParameters`, and an `OnTokenRequired` callback), a session (`GetSessionResult`, `GetParticipants`, `Accept`, `Start`, `Stop`, `GetStreams`, `CreateStream`), and a media control described in [Media channels](#media-channels).

## Orchestration request

The client adds DirectStream to the protocol configuration it posts to the AVD orchestration endpoint.

At the top level of the orchestration request:

| Field | JSON type | Value |
| --- | --- | --- |
| `directStreamVersion` | number | the `DirectStreamVersion` registry value, or 1 |

Inside the protocol configuration, under `TransportCapabilities`:

| Field | JSON type | Value |
| --- | --- | --- |
| `DirectStream.ProtocolVersion` | number | 3 |
| `DirectStream.ProtocolVersionMin` | number | 3; omitted when 0 |
| `DirectStream.clientCertificate` | string | standard padded Base64 of the client's DTLS certificate (DER) |

The client emits the `DirectStream` entry only when the DirectStream library loaded.
It includes `clientCertificate` when DTLS pinning is enabled; if it cannot encode its certificate, it aborts orchestration because the session must be end-to-end encrypted.
Windows App posts the protocol configuration as a JSON string named `protocolConfigRequestAsJson`.
IronRDP keeps the field name its existing AVD connection already uses and only adds the `DirectStream` entry and `directStreamVersion`.

Windows App also places these settings beside `DirectStream` in the same request; they belong to the legacy RDP transport and IronRDP does not send them: `RDPLegacy.SkipLegacyProtocolSupportedVersion` 3, `EnableClipboardDVC` 1, `EnableRdpDrDVC` 1, and the transport tuning keys `ListenerInSmiles`, `FinPktMode` 2, `EnableSequencerHeader`, `EnableFecMode`, `UseSidebandSmilesOperations`.

## Orchestration response

`protocolConfigResponseAsJson` is a JSON string.
Decoded, its `TransportCapabilities.DirectStream` object selects DirectStream:

| Field | JSON type | Meaning |
| --- | --- | --- |
| `ProtocolVersion` | number | negotiated version; 0 leaves DirectStream disabled |
| `SkipLegacyProtocol` | number | skip-legacy-protocol version |
| `TargetId` | string | the session host's DirectStream endpoint |
| `EnableDirectStreamCapabilitiesCheck` | bool | |
| `EnableDirectStreamIncrementalMonitorUpdates` | bool | |
| `EnableClipboardDVC` | number | nonzero: clipboard over its dynamic channel |
| `EnableRdpDrDVC` | number | nonzero: device redirection over its dynamic channel |
| `serverCertificate` | string | standard padded Base64 of the session host's DTLS certificate (DER) |

A field with another JSON type is ignored and keeps its default (0, false, or absent).
The top-level `directStreamClientSettings` object carries:

| Field | JSON type | Meaning |
| --- | --- | --- |
| `clientMRI` | string | the client's identity in the calling service |
| `avdProperties` | string | an opaque JSON string forwarded with the session start |
| `ic3Ring` | string | the calling service ring |

Selection rules:

- DirectStream is enabled only when `ProtocolVersion` is not 0.
- At version 2 or later the client skips the legacy protocol, at version `SkipLegacyProtocol`, or 2 when that is 0.
- Pinning is in effect when the client sent `clientCertificate` and the version is at least 3.
  Then a missing or empty `serverCertificate` aborts the connection.
- The client stores the result as the connection properties `DirectStreamPeerCertBase64`, `DtlsPinningInEffect`, `ClientMRI`, `TargetId`, `ClientAvdProperties`, `IC3Ring`, `EnableDirectStreamCapabilitiesCheck`, and `EnableMonitorIncrementalUpdates`.

IronRDP additionally rejects a selection without a `TargetId`, which it cannot start a session with.

## Connection sequence

1. Token: the client asks Entra ID for a token using the AVD gateway claims hint, with its `Resource=` element (up to the next `;`) replaced by `Resource=4fe8abb6-4ddf-4e5e-b2f2-d9409f2a9706`.
2. Login: the stack logs in with the `clientMRI`, the token, and a ring.
   The ring is the `IC3Ring` registry value if set, else `ic3Ring` from orchestration, else `ring1`.
3. Session: the client creates a session, sets the expected peer certificate (the DER decoded from `serverCertificate`) when pinning is in effect, registers its callbacks, and starts the session with the `TargetId` and the `avdProperties` string (or none).
4. Connect budget: a timer starts with the session.
   It defaults to 15000 ms; a service flight and a registry value can change it or disable it.
   If the data channel has not opened when it fires, the connection fails.
5. Token refresh: when the stack reports that its token is about to expire, the client acquires a new one and passes it to the stack.
6. Data channel: when the stack reports the data channel open, RDP starts on it.

The login has no timer of its own: `DirectStreamStack::Login` (`rdclientax.dll` `0x180520330`) starts it and returns.
What bounds it is the transport connection timer.
The DirectStream transport's connect method (`0x1803F5FE0`) acquires the token, starts the login (`0x1803F6DE0`), and returns a connection timeout of 180, the same value its gateway path returns.
`TransportStack::DoStartConnect` (`0x1808763E0`) arms the transport's connection timer with it in seconds (`0x180876E40`), and `TSTransportStack::OnConnected` or `OnDisconnected` cancels it, so 180 seconds cover the login, the session start, and the data channel opening.
The connect budget runs inside it, from the login ("Logged in", `0x1803FBF60`, starts the session in `0x1803F8460`).
The token is acquired before the timer is armed, so only the overall connection timeout bounds it (CoreFSM, `0x180378E90`: the `ConnectionTimeout` property, 900 seconds by default).

IronRDP applies the 180 seconds from the token request on, so a token that never comes fails the connection as well, but without reason 516, which only the timer reports.

`ClientSession` reproduces steps 1 to 6 without I/O.
It also refuses a data channel that opens before the peer certificate was checked against the pin, so a transport that skips the check cannot carry RDP.

### When the connection fails

The addresses in this section are in `rdclientax.dll`.

When the transport connection timer fires while the stack is still connecting (`0x180877240`), it cancels the timer, closes the transports of the connection slot, and reports the disconnect with reason `0x204` (516) in place of the transport's own reason (`0x180877500`, applied by `OnDisconnected`, `0x1808750B0`); its telemetry records `TcpEventConnectionTimeout` with `E_ABORT`.
Nothing on this path switches to the gateway.
The only retry `OnDisconnected` makes, a new `DoStartConnect` through the proxy ("DoStartConnect (proxy) failed"), depends on a flag only the direct TCP path of `Connect` (`0x180872E70`, `0x18087454B`) sets; whether an AVD connection can take that path was not traced.

The AVD transport chooses between DirectStream and the AVD gateway once, in its connect method (`0x1803F5FE0`), from `DirectStreamEnabled`, and no switch from one to the other after a failure was found: `rdclientax.dll` logs no such fallback, and its only fallback string (`0x18052B320`, "falling back to legacy entry point") is about which DirectStream entry point the support check calls.

Earlier failures end the connection with other reasons:

- A login that fails synchronously ("Failed to log in to DirectStream stack", `0x1803F6DE0`) fails the transport's connect, so `DoStartConnect` fails before the timer is armed.
- A login that never completes ends with the transport connection timer, reason 516: the stack's listener (vtable near `0x180A79A70`) has callbacks for a registered connection (`0x1803FBF30`), a login (`0x1803FBF60`), a token request (`0x1803FC040`) and an incoming session (`0x1803FC010`), and none for a failed login.
- A session that cannot start after the login (`0x1803FBF60`) maps its `HRESULT` through the table below and reports the disconnect (`WVDTransport::ReportDisconnect`, `0x1803FB460`).
- When the connect budget fires (`0x1803F5AC0`) before the data channel opened, the client logs "DirectStream connection timed out after %u ms; canceling (hr=0x84530002)", stops the session, turns auto-reconnect off, and reports reason `0x20F` (527), the mapping of `0x84530002`.
- When the session terminates (`0x1803FC880`, "Session terminated; hr = 0x%08x"), a success `HRESULT` reports reason 1, and a failure is mapped through the table, reports 1 when it is not in it ("Unmapped disconnect reason"), turns auto-reconnect off, and sets the extended error information.

The table (`0x1809CEC00` to `0x1809CECB8`) maps `0x8453000N` to `(N << 8) | 0x0F` for `N` from 1 to `0x18` except 9, so `0x84530001` reads as 271, `0x84530002` as 527 and `0x84530018` as 6159.

The session-terminated callback is slot 4 of the transport's DirectStream listener (vtable `0x180A79AA8`), after the one for an opened data channel (`0x1803FC420`).
`DirectStreamSession::OnSessionTerminated` (`0x180533FE0`, slot 5 of the session callback vtable `0x180AACBE8`) calls it with the `HRESULT` and the extended error information.
`DirectStreamStack::OnSessionTerminated` (`0x180527CF0`), run from a thread-pool callback (`0x18052B8F0`), calls that for the session whose call ID matches the stack's session-terminated event.
The `HRESULT` does not come from the stack: `0x180527CF0` reads a call end code and subcode from the event and looks the pair up in a table (`0x1809CEA00` to `0x1809CEBF8`, entries of code, subcode, `HRESULT` and name).
Code and subcode 0 give 0, and a pair that is not in the table gives `0x84530001` (`0x18052824A`).
`DirectStreamExtendedErrorInfo::GetErrorMessage` (`0x1805403E0`) formats the entry's name as "%s Error code: 0x%x. [code: %u; subcode: %d]".

| Code | Subcode | `HRESULT` | Name |
| ---- | ------- | ------------ | ------------------------------------------- |
| 403 | 0 | `0x84530002` | DirectStreamConnectionCanceledOnTimeout |
| 403 | 10011 | `0x84530003` | DirectStreamConnectionTimeoutAfterAttach |
| 408 | 0 | `0x84530018` | DirectStreamConversationEstablishmentFailed |
| 408 | 3104 | `0x8453000C` | DirectStreamMediaOfferTimeout |
| 408 | 10057 | `0x84530004` | DirectStreamConnectionTimeout |
| 408 | 10325 | `0x84530004` | DirectStreamConnectionTimeout |
| 410 | 0 | `0x84530005` | DirectStreamGeneralMediaError |
| 410 | 3113 | `0x8453000D` | DirectStreamMediaConferenceCreationFailed |
| 410 | 3806 | `0x84530006` | DirectStreamConnectionMediaError |
| 410 | 3808 | `0x84530007` | DirectStreamMediaError |
| 429 | 10110 | `0x84530008` | DirectStreamExceededMaxCallLifetime |
| 430 | 10065 | `0x8453000E` | DirectStreamSignalingGatewayTimeout |
| 430 | 10112 | `0x84530017` | DirectStreamSignalingSendFailed |
| 430 | 10315 | `0x8453000F` | DirectStreamSignalingLocalError |
| 430 | 10317 | `0x84530010` | DirectStreamSignalingNotFound |
| 480 | 10037 | `0x84530011` | DirectStreamNoEndpointsRegistered |
| 480 | 10076 | `0x84530012` | DirectStreamEndpointDeliveryFailed |
| 487 | 0 | `0x84530013` | DirectStreamLocalUserInitiated |
| 487 | 10004 | `0x84530014` | DirectStreamRequestTerminatedOnTimeout |
| 496 | 4026 | `0x84530016` | DirectStreamDnsResolveFailure |
| 500 | 70084 | `0x84530015` | DirectStreamServiceError |

No pair gives `0x84530009` to `0x8453000B`.

The stack is `DirectStream.dll`, a calling stack with its own Trouter client and call controller client.
The addresses in this paragraph are in the copy Windows App 2.0.1750.0 ships (`msrdc\DirectStream.dll`); its strings contain no `0x8453000N` value.
The call controller ends a call by posting to the call leg's `end` callback, the `end` link of the call invitation.
The call leg's Trouter request handler (`0x1804C2330`) hands that callback to `0x1804B8720`, which reads the body through the schema of a `callEnd` object (`0x180499CA4`, `0x1804519AC`) with `reason`, `sender`, `code`, `subCode`, `phrase`, `result`, `resultCategories`, `additionalData`, `originalServicePayload`, `callQualityDiagnosticsInformation`, `acceptedElsewhereBy`, `unparkContent`, `applicationType` and `areaContent`.
It reads `code` and `subCode` as numbers that start at 0, and `phrase` as a string.
An `end` callback without a body takes code 603 and subcode 0 with the phrase `RemoteUserInitiated` (`0x1809210E0`), or code 0 (`0x180921110`) when the call leg's state (vtable `0x180922098` slot `+0x608`, `0x1804B37A0`, which gives 13 for a call without a state machine) is 7 or 9 to 11.
If the states follow the call leg's timestamp names (`0x1804D1ED0`), whose 13 is `Disconnected`, states 7 and 9 to 11 are `NegotiatingEncryption`, `Preheating`, `Preheated` and `EnablingMedia`, and 1 to 4 are `Connecting`, `Ringing`, `EarlyMedia` and `Connected`; that correspondence was not proven.
That the event `rdclientax.dll` reads carries these two numbers unchanged is inferred from the matching names and values; the stack's event objects were not traced.
The stack also ends calls itself with the same object (`0x180499DE8`): a local reject (`0x1806581D0`) uses code 406 and subcode 3030 (`CallAlreadyExists`), and the table's timeout and media codes suggest more such local ends, which were not traced.
The conversation's Trouter request handler (`0x18046C280`) hands its `conversationEnd` callback, number 8 of the conversation's callback names (`0x180479BBC`), to `0x180461DD4`.
That handler reads the body itself, with no wrapping object, through the base of the `callEnd` schema (`0x1804519AC`) plus `conversationUrl`, `broadcastOperationFailure`, `correlationId`, `threadId`, `messageId`, `conversationType` and `endContext` (`0x18044B6E8`), so code and subcode stay 0 without a body.
It then ends the conversation (slot `+0x78` of the conversation vtable `0x1809164C0`) with the code and subcode and the end reason `ConversationEndReceivedFromService` (87), or the one subcode 5000, 5001, 5027, 5854 or 5855 picks (`0x180466180`); no check of the call's state was seen on that path.
Two cases differ.
With code 409 and a `Location`, it first stores the `Location` in the conversation (offset `0x9C0`) and hands it to the call (slot `+0x130`, `0x1804CC390`, offset `0xC00`) in `0x180477A3C`, and then still ends the conversation; no new join on that path and no reader of either copy were identified.
With code 403 and subcode 6150 it does not end the conversation when bit `0x40` of the conversation's flags (offset 1124, `0x180460440`) is set, and instead calls slot `+0x138` (`0x180476830`).
That checks the flag again and, unless the call's (offset `0x5E8`) slot `+0x38` returns true for 3, calls the call's slot `+0xD8`, then `0x180458F64`, `0x18045BF5C` with 39, the conversation's slot `+0x248` and `0x180468454`; what those do was not traced.
The conversation copies its flags from offset `0x298` of the parameters it is created with (`0x180449DD7`), which `0x1801F0264` sets from offset `0x3E0` of the API call parameters masked with `0x1FFFFFFF`; a provider fills that field from its slot `+0x20` or `+0x28` (`0x180235F30`); which flag bit `0x40` stands for was not traced.
That the code and subcode reach the session-terminated event of `rdclientax.dll`, as for `end`, is inferred and was not traced.

A termination reaches `0x1803FC880` whether or not the data channel opened.
The transport's connect state (offset 336 of the transport object) is 1 while connecting, 2 once the connect budget fired, and 3 once the data channel opened or the session ended; only state 2 keeps the termination from reporting a disconnect, since the budget already reported 527.
So a call end after the data channel opened ends the connection with the mapped reason too, and a failure `HRESULT` turns auto-reconnect off.

Whether `msrdc.exe` or the orchestration retries a failed connection without DirectStream was not checked.
The IronRDP client falls back to the gateway whenever DirectStream fails to connect, which Windows App was not seen to do, unless that fallback is turned off (see [What IronRDP implements](#what-ironrdp-implements)).

## DTLS and pinning

The media transport authenticates with DTLS-SRTP style fingerprints: the SDP carries `a=fingerprint:sha-256` over the certificate each side presents ([RFC 8122] section 5).
The control generates the certificate it advertises in orchestration and hands it to the stack with `SetLocalDtlsCertificate`; the media platform computes the SHA-256 hash of that same certificate for its local DTLS parameters, so the certificate advertised for pinning is the one presented in the handshake.
The media platform creates its DTLS pipe for DTLS 1.2 (version argument 12), as client (`C`) or server (`S`), with the SRTP profile `AEAD_AES_256_GCM` or `AES128_CM_HMAC_SHA1_80`, depending on a flag of its caller.
DirectStream certificates are self-signed ECDSA certificates; the curve the stack chooses was not recovered, and IronRDP uses P-256.

With pinning, each side learns the other's exact certificate through orchestration, and the handshake must present that certificate.
IronRDP checks that the SDP answer's fingerprint matches the pinned certificate before connecting, then that the DTLS peer presents exactly the pinned DER and matches the answer's fingerprint.
Where Windows App itself compares the peer certificate with the pin was not found: the places that read the remote certificate only report end-to-end encryption status.

[RFC 8122]: https://www.rfc-editor.org/rfc/rfc8122#section-5

## Signalling

The calling stack signals through two services: a push channel (Trouter) that delivers callbacks to the client, and the conversation service that starts the call.

### Trouter push channel

- The client opens a WebSocket to `https://go.trouter.teams.microsoft.com/v3/c` (as `wss:`), adding `ccid=<id>` when it has a cached client ID.
- Headers: the token as `X-Skypetoken` or `Authorization: Bearer`, depending on the configured token type, then `User-Agent`, `Trouter-Client`, `X-ClientCorrelationId`, `X-ConnectionAttempts`, `X-ClientTelemetryEnabled`, `X-MS-Migration`, and `X-Trouter-RegistrationInfo`.
- The registration info is JSON with, in this order, `RegistrationId`, `PnhAppId`, `Platform`, `PlatformUiVersion`, `PnhTemplateKey`, `ProductContext`, `Context`, and the number `Version`; it is limited to 1500 bytes, and empty or blank values are refused.
- Frames use Socket.IO 0.9 syntax: `<type>:<id>[+]:<endpoint>:<data>`.
  Events are `5:<id>+::{"name":...,"args":[...]}`, messages `3:::<json>`, heartbeats `2::`, and close `0::`.
- The service announces the connection with the event `trouter.connected`, whose first argument carries `id`, `surl` (the callback base URL), `reconnectUrl`, and `ccid` (all required), and `curlb`, `se`, `ttl` (default -1), `dur`, `poll`, and `pollInterval` (default 40) when present.
  The event `trouter.reconnect` asks for a new connection, as described below.
- A callback arrives as a JSON object `{id, method, url, headers, body}` (plus an optional `shortUrl`), and the client answers with `{id, status, headers, body}`.

When a connection drops, the Trouter client of `DirectStream.dll` connects again by itself.
The addresses in this list are in the copy Windows App 2.0.1750.0 ships.

- Its connection loop (`0x1803F2A0C`) counts a connection or connection attempt that ends less than two minutes after it started as a failure; the two minutes are offset `0x178` of its configuration, 120000 ms by default (`0x1803DFBBC`).
  After the n-th failure in a row, counted from 0, the next attempt waits `1000 << n` ms, and 120000 ms from the seventh failure on, plus `delay * ((r & 0x3FF) - 512) / 1024` for a random `r` (`0x1803E1358`).
  A later end sets the failures back to 0, and the next attempt starts at once.
- An attempt returns to the previous connection's `reconnectUrl` when that connection's `se`, kept in whole seconds, is more than an hour away and its `ttl` is not between 1 and 3599, and goes to the configured connect URL otherwise (`0x1803E2224`).
  From the third failure in a row on, or when a configuration flag (offset `0x1A8`, off by default) is set, it drops the URL's query.
  It then adds `ccid=` with the previous connection's `ccid` unless the URL already has one (`0x1803E1AA0`), and `epid` with the endpoint ID when it has one; `X-ConnectionAttempts` counts the attempts (`0x1803EAB60`).
- The endpoint ID is the one the client's host passes when it opens the client (`0x1803ED8B0`, logged as `epid:%s,act:%d`, from the host's slot `+0x108` in `0x1803DA868`).
  The host, `TrouterModule`'s (vtable `0x1808D5120`, slot `+0x108` is `0x180117050`), takes it at construction from a stack service (service 22, slot `+0x68`, in `0x18011575C`) given the account's identity; what that service returns was not traced.
- An attempt that has not received `trouter.connected` one second after `ConnectionTimeoutMilliseconds` fails with error 1 and status 50, and counts as a failure like any other (`0x1803F2A0C`, from `0x1803F3C04`).
  The setting is offset `0x120` of the configuration, 30000 ms by default and no less than 5000 ms (`0x1803DFD59`, `0x1803E0520`); the loop wakes up when the setting runs out (the check runs when the loop does), and the `trouter.connected` handler (`0x1803EBC70`) clears the attempt's connecting flag (`0x1803EBFFE`).
- No limit on the attempts was found in that loop.
  `*Lib/Trouter/MaxReconnectCount` is read as an integer kept only when greater than 0 (`0x1801194BC`), 0 by default (`0x1801155E8`), and copied into offset `0xF4` of the client's configuration (`0x1803DFFE9`, -1 before that, `0x1803DFD0D`), which only slot `+0x20` of the configuration's vtable (`0x18090C920`, getter `0x1803E0390`) reads; no caller of that slot was identified, so its use was not recovered.
- When an attempt fails with HTTP 401 (error 11 or 5 with status 401, from the two transports, `0x180400E80` and `0x180404F30`), the loop drops the token, keeps the response's `WWW-Authenticate` header (offset `0x150` of the client, from the connection's offset `0xF0`, `0x1803EB820`), and runs again at once (`0x1803F2670`, up to 10 times).
  The first 401 after another kind of end clears the failures and does not wait; a 401 after a 401 counts as a failure.
- Without a token the loop does not connect: it asks its host for one (`authReq`, slot 0 of the host interface, `0x1803D7690`, logged as `authtoken-request` with `requiresNewToken` when it had a token and `hasChallenges` when it kept a challenge).
  It gives a request 60 seconds, and spaces the requests by the same backoff as the connection attempts, counting the requests since it last received a token; a token (`0x1803EE3D0`, logged as `authSet`) clears that count and starts the connection loop.
- `TrouterModule`'s host (`0x180119D50`, then `0x18011B740`) asks the stack's token manager (service 21, slot `+0xA8`, `0x1801B73D0`) for the account's token, passing the token it last received when the client asks for a new one.
  The manager returns its cached token unless it has none, or it was passed a token and its cached token is that one; then it raises `APIEVENT_SKYPE_TOKEN_REQUIRED_SLIMCORE` (279, `0x1801B771C`), which the session handler reports as `OnSkypeTokenRequired` (`0x1800C4C48`; the link from the event to that function was not traced).
  `rdclientax.dll` handles every token request the same way (`DirectStreamStack::HandleTokenRequired`, `0x1805262C0`, logging the kind only, then `0x1803FC040`): it acquires a new Entra ID token for the DirectStream login and passes it to the stack with `UpdateToken`.
  With the `UseRequestTokenApi` setting on, the host is asked through slot 1 with the request (`0x1803D78B0`, then `0x180119C30` and `0x18011B300`, which passes `TROUTER` to the token manager's slot `+0xB8`) instead.
- The event `trouter.reconnect` (`0x1803EBC70`) takes exactly one argument; any other count is an error that drops the connection.
  From an object argument it reads `target`, and for `host` also `url`; `0x1803F0B70` then asks the host to reconnect to the current connection's URL for `self`, to the configured connect URL for `global`, and to `url` for `host`, and does nothing for anything else.
  The host (`0x1803D9E20`) stops the client and starts a new one with that URL (`0x1803DA868`).
- The calling layer only takes note: its Trouter listener (`0x18022BD44`) marks Trouter as disconnected, and on `TrouterReconnected` refreshes its push registration.
  The call leg's event names include `TrouterDisconnected` and `TrouterUrlChanged` (`0x1804D1ED0`).
  No call end on a dropped connection was found, nor any new publication of the call's callback links; what a call does when the `surl` changes was not traced.

### Conversation request

The client posts the conversation request to the flight proxy, `https://api.flightproxy.teams.microsoft.com/api/v2/epconv/`.
The request object carries `subject`, `links`, `roster`, `suppressDialout`, `conversationType`, `applicationType`, `targetApplicationType`, `devicetype`, `scenario`, `conversationProperties`, `captchaContent`, and `avdProperties`.
A JSON template in the library shows the shape of the body:

- `callInvitation`: `callModalities`, `links` (`acceptance`, `end`, `mediaAnswer`, `p2pForkNotification`), and `mediaContent` with the SDP offer as `blob` and the `contentType` `application/sdp`;
- `conversationRequest`: `links` (`addParticipantFailure`, `addParticipantSuccess`, `conversationEnd`, `conversationUpdate`, `localParticipantUpdate`), `roster` (`rosterUpdate`, `type` `MultiParty`), `subject`, and `suppressDialout`;
- `debugContent`: `callId`, `endpointId`, and `operationId`;
- `participants`: `from` (`endpointId`, `id`, `languageId`) and `to` (a list of `id`).

Callback links point under the `surl` of the Trouter connection.
The SDP answer arrives either in the response or on the `mediaAnswer` callback, as an object whose `contentType` is `application/sdp` and whose `blob` is the SDP.

## Offer and answer

The data channel is the `m=x-data` media line of the offer:

```text
a=group:BUNDLE data_1
m=x-data <port> RTP/SAVP 127 126
a=rtcp-fb:* nack
a=rtcp-rsize
a=label:data
a=ice-ufrag:... / a=ice-pwd:... / a=candidate:...
a=fingerprint:sha-256 ...
a=setup:actpass
a=rtcp:<port>
a=mid:data_1
a=rtpmap:127 x-data/90000
a=rtpmap:126 rtx/90000
a=fmtp:126 apt=127
a=rtcp-mux
a=x-data-protocol: sctp
```

`a=x-data-protocol` selects how the data channel travels: ` rtp` (the media stack's RTP data framing on payload types 127 and 126, see "RTP data mode") or ` sctp` (a standard WebRTC data channel).
The media platform reads the attribute into a bit field, `rtp` = 1 and `sctp` = 2.
"RTP data mode" records how each side picks one.
When it opens the SCTP channel as the DTLS client, it creates one ordered, reliable data channel labelled `main-channel` with an empty protocol; as the DTLS server it accepts it.

The answer's video media lines labelled `applicationsharing-video` carry the screen video.

## Data channel

The client control wraps the open data channel in a stream adapter that carries raw RDP bytes, starting with the X.224 connection request.
There is no framing: each write is one data-channel message, and received messages are queued in order, up to 1500 of them.
The adapter reacts to four channel events: opened, paused (stop writing), available bandwidth changed, and buffer available (resume writing).
`ChannelEvent` mirrors them.

## RTP data mode

The media stack of Windows App 2.0.1747.0 is `RtmMediaManager.dll` and `RTMPLTFM.dll`, both version `2026.44.1.6` ("Microsoft Real Time Media Stack").
Addresses below are their image addresses.

### Selection

- `CRTCMediaParticipant::SetDataChannelProtocolFromSDP` (`RtmMediaManager` `0x1800EF3E8`) takes the remote `x-data-protocol` bit field and the local one (`IRtpDataConfigurationContext`, filled from the media configuration), and keeps their intersection.
  When both bits remain, it stores `(callType == 4) + 1`: SCTP for call type 4 and RTP for the others.
- The description writer (`0x180082464`, assertion in `MediaChannelImpl.cpp` line 2760) writes the local field in an offer, forced to SCTP alone for call type 4, and in an answer the intersection reduced by the same rule, so an answer lists one protocol.
- `msrtc::to_string(CallType)` (`0x18004C800`) names the call types: 0 `p2p`, 1 `conference`, 2 `pstn`, 3 `boradcasting` (sic), 4 `wb`.
  `ConvertConferenceTypeToMMCallType` in `DirectStream.dll` (`0x1802F404C`, `mmutils.cpp` line 684) maps conference types 0, 3, 4, 9 and 10 to `p2p`, 2 and 5 to `conference`, 1, 7 and 8 to `pstn`, 6 to `boradcasting`, and 11 to `wb`.
- The pre-setup connection blob (`PreSetupConnectionBlobHandler`, used only for call type 4) builds each section from a template whose data section ends in `a=x-data-protocol: sctp`, and adds `a=x-ssrc-range:<low>-<high>` and `a=ssrc-group:FID <ssrc> <rtx ssrc>` after the section's first lines, before the ICE and DTLS lines (`0x18011D188`).
- `SlimDataChannelInfo::Start` (`RTMPLTFM` `0x1803D29E0`) opens the SCTP network device when the selected protocol is 2 and the RTP data device otherwise.

Which conference type DirectStream passes was not recovered.
The pre-setup template suggests that DirectStream calls are of type `wb` and so prefer SCTP; IronRDP offers both and, when both sides list both, takes SCTP.

### Data packets

`CDataPacketizer` (`DataPacketizer.cpp`, `RTMPLTFM` `0x1807EE820` and `0x1807EF954`) cuts each message into chunks and sends each chunk as the payload of one RTP packet of type 127, behind a header:

| Offset | Size | Value |
|---|---|---|
| 0 | 1 | data identifier (six bits), `0x80` on the first chunk of a message |
| 1 | 2 | sequence number, big endian, counting every chunk of the packetizer |
| 3 | 1 | chunk count of the message minus one, in every chunk |
| 4 | 1 | `4n + 1`, the header bytes after this one |
| 5 | 1 | `n` |
| 6 | `4n` | `n` big-endian words from the caller |

The header and chunk together are at most 1200 bytes, so a chunk without words carries 1194 bytes, and a message spans at most 256 chunks.
The packetizer refuses an empty message.
`CDataDepacketizer` (`0x1807EEAF0`) refuses a packet of fewer than seven bytes or whose payload offset, `byte 4 + 5`, is not inside it.
A first chunk starts a buffer of `1200 × chunk count` bytes; a single chunk is delivered at once.
A chunk whose sequence number does not follow the previous one drops the message, and chunks are discarded until the next first chunk.
The depacketizer keys its streams by the RTP CSRC (it requires exactly one), and the sender writes one CSRC: its SSRC when its SSRC range holds a single value.
The data identifier selects one of at most 64 data sources; the value DirectStream uses was not recovered, and IronRDP writes 0.

### Retransmission

- Receivers ask for lost packets with RTCP generic NACKs ([RFC 4585] section 6.2.1): `RtxRtcpProcessor` decodes them at `0x18044F7E4` and fills them at `0x18044FDC4`, adding a sequence number to the current item's bitmask when it is at most 16 past its `PID` and starting an item otherwise, in packets of at most 1300 bytes.
- `RtxRtpProcessor::Prepare` (`0x180452864`) builds a retransmission in the format of [RFC 4588]: the original sequence number before the original payload, the payload type and SSRC rewritten through the RTX mapping, and the RTX stream's own sequence numbers.
  It asserts that an RTX payload type has an RTX SSRC, which comes from `a=ssrc-group:FID`.
- `RtxDataController` (constructor `0x1803A54A8`) asks again for a packet after its round-trip estimate plus 20 ms (`0x1803A55D0`); it also holds 3000, 20, 3 s and 2000 in fields whose use was not recovered.
- `DataReorderQueue` (`0x1803A49BC` and `0x1803A46D0`) orders packets by extended sequence number and releases each by a deadline, skipping a gap that is still open then, so the RTP data device is lossy on its own.
- A message-level `ReliableDevice` (`0x180945A10` `SendData`, `0x180942B38` `ProcessEngineTick`) keeps message identifiers, a window, a cumulative acknowledgement and a retransmission limit, with a 16-bit host-order type (0 to 3) at offset 0 of its messages.
  `SlimDataChannelInfo::RegisterReliableSource` and `RegisterReliableSink` attach it to a data channel; whether DirectStream does, and its wire format beyond these fields, were not recovered.
- `DirectStream.dll` reads `HKLM\Software\Microsoft\Terminal Server Client\ReliableMode` (`lossy` or `reliable`, default `reliable`) when the data channel opens (`DataStreamHandler::HandleStatusChange`, `0x18005AF6C`); what it changes was not recovered.

IronRDP carries an RDP byte stream, which tolerates no loss, so its receiver keeps asking for a missing packet, every 100 ms, and fails the channel after ten seconds.
Its sender keeps the last 4096 packets for retransmission and, after 200 ms without new data, retransmits its last packet up to three times so that the receiver notices a lost tail; the media stack was not seen doing so.
RTCP travels as SRTCP ([RFC 3711] section 3.4, [RFC 7714] section 9) with the DTLS-SRTP keys.
The RTP mode has no end-of-stream signal: a closed IronRDP channel keeps answering retransmission requests until the peer has been silent for two seconds, then closes DTLS.

[RFC 4585]: https://www.rfc-editor.org/rfc/rfc4585#section-6.2.1
[RFC 4588]: https://www.rfc-editor.org/rfc/rfc4588#section-4
[RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.4

## Video

Video arrives as SRTP-protected RTP on the same ICE and DTLS flow, separated from DTLS by the first byte ([RFC 7983]).
The SRTP keys are the DTLS-SRTP exporter output ([RFC 5764] section 4.2); `AEAD_AES_256_GCM` follows [RFC 7714].
The payload is H.264 packetized per [RFC 6184]; the session description names it `H264` or `X-H264UC`, the latter adding scalable video coding NAL units (types 14 and 20) that a base-layer decoder skips.

[RFC 7983]: https://www.rfc-editor.org/rfc/rfc7983
[RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.2
[RFC 6184]: https://www.rfc-editor.org/rfc/rfc6184
[RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714

## Media channels

The `Microsoft::Windows::RDS::DsGfx` dynamic channel carries graphics signalling only.
Its stream creation PDU names a DirectStream media channel, `applicationsharing-video` by default, and the video travels over that media channel; the DirectStream library decodes it on the client's Direct3D 11 device.
The DsGfx plugin reaches the media channel through `IDirectStreamMediaControl` (IID `eeae5dee-7c26-457d-854d-17c58903ea01`), whose methods are `RegisterCallback`, `OpenMediaChannelWithSink`, `CloseMediaChannel`, `GetMediaClock`, and `SubmitReport`.
When the DsGfx receiver starts, it opens the media channel with its sink unless it still holds the sink of an earlier start, in which case it only registers its callbacks; see [How a stream gets its video](#how-a-stream-gets-its-video).
The client turns DirectStream media on by advertising extended capabilities with an encoder local context `{1b2ac62b-8902-4341-9f34-c72c0ab8993e}`, unless the `FeatureFlags\DisableDirectStreamMedia` registry value is set.

### Encoder local context

After the DirectStream login, the client sets two core properties: `EnableExtendedCaps` (`TS_PROP_CORE_ENABLE_EXTENDEDCAPS`) to true and `EncoderLocalContext` (`TS_PROP_CORE_ENCODER_LOCAL_CONTEXT_GUID`) to the string above.
`SetGfxCapsAdvertiseProperties` in the protocol connection also sets `EnableExtendedCaps`, and sets the local context `{fa655af7-3bcb-4415-8259-22466f561e99}` only when none is set yet.
The graphics pipeline ([MS-RDPEGFX]) consumes them, not the DsGfx channel: `ClientGrfxCapsManager::PrepareCaps` runs `PrepareV12_3` and then `PrepareV12_1`, which parses the `EncoderGlobalContext` and `EncoderLocalContext` strings into GUIDs and copies them, at offsets 8 and 24 of its in-memory capability set, into every set of version `0xC0100` or later.
The context therefore travels in the graphics pipeline's capability advertisement, inside capability sets of version 12.1 and later, which [MS-RDPEGFX] does not document.
Their layout, where `EncoderGlobalContext` comes from, and what a confirmation of such a version changes in the client are in "Extended capability sets" in `crates/ironrdp-egfx/PROTOCOL.md`.

IronRDP sends the 12.1 and 12.2 sets with this local context only once DirectStream graphics have attached; what the server does differently for them was not recovered.

[MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/

`MediaChannels` is the IronRDP side of that interface:

- The transport reports a media channel the peer offers with `channel_available`; the first report of a name is when the DsGfx client must be told, through `DsGfxClient::media_channel_available` (see [DsGfx channel](#dsgfx-channel)).
- When `DsGfxHandler::start_stream` asks for the stream, the embedder opens the channel with a `MediaFrameSink`.
- The transport hands each decoded frame to `deliver`, which routes it to the sink of that channel, or to `deliver_from` with the RTP synchronization source the frame came from; the IronRDP client's sink, like Windows App's, does not tell sources apart.

## DsGfx channel

No Microsoft Open Specification documents `Microsoft::Windows::RDS::DsGfx` either.
The layouts and rules below follow the Windows App 2.0.1747.0 client (`RdpDsGfxPlugin` in `rdclientax.dll`), and the `dsgfx` module implements them.
Field names come from the client's trace events where it logs them, such as `pStreamCreate->Rect.Origin.x`.

All binary fields are little-endian.

### What travels where

The dynamic channel carries only signalling: capability negotiation, stream lifetime, and geometry.
No pixel data, encoded video, frame acknowledgement, or flow control travels over it, and the client sends exactly one PDU, the capability advertisement.

The video of each stream travels over a DirectStream media channel.
The stream create PDU names that media channel; the default is `applicationsharing-video`.
The client reaches DirectStream through the `DirectStreamMediaControl` property of its core properties (`TS_PROP_CORE_DIRECT_STREAM_MEDIA_CONTROL`), an `IDirectStreamMediaControl` with IID `eeae5dee-7c26-457d-854d-17c58903ea01`.
The calls the graphics plugin makes on it are:

| Vtable offset | Use |
| --- | --- |
| `+0x18` | Registers the channel's callback: media channel available (name), media channel quality changed (name, state, quality), session terminated (reason). |
| `+0x48` | `OpenMediaChannelWithSink`: opens the named media channel and attaches the client's frame sink. |
| `+0x50` | `CloseMediaChannel`. |
| `+0x58` | `GetMediaClock`, used for audio and video synchronization. |
| `+0x68` | `SubmitReport` with the title `Media API Timeout`, on a stream timeout (see below). |

DirectStream decodes the video itself, on a Direct3D 11 device the client passes in, and hands decoded textures to the client's sink (`DsGfxStreamSink`, a DirectStream `nanocom` stream sink).
The codec, the bitstream, and their negotiation therefore live entirely inside DirectStream and never appear on this channel.

The join between the two halves is the media channel name: a stream presents frames only once the server has started it on this channel and DirectStream has reported its media channel available.
In the `dsgfx` module, the embedder reports availability with `DsGfxClient::media_channel_available`, and `DsGfxHandler::start_stream` is the point at which it opens the media channel with a sink.

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `pduLength`: the whole PDU, header included |
| 4 | 4 | `cmdId` |

The client rejects a message shorter than 8 bytes and a `pduLength` greater than the message.
It then checks `pduLength` against the command's minimum length below, reads only the fields it knows, and ignores the bytes after them.
It handles one PDU per message, and ignores a command it does not know.

### Commands

| `cmdId` | Name | Direction | Minimum `pduLength` |
| --- | --- | --- | --- |
| 1 | Caps advertise | client to server | sent as 68 |
| 2 | Caps confirm | server to client | 8, and the capability set must fit |
| 3 | Stream create | server to client | 52 |
| 4 | Stream start | server to client | 48 |
| 5 | Stream stop | server to client | 24 |
| 6 | Stream destroy | server to client | 24 |
| 7 | Virtual desktop update | server to client | 24 |
| 8 | Update rect | server to client | 48 |

#### Capability sets

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `signature`: `0x53504143`, the bytes `CAPS` |
| 4 | 4 | `version` |
| 8 | 4 | `length`: the whole set, header included |
| 12 | `length - 12` | version-specific data |

#### Caps advertise

The header followed by capability sets.
Windows App sends five sets, versions 1 through 5, each 12 bytes with no data, when the channel opens.

#### Caps confirm

The header followed by one capability set, which the client accepts when:

- at least 12 bytes follow the header,
- the signature is `CAPS`,
- `length` is not 0 and fits in the bytes after the header, and
- the client advertised the same `version` with a `length` no greater than this one, so `length` is at least 12.

A second confirmation fails unless the client is recovering from a lost graphics device.

The confirmed version enables features:

- Version 3 and later: multi-monitor support. From the confirmation on, and again after each stream create, stream starts wait for a virtual desktop update, and the virtual desktop update, not the stream start, sizes the output.
- Version 4 and later: rect updates. The client logs, but still handles, an update rect PDU when the version is lower.
- Version 5 and later: stream timeouts, read from the set data.

No client behavior distinguishes version 1 from version 2.

Version 5 data, read only when `length` is at least 24:

| Offset in the set | Size | Field |
| --- | --- | --- |
| 12 | 4 | `InitialTimeout`, milliseconds; values above 50000 are clamped to 50000; 0 disables the timeouts |
| 16 | 4 | `DisconnectGracePeriod`, milliseconds; values above 25000 are clamped to 25000 |
| 20 | 4 | report flag: 1 submits a report before disconnecting; any other value disconnects at once |

When a version 5 set is shorter, the client disables the timeouts.

#### Stream create

| Offset | Size | Field |
| --- | --- | --- |
| 8 | 16 | `StreamId`, a GUID |
| 24 | 4 | `SurfaceId` |
| 28 | 4 | `Size.cx` |
| 32 | 4 | `Size.cy` |
| 36 | 4 | `Rect.Origin.x`, signed |
| 40 | 4 | `Rect.Origin.y`, signed |
| 44 | 4 | `Rect.Size.cx` |
| 48 | 4 | `Rect.Size.cy` |
| 52 | 1 | `ChannelNameLength`, present only when `pduLength` is greater than 52 |
| 53 | `ChannelNameLength` | `ChannelName`, bytes with no terminator |

When the length byte is absent or 0, the media channel is `applicationsharing-video`.
A name that runs past `pduLength` fails the PDU.

The client only logs `SurfaceId`, `Size`, and `Rect`; it records the stream under `StreamId` with its media channel name.
A `StreamId` the client already knows fails the PDU.
With multi-monitor support, the client then waits for a virtual desktop update before starting any stream.
When stream timeouts are enabled, it starts the stream's initial timeout.

#### Stream start and update rect

Both have the same layout.

| Offset | Size | Field |
| --- | --- | --- |
| 8 | 16 | `StreamId` |
| 24 | 4 | `Size.cx` |
| 28 | 4 | `Size.cy` |
| 32 | 4 | `Rect.Origin.x`, signed |
| 36 | 4 | `Rect.Origin.y`, signed |
| 40 | 4 | `Rect.Size.cx` |
| 44 | 4 | `Rect.Size.cy` |

The client computes the stream's position as left and top `Rect.Origin`, right `Rect.Origin.x + Size.cx`, and bottom `Rect.Origin.y + Size.cy`, in 32-bit wrapping arithmetic.
`Rect.Size` is only logged.
The target rectangle is that position minus the origin of the last virtual desktop update, or minus (0, 0) before the first one.

On a stream start for a known `StreamId`, the client:

1. creates the stream's decoder output and receiver for its media channel the first time, or moves the existing one to the new target rectangle;
2. when the media channel is not yet marked available, looks it up in the list of media channels that became available before any stream named them, and if found, removes it from the list and marks the stream's channel available;
3. records the position;
4. starts the stream, opening the media channel with a sink, when the channel is available and no virtual desktop update is awaited;
5. without multi-monitor support, resizes the output to `Size`, unless starting the stream failed.

An unknown `StreamId` fails the PDU.

On an update rect for a known `StreamId`, the client only records the position.
The stream moves there at the next virtual desktop update.

#### Stream stop and stream destroy

| Offset | Size | Field |
| --- | --- | --- |
| 8 | 16 | `StreamId` |

Stream stop stops a started stream, keeps it known, and cancels its initial timeout.
Stream destroy forgets the stream, releases its output and receiver, and cancels its initial timeout.
An unknown `StreamId` fails either PDU.

#### Virtual desktop update

| Offset | Size | Field |
| --- | --- | --- |
| 8 | 4 | `Rect.Origin.x`, signed |
| 12 | 4 | `Rect.Origin.y`, signed |
| 16 | 4 | `Rect.Size.cx` |
| 20 | 4 | `Rect.Size.cy` |

The client records the rectangle and resizes the output to `Rect.Size`.
It moves every created stream to its recorded position minus the new origin, stops awaiting a virtual desktop update, and starts every created stream whose media channel is available.

### Media channel availability

When DirectStream reports a media channel available, the client marks the first stream in its stream map whose media channel has that name.
The map is ordered by `StreamId` with a comparator that was not examined; IronRDP orders by the GUID's wire bytes, which matters only when two streams share a media channel.
It starts that stream when the stream was already created by a stream start and no virtual desktop update is awaited.
When no known stream names the channel, the client remembers the name for later stream starts.

Whether Windows App skips a stream already marked available was not recovered.
IronRDP marks the first stream on the channel not yet marked, or the first stream on it when all are, so an embedder that reports a shared channel once per stream makes every stream on it available.
The IronRDP client does so for each stream create that names an offered channel, including one created after every earlier stream on the channel was destroyed.

### How a stream gets its video

The addresses in this section are in `rdclientax.dll`.

The first stream start of a stream creates its decoder output, its receiver, and the stream object (`0x1804A6B60`); the receiver (`0x1804B95F0`) keeps the stream's media channel name.
Starting the receiver (`DsGfxReceiver::Start`, `0x1804B9DB0`) creates a `DsGfxStreamSink` (`0x1804BC390`) and passes it with that name to `OpenMediaChannelWithSink` (vtable `+0x48`).
Only when the receiver still holds the sink of an earlier start does it skip the call and register its callbacks on that sink again ("DS media channel already open").
The sink only advertises picture formats, `DXGI_FORMAT_B8G8R8A8_UNORM` (87) and `DXGI_FORMAT_NV12` (103) up to 16384 by 16384 pixels (`0x1804BEC50`, `0x1804C1F80`); nothing in it names an RTP source or a DsGfx stream.

`IDirectStreamMediaControl` is implemented in `rdclientax.dll` itself, by `DirectStreamSession`:

- When the DirectStream library reports stream descriptors (`OnStreamDescriptorsAdded`, `0x180537610`), the session takes each one of direction 1 whose media type is `{7229bf96-58e7-4b24-99d3-3d3f9543cd19}`, creates a receive stream for it, files the stream under the descriptor's label, and reports the label as an available media channel (`RaiseMediaChannelAvailable`, `0x1805395C0`).
- `OpenMediaChannelWithSink` (`0x180532430`) fails with `0x800700B7` (`HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`, "Open media channel with sink called on already opened channel") when the name is in its list of open channels, and with `0x80070490` (`HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`) when no receive stream has that label.
  Otherwise it registers the sink with the label's receive stream, starts that stream, and adds the name to the open list.
- `CloseMediaChannel` (`0x180532B40`) stops the receive stream, unregisters the sink, and forgets both the name and the label's receive stream.

So a media channel is one receive stream of the DirectStream library, named by its label, and it feeds exactly one sink.
The client does not tell RTP sources apart: every picture the library decodes for the receive stream reaches the one DsGfx stream whose receiver opened the channel.
How the library assigns RTP packets to the receive stream happens inside `DirectStream.dll` and was not followed; that the label is the media line's `a=label` is inferred from the answer's `applicationsharing-video` label.

When two streams name the same media channel, the receiver of the second one gets `0x800700B7`, so its stream start fails ("Stream start failed", `0x1804A5014` in the stream start handler and `0x1804A5B0C` at a virtual desktop update) and the stream shows nothing.
At a virtual desktop update a failing start also ends the loop, so the streams after it in the stream map are not started (`0x1804A5AFF`).
Nothing on that path cancels the stream's initial timeout, so with stream timeouts negotiated such a stream should end the session with code 527 (inferred from [Stream timeouts](#stream-timeouts), not traced).
A stream stop (`DsGfxStream::Stop`, `0x1804AE770`, then `DsGfxReceiver::Stop`, `0x1804BA590`) clears the sink's callbacks and keeps the channel open with the stream's sink, so a stopped stream keeps its channel.
The channel closes when the receiver is released (`DsGfxReceiver::Terminate`, `0x1804BABF0`, then `ReleaseExternalDsResources`, `0x1804BACE0`): a stream destroy (`0x1804A5540`) drops the stream and so its receiver, and the channel's close (`0x1804A2E80`) and the session's termination (`0x1804A38C0`) release the streams' resources.
After that close the label has no receive stream until the library reports its descriptor again.

### Stream timeouts

The initial timeout of a stream runs from its stream create PDU until its first decoded frame, a stream stop, or a stream destroy.
When it expires, the client either drops the connection at once, or, with the report flag, submits a `Media API Timeout` report through DirectStream, waits `DisconnectGracePeriod` milliseconds, and then drops the connection.
Either way it disconnects with code 527.

The `dsgfx` module does not run timers.
It reports the negotiated timeouts and each announced stream to the embedder, which owns the clock and the decoded frames.
The IronRDP client runs them and ends the session with an error carrying code 527; it has no DirectStream report submission, so with the report flag it only logs the report before the grace period.

### How the IronRDP client presents streams

What Windows App does with the output size beyond handing it to its renderer was not followed.
Its renderer's `ResizeOutput` sets the desktop size, so the IronRDP client treats the output as the session image: target rectangles are in output coordinates, and an output of another size than the image is stretched over it.
The client crops a decoded picture to its stream size when the picture only pads that size to whole 16-pixel macroblocks, and otherwise scales the picture to the stream size with nearest-neighbour sampling.
It converts NV12 pictures with the BT.601 limited-range matrix, the H.264 default without colour description.

The client gives a stream its video as [How a stream gets its video](#how-a-stream-gets-its-video) records: the first stream it starts on a media channel opens the channel with a sink of its own, every picture of the channel goes to that stream while it runs, a stop only hides the pictures, and the stream's destroy closes the channel.
Another stream on the channel does not start while the channel is open.
Its initial timeout is cleared when its start is refused, so it never ends the session: that Windows App ends the session with code 527 for it is inferred, not traced, and the client does not end a session whose first stream still runs on that inference.
`DsGfxHandler::start_stream` reports no failure, so unlike Windows App such a stream start still resizes the output without multi-monitor support, and a virtual desktop update still starts the streams after it.
The client decodes each RTP synchronization source ([RFC 3550] section 3) of the channel with a decoder of its own, so pictures of several sources do not corrupt each other, and shows the latest picture of any of them.
It keeps the channel available after closing it, so a stream created later can open it again; Windows App can only once the library reports the label's descriptor again.

[RFC 3550]: https://www.rfc-editor.org/rfc/rfc3550#section-3

## What IronRDP implements

`ironrdp-directstream` implements, without I/O, the orchestration fields, the selection rules, the pin, the IC3 token hint and ring choice, the connection state machine, the DsGfx channel client (`dsgfx`), media channel bookkeeping, Trouter frames and messages (`trouter`), the conversation request (`ngc`), the offer and answer (`sdp`), RTP and H.264 depacketization (`rtp`), and the RTP data mode (`xdata`).
SRTP and SRTCP come from `ironrdp-srtp`, re-exported as `srtp`; besides the two profiles above it keys `AEAD_AES_128_GCM`, which `dimpl` also offers during the handshake.

`ironrdp-directstream-tokio` signals through Trouter and the conversation service, connects ICE (with STUN and UDP TURN servers from orchestration), runs DTLS 1.2 through `dimpl` pinned to the orchestration certificate, and opens the data channel in the protocol the answer selects: the `main-channel` SCTP data channel or the RTP data mode.
It offers both ` rtp sctp` and its RTP SSRCs; a tie goes to SCTP.
Its connection errors carry a `ConnectFailure` with the disconnect reason Windows App reports: 516 when its 180-second connection timeout runs out, and 527 when the connect budget does.
`ironrdp-directstream` exposes the disconnect reason table as `session::disconnect_reason`, which `CloseReason::disconnect_reason` applies to a terminated session, and reads the call leg's `end` callback with `ngc::CallEnd`, whose `result_code` applies the call end table.
`Ic3Signaling` reports a call end through `Signaling::termination`, from the call leg's `end` callback or the conversation's `conversationEnd` callback, which `CallEnd` reads too; like Windows App it ends the session on a 409, and it does not spare a 403 with subcode 6150.
`trouter::Reconnect` schedules Trouter connection attempts as above, and `Ic3Signaling` reconnects a dropped Trouter connection on that schedule, without an `epid`, and keeps reading the call's ends from the new connection; it does not publish new callback links when the `surl` changes.
It gives each attempt `trouter::ATTEMPT_TIMEOUT` (31 seconds, `Ic3Config::trouter_attempt_timeout`) to receive `trouter.connected`.
When the service refuses an attempt with HTTP 401, it asks its token source for a `TokenPurpose::Refresh` token, spacing the requests and bounding each by `Ic3Config::token_request_timeout`, `trouter::TOKEN_REQUEST_TIMEOUT` by default, as above, and connects with the new token, which the conversation request then uses too.
When the service refuses its first connection with HTTP 401, it asks for a `TokenPurpose::Refresh` token once, within the same bound, and connects with that token, failing the login if the service refuses it too or none comes in time.
Its closing frame to a connection it leaves gets no more than an attempt's timeout.
On `trouter.reconnect`, which `trouter::ReconnectTarget` reads, it replaces the connection with one to the named URL, starting again from the first attempt without a `ccid`, as its first connection does, and drops that URL's query from the third failure in a row on, with `Reconnect::fresh_url`, until a connection is described; it falls back to that URL on later reconnections.
Before the data channel opens, `connect_session` then fails with a `ConnectFailure` carrying the terminated session's disconnect reason.
After it opens, the connection's `termination` keeps the Trouter connection open, and `SessionChannel` fails the data channel's reads with `SessionTerminated`, which carries the disconnect reason.
`spawn_video_receiver` decrypts and depacketizes the video and hands access units to a caller-supplied decoder, whose frames reach `MediaChannels`.

The IronRDP client falls back to the gateway when DirectStream fails, logging the disconnect reason, so that a session host the gateway still reaches connects.
Windows App does not: it ends the connection with the disconnect reason.
With `ConfigBuilder::with_direct_stream_gateway_fallback(false)` the IronRDP client does the same, and the connection fails with an error whose source is the `ConnectFailure`.
Once connected, the client reads RDP through `SessionChannel`, and a call end ends the session without reconnecting, with an error whose source is the `SessionTerminated`.

## Not recovered

- The ECDSA curve of DirectStream certificates, and where Windows App compares the peer certificate with the pin.
- The Trouter message type of callback requests (IronRDP assumes `3`, as for responses), the connect URL parameters other than `ccid`, and which token header DirectStream configures (IronRDP sends `Authorization: Bearer`).
- The `callModalities`, `conversationType`, and `applicationType` values DirectStream sends, and the exact path of callback links (IronRDP uses `csa/outgoingCallLeg/<call>/<link>` under `surl`).
- How the client obtains TURN relay credentials from the calling service; IronRDP uses the ICE servers from orchestration.
- The DirectStream conference type, and so which protocol a session host picks when both are offered.
- The data identifier DirectStream writes, the words the packetizer's caller may put in the header, the marker bit, and whether DirectStream adds the `ReliableDevice` layer on top of the RTP data mode.
- The use of the RTX controller's other fields and of the `ReliableMode` registry value.
- The `X-H264UC` extensions beyond the SVC NAL units.
- What the server does differently when the graphics pipeline confirms a capability set of version 12.1 or later that carries the DirectStream encoder local context.
- Which condition makes the media platform choose `AEAD_AES_256_GCM` over `AES128_CM_HMAC_SHA1_80`, and how it pads the 96-bit `AEAD_AES_256_GCM` master salt for key derivation (IronRDP pads with zeros on the right, like libsrtp).
- The meaning of `EnableDirectStreamCapabilitiesCheck` and `EnableDirectStreamIncrementalMonitorUpdates` beyond their names.
- Any meaning of the DsGfx `SurfaceId`, the stream create `Size` and `Rect`, and the stream start `Rect.Size` beyond logging.
- What the server does differently for DsGfx capability versions 1 and 2.
- How the DirectStream library assigns the RTP packets of a media line to the receive stream of its label, and what it decodes when the line carries several RTP sources.
- The names of the call states in which a bodiless `end` callback gives code 0 rather than 603 (IronRDP reads it as 603), which call ends the stack generates itself, and whether a `conversationEnd` callback's code and subcode reach the session-terminated event unchanged.
- The use of `MaxReconnectCount` (IronRDP sets no limit), what a call does when Trouter reconnects under another `surl`, and which endpoint ID the Trouter client sends as `epid` (IronRDP sends none).
- Whether the client a `trouter.reconnect` event starts sends a cached `ccid` and falls back to the named URL or to the configured one on later reconnections, and what a `host` target without a `url` does (IronRDP ignores it).
- What the conversation flag bit `0x40` at offset 1124 stands for, and whether anything reads the `Location` of a 409 `conversationEnd`.
