# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.14.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.13.0...ironrdp-session-v0.14.0)] - 2026-12-11

### <!-- 1 -->Features

- Expose display control readiness and capabilities ([#2285](https://github.com/Devolutions/IronRDP/issues/2285)) ([851747a1c7](https://github.com/Devolutions/IronRDP/commit/851747a1c72b77cff9002ca3dbfdfda5ae200833)) 

  `ActiveStage.EncodedResize` returns `null` until the Display Control
  channel has received the server's capabilities, and the .NET binding
  gave a client no way to tell when that happens, so clients polled or
  retried blindly.
  
  Add `ActiveStage.DisplayControlState` (`Unavailable`, `Pending`,
  `Ready`) and `ActiveStage.DisplayControlCapabilities` (`MaxNumMonitors`,
  `MaxMonitorArea`), wrapping
  `ironrdp_session::ActiveStage::display_control_ready` and
  `display_control_capabilities`. A client checks the state after each
  `Process` call and sends its first resize once it becomes `Ready`.
  
  `display_control_ready` now takes `&self`, which Diplomat requires for a
  getter; it never needed `&mut self`.

- Encode fast-path input without the active stage ([#2288](https://github.com/Devolutions/IronRDP/issues/2288)) ([cd6c224335](https://github.com/Devolutions/IronRDP/commit/cd6c224335dd83401308d66d4de4fcac28a080c7)) 

  `ActiveStage.ProcessFastpathInput` was the only way for a .NET client to
  turn input events into wire bytes, and it takes the stage and the image,
  so input handlers had to share the lock that the PDU decode loop holds.
  On a busy screen the UI thread waited on frame decoding for every mouse
  move.
  
  Encoding needs no session state:
  `ironrdp_session::encode_fastpath_input` chunks the events into
  Fast-Path Input PDUs, and `ActiveStage::process_fastpath_input` reuses
  it, so its output is unchanged. The .NET binding exposes it as
  `FastPathInputEventIterator.Encode()`, which returns the PDUs for one
  `InputDatabase.Apply` as a `VecU8` ready for `Framed.Write`, without
  touching an `ActiveStage` or `DecodedImage`. `ProcessFastpathInput`
  stays for clients with software pointer rendering, which also redraws
  the pointer in the image.
  
  The Avalonia example sends input through `Encode()` unless software
  pointer rendering is on, and the README states which calls no longer
  need the stage lock.

- Add the MS-RDPEMSC mouse cursor dynamic channel ([#2321](https://github.com/Devolutions/IronRDP/issues/2321)) ([bbd1b879ce](https://github.com/Devolutions/IronRDP/commit/bbd1b879cead8fbb8333f94fdebe337d0c0105e5)) 

  Implements [MS-RDPEMSC] (the `Microsoft::Windows::RDS::MouseCursor`
  dynamic channel) and connects it to the client's existing pointer
  handling.
  
  The channel is **off by default** because it hasn't been run against a
  real Windows or AVD server yet. With it off, the client declines the
  channel as before, and pointer updates stay on the fast path. To turn it
  on, call `ConfigBuilder::with_mouse_cursor_channel(true)`:
  
  ```rust
  let builder = builder.with_mouse_cursor_channel(true);
  ```
  
  You can also set `ChannelConfig::mouse_cursor = true` directly.
  
  ## New crate: `ironrdp-rdpemsc`
  
  - **PDUs** (`no_std`): encode and decode for the capability advertise,
  capability confirm and pointer update messages.
  - TS_POINTERATTRIBUTE and TS_LARGEPOINTERATTRIBUTE have the same byte
  layout as in MS-RDPBCGR, so the update payloads reuse the codecs in
  `ironrdp_pdu::pointer`.
  - `PointerUpdate::as_pointer_update_data()` converts an update into the
  existing `PointerUpdateData`.
  - Encoding a version 1 capability set that carries data returns an
  error, matching what the decoder accepts.
  - **`MouseCursorClient`**: sends the version 1 capabilities when the
  channel starts, and becomes ready only when the server confirms version
  1.
  - Pointer updates are queued for the caller, up to 64 of them. Updates
  that arrive before the confirmation are queued too.
  - When the queue is full, it first drops updates that a later one
  replaces: older positions, older visible-pointer changes, and older
  shapes for the same cache slot. Applying what's left gives the same
  position, visible pointer and pointer cache. The oldest update is
  dropped only if the queue still holds a shape for 64 different cache
  slots; the client advertises 32.
    - Unexpected or malformed messages are logged and ignored.
  - **`MouseCursorServer`**: when the client advertises version 1, it
  replies with a version 1 confirmation and becomes ready. It is not wired
  into `ironrdp-server` yet.
  
  ## Wiring
  
  - `ironrdp-session`: new `ActiveStage::process_pointer_update(image,
  PointerUpdateData)`. It uses the same pointer cache, server-pointer
  setting and software rendering as fast-path pointer updates. The
  update-to-output loop in `process` moved into a private helper that both
  paths share. The helper also widens the first graphics update to a full
  refresh after a graphics reset.
  - `ironrdp-client`:
  - New `ChannelConfig::mouse_cursor` field, `false` by default, set with
  `with_mouse_cursor_channel`.
  - When it is on, `rdp.rs` registers `MouseCursorClient` on the DRDYNVC
  client.
  - The new `mouse_cursor::present` applies the queued updates after each
  session loop iteration, the same way `video::present` does. When the
  channel isn't registered, it does nothing.
  - Also updated: fuzzing oracles (decode and round-trip), the
  `ARCHITECTURE.md` entry, and both lockfiles.
  
  ## Tests (`ironrdp-testsuite-core/tests/rdpemsc`)
  
  - Spec examples from §4.1.1, §4.1.2, §4.2.1 and §4.2.2.
  - Large pointer layout (§2.2.2.6), the optional pad byte, the hidden,
  default and cached updates, and capability size and signature checks,
  including the encode-side check.
  - Client and server behaviour:
  - the handshake, including that a confirmation of capabilities the
  client didn't advertise leaves it not ready;
    - ignoring unexpected messages, and reset on close.
  - The queue:
    - a cached update still finds a shape sent 64 updates earlier;
  - the oldest update is dropped only when every queued update is a shape
  for a different cache slot;
  - a property test checks that the queued updates leave the same pointer
  state as all received updates.
  - Through `ActiveStage`: a cached pointer gives the same image as the
  shape that filled its slot, and position updates are applied.
  - A proptest round trip that also checks `encode` writes exactly
  `size()` bytes.
  
  ## Not tested
  
  - I haven't run it against a real Windows or AVD server, which is why it
  is off by default.
  - `mouse_cursor::present` in the client has no test of its own. The
  pieces on either side (client queueing and
  `ActiveStage::process_pointer_update`) are tested.
  - Locally, `cargo xtask ci` passed fmt, typos, tests, clippy, the
  feature matrix, dependencies, captures and the WASM build. It stopped at
  `wasm2wat`, which isn't installed. The fuzz step (needs `cargo-fuzz` on
  nightly) and the web step (npm) didn't run. `cargo xtask check locks`
  passes.
  - The Soft-Sync comment in `crates/ironrdp-dvc/src/client.rs` still
  names MouseCursor as a declined channel. I left it alone because the
  MS-RDPECI change touches the same line.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------

- Add MS-RDPECI core input dynamic channel ([#2319](https://github.com/Devolutions/IronRDP/issues/2319)) ([fbf2599863](https://github.com/Devolutions/IronRDP/commit/fbf25998630e1692dbea5479e33820cf0bd70acb)) 

  Add the ironrdp-rdpeci crate with the MS-RDPECI PDUs and a client
  processor for the Microsoft::Windows::RDS::CoreInput dynamic channel.
  Input events reuse the fast-path input event type, since MS-RDPECI packs
  events in the same format.
  
  The client can opt in with the `core-input` feature and
  ChannelConfig::core_input. Once the server opens the channel and selects
  version 1.0, keyboard and mouse input is sent over it; otherwise input
  stays on fast-path.

- Use zrip for QOIZ zstd compression and decompression ([#2477](https://github.com/Devolutions/IronRDP/issues/2477)) ([1e52787582](https://github.com/Devolutions/IronRDP/commit/1e52787582c0c812e66e49997ee2962d39f456db)) 

  The `qoiz` feature relies on `zstd-safe`, which binds to a C library. As
  a result, clients targeting WASM need a C compiler capable of targeting
  WASM in addition to the Rust WASM target.
  
  This PR adds `zrip`, a pure Rust zstd implementation, as an alternative
  backend for both the server compressor and session decompressor.
  `zstd-safe` stays the default because it's faster on native targets.
  `zrip` is slightly faster on WASM, and it removes the C toolchain
  requirement. The wire format is unchanged, so peers using different
  backends stay interoperable.
  
  The two new features were added:
  * `qoiz-zstd` - enables QOIZ with `zstd-safe` as the backend
  * `qoiz-zrip` - enabled QOIZ with `zrip` as the backend
  
  The existing `qoiz` feature now enables `qoiz-zstd`, preserving the
  current behavior and ensuring that existing crate consumers are
  unaffected unless they explicitly opt into the `zrip` backend.
  
  ---------

- Add display_updates session extension ([#2366](https://github.com/Devolutions/IronRDP/issues/2366)) ([950b0b1093](https://github.com/Devolutions/IronRDP/commit/950b0b10933f2bdef7c3679a6af3f4660ad95149)) 

  Let a web app stop the server's display updates while its page is
  hidden, as desktop clients do when their window is minimized.
  `session.invokeExtension(displayUpdates(false))` sends a Suppress Output
  PDU ([MS-RDPBCGR] 2.2.11.3.1) without a rectangle, and
  `displayUpdates(true)` sends one naming the whole desktop, so the server
  repaints it.
  
  Every byte the server sends crosses the WebSocket and any proxy in front
  of it, so a hidden tab otherwise keeps paying for frames nobody sees.
  
  The new `ActiveStage::encode_suppress_output` builds either PDU.
  `request_full_redraw` sends the same two back to back and now uses it.
  
  The PDU is sent only when the server advertised Suppress Output support
  in its General Capability Set; that support is read again after a
  Deactivation-Reactivation Sequence. Otherwise the toggle is ignored.

- Decode EGFX H.264 with WebCodecs ([#2551](https://github.com/Devolutions/IronRDP/issues/2551)) ([5d3130bdbc](https://github.com/Devolutions/IronRDP/commit/5d3130bdbc93cbaa2ee7fb1c8576bd3154dc25ac)) 

  The web client decodes no H.264, so its graphics pipeline falls back to
  non-AVC V8 and a scrolling 1080p page costs several megabytes a second.
  With the new `gfx_h264` extension set to true, it offers AVC420 and
  decodes it with the browser's WebCodecs `VideoDecoder`, when
  `VideoDecoder.isConfigSupported` accepts Constrained Baseline H.264. The
  extension is off by default.
  
  **EGFX, asynchronous decoding.** `H264Decoder::submit` may return
  `DecodeStatus::Pending` and hand the picture back later through
  `poll_decoded`. The pipeline holds the pending AVC420 picture and every
  command after it, then paints it and acknowledges its frame, so commands
  keep their order and frame acknowledgements give back-pressure. The
  caller passes the time: a late picture's decoder is flushed after 100
  ms, and after 2 s the picture is dropped, its frame acknowledged and its
  decoder reset. Held commands, held bytes, pictures in flight and pending
  decoded bytes are bounded across the shared and per-surface decoders.
  Synchronous decoders are unaffected, and the API change is additive.
  
  **EGFX, Annex B parsing.** `annex_b` finds IDR pictures, keeps SPS and
  PPS by id so a decoder opened mid-stream gets the sets an IDR picture
  refers to, and reads the size, profile, level and
  `video_full_range_flag` from the SPS, with checked arithmetic. A new
  `egfx_annex_b` fuzz target covers it.
  
  **Session.** `ActiveStage::poll_graphics_pipeline` paints returned
  pictures and the commands behind them, and returns the acknowledgements
  to send.
  
  **Web.** Each `VideoDecoder` is configured from the stream's SPS,
  falling back on the probed codec string. Pictures that come back as
  I420, I420A or NV12 planes, as in Chrome, go through the MS-RDPEGFX
  §3.3.8.3.1 conversion, not the browser's. Firefox on macOS returns BGRX
  pictures instead; RGBA, RGBX, BGRA and BGRX pictures are painted as the
  browser converted them. AVC444 stays off, since it needs pictures
  decoded synchronously.
  
  - After a flush WebCodecs needs a key chunk, so the access units since
  the last IDR picture given are replayed first, bounded in units, bytes
  and chunks outstanding. A flush asked for during a replay is made once
  its live chunk is given. A replay that makes no progress for one second
  with the decoder full is given up; a configuration that stalls twice in
  a row falls back on the probed codec.
  - Decoded pictures count against a 96 MiB session budget until polled.
  - The session polls the pipeline every 25 ms while pictures are pending.
  - A full-range stream that the browser reports as limited range, with a
  BT.709 matrix or none, is expanded back to full range. Chrome on macOS
  does this conversion in manual runs; no browser fixture verifies it, and
  expansion cannot restore what limited-range quantization lost.
  
  Measured in Chrome on macOS against a 1080p desktop streamed by a
  VideoToolbox encoder:
  
  | | Bandwidth | Frames/s | Browser CPU |
  |---|---|---|---|
  | Scroll, H.264 | 1.0 MB/s | 20 | 26% |
  | Scroll, V8 bitmaps | 5.0 MB/s | | |
  | Animation, H.264 | 0.19 MB/s | 27 | 22% |
  
  `iron-remote-desktop-rdp` exports `gfxH264`. #2395 also edits
  `crates/ironrdp-web/src/session.rs`; the two touch different parts of
  the session loop.

- Decode NSCodec surface bits ([#2674](https://github.com/Devolutions/IronRDP/issues/2674)) ([40d2e32cfd](https://github.com/Devolutions/IronRDP/commit/40d2e32cfd1970cf6c8a96c2b87003093baaa117)) 

  Adds an `nscodec` client codec option ([MS-RDPNSC]) with codec ID 1 and
  FreeRDP's default properties. It is off by default so that it does not
  change the codec a server picks; turn it on with `nscodec:on`, for
  example `--codecs nscodec:on` in the viewer.
  
  Set and Stream Surface Bits commands carrying NSCodec are decoded into
  the session image. A bitmap that does not fit the desktop is dropped
  before decoding, because the decoder allocates its planes from the
  bitmap's size. A bitmap that fails to decode requests a refresh, like
  the other surface bits codecs, rather than dropping the connection as
  MS-RDPNSC 3.1.5.2 suggests (a SHOULD).
  
  Tests in `ironrdp-testsuite-core` decode NSCodec through both surface
  bits commands into the image. They check that a malformed stream
  requests a redraw, that a bitmap past the right or bottom edge is
  dropped before decoding, and that the option advertises codec ID 1 with
  FreeRDP's properties only when enabled. A new `nscodec_decode` fuzz
  target, with hand-built seeds checked in `fuzz_regression.rs`, exercises
  the decoder.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------

- Surface server notification share data PDUs ([#2673](https://github.com/Devolutions/IronRDP/issues/2673)) ([db11a07872](https://github.com/Devolutions/IronRDP/commit/db11a07872d4e5bd41cef241361ce87d00e02c32)) 

  Servers send Set Keyboard IME Status, Play Sound and Status Info share
  data PDUs during normal sessions, and before this change each of them
  ended the session with "unhandled PDU". Set Keyboard Indicators was
  decoded nowhere and dropped.
  
  This change:
  
  - adds `ironrdp_pdu::rdp::server_notifications` with
  `SetKeyboardIndicatorsPdu`, `SetKeyboardImeStatusPdu`, `PlaySoundPdu`
  and `StatusInfoPdu` ([MS-RDPBCGR] 2.2.8.2.1.1, 2.2.8.2.2.1,
  2.2.9.1.1.5.1 and 2.2.5.2), plus `KeyboardIndicators` flags and
  `StatusCode` with its documented values;
  - has the x224 processor decode them and report
  `ActiveStageOutput::{KeyboardIndicators, KeyboardImeStatus, PlaySound,
  ServerStatus}`; because they only inform the client, one that does not
  decode is logged and skipped instead of ending the session;
  - forwards them as `RdpOutputEvent` variants of the same names in
  `ironrdp-client`, and exposes them in the .NET binding as
  `ActiveStageOutputType` 19 to 22 with getters;
  - logs and ignores the bitmap, offscreen, nine-grid and GDI+ cache error
  PDUs and the Persistent Key List PDU instead of ending the session.
  These are client-to-server PDUs that a server has no reason to send, and
  FreeRDP's client also logs and skips them.
  
  The viewer, web client and daemon log the new events; the ActiveX
  control ignores them.
  
  Tests in `ironrdp-testsuite-core` cover decoding and encoding of each
  PDU, that the session reports each one as its output, and that a
  truncated one is skipped. FFI tests check each .NET getter and its error
  for other outputs. The PDUs also joined the `pdu_decode` and
  `pdu_round_trip` fuzz oracles.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)

- Render drawing orders ([#2696](https://github.com/Devolutions/IronRDP/issues/2696)) ([44b9971749](https://github.com/Devolutions/IronRDP/commit/44b9971749a9f747986a450b054eadcf0c046548)) 

  Adds a software renderer for the MS-RDPEGDI drawing orders that
  `ironrdp_pdu::orders` decodes ([MS-RDPEGDI] 2.2.2), so a session can
  draw them into its image.
  
  - The new `ironrdp_session::gdi` module keeps the caches the orders
  refer to: the bitmap caches, the ten glyph caches, the glyph fragment
  cache, the monochrome and color brush caches, and the offscreen bitmap
  cache. Switch Surface redirects drawing to an offscreen bitmap and back
  to the screen. Cached bitmaps larger than their cache's tile size
  ([MS-RDPEGDI] 3.1.1.1.1) and brushes that are not 8x8 are dropped, which
  bounds the memory the caches take.
  - It draws DstBlt, PatBlt, ScrBlt, MemBlt, Mem3Blt, their Multi
  variants, OpaqueRect, MultiOpaqueRect, LineTo, Polyline, GlyphIndex,
  FastIndex and FastGlyph, with the ternary and binary raster operations
  and the hatched, pattern and cached brushes. Colors follow the color
  depth the embedder passes in.
  - `ActiveStage::set_drawing_orders` turns rendering on for Fast-Path and
  slow-path Orders updates, with fresh caches. Each update then reports
  the region it damaged. RemoteApp windowing orders in the same update are
  still forwarded, so a RemoteApp session can use both. A
  Deactivation-Reactivation Sequence turns rendering off until the
  embedder enables it again. The public `fast_path::UpdateKind` enum is
  unchanged.
  - `ironrdp_pdu::orders::ClientCacheLimits` holds the cache sizes. The
  renderer sizes its caches with `ClientCacheLimits::DEFAULT` and rejects
  cache indices beyond them, so a client that renders drawing orders must
  advertise those values.
  
  Rendering is off by default and nothing enables it here: the client
  still advertises no order support. #2697 is stacked on this PR: it
  advertises the orders and their caches, reports the color depth the
  server confirmed, and turns rendering on in `ironrdp-client`.
  
  Polygons, ellipses, SaveBitmap, nine-grid orders and Cache Bitmap
  Revision 3 are decoded but not rendered. Cache Color Table orders fill
  the six-entry color table cache, and MemBlt and Mem3Blt draw cached 8
  bpp bitmaps with the table their cacheId selects, or with the session
  palette when none was stored there (FreeRDP stores these tables but does
  not use them). A malformed order fails the update with a session error,
  since the decoder state it leaves cannot be trusted. The renderer has
  not yet been run against a live server.
  
  Tests in `ironrdp-testsuite-core` run hand-built Orders updates through
  an `ActiveStage` and check pixels: fills and clipping to the order
  bounds, 16-bit and 15-bit colors, cached bitmaps (uncompressed, RLE,
  planar, Revision 1, and the waiting list entry), ScrBlt from the screen,
  the Multi variants of DstBlt, PatBlt, ScrBlt and OpaqueRect, hatched,
  pattern and cached monochrome and color brushes, LineTo and Polyline,
  GlyphIndex, FastIndex and FastGlyph text with fragments, deltas,
  reversed and vertical layout, offscreen bitmaps, raster operations, the
  cache limits, slow-path updates and reactivation. Two properties cover
  compressed bitmaps against generated pixels and arbitrary hostile
  orders, and the new `drawing_orders_render` fuzz target runs fuzzed
  Orders updates through an `ActiveStage`.
  
  Drawing under a software pointer is tested. The advance of vertical text
  with SO_CHAR_INC_EQUAL_BM_BASE, which no source defines, has no test;
  the module docs say so.

### <!-- 4 -->Bug Fixes

- Stop RFX geometry from wrapping u16 ([#2096](https://github.com/Devolutions/IronRDP/issues/2096)) ([56d691e3ff](https://github.com/Devolutions/IronRDP/commit/56d691e3ff4f38b2ddd3c72b504a339f116f01d4)) 

  The RemoteFX decoder computed tile rectangles (xIdx * 64) and clip
  rectangles (x + width - 1) in u16 from values the server sends. A large
  tile index overflowed, panicking debug builds and wrapping in release
  builds, where the tile could land at the wrong position. A zero width or
  height could underflow the same way and widen the clip to the whole
  channel, or produce an inverted rectangle.
  
  Tile positions are now checked in u16 and clip rectangles computed in
  u32. A tile that starts past the u16 range is skipped, which draws the
  same as a tile outside the clip region, and a tile crossing the end of
  the range is cut there. Clip rectangles use exclusive bounds limited to
  the channel, so a zero-sized region rectangle or channel clips nothing,
  and a rectangle entirely outside the channel no longer leaves a
  one-pixel strip at its edge.
  
  #2095 suggested failing the frame for such a tile; skipping it keeps
  tiles past the u16 range consistent with other off-screen tiles.

- [**breaking**] Let the caller take monitor layouts ([#2401](https://github.com/Devolutions/IronRDP/issues/2401)) ([b553ed4315](https://github.com/Devolutions/IronRDP/commit/b553ed4315655d9003e37d7bcae13a029405b845)) 

  DisplayControlServer handed each received monitor layout to a handler
  callback. A callback runs inside channel processing, where the server
  cannot reach its display, so ironrdp-server spawned a blocking task per
  layout to lock the display from another thread.
  
  DisplayControlServer now keeps the layouts it receives until the caller
  takes them with take_monitor_layouts(), and is created with the
  capabilities it advertises. ironrdp-server takes the layouts after the
  DRDYNVC processor handles data, over TCP or the UDP tunnel, and passes
  them to RdpServerDisplay::request_layout() on the connection's task, in
  the order they arrived. The zero and out-of-range monitor count fallback
  moves to where the channel is attached.

- Tolerate under-declared VRDP pointer PDU ([#1536](https://github.com/Devolutions/IronRDP/issues/1536)) ([6cdd9cc206](https://github.com/Devolutions/IronRDP/commit/6cdd9cc206e8753b8462e0d045639215cc1bfb91)) 

  VirtualBox's VRDP server declares `totalLength` as 24 (the Share Control
  Header, Share Data Header, 4-byte `TS_POINTER_PDU` prefix, and leading
  2-byte `xorBpp` field) on complete slow-path pointer shape updates,
  omitting the `TS_COLORPOINTERATTRIBUTE` structure and mask bytes.
  Rejecting that mismatch in `ShareControlHeader::decode`, or splitting
  the MCS user data at byte 24 as concatenated Share Control PDUs in
  `x224::Processor`, drops the session on the first pointer shape update.
  
  Accept `totalLength = 24` on uncompressed `ShareDataPdu::Pointer` PDUs
  when `decode_slow_path_pointer` decodes a Color or New pointer attribute
  that consumes the entire payload (allowing the optional 1-byte trailing
  `pad` field specified in MS-RDPBCGR 2.2.9.1.1.4.4 and 2.2.9.1.1.4.5). In
  `x224::Processor`, gate the single-pointer check on
  `VRDP_POINTER_DECLARED_LENGTH` across `&data[offset..]` before splitting
  concatenated Share Control PDUs; a self-consistent 24-byte Cached
  Pointer PDU followed by another PDU still splits normally because
  `Cached` is not a pointer shape attribute and trailing PDU bytes fail
  the complete-pointer check.

- Place surface bits by their bitmap's size ([#2490](https://github.com/Devolutions/IronRDP/issues/2490)) ([325dcd6e80](https://github.com/Devolutions/IronRDP/commit/325dcd6e80ac8d28df3fe2700ab4e2cb85d247b0)) 

  A Set Surface Bits or Stream Surface Bits command's destination was
  turned into an inclusive rectangle by subtracting 1 from destRight and
  destBottom without a check. A server could crash the client with a zero
  destRight or destBottom, and with any destRight at or below destLeft
  through the rectangle's width. The web_replay_pdu_processing fuzz target
  from #1216 found the zero destBottom case, and until this lands its
  five-second run in CI can fail the Fuzzing job of any pull request on
  that input, as it did on #2479.
  
  MS-RDPBCGR 2.2.9.2.1.1 gives the Extended Bitmap Data's width and height
  as the size of the decoded bitmap image, and both commands carry it. For
  Set Surface Bits, 2.2.9.2.1 also says destRight and destBottom SHOULD be
  ignored. Stream Surface Bits doesn't say so (2.2.9.2.2), but its bitmap
  data has the same size either way. Uncompressed and QOI bitmaps are now
  placed at destLeft and destTop with that size, using checked arithmetic,
  and one with no pixels or one that would run past 65535 is skipped with
  a warning, as an unsupported bpp already is. A destination that
  disagrees with the bitmap no longer sets the stride an uncompressed
  bitmap is read with: A destination wider than the bitmap made the data
  look too short, and nothing was drawn.
  
  RemoteFX is decoded as before, whatever the bitmap's size says, because
  its decoder places tiles from destLeft and destTop and clips them to its
  channel's size (MS-RDPRFX 2.2.2.1.3). QOIZ data is decompressed before
  an empty bitmap is skipped, so the zstd stream its frames share stays in
  step.
  
  FreeRDP's shadow server, Weston, xrdp and IronRDP's own server all set
  width and height to the destination's extent, so nothing is drawn
  differently for them. FreeRDP's client clips to the smaller of the
  destination and the bitmap instead. For a destination at least as large
  as the bitmap the two give the same result. For a smaller one, such as
  the zero destBottom the fuzzer found, FreeRDP draws nothing and this
  draws the whole bitmap, as the spec reads.
  
  The tests in ironrdp-testsuite-core cover uncompressed surface bits with
  a zero destBottom, a destination larger than the bitmap with both
  commands and at 15, 16, 24 and 32bpp, bitmaps away from the origin, and
  bitmaps with zero width, zero height or past the coordinate range, plus
  RemoteFX, QOI and QOIZ frames from IronRDP's server encoder. Thirteen of
  the eighteen cases fail on master: Six panic, six draw nothing where the
  bitmap belongs, and one draws a QOI bitmap that claims no pixels. The
  other five pass on master and keep what it already does: Placement away
  from the origin, a RemoteFX frame with a zero bitmap size, and the QOIZ
  stream across a frame with no pixels.

- Decompress static channel chunks before reassembly ([#2602](https://github.com/Devolutions/IronRDP/issues/2602)) ([b327c18c7b](https://github.com/Devolutions/IronRDP/commit/b327c18c7bac00db8ab95397a067ff2608311e90)) 

  Static channels that negotiate CHANNEL_OPTION_COMPRESS_RDP can have
  their chunks compressed. ironrdp-svc reassembled those compressed bytes
  and passed them to the channel processor, which then failed to decode
  clipboard, drive, or DVC traffic.
  
  Decompress each compressed chunk before reassembly when a decompressor
  is available, using the compression package and history flags from the
  Channel PDU Header. Chunks carrying CHANNEL_PACKET_FLUSHED also reach
  the decompressor, even without CHANNEL_PACKET_COMPRESSED, so the
  receiver resets its history as the sender did. Keep the existing
  process() behavior for callers that do not provide one.

### <!-- 5 -->Performance

- Copy RGBA32 updates a row at a time ([#2297](https://github.com/Devolutions/IronRDP/issues/2297)) ([c3a782ff7b](https://github.com/Devolutions/IronRDP/commit/c3a782ff7b6fbd91adee0264ee5ed1a0f8cee554)) 

  A macOS client decoding 1080p AVC444 spent 37% of its busy samples
  copying RGBA32 updates one pixel at a time.

### <!-- 6 -->Documentation

- Describe the crate as client-side ([#2550](https://github.com/Devolutions/IronRDP/issues/2550)) ([f633ea7a4f](https://github.com/Devolutions/IronRDP/commit/f633ea7a4f2598afc4683bfe75df2fb614ae8696)) 

  The session state machine drives only the client end of a connection.
  The crate description, README and architecture
  entry now say so.



## [[0.13.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.12.0...ironrdp-session-v0.13.0)] - 2026-10-27

### <!-- 1 -->Features

- [**breaking**] Add `ActiveStageOutput::WindowSurfaceUpdates` for EGFX surfaces mapped to RemoteApp windows ([#2197](https://github.com/Devolutions/IronRDP/issues/2197)) ([6e54d5e9ec](https://github.com/Devolutions/IronRDP/commit/6e54d5e9ec58c69debaff96fa49bed4343348d3e))

- [**breaking**] Add `ActiveStageOutput::SessionId` and `ActiveStageOutput::LogonErrors`, reported from Save Session Info PDUs ([#2211](https://github.com/Devolutions/IronRDP/issues/2211)) ([98413f16cc](https://github.com/Devolutions/IronRDP/commit/98413f16cc3792a3debe14ef4a2956374957a615))

- Add `composite_graphics_pipeline` and `CompositedGraphics`, to composite EGFX output from a `GraphicsPipelineClient` running outside `ActiveStage` ([#2120](https://github.com/Devolutions/IronRDP/issues/2120)) ([c25dba154b](https://github.com/Devolutions/IronRDP/commit/c25dba154b39a865c2a9ebc5c9074d16227ff2dd))

### <!-- 4 -->Bug Fixes

- The QOIZ decompressor no longer loops forever on an empty update ([#2147](https://github.com/Devolutions/IronRDP/issues/2147)) ([b343a6f9d3](https://github.com/Devolutions/IronRDP/commit/b343a6f9d3fedd2306204f668f745bfc44411ade))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-egfx` public dependency to 0.5

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.11

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-rdpei` public dependency to 0.3

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.12.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.11.0...ironrdp-session-v0.12.0)] - 2026-10-23

### <!-- 1 -->Features

- [**breaking**] Add `ActiveStageOutput::ServerRedirection` and `x224::ProcessorOutput::ServerRedirection`, reported when the server sends a Server Redirection PDU during the session ([#2208](https://github.com/Devolutions/IronRDP/issues/2208)) ([485657a6ec](https://github.com/Devolutions/IronRDP/commit/485657a6eca682a0356e100a9fda229342861fd7))

- [**breaking**] `ActiveStage::process` and `x224::Processor::process` take the frame arrival time as a new `received_at` parameter, used to answer continuous reliable bandwidth measurements during the session ([#2012](https://github.com/Devolutions/IronRDP/issues/2012)) ([9be90a7674](https://github.com/Devolutions/IronRDP/commit/9be90a767483cb4ac8153425a177da8ebfbde132))

- [**breaking**] Add `ActiveStageOutput::AutoReconnectCookie` and `ActiveStageOutput::AutoReconnectFailed`, with matching `x224::ProcessorOutput` variants, to resume a session through `ClientConnector::with_auto_reconnect_cookie` ([#1501](https://github.com/Devolutions/IronRDP/issues/1501)) ([74b3365c1f](https://github.com/Devolutions/IronRDP/commit/74b3365c1f98c0da6feed7507779c67e1b8e6d08)) ([#1662](https://github.com/Devolutions/IronRDP/issues/1662)) ([34d7b31dc5](https://github.com/Devolutions/IronRDP/commit/34d7b31dc5039273dc5502d0ca3301f256eb6154))

- [**breaking**] Add `ActiveStageOutput::SaveSessionInfo` and `x224::ProcessorOutput::SaveSessionInfo`, reporting whether a Save Session Info PDU signals a completed logon ([#1522](https://github.com/Devolutions/IronRDP/issues/1522)) ([57b1366650](https://github.com/Devolutions/IronRDP/commit/57b13666506dc40c15b4c4702d35150beee99133))

- [**breaking**] Add `ActiveStageOutput::MonitorLayout` and `x224::ProcessorOutput::MonitorLayout` for the server-reported monitor layout ([#1675](https://github.com/Devolutions/IronRDP/issues/1675)) ([063efcdc30](https://github.com/Devolutions/IronRDP/commit/063efcdc3088d8f44e423cc322077d40bf9aadf2))

- [**breaking**] Add `ActiveStage::set_window_support_level` and forward decoded windowing orders as `ActiveStageOutput::WindowingOrders` when window support is negotiated; `fast_path::UpdateKind` gains an `Orders` variant ([#1631](https://github.com/Devolutions/IronRDP/issues/1631)) ([0c3fbe78b4](https://github.com/Devolutions/IronRDP/commit/0c3fbe78b4366533b9fcea046b2b53654e003a72)) ([#2195](https://github.com/Devolutions/IronRDP/issues/2195)) ([2bc793ef3f](https://github.com/Devolutions/IronRDP/commit/2bc793ef3f5bb21b4a219175e653a2f65d6f5dac))

- [**breaking**] `ActiveStage::get_dvc` and `x224::Processor::get_dvc` take `&self` and return a typed `DynamicChannelRef`, and `get_dvc_by_channel_id` takes the processor type ([#1377](https://github.com/Devolutions/IronRDP/issues/1377)) ([d43ecf9a54](https://github.com/Devolutions/IronRDP/commit/d43ecf9a54363d37e0c485a1e9e73da0d47ae540))

- Add `ActiveStage::get_dvc_mut` and `x224::Processor::get_dvc_mut` ([#1778](https://github.com/Devolutions/IronRDP/issues/1778)) ([1cee7a8613](https://github.com/Devolutions/IronRDP/commit/1cee7a86135a0556c01965d0406233bd7df367a9))

- [**breaking**] Remove `fast_path::ProcessorBuilder::bulk_decompressor`; the session owns one bulk decompressor shared by Fast-Path and slow-path output, which `fast_path::Processor::process` and `x224::Processor::process` now take as a parameter ([#1255](https://github.com/Devolutions/IronRDP/issues/1255)) ([0dc0194418](https://github.com/Devolutions/IronRDP/commit/0dc0194418375d504a8041b75ba250dc8eeb21ad)) ([#1518](https://github.com/Devolutions/IronRDP/issues/1518)) ([6151e21bf5](https://github.com/Devolutions/IronRDP/commit/6151e21bf58b7297e9b4abc2167aa36fc2ba77e4))

- Add `ActiveStage::reactivate` to rebuild the session for a Deactivation-Reactivation Sequence without losing bulk decompression ([#1474](https://github.com/Devolutions/IronRDP/issues/1474)) ([8fcffb9e8f](https://github.com/Devolutions/IronRDP/commit/8fcffb9e8f1a2c468321c05a56ec96144316c90a))

- Render the EGFX graphics pipeline: `ActiveStage::process` composites completed frames into the image, follows ResetGraphics, and reports exact changed regions through `ActiveStage::take_damage_regions` ([#1461](https://github.com/Devolutions/IronRDP/issues/1461)) ([d414622231](https://github.com/Devolutions/IronRDP/commit/d414622231ed3a944d8896118f409edead1d3df3)) ([#1874](https://github.com/Devolutions/IronRDP/issues/1874)) ([2b44c62bdb](https://github.com/Devolutions/IronRDP/commit/2b44c62bdbd997f4aa33bdbaf4749ac4ecc85140))

- Add `ActiveStage::composite_rgba32` to composite pixels rendered outside the session, such as client-side video ([#2185](https://github.com/Devolutions/IronRDP/issues/2185)) ([ed65759d4a](https://github.com/Devolutions/IronRDP/commit/ed65759d4ac670f661fbacfb5e15d14ea98d9b38))

- Add Soft-Sync tunnel support to `ActiveStage`: `enable_reliable_udp_dvc_tunnel`, `process_dvc_tunnel` (which also renders EGFX frames carried by the tunnel) and `prepare_*` methods returning a `DvcMessageBatch` for TCP or the tunnel ([#1857](https://github.com/Devolutions/IronRDP/issues/1857)) ([8369ea6989](https://github.com/Devolutions/IronRDP/commit/8369ea69897e6d6892d2c7d8f93f35b943467e9f)) ([#2008](https://github.com/Devolutions/IronRDP/issues/2008)) ([bfd16a2e55](https://github.com/Devolutions/IronRDP/commit/bfd16a2e5573d4cd6617dd71b2802b4e7b944a59))

- Surface Initiate Multitransport Requests received on the message channel instead of the I/O channel, and add `encode_multitransport_response` on `ActiveStage` and `x224::Processor` ([#1836](https://github.com/Devolutions/IronRDP/issues/1836)) ([561aebd0d8](https://github.com/Devolutions/IronRDP/commit/561aebd0d85e1a01a5c7ae63e5befd71d55887e3))

- Add `process_svc_messages_by_name` on `ActiveStage` and `x224::Processor` for runtime-defined static channels ([#1517](https://github.com/Devolutions/IronRDP/issues/1517)) ([8b4c483ba0](https://github.com/Devolutions/IronRDP/commit/8b4c483ba0c900a8de0b2718347754f56dd363ba))

- Add `set_static_channel_chunk_size` and `static_channel_chunk_size` on `ActiveStage` and `x224::Processor` to send static channel data in chunks of the negotiated size ([#1622](https://github.com/Devolutions/IronRDP/issues/1622)) ([4e3903fbbe](https://github.com/Devolutions/IronRDP/commit/4e3903fbbef2904505f35e3437a7106807ac5987))

- Add `ActiveStage::display_control_ready`, and return `None` from `ActiveStage::encode_resize` until the server sent its Display Control capabilities ([#1522](https://github.com/Devolutions/IronRDP/issues/1522)) ([57b1366650](https://github.com/Devolutions/IronRDP/commit/57b13666506dc40c15b4c4702d35150beee99133))

- Add `ActiveStage::display_control_capabilities` and `ActiveStage::encode_monitor_layout` to send complete multi-monitor layouts ([#2182](https://github.com/Devolutions/IronRDP/issues/2182)) ([0784fceca8](https://github.com/Devolutions/IronRDP/commit/0784fceca8d1c29cdceda2c74339e13311f0b857))

- Add touch and pen input over RDPEI to `ActiveStage`, including `rdpei_input_state`, `encode_rdpei_touch`, `encode_rdpei_pen` and `encode_rdpei_dismiss_hovering` ([#1647](https://github.com/Devolutions/IronRDP/issues/1647)) ([a912e19bd2](https://github.com/Devolutions/IronRDP/commit/a912e19bd2bb31f403fd7c35c8efd729a5ab5f6f)) ([#1652](https://github.com/Devolutions/IronRDP/issues/1652)) ([51f8738ea1](https://github.com/Devolutions/IronRDP/commit/51f8738ea156daeea292c63bba09d9137791af57)) ([#2198](https://github.com/Devolutions/IronRDP/issues/2198)) ([637f838ea0](https://github.com/Devolutions/IronRDP/commit/637f838ea0e2adcfbfddc94b147958ec672898ff))

### <!-- 4 -->Bug Fixes

- Decompress compressed slow-path share data, and report bulk decompression failures as `SessionErrorKind::FastPathBulkDecompression` ([#1518](https://github.com/Devolutions/IronRDP/issues/1518)) ([6151e21bf5](https://github.com/Devolutions/IronRDP/commit/6151e21bf58b7297e9b4abc2167aa36fc2ba77e4))

- Discard malformed bitmap and pointer updates instead of terminating the session; `ActiveStage::take_bitmap_recovery_request` and `ActiveStage::request_full_redraw` let the caller request one full redraw ([#1521](https://github.com/Devolutions/IronRDP/issues/1521)) ([20e2d414e5](https://github.com/Devolutions/IronRDP/commit/20e2d414e5ac060db25a100ed219f417e19f79b2))

- Preserve the source stride of bitmap updates ([#1486](https://github.com/Devolutions/IronRDP/issues/1486)) ([80bb81b344](https://github.com/Devolutions/IronRDP/commit/80bb81b344dba0197aa7b870c685f398dc4bcaee))

- Decode indexed pointers with the current palette and apply slow-path palette updates ([#1519](https://github.com/Devolutions/IronRDP/issues/1519)) ([ad19280762](https://github.com/Devolutions/IronRDP/commit/ad192807620bcc3a0467eaeb07173a79cb1da257))

- Compute RemoteFX update regions correctly for monitors at a non-zero framebuffer offset ([#1982](https://github.com/Devolutions/IronRDP/issues/1982)) ([ea5f247174](https://github.com/Devolutions/IronRDP/commit/ea5f247174eb4af18c3f9150c4263c7fbc785759))

- Split Fast-Path input into several frames when it exceeds the 255-event limit ([#1630](https://github.com/Devolutions/IronRDP/issues/1630)) ([3818b48037](https://github.com/Devolutions/IronRDP/commit/3818b480375ec9411d5319d8e7af161f1d662cbf))

- Draw the software cursor at the last mouse position of an input batch ([#1872](https://github.com/Devolutions/IronRDP/issues/1872)) ([ffb921c211](https://github.com/Devolutions/IronRDP/commit/ffb921c211477c6b77cccaf98eb500d627513374))

- Report a standalone MCS Disconnect Provider Ultimatum as a graceful disconnect instead of a protocol error ([#1692](https://github.com/Devolutions/IronRDP/issues/1692)) ([75ea3b96f0](https://github.com/Devolutions/IronRDP/commit/75ea3b96f08a59e3b70fb75fedc4eb358aa8682c))

- Ignore Server Heartbeat PDUs and unknown PDUs on the message channel instead of failing the session ([#1814](https://github.com/Devolutions/IronRDP/issues/1814)) ([4275b3d7fd](https://github.com/Devolutions/IronRDP/commit/4275b3d7fdf33c0aedeeb6bc9f58bfec83d0893d))

- Decode several Share Control PDUs concatenated in one Send Data Indication on the I/O channel ([#1861](https://github.com/Devolutions/IronRDP/issues/1861)) ([2971839d59](https://github.com/Devolutions/IronRDP/commit/2971839d59e5269b511deba4e17868bc4710db84))

- Set `CHANNEL_FLAG_SHOW_PROTOCOL` on the messages of a static channel defined with `CHANNEL_OPTION_SHOW_PROTOCOL` ([#2177](https://github.com/Devolutions/IronRDP/issues/2177)) ([8575afc308](https://github.com/Devolutions/IronRDP/commit/8575afc308ba7f67fced0b0f61ce07fa4aca5995))

### <!-- 7 -->Build

- Bump the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

- `ironrdp-bulk` 0.2 is now a public dependency

- `ironrdp-rdpei` 0.2 is a new public dependency

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-svc` public dependency to 0.9

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.9

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.10



## [[0.11.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.10.0...ironrdp-session-v0.11.0)] - 2026-07-10

### <!-- 0 -->Security

- [**breaking**] Send NetworkAutoDetect over the MCS message channel ([#1348](https://github.com/Devolutions/IronRDP/issues/1348)) ([8a1fd0118e](https://github.com/Devolutions/IronRDP/commit/8a1fd0118e0bac214c9050b6ca6b36a040046dd3)) 

  Corrects Network Auto-Detect framing and routing to match MS-RDPBCGR by
  moving it off the I/O channel slow-path Share Data PDUs and onto the MCS
  message channel with the required Basic Security Header
  (SEC_AUTODETECT_REQ / SEC_AUTODETECT_RSP). This aligns IronRDP with
  mstsc/xfreerdp behavior and enables both connect-time and continuous
  auto-detection to actually function.

### <!-- 4 -->Bug Fixes

- Propagate caller location through error constructor helpers ([#1392](https://github.com/Devolutions/IronRDP/issues/1392)) ([d6990d81a1](https://github.com/Devolutions/IronRDP/commit/d6990d81a17e8349e52768ad8a82f673b1e1462d)) 

  The error constructor helpers in several crates wrap the #[track_caller]
  ironrdp_error::Error::new, but were not themselves marked
  #[track_caller]. As a result, the captured location pointed at the
  helper body instead of the real call site, giving misleading "@
  file:line" info in error reports.

- Reduce dependency on ironrdp-connector ([#1419](https://github.com/Devolutions/IronRDP/issues/1419)) ([5c22f86a71](https://github.com/Devolutions/IronRDP/commit/5c22f86a7150bc10c26a3be39bfaebf84c67d781)) 

  Drops session's reliance on ironrdp-connector legacy helpers, now sourced from ironrdp-pdu.

- [**breaking**] Remove ironrdp-connector dependency ([#1435](https://github.com/Devolutions/IronRDP/issues/1435)) ([c6a0286dcb](https://github.com/Devolutions/IronRDP/commit/c6a0286dcb49d9ac54c65c4f9325b41e05d541b8)) 

  Removes the last ironrdp-connector coupling from ironrdp-session by
  turning Deactivate-All handling into a bare signal and shifting ownership
  of the Deactivation-Reactivation activation sequence back to each consumer.
  It introduces a ConnectionActivationFactory (fresh sequence per reactivation)
  and an ActiveStageBuilder so session construction no longer depends on
  ConnectionResult.



## [[0.10.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.9.0...ironrdp-session-v0.10.0)] - 2026-06-05

### <!-- 4 -->Bug Fixes

- Decode RGBA QOI bitmaps instead of dropping the frame ([#1341](https://github.com/Devolutions/IronRDP/issues/1341)) ([ef20ea4e90](https://github.com/Devolutions/IronRDP/commit/ef20ea4e90455d6c6db0d3521f6522d1e960c0bb)) 

  Fixes the client-side QOI decode path in ironrdp-session so RGBA-channel QOI frames are decoded and applied to the framebuffer instead of being dropped, improving interoperability with third-party RDP servers and older ironrdp-server builds that emit RGBA QOI.

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency



## [[0.9.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.8.0...ironrdp-session-v0.9.0)] - 2026-05-27

### <!-- 1 -->Features

- Dispatch multitransport PDUs on IO channel ([#1096](https://github.com/Devolutions/IronRDP/issues/1096)) ([7853e3cc6f](https://github.com/Devolutions/IronRDP/commit/7853e3cc6f26acaf3da000c6177ca3cef6ef85fd)) 

  `decode_io_channel()` assumes all IO channel PDUs begin with
  a`ShareControlHeader`. Multitransport Request PDUs use a
  `BasicSecurityHeader` with `SEC_TRANSPORT_REQ` instead ([MS-RDPBCGR]
  2.2.15.1).
  
  This adds a peek-based dispatch: check the first `u16`
  for`TRANSPORT_REQ`, decode as `MultitransportRequestPdu` if set,
  otherwise fall through to the existing `decode_share_control()` path
  unchanged.
  
  The new variant is propagated through `ProcessorOutput` and
  'ActiveStageOutput` so applications can handle multitransport requests.
  Client and web consumers log the request (no UDP transport yet).

- Add bulk compression and wire negotiation ([ebf5da5f33](https://github.com/Devolutions/IronRDP/commit/ebf5da5f3380a3355f6c95814d669f8190425ded)) 

  - add ironrdp-bulk crate with MPPC/NCRUSH/XCRUSH, bitstream, benches, and metrics
  - advertise compression in Client Info and plumb compression_type through connector
  - decode compressed FastPath/ShareData updates using BulkCompressor
  - update CLI to numeric compression flags (enabled by default, level 0-3)
  - extend screenshot example with compression options and negotiated logging
  - refresh tests, FFI/web configs, typos, and Cargo.lock

- Complete pixel format support for bitmap updates ([#1134](https://github.com/Devolutions/IronRDP/issues/1134)) ([a6b41093ce](https://github.com/Devolutions/IronRDP/commit/a6b41093ce4ece081d2538c157f6bc547c3b2607)) 

  Wires missing bitmap pixel formats (8/15/24bpp) into the session rendering
  pipeline so bitmap updates at those depths are rendered instead of being
  dropped, and adds fast-path palette update parsing to support 8bpp indexed
  color sessions.

- Handle Auto-Detect Request PDUs from server ([#1178](https://github.com/Devolutions/IronRDP/issues/1178)) ([4dcad09980](https://github.com/Devolutions/IronRDP/commit/4dcad09980e4f5354e4e435a134cc0956e2fcf9e)) 

  Fixes a crash when the server sends Auto-Detect Request PDUs during an
  active session. After #1176 added ShareDataPdu::AutoDetectReq routing,
  these PDUs decode correctly but hit the catch-all error path in the x224
  processor: "unhandled PDU: Auto-Detect Request PDU".

- Handle slow-path graphics and pointer updates ([#1132](https://github.com/Devolutions/IronRDP/issues/1132)) ([9383380292](https://github.com/Devolutions/IronRDP/commit/938338029290f1be82a7f784d544bb77ac797aeb)) 

  Adds support for slow-path graphics and pointer updates to IronRDP, fixing connectivity issues with servers like XRDP that use slow-path output instead of fast-path. The implementation parses slow-path framing headers and routes the inner payload structures through the existing fast-path processing pipeline by extracting shared bitmap and pointer processing methods.

### <!-- 4 -->Bug Fixes

- Fix pixel format handling in bitmap decoders ([#1101](https://github.com/Devolutions/IronRDP/issues/1101)) ([75863245ab](https://github.com/Devolutions/IronRDP/commit/75863245ab376f15e35c00df434860c93b123633)) 

- Handle row padding in uncompressed bitmap updates ([4262ae75ff](https://github.com/Devolutions/IronRDP/commit/4262ae75ffa5cb1fabb4ca07d598e33d855e8fdd)) 

  Uncompressed bitmap data has rows padded to 4-byte boundaries per
  [MS-RDPBCGR] 2.2.9.1.1.3.1.2.2, but the bitmap apply functions
  expect tightly packed pixel data. Strip the per-row padding before
  passing raw bitmap data to the apply functions.
  
  This fixes garbled bitmap rendering when connecting to servers that
  send uncompressed bitmaps with non-aligned row widths, such as XRDP
  at 16 bpp.

- Skip bitmap updates that exceed bounds ([#1146](https://github.com/Devolutions/IronRDP/issues/1146)) ([2b97a95e6d](https://github.com/Devolutions/IronRDP/commit/2b97a95e6da8833e8a84e9f42960da91eee87cd6)) 

  After a desktop resize, an RDP server can send a burst of bitmap updates
  for the old resolution before its rendering pipeline has fully
  transitioned to the new one. These updates reference coordinates beyond
  the current image buffer in `DecodedImage`, causing index-out-of-bounds
  panics in the `apply_*` methods. On the server side, the same stale
  bitmaps can reach the encoder with dimensions exceeding the negotiated
  desktop size, panicking in `NoneHandler::handle()`.
  
  This commit adds bounds checks at two levels:
  - `DecodedImage::rect_fits()` guard at the entry of each `apply_*`
  method, returning an empty rectangle when the update doesn't fit
  - Encoder-level guard in `EncoderIter::next()` that drops
  `BitmapUpdate`s exceeding the current desktop size

- Propagate negotiated share_id to all outgoing ShareDataPdu ([#1147](https://github.com/Devolutions/IronRDP/issues/1147)) ([2b24e9664d](https://github.com/Devolutions/IronRDP/commit/2b24e9664dd05620ff63a24d092377477fdde863)) 

## [[0.8.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.7.0...ironrdp-session-v0.8.0)] - 2025-12-18


## [[0.6.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.5.0...ironrdp-session-v0.6.0)] - 2025-08-29

### <!-- 1 -->Features

- Add QOI image codec ([613fd51f26](https://github.com/Devolutions/IronRDP/commit/613fd51f26315d8212662c46f8e625c541e4bb59)) 

  The Quite OK Image format ([1]) losslessly compresses images to a similar size
  of PNG, while offering 20x-50x faster encoding and 3x-4x faster decoding.

- Add QOIZ image codec ([87df67fdc7](https://github.com/Devolutions/IronRDP/commit/87df67fdc76ff4f39d4b83521e34bf3b5e2e73bb)) 

  Add a new QOIZ codec for SetSurface command. The PDU data contains the same
  data as the QOI codec, with zstd compression.

## [[0.4.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.4.0...ironrdp-session-v0.4.1)] - 2025-06-27

### <!-- 1 -->Features

- More functions on `ActiveStage` (#791) ([5482365655](https://github.com/Devolutions/IronRDP/commit/5482365655e5c171cd967eda401b01161a9f6602)) 
  - `get_dvc_by_channel_id`
  - `encode_dvc_messages`


## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.3.0...ironrdp-session-v0.4.0)] - 2025-05-27

### <!-- 1 -->Features

- [**breaking**] Make DecodedImage Send ([45f66117ba](https://github.com/Devolutions/IronRDP/commit/45f66117ba05170d95b21ec7d97017b44b954f28)) 

- Add DecodeImage helpers ([cd7a60ba45](https://github.com/Devolutions/IronRDP/commit/cd7a60ba45a0241be4ecf3860ec4f82b431a7ce2)) 

### <!-- 4 -->Bug Fixes

- Update rectangle when applying None codecs updates (#728) ([a50cd643dc](https://github.com/Devolutions/IronRDP/commit/a50cd643dce9621f314231b7598d2fd31e4718c6)) 

- Return the correct updated region ([7507a152f1](https://github.com/Devolutions/IronRDP/commit/7507a152f14db594e4067bbc01e243cfba77770f)) 

  "update_rectangle" is set to empty(). The surface updates are then added
  by "union". But a union with an empty rectangle at (0,0) is still a
  rectangle at (0,0). We end up with big region updates rooted at (0,0)...

- Decrease verbosity of Rfx frame_index ([b31b99eafb](https://github.com/Devolutions/IronRDP/commit/b31b99eafb0aac2a5e5a610af21a4027ae5cd698)) 

- Decrease verbosity of FastPath header ([f9b6992e74](https://github.com/Devolutions/IronRDP/commit/f9b6992e74abb929f3001e76abaff5d7215e1cb4)) 


## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.2.3...ironrdp-session-v0.3.0)] - 2025-03-12

### <!-- 7 -->Build

- Bump ironrdp-pdu

## [[0.2.3](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.2.2...ironrdp-session-v0.2.3)] - 2025-03-12

### <!-- 7 -->Build

- Update dependencies (#695) ([c21fa44fd6](https://github.com/Devolutions/IronRDP/commit/c21fa44fd6f3c6a6b74788ff68e83133c1314caa)) 


## [[0.2.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.2.1...ironrdp-session-v0.2.2)] - 2025-01-28

### <!-- 6 -->Documentation

- Use CDN URLs instead of the blob storage URLs for Devolutions logo (#631) ([dd249909a8](https://github.com/Devolutions/IronRDP/commit/dd249909a894004d4f728d30b3a4aa77a0f8193b)) 


## [[0.2.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.2.0...ironrdp-session-v0.2.1)] - 2024-12-14

### Other

- Symlinks to license files in packages ([#604](https://github.com/Devolutions/IronRDP/pull/604)) ([6c2de344c2](https://github.com/Devolutions/IronRDP/commit/6c2de344c2dd93ce9621834e0497ed7c3bfaf91a)) 
