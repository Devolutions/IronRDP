# Architecture

This document describes the high-level architecture of IronRDP.

> Roughly, it takes 2x more time to write a patch if you are unfamiliar with the
> project, but it takes 10x more time to figure out where you should change the
> code.

[Source](https://matklad.github.io/2021/02/06/ARCHITECTURE.md.html)

## Code Map

This section talks briefly about various important directories and data structures.

Note also which crates are **API Boundaries**.
Remember, [rules at the boundary are different](https://www.tedinski.com/2018/02/06/system-boundaries.html).

### Core Tier

Set of foundational libraries for which strict quality standards must be observed.
Note that all crates in this tier are **API Boundaries**.
Pay attention to the "**Architecture Invariant**" sections.

**Architectural Invariant**: doing I/O is not allowed for these crates.

**Architectural Invariant**: all these crates must be fuzzed.

**Architectural Invariant**: must be `#[no_std]`-compatible (optionally using the `alloc` crate). Usage of the standard
library must be opt-in through a feature flag called `std` that is enabled by default. When the `alloc` crate is optional,
a feature flag called `alloc` must exist to enable its use.

**Architectural Invariant**: no platform-dependant code (`#[cfg(windows)]` and such).

**Architectural Invariant**: no non-essential dependency is allowed.

**Architectural Invariant**: no proc-macro dependency. Dependencies such as `syn` should be pushed
as far as possible from the foundational crates so it doesn’t become too much of a compilation
bottleneck. [Compilation time is a multiplier for everything][why-care-about-build-time].
The paper [Developer Productivity For Humans, Part 4: Build Latency, Predictability,
and Developer Productivity][developer-productivity] by Ciera Jaspan and Collin Green, Google
researchers, also elaborates on why it is important to keep build times low.

**Architectural Invariant**: unless the performance, usability or ergonomic gain is really worth
it, the amount of [monomorphization] incurred in downstream user code should be minimal to avoid
binary bloating and to keep the compilation as parallel as possible. Large generic functions should
be avoided if possible.

[why-care-about-build-time]: https://matklad.github.io/2021/09/04/fast-rust-builds.html#Why-Care-About-Build-Times
[developer-productivity]: https://www.computer.org/csdl/magazine/so/2023/04/10176199/1OAJyfknInm
[monomorphization]: https://rustc-dev-guide.rust-lang.org/backend/monomorph.html

#### [`crates/ironrdp`](./crates/ironrdp)

Meta crate re-exporting important crates.

**Architectural Invariant**: this crate re-exports other crates and does not provide anything else.

#### [`crates/ironrdp-core`](./crates/ironrdp-core)

Common traits and types.

This crate is motivated by the fact that only a few items are required to build most of the other crates such as the virtual channels.
To move up these crates up in the compilation tree, `ironrdp-core` must remain small, with very few dependencies.
It contains the most "low-context" building blocks.

Most notable traits are `Decode` and `Encode` which are used to define a common interface for PDU encoding and decoding.
These are object-safe, and must remain so.

Most notable types are `ReadCursor`, `WriteCursor` and `WriteBuf` which are used pervasively for encoding and decoding in a `no-std` manner.

#### [`crates/ironrdp-pdu`](./crates/ironrdp-pdu)

PDU encoding and decoding.

_TODO_: clean up the dependencies

#### [`crates/ironrdp-usb`](./crates/ironrdp-usb)

Protocol-independent USB types, descriptor parsing, validation, and transfer semantics.

#### [`crates/ironrdp-graphics`](./crates/ironrdp-graphics)

Image processing primitives.

_TODO_: break down into multiple smaller crates

_TODO_: clean up the dependencies

#### [`crates/ironrdp-svc`](./crates/ironrdp-svc)

Traits to implement RDP static virtual channels.

#### [`crates/ironrdp-dvc`](./crates/ironrdp-dvc)

DRDYNVC static channel implementation and traits to implement dynamic virtual channels.

#### [`crates/ironrdp-cliprdr`](./crates/ironrdp-cliprdr)

CLIPRDR static channel for clipboard implemented as described in MS-RDPECLIP.

#### [`crates/ironrdp-rdpdr`](./crates/ironrdp-rdpdr)

RDPDR channel implementation.

#### [`crates/ironrdp-rdpsnd`](./crates/ironrdp-rdpsnd)

Audio output channels (the static RDPSND channel and the AUDIO_PLAYBACK_DVC dynamic channels), wave codecs and a jitter-buffer policy, implemented as described in MS-RDPEA.

#### [`crates/ironrdp-egfx`](./crates/ironrdp-egfx)

EGFX dynamic channel implemented as described in MS-RDPEGFX.

#### [`crates/ironrdp-rdpeai`](./crates/ironrdp-rdpeai)

AUDIO_INPUT dynamic channel for client microphone capture implemented as described in MS-RDPEAI.

#### [`crates/ironrdp-rdpaudio`](./crates/ironrdp-rdpaudio)

Audio endpoint redirection dynamic channel clients and PDU codecs (`RDPAUDIO_DEVICE_ENUMERATOR`, `RDPAUDIO_OUTPUT_DATA`, `RDPAUDIO_INPUT_DATA`), following the Windows App client because no Microsoft Open Specification documents the channels.
The data channels reuse the `ironrdp-rdpsnd` and `ironrdp-rdpeai` clients; the crate takes the endpoint list from its caller, reports endpoint selections through handlers, and performs no I/O.

#### [`crates/ironrdp-rdpeusb`](./crates/ironrdp-rdpeusb)

URBDRC dynamic channel state machines, PDU codecs, and USB device backend interfaces implemented as described in MS-RDPEUSB.
The crate performs no USB I/O; host device access belongs to a backend.

#### [`crates/ironrdp-rdpepnp`](./crates/ironrdp-rdpepnp)

PNPDR and FileRedirectorChannel dynamic channel clients and PDU codecs implemented as described in MS-RDPEPNP.
The crate performs no device I/O; an embedder supplies the device descriptions and a backend that opens and drives file handles, such as the Windows one of [`crates/ironrdp-rdpepnp-native`](./crates/ironrdp-rdpepnp-native).

#### [`crates/ironrdp-rdpecam`](./crates/ironrdp-rdpecam)

Video capture dynamic channel client and backend boundary implemented as described in MS-RDPECAM.
The crate performs no camera I/O and advertises only devices explicitly supplied by its caller.
The Windows Media Foundation capture backend lives in [`crates/ironrdp-rdpecam-native`](./crates/ironrdp-rdpecam-native).

#### [`crates/ironrdp-egfx-native`](./crates/ironrdp-egfx-native)

Native H.264 decoders for the `ironrdp-egfx` decoder trait; on Windows, the Media Foundation decoder transform.

#### [`crates/ironrdp-rdpegt`](./crates/ironrdp-rdpegt)

Geometry tracking dynamic channel client and PDU codecs implemented as described in MS-RDPEGT.

#### [`crates/ironrdp-rdpev`](./crates/ironrdp-rdpev)

Video redirection (TSMF) dynamic channel client and PDU codecs implemented as described in MS-RDPEV.
It tracks presentations, streams, and channels, and hands formats, samples, playback state, geometry, and volume to an embedder-supplied media handler; it decodes no media.

#### [`crates/ironrdp-rdpevor`](./crates/ironrdp-rdpevor)

Video optimized remoting dynamic channel clients implemented as described in MS-RDPEVOR.
Its presenter decodes H.264 through the `ironrdp-egfx` decoder trait and places pictures with MS-RDPEGT geometry; it performs no I/O and takes time from a caller-supplied clock.

#### [`crates/ironrdp-mmr`](./crates/ironrdp-mmr)

Azure Virtual Desktop multimedia redirection dynamic channel client and protobuf message codecs, following the Windows App client because no Microsoft Open Specification documents the channel.
The crate hands media frames, playback control, overlay placement and WebRTC messages to a handler and performs no I/O or media decoding.

#### [`crates/ironrdp-rdpev-native`](./crates/ironrdp-rdpev-native)

Media handlers for `ironrdp-rdpev` (TSMF) and `ironrdp-mmr` (multimedia redirection) on a shared playback engine: it decodes with the platform's decoders (Media Foundation on Windows, none elsewhere), plays audio through `ironrdp-rdpsnd-native`, and returns due pictures, scaled and clipped to the server's placement, for the caller to composite.

#### [`crates/ironrdp-rdpel`](./crates/ironrdp-rdpel)

Location dynamic channel client and PDU codecs implemented as described in MS-RDPEL.
The crate forwards only location data supplied by its caller and performs no location acquisition or I/O.

#### [`crates/ironrdp-rdpet`](./crates/ironrdp-rdpet)

Telemetry dynamic channel client and PDU codec implemented as described in MS-RDPET.
The crate sends only the connection milestones measured by its caller and reads no clock.

#### [`crates/ironrdp-rdpemsc`](./crates/ironrdp-rdpemsc)

Mouse cursor dynamic channel client, server, and PDU codecs implemented as described in MS-RDPEMSC.
The client queues pointer updates for the caller, which applies them through its existing MS-RDPBCGR pointer handling; the crate performs no I/O.

#### [`crates/ironrdp-gfxredir`](./crates/ironrdp-gfxredir)

RemoteApp graphics redirection dynamic channel client and PDU codecs, following FreeRDP's `gfxredir` channel since the channel has no published specification.
The server presents RemoteApp windows from buffers in shared memory pools, as WSLg's compositor does; the crate performs no I/O, and an embedder maps the pools and shows the windows.

#### [`crates/ironrdp-rdpadrv`](./crates/ironrdp-rdpadrv)

Audio level and drive letter persistence dynamic channel clients, servers, and PDU codecs implemented as described in MS-RDPADRV.
The crate reports the values a session wants persisted through handlers and performs no storage or I/O.

#### [`crates/ironrdp-rdpetxt`](./crates/ironrdp-rdpetxt)

Text input dynamic channel client, server, and PDU codecs implemented as described in MS-RDPETXT.
The client tracks the focused remote edit control and inserts text committed by its caller; it hosts no input method and performs no I/O.

#### [`crates/ironrdp-rdpeci`](./crates/ironrdp-rdpeci)

Core input dynamic channel client processor and PDU codecs implemented as described in MS-RDPECI.
Input events reuse the fast-path input event type from `ironrdp-pdu`, whose wire format the channel shares.

#### [`crates/ironrdp-w365`](./crates/ironrdp-w365)

Windows 365 battery status, power request, screen capture redirection, and virtual desktop control dynamic channel clients and PDU codecs, following the Windows App client because no Microsoft Open Specification documents the channels.
The crate takes battery readings and screenshots from its caller, reports power-request changes, save results, and switch-to-local and local-action requests through handlers, and performs no I/O.

#### [`crates/ironrdp-rdpexps`](./crates/ironrdp-rdpexps)

XPS print (Easy Print) printer ticket and printer driver dynamic channel clients and PDU codecs, as described in MS-RDPEXPS.
The crate answers each request through a handler that stands for the client printer driver, reports closed asynchronous properties dialogs through its processor, and performs no I/O.
The Windows handlers live in the `easy_print` module of [`crates/ironrdp-rdpdr-native`](./crates/ironrdp-rdpdr-native), next to the printer backend that prints the XPS jobs.

#### [`crates/ironrdp-rdptwain`](./crates/ironrdp-rdptwain)

TWAIN scanner redirection dynamic channel client and PDU codecs, following the Windows App client because no Microsoft Open Specification documents the channel.
The crate forwards each TWAIN request to a local data source manager through a handler and performs no I/O.
The local backends live in [`crates/ironrdp-rdptwain-native`](./crates/ironrdp-rdptwain-native).

#### [`crates/ironrdp-rdsext`](./crates/ironrdp-rdsext)

Named pipe redirection, UI Automation notify, monitor configuration, ShellExecute redirection, and RemoteApp auxiliary redirection dynamic channel clients and PDU codecs, following the Windows clients because no Microsoft Open Specification documents the channels.
The crate takes monitor descriptions and pipe data from its caller, reports pipe events and server notifications through handlers, asks handlers whether to open a URI and to change the desktop composition priority, and performs no I/O.
#### [`crates/ironrdp-teamsredir`](./crates/ironrdp-teamsredir)

Microsoft Teams media optimization dynamic channel clients and JSON message codecs (WebRTC redirection, SlimCore loading, and WebView call remoting), following the Windows App client because no Microsoft Open Specification documents the channels.
The crate hands method calls, SlimCore requests, and page traffic to handlers that own the WebRTC stack, the media engine, and the browser view, and performs no I/O.

#### [`crates/ironrdp-rdpewa`](./crates/ironrdp-rdpewa)

RDPEWA dynamic virtual channel for WebAuthn redirection as described in MS-RDPEWA.
The Windows backend lives in [`crates/ironrdp-rdpewa-native`](./crates/ironrdp-rdpewa-native).

#### [`crates/ironrdp-rdpear`](./crates/ironrdp-rdpear)

Authentication-redirection dynamic channel framing, borrowed DER inner-packet codecs, portable NDR wire profiles, and an encrypted-payload backend boundary as described in MS-RDPEAR.
The crate performs no authentication or I/O and does not enable Remote Credential Guard by itself.

#### [`crates/ironrdp-assistance`](./crates/ironrdp-assistance)

Remote Assistance building blocks: the session-initialization channel (`remdesk`, MS-RA) with its expert (client) and novice (server) processors, the multiparty channel (`encomsp`, MS-RDPEMC) with its client and server processors, and parsing of `.msrcincident` invitations with LHTICKET decryption and PassStub encryption (MS-RAI, following FreeRDP).
The crate takes invitation text and passwords from its caller, has handlers judge credentials and report outcomes, and performs no I/O.

#### [`crates/ironrdp-rdpsec`](./crates/ironrdp-rdpsec)

Standard RDP Security key exchange and packet protection for legacy RC4 connections (MS-RDPBCGR section 5.3).
The connector, activation sequences and active session share one pair of cipher streams per connection.

#### [`crates/ironrdp-connector`](./crates/ironrdp-connector)

State machines to drive an RDP connection sequence.
The experimental `remote-guard` feature owns the SSPI-to-RDPEAR backend and moves a completed CredSSP context into the authentication DVC without adding authentication dependencies to `ironrdp-rdpear`.
See the connector README for supported operations and interoperability limits.

#### [`crates/ironrdp-session`](./crates/ironrdp-session)

State machines to drive an RDP client session.

#### [`crates/ironrdp-input`](./crates/ironrdp-input)

Utilities to manage and build input packets.

#### [`crates/ironrdp-keyboard-layout`](./crates/ironrdp-keyboard-layout)

Windows keyboard layout tables and a keyboard state machine that turns client scancodes into virtual keys and text the way Windows does, for servers that do not run Windows' input stack.
The tables are generated by [`crates/ironrdp-keyboard-layout-generator`](./crates/ironrdp-keyboard-layout-generator).

#### [`crates/ironrdp-rdcleanpath`](./crates/ironrdp-rdcleanpath)

RDCleanPath PDU structure used by IronRDP web client and Devolutions Gateway.

#### [`crates/ironrdp-error`](./crates/ironrdp-error)

Lightweight and `no_std`-compatible generic `Error` and `Report` types.
The `Error` type wraps a custom consumer-defined type for domain-specific details (such as `PduErrorKind`).

#### [`crates/ironrdp-propertyset`](./crates/ironrdp-propertyset)

The main type is `PropertySet`, a key-value store for configuration options.

#### [`crates/ironrdp-rdpfile`](./crates/ironrdp-rdpfile)

Loader and writer for the .RDP file format.

### Extra Tier

Higher level libraries and binaries built on top of the core tier.
Guidelines and constraints are relaxed to some extent.

#### [`crates/ironrdp-blocking`](./crates/ironrdp-blocking)

Blocking I/O abstraction wrapping the state machines conveniently.

This crate is an **API Boundary**.

#### [`crates/ironrdp-async`](./crates/ironrdp-async)

Provides `Future`s wrapping the state machines conveniently.

This crate is an **API Boundary**.

#### [`crates/ironrdp-tokio`](./crates/ironrdp-tokio)

`Framed*` traits implementation above `tokio`’s traits.

This crate is an **API Boundary**.

#### [`crates/ironrdp-futures`](./crates/ironrdp-futures)

`Framed*` traits implementation above `futures`’s traits.

This crate is an **API Boundary**.

#### [`crates/ironrdp-tls`](./crates/ironrdp-tls)

TLS boilerplate common with most IronRDP clients.

NOTE: it’s not yet clear if this crate is an API Boundary or an implementation detail for the native clients.

#### [`crates/ironrdp-client`](./crates/ironrdp-client)

Reusable client engine library: holds the `Config`/`ConfigBuilder`, the `RdpClient` runtime,
input/output event types, and the WebSocket transport. Consumed by `ironrdp-viewer` and any
other embedder (e.g. a headless agent).

#### [`crates/ironrdp-vmconnect`](./crates/ironrdp-vmconnect)

Hyper-V VM console front-end implementing the PCB → TLS → CredSSP → X.224 connection ordering.
This crate is an **API Boundary**, exposed directly through the `ironrdp` meta crate's optional
`vmconnect` feature and integrated into `ironrdp-client` through its optional `vmconnect` feature.

#### [`crates/ironrdp-viewer`](./crates/ironrdp-viewer)

Portable RDP client binary without GPU acceleration. A thin wrapper around `ironrdp-client`
that adds the winit/softbuffer GUI event loop, the clap CLI, the inquire prompts and the
`.rdp` file / PropertySet plumbing.

#### [`crates/ironrdp-daemon`](./crates/ironrdp-daemon)

Reusable persistent RDP-session support. It provides local RPC daemon lifecycle and
server handling, retained framebuffer, input and screenshot handling, session log buffering, NOW
endpoint management, and durable NOW operations. Its RPC schema and transport dependency is
[`ironrdp-rpc`](./crates/ironrdp-rpc).

#### [`crates/ironrdp-rpc`](./crates/ironrdp-rpc)

Shared local RPC protocol and transport: typed request/response schema, binary codecs, framed
messages, Unix-domain-socket and Windows named-pipe transports. Used by `ironrdp-daemon` and its
local clients (`ironrdp-agent`, `ironrdp-viewer`, `ironrdp-activex`); both endpoints must use
compatible protocol versions.

#### [`client/mstsc`](./client/mstsc)

Windows-only Rustolonia client that hosts the `ironrdp-activex` control in-process and drives it through its COM automation interface.
It is a Cargo workspace of its own, because it needs a static C runtime and a prebuilt Rustolonia host that the main workspace does not use.
`cargo xtask ci` does not build it.

#### [`crates/ironrdp-web`](./crates/ironrdp-web)

WebAssembly high-level bindings targeting web browsers.

This crate is an **API Boundary** (WASM module).

#### [`web-client/iron-remote-desktop`](./web-client/iron-remote-desktop)

Protocol-agnostic web component and NPM package for remote desktop sessions.
Used by `iron-svelte-client` as a Web Component.

This crate is an **API Boundary**.

**Architectural Invariant**: `iron-remote-desktop` must remain completely agnostic of any specific
remote protocol (RDP, VNC, or otherwise). It defines the universal surface for features that are
meaningful regardless of the underlying protocol: keyboard and mouse input, canvas rendering,
clipboard text/binary transfer, resize, connection lifecycle, and cursor style.

A method belongs in the base API if **either** of the following is true:

1. **The web component itself needs to call it** to implement transparent, protocol-independent
   behaviour (e.g., `supportsUnicodeKeyboardShortcuts()` is called internally by the component
   to adapt keyboard handling, without consumer involvement).
2. **The feature is universal** — every reasonable remote protocol backend would implement it
   in a meaningful way (e.g., resize, clipboard text/binary, cursor style).

If neither applies, particularly if the method exposes protocol wire concepts such as PDU
fields, lock IDs, stream IDs, or protocol-specific flags, it belongs in the backend and must
be delivered via the extension mechanism.

The extension system works as follows:
- `Extension` is typed as `unknown`; intentionally opaque at this layer.
- Backends define their own concrete `Extension` types and factory functions.
- The consumer calls `userInteraction.configBuilder().withExtension(ext)` or
  `userInteraction.invokeExtension(ext)` at runtime.
- `iron-remote-desktop` passes the value through to the backend without inspection.
- The backend (e.g., `iron-remote-desktop-rdp`) interprets it meaningfully.

See [`web-client/iron-remote-desktop-rdp`](./web-client/iron-remote-desktop-rdp) for a concrete
example: RDP-specific capabilities such as `preConnectionBlob`, `displayControl`, `credentialsCallback`,
and `enableCredssp` are all delivered as backend extensions, not as base API surface.

#### [`web-client/iron-remote-desktop-rdp`](./web-client/iron-remote-desktop-rdp)

RDP backend for `iron-remote-desktop`. Implements `RemoteDesktopModule` using the WASM bindings
from `ironrdp-web`, and exposes RDP-specific Extension factory functions.

This crate is an **API Boundary**.

#### [`web-client/iron-svelte-client`](./web-client/iron-svelte-client)

Web-based frontend using `Svelte` and `Material` frameworks.

#### [`crates/ironrdp-cliprdr-native`](./crates/ironrdp-cliprdr-native)

Native CLIPRDR backend implementations.

#### [`crates/ironrdp-rdpei-native`](./crates/ironrdp-rdpei-native)

Windows touch and pen injection for RDPEI server consumers.
Owns native input devices and contact timing without coupling injection to a server runtime or companion process.

#### [`crates/ironrdp-rdptwain-native`](./crates/ironrdp-rdptwain-native)

The local TWAIN backend for the `ironrdp-rdptwain` client: the 64-bit TWAIN 2 data source manager, loaded in process.
Requests run on a worker thread, so a request that waits for the user does not hold the session loop.
[`crates/ironrdp-client`](./crates/ironrdp-client) integrates it through its optional `twain` feature.

#### [`crates/ironrdp-teamsredir-native`](./crates/ironrdp-teamsredir-native)

Endpoint backends for the Microsoft Teams channels of [`crates/ironrdp-teamsredir`](./crates/ironrdp-teamsredir): WebRTC redirection on the pure Rust webrtc-rs stack with audio through `ironrdp-rdpsnd-native`, the call remoting page in a hidden WebView2 on Windows, and a SlimCore endpoint that declines to load the proprietary media engine.
Media and ICE traffic leave the endpoint directly; only signaling crosses the session.
[`crates/ironrdp-client`](./crates/ironrdp-client) integrates it through its optional `teams-webrtc`, `teams-webview`, and `teams-slimcore` features.

#### [`crates/ironrdp-rdpeusb-native`](./crates/ironrdp-rdpeusb-native)

nusb backend for the MS-RDPEUSB client, handling device selection, discovery, and USB I/O outside the session loop.
[`crates/ironrdp-client`](./crates/ironrdp-client) integrates it through its optional `usb` feature.

#### [`crates/ironrdp-rdpepnp-native`](./crates/ironrdp-rdpepnp-native)

Windows backend for the MS-RDPEPNP client: lists the MTP and PTP devices of the computer and runs the server's reads, writes and I/O controls as overlapped I/O on their device interfaces.
[`crates/ironrdp-client`](./crates/ironrdp-client) integrates it through its optional `pnp` feature.

#### [`crates/ironrdp-rdsext-native`](./crates/ironrdp-rdsext-native)

Backends for the clients of [`crates/ironrdp-rdsext`](./crates/ironrdp-rdsext): a bridge from shared pipes to local Windows pipe servers on a tokio runtime, monitor descriptions built from the Windows display configuration, the ShellExecute redirection URI allow-list and URI launches through the operating system, and MMCSS scheduling on Windows.
[`crates/ironrdp-client`](./crates/ironrdp-client) integrates the named pipe, notify, and monitor configuration channels through its optional `rdsext` feature, and ShellExecute and RemoteApp auxiliary redirection through its optional `rdsredir` feature.

#### [`crates/ironrdp-sspi-native`](./crates/ironrdp-sspi-native)

Windows SSPI security packages in place of the sspi crate's: a CredSSP security provider for `ironrdp-connector`, and the SSPI client context with which `ironrdp-mstsgu` authenticates to an RD Gateway.
[`crates/ironrdp-mstsgu`](./crates/ironrdp-mstsgu) and [`crates/ironrdp-client`](./crates/ironrdp-client) integrate it through their optional `native-sspi` features.

#### [`crates/ironrdp-cfg`](./crates/ironrdp-cfg)

IronRDP-related utilities for ironrdp-propertyset.

### Internal Tier

Crates that are only used inside the IronRDP project, not meant to be published.
This is mostly test case generators, fuzzing oracles, build tools, and so on.

**Architecture Invariant**: these crates are not, and will never be, an **API Boundary**.

#### [`crates/ironrdp-pdu-generators`](./crates/ironrdp-pdu-generators)

`proptest` generators for `ironrdp-pdu` types.

#### [`crates/ironrdp-session-generators`](./crates/ironrdp-session-generators)

`proptest` generators for `ironrdp-session` types.

#### [`crates/ironrdp-keyboard-layout-generator`](./crates/ironrdp-keyboard-layout-generator)

Windows-only tool that reads the keyboard layout DLLs of the Windows installation it runs on and generates the tables of `ironrdp-keyboard-layout`.

#### [`crates/ironrdp-testsuite-core`](./crates/ironrdp-testsuite-core)

Single test binary for portable Sans-I/O behavior (see [Testing](#testing)).

**Architectural Invariant**: no dependency from another tier is allowed. It must be the case that
compiling and running the core test suite does not require building any library from the extra tier.
This is to keep iteration time short.

#### [`crates/ironrdp-testsuite-extra`](./crates/ironrdp-testsuite-extra)

Single test binary for I/O, native backends and integration requiring Extra dependencies (see [Testing](#testing)).

#### [`crates/ironrdp-fuzzing`](./crates/ironrdp-fuzzing)

Provides test case generators and oracles for use with fuzzing.

#### [`crates/ironrdp-capture-replay`](./crates/ironrdp-capture-replay)

Offline direct-TCP RDP capture analysis that routes recovered plaintext and exports payload-free replay diagnostics with rendered framebuffer snapshots.

#### [`fuzz`](./fuzz)

Fuzz targets for code in core tier.

#### [`xtask`](./xtask)

IronRDP’s free-form automation using Rust code.

### Community Tier

Crates provided and maintained by the community. Core maintainers will not invest a lot of time into
these. One or several community maintainers are associated to each one.

The IronRDP team is happy to accept new crates but may not necessarily commit to keeping them
working when changing foundational libraries. We promise to notify you if such a crate breaks, and
will always try to fix things when it's a minor change.

#### [`crates/ironrdp-acceptor`](./crates/ironrdp-acceptor) (@mihneabuz)

State machines to drive an RDP connection acceptance sequence

#### [`crates/ironrdp-server`](./crates/ironrdp-server) (@mihneabuz)

Extendable skeleton for implementing custom RDP servers.

#### [`crates/ironrdp-server-session`](./crates/ironrdp-server-session) (@uchouT)

State machines to drive the server side of an RDP session after the connection sequence.

**Architectural Invariant**: the crate does no I/O and reads no clock or random source itself.

**Architectural Invariant**: the crate holds protocol state only. The transport, the write queue,
and state that outlives a connection belong to the driver, and so do rules that only manage them.
The driver passes in what the protocol needs to know about them, such as when a PDU was sent.

#### [`crates/ironrdp-mstsgu`](./crates/ironrdp-mstsgu) (@steffengy)

Terminal Services Gateway Server Protocol implementation.

#### [`crates/ironrdp-srtp`](./crates/ironrdp-srtp)

SRTP and SRTCP packet protection (RFC 3711, with the AES-GCM profiles of RFC 7714) shared by the DirectStream and Nano transports: key derivation, the rollover counter and replay window of each source, and the bound on tracked sources.
The crate performs no I/O, is `no_std` with `alloc`, and is fuzzed.

#### [`crates/ironrdp-rdpnano`](./crates/ironrdp-rdpnano)

Codecs and connection state machine for the Nano transport stack that Azure Virtual Desktop can select during orchestration, following the Windows App client because no Microsoft Open Specification documents it.
The crate performs no I/O.

#### [`crates/ironrdp-rdpnano-tokio`](./crates/ironrdp-rdpnano-tokio)

Tokio UDP driver for the `ironrdp-rdpnano` connection state machine.

#### [`crates/ironrdp-directstream`](./crates/ironrdp-directstream)

Azure Virtual Desktop DirectStream transport: orchestration fields and selection rules, DTLS certificate pinning, the calling service login parameters, Trouter and conversation messages, the SDP offer and answer, the RTP data mode of the data channel, H.264 depacketization, a connection state machine, media channel bookkeeping, and the DirectStream graphics (`Microsoft::Windows::RDS::DsGfx`) dynamic channel client and PDU codecs, following the Windows App client because no Microsoft Open Specification documents the transport or the channel.
The DsGfx channel only signals streams whose video arrives over a DirectStream media channel; the client reports stream presentation requests through a handler.
The crate performs no I/O.

#### [`crates/ironrdp-directstream-tokio`](./crates/ironrdp-directstream-tokio)

Drives the DirectStream state machine with tokio: calling service signalling, ICE, a pinned DTLS handshake, the SCTP or RTP data channel that carries RDP, and SRTP video reception.
Neither the calling service paths nor the RTP data channel are tested against a Microsoft session host.

#### [`crates/ironrdp-glutin-renderer`](./crates/ironrdp-glutin-renderer) (no maintainer)

`glutin` primitives for OpenGL rendering.

#### [`crates/ironrdp-client-glutin`](./crates/ironrdp-client-glutin) (no maintainer)

GPU-accelerated RDP client using glutin.

#### [`crates/ironrdp-replay-client`](./crates/ironrdp-replay-client) (no maintainer)

Utility tool to replay RDP graphics pipeline for debugging purposes.

## Cross-Cutting Concerns

This section talks about the things which are everywhere and nowhere in particular.

### General

- Dependency injection when runtime information is necessary in core tier crates (no system call such as `gethostname`)
- Keep non-portable code out of core tier crates
- Make crate `no_std`-compatible wherever possible
- Facilitate fuzzing
- In libraries, provide concrete error types either hand-crafted or using `thiserror` crate
- In binaries, use the convenient catch-all error type `anyhow::Error`
- Free-form automation a-la `make` following [`cargo xtask`](https://github.com/matklad/cargo-xtask) specification

### Avoid I/O wherever possible

**Architecture Invariant**: core tier crates must never interact with the outside world. Only extra tier crates
such as `ironrdp-client`, `ironrdp-web` or `ironrdp-async` are allowed to do I/O.

### Continuous integration

We use GitHub action and our workflows simply run `cargo xtask`.
The expectation is that, if `cargo xtask ci` passes locally, the CI will be green as well.

**Architecture Invariant**: `cargo xtask ci` and CI workflow must be logically equivalents. It must
be the case that a successful `cargo xtask ci` run implies a successful CI workflow run and vice versa.

### MSRV policy

IronRDP libraries follow a conservative MSRV (Minimum Supported Rust Version) policy.

**Definition**: The MSRV is the oldest of:

- the latest stable Rust release that is at least 6 months old;
- the Rust version packaged by the [latest Fedora stable release](https://packages.fedoraproject.org/pkgs/rust/rust/); or
- the Rust version available in [Debian stable-backports](https://packages.debian.org/search?suite=all&arch=any&searchon=names&keywords=rust).

**Toolchain and CI**: The Rust toolchain pinned in `rust-toolchain.toml` is both the project toolchain and the MSRV validated by CI.
The `rust-version` key in each published crate's `Cargo.toml` is kept in sync with this toolchain version.
The workspace is compiled once using the pinned toolchain to keep CI efficient; there are no separate CI jobs dedicated to validating older Rust versions.

**Architecture Invariant**: The MSRV is not validated by a separately configured toolchain or a dedicated CI job.
The pinned toolchain in `rust-toolchain.toml` serves as the single source of truth.

**Bumping the MSRV**: The MSRV may be bumped when:

- a dependency requires a newer version of Rust; or
- a newer Rust feature offers a clear maintenance, correctness, or performance benefit.

MSRV bumps must be documented in the release notes and must not occur in patch releases.

### Testing

#### Where to put a test

Test observable behavior through the public API.
Use two product test binaries to reduce repeated linking and let more cases run in parallel within each binary.
Add modules under the appropriate suite’s `tests/main.rs`.

- [Core](./crates/ironrdp-testsuite-core/AGENTS.md) covers portable Sans-I/O behavior, such as decoding a message or advancing a state machine.
  Tests can span several crates as long as building and running Core requires no Extra libraries.
- [Extra](./crates/ironrdp-testsuite-extra/AGENTS.md) covers I/O, native backends and integration that requires Extra dependencies.
  Repeat a protocol case here only if the integration can fail in a way Core cannot observe.

These rules describe the target layout.
The `integration_tests_core` target still builds `ironrdp-async` through the [development dependencies of `ironrdp-testsuite-core`](./crates/ironrdp-testsuite-core/Cargo.toml).
It also runs [UDP loopback tests](./crates/ironrdp-testsuite-core/tests/rdpnano/loopback.rs) and, on Windows, [Media Foundation decoder tests](./crates/ironrdp-testsuite-core/tests/rdpevor/mod.rs) that belong in Extra.
The [workspace checks](./xtask/src/check.rs) still run other test binaries.
Before disabling a target, verify that its replacement covers the same behavior on each applicable platform and feature configuration.
Track compilation and execution separately, including explicitly selected targets and ignored cases.

#### When a separate harness is justified

Keep a strict allowlist of test harnesses across all crates.
Even during migration, add no new harness without an approved exception.
Count library and binary unit test harnesses, integration targets, doctests and helpers that act as harnesses, even when the default workspace command skips them.
For each exception, explain why neither suite suffices and show at least one of the following.

- Only a separate harness can exercise the actual behavior faithfully.
- Measured performance gains justify maintaining another harness.
- Moving independent repository infrastructure into a product suite would couple the two.

Private access, existing practice, migration effort and platform specificity alone do not justify exceptions.
`xtask` qualifies as independent infrastructure.
`cargo test --workspace` skips its harness.
CI runs `cargo test --locked -p xtask --bin xtask` in parallel with product checks.

#### Exercising a process

Prefer a public in-process API, then an existing production executable.
If isolation or feature selection requires a helper, keep it narrowly focused and unpublished.
Keep scenario selection and assertions in the suite wherever practical.
Do not add test-only options to a production CLI.
Consider a [separate harness](#when-a-separate-harness-is-justified) only if these options fall short.

For each incompatible configuration, CI must supply the path to the matching prebuilt executable and fail if the path is missing or invalid.
Locally, use `escargot` to build on demand.
Isolate each child’s environment, bound its lifetime, retain diagnostics and clean up processes and temporary files even on failure.

#### Coverage and execution

Choose the smallest set of configurations that exercises each distinct behavior, including feature interactions and behavior with features disabled.

**Architectural Invariant**

Product tests must be reproducible without external resources.
Limit their network access to loopback.
Run live interoperability checks separately from the product suites.

Use this target schedule when assigning checks.

| When | Checks |
| --- | --- |
| Every pull request | Ordinary deterministic tests |
| Every update to `master` | Expensive deterministic cases and configurations |
| Scheduled runs on suitable infrastructure | Endurance tests and live checks, with advisory failures |

When an external corpus reveals a meaningful regression, where feasible extract a minimal redistributable fixture or create a self-contained reproducer and add a permanent regression test to the appropriate centralized suite.
It should run on every PR without downloading the external corpus.

Provide a local reproducer and individual results for expensive and scheduled checks.
A reliable selector may add early coverage on a pull request, but model recommendations must never replace a guaranteed run.

#### Measuring test layout changes

Use end-to-end pull request CI wall time as the primary measure.
Optimize CI and measure the resulting baseline before comparing suite layouts.
Measure cache changes separately.
Once migration to two suites is complete, compare the usual schedule with running both suites in parallel under the same workload and cache conditions.
Compare running three suites in parallel (for example, splitting Viewer and Agent into an Applications suite) against the faster two-suite schedule.
Use repeated runs to assess variation, runner minutes and local iteration costs before deciding what improvement justifies another harness.

#### Fuzzing

See [`fuzz/README.md`](./fuzz/README.md).

#### Readability

Do not include huge binary chunks directly in source files (`*.rs`). Place these in separate files (`*.bin`, `*.bmp`)
and include them using macros such as `include_bytes!` or `include_str!`.

#### Use `expect-test` for snapshot testing

When comparing structured data (e.g.: error results, decoded PDUs), use `expect-test`. It is both easy to create
and maintain such tests. When something affecting the representation is changed, simply run the test again with
`UPDATE_EXPECT=1` env variable to magically update the code.

See:

- <https://matklad.github.io/2021/05/31/how-to-test.html#Expect-Tests>
- <https://docs.rs/expect-test/latest/expect_test/>

TODO: take further inspiration from rust-analyzer

- https://github.com/rust-lang/rust-analyzer/blob/d7c99931d05e3723d878bea5dc26766791fa4e69/docs/dev/architecture.md#testing
- https://matklad.github.io/2021/05/31/how-to-test.html

#### Use `rstest` for fixture-based testing

When a test can be generalized for multiple inputs, use [`rstest`](https://github.com/la10736/rstest) to avoid code duplication.

#### Use `proptest` for property testing

It allows to test that certain properties of your code hold for arbitrary inputs, and if a failure
is found, automatically finds the minimal test case to reproduce the problem.
