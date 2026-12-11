# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [[0.6.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-egfx-v0.5.0...ironrdp-egfx-v0.6.0)] - 2026-12-11

### <!-- 1 -->Features

- Bound dynamic channel messages and report RDPSND backpressure ([#2441](https://github.com/Devolutions/IronRDP/issues/2441)) ([e05f890d0a](https://github.com/Devolutions/IronRDP/commit/e05f890d0a6db5121eda2767cb4ca812242461e8)) 

  Cap inbound dynamic virtual channel message reassembly to 64 KiB on
  `RdpeiServer` and 256 KiB on `GraphicsPipelineServer`, `GfxDvcBridge`,
  and `RdpeaiServer`, and forward RDPEI channel teardown to
  `RdpeiHandler::close`.
  
  Bound `TouchFrame`, `TouchEventPdu`, `PenFrame`, and `PenEventPdu`
  preallocation against the remaining payload bytes so a 2-byte count
  header cannot preallocate more items than the buffer can hold.
  
  Add `RdpsndServerHandler::unconfirmed_waves_changed` and invoke it on
  wave transmission and on the first timestamp-valid `WaveConfirm` so
  audio producers can track in-flight unconfirmed waves.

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

- Present server surfaces as RemoteApp windows ([#2578](https://github.com/Devolutions/IronRDP/issues/2578)) ([5edba75d6a](https://github.com/Devolutions/IronRDP/commit/5edba75d6a7c753f67821f4c32d7e6b5243962b2)) 

  An Enhanced RemoteApp server draws each window into its own graphics
  pipeline surface. The server side of `ironrdp-egfx` could only map
  surfaces to the output, and had no way to send a window's transparency.
  WSLg's compositor needs both to present Linux windows to an IronRDP or
  mstsc client.
  
  - `GraphicsPipelineServer::map_surface_to_window` queues an
  RDPGFX_MAP_SURFACE_TO_WINDOW_PDU (MS-RDPEGFX 2.2.2.20). It returns
  `false` for an unknown surface, as `map_surface_to_output` does.
  - `GraphicsPipelineServer::try_send_alpha_region` sends the opacity of a
  region with the Alpha codec (2.2.4.3). A client keeps the alpha that
  other codecs carry out of a window-mapped surface (3.3.5.1), so this is
  the only way to make such a window translucent, for example for
  client-side shadows. Its argument checks are those of
  `try_send_uncompressed_region`.
  - `ironrdp_graphics::alpha::encode` writes an
  `ALPHACODEC_BITMAP_STREAM`: run-length encoded, or raw when the runs
  would take more bytes.
  - `WindowUpdate::new` lets a client present window content that reaches
  it by another path than a surface, such as a shared memory buffer,
  through the same event as surface-mapped windows. `WindowUpdate` is
  non-exhaustive, so it could not be built outside the crate.
  
  ## Tests

- Let the handler decline the graphics pipeline ([#2590](https://github.com/Devolutions/IronRDP/issues/2590)) ([173761a4a1](https://github.com/Devolutions/IronRDP/commit/173761a4a137f52199b4e4c58f3e31aa20b8ed6e)) 

  `GraphicsPipelineServer` always queues a CapabilitiesConfirm once a
  client advertises; the handler can only observe the negotiation. A
  server that can't produce anything the client decodes, for example one
  that only encodes H.264 facing a client with `AVC_DISABLED` on every
  capability set, ends up with a confirmed pipeline it never uses and
  sends bitmap updates instead. Windows App for Android treats that as a
  protocol error and disconnects about two seconds after activation.
  
  This adds `GraphicsPipelineHandler::accept_capabilities`, called with
  the set about to be confirmed. Returning `false` sends no
  CapabilitiesConfirm, skips `on_ready`, and leaves the server waiting for
  capabilities, the state in which clients render bitmap updates.
  MS-RDPEGFX has no decline PDU, so not confirming is how a server
  declines. The default accepts, so existing handlers are unchanged.
  
  macrdp has carried the equivalent as a fork patch since July 2026.
  Without it, Windows App for Android disconnected about 2 s in. With it,
  the client stays connected on bitmap updates (re-verified 2026-12-03 on
  Windows App for Android, Samsung SM-A566B). It's also checked with
  FreeRDP: `/gfx:progressive` advertises the same `AVC_DISABLED` sets and
  is declined, while plain FreeRDP still gets H.264.

- Send bitmap cache commands ([#2668](https://github.com/Devolutions/IronRDP/issues/2668)) ([2453d0db2d](https://github.com/Devolutions/IronRDP/commit/2453d0db2d5a00dfcae8435951fd6a48dae85359)) 

  GraphicsPipelineServer has no way to send RDPGFX_SURFACE_TO_CACHE_PDU,
  RDPGFX_CACHE_TO_SURFACE_PDU or RDPGFX_EVICT_CACHE_ENTRY_PDU, which
  MS-RDPEGFX 2.2.2.6 to 2.2.2.8 use "to instruct the client to copy bitmap
  data from a source surface to the bitmap cache", to copy it from the
  cache to a surface, and "to delete an entry from the bitmap cache". The
  PDUs exist and encode, but the output queue is private, so a server
  built on this crate can't queue them, and a tile that comes back on
  screen has to be encoded again each time. IronRDP's client already keeps
  the cache and runs the three commands, and so does FreeRDP's in
  gdi_SurfaceToCache, gdi_CacheToSurface and gdi_EvictCacheEntry.
  
  I added GraphicsPipelineServer::try_send_surface_to_cache,
  try_send_cache_to_surface and try_send_evict_cache_entry. The first two
  queue StartFrame, the command and EndFrame, since 3.2.5.6 and 3.2.5.7
  require the PDU to be "part of a logical frame", and track the frame for
  acknowledgement. 3.2.5.8 has no such requirement, so the eviction is
  queued alone, has no frame ID and is not refused under backpressure.
  
  3.2.5.7 and 3.2.5.8 require the slot to "contain a valid bitmap entry on
  the client", so the server records which slots of the Bitmap Cache Map
  (3.2.1.1) are filled and the size of each bitmap, but not the keys,
  which no command depends on. A paste or an eviction of a slot with no
  entry is refused with a new FrameSubmissionError::UnknownCacheSlot. A
  slot is filled by try_send_surface_to_cache, or by the slot that
  on_cache_import_offer assigns to an offered entry (3.2.5.16). An offer
  gives the size of an entry in bytes only, so a paste from an imported
  entry isn't checked against the destination surface, while one from a
  stored entry must lie inside it, as FreeRDP's client fails the whole
  command otherwise. The record survives surface deletion and
  ResetGraphics, and is emptied when the client advertises capabilities
  again mid-session (3.2.5.18) and when the channel closes.
  
  3.3.1.4 numbers the slots from one and caps them at 25,600, or at 4,096
  when the confirmed capabilities constrain the cache to 16 MB.
  SMALL_CACHE does that, THINCLIENT does in versions 8 and 8.1, and
  version 10.3 does without a flag. The bitmaps, four bytes a pixel, are
  also held to 100 MB or 16 MB, since 3.3.1.4 says they "MUST NOT exceed
  the total size of the cache". The limits come from the confirmed
  capability set, not from CodecCapabilities::small_cache.
  
  The senders follow try_send_uncompressed_region. A store with slot 0 or
  an empty source rectangle, and a paste with no points, more than 65,535
  points (destPtsCount is 16 bits wide) or a coordinate above 32,767
  (RDPGFX_POINT16 of 2.2.1.1 is signed, while Point holds a u16), are
  refused with InvalidFrame before readiness and backpressure are looked
  at. An unknown surface or slot, a rectangle or paste that doesn't fit,
  and a slot or size past the cache's limits are refused after them. A
  refusal queues and records nothing. The tests in ironrdp-testsuite-core
  cover each command, each refusal and the slot and size limits of every
  capability version.
  
  The change is additive. It adds three public methods and one variant to
  the non_exhaustive FrameSubmissionError.

- Send DeleteEncodingContext ([#2628](https://github.com/Devolutions/IronRDP/issues/2628)) ([d98fda4bf6](https://github.com/Devolutions/IronRDP/commit/d98fda4bf6e767e31ed06394094c46be1fde3ac3)) 

  GraphicsPipelineServer can send RemoteFX Progressive data, and the
  client creates a codec context for every codec_context_id it receives
  (MS-RDPEGFX 3.3.5.2), but the server has no way to delete one. A server
  built on this crate can open contexts and can't delete them.
  
  1.5.2 lists RDPGFX_DELETE_ENCODING_CONTEXT_PDU among the messages a
  server must be capable of sending, and 3.3.1.1 has the server send it
  once it determines that a context will no longer be used.
  
  I added GraphicsPipelineServer::delete_encoding_context(surface_id,
  codec_context_id). It queues the PDU (2.2.2.3), or returns false and
  queues nothing when the server isn't ready or the surface is unknown.
  3.2.5.3 requires that the surface and the codec context both exist on
  the client, and the server keeps no record of contexts, so the caller
  answers for the context ID.
  
  3.2.5.2 requires a logical frame for the Progressive data and 3.2.5.3
  requires none for the deletion, so the PDU is queued on its own, between
  frames. It gets no frame ID and isn't refused under backpressure. Like
  delete_surface and map_surface_to_window it isn't a frame. Unlike them
  it also refuses before the server is ready, because a channel that
  starts again without a close keeps its surfaces while it waits for
  capabilities.
  
  The tests in ironrdp-testsuite-core check the wire bytes against 2.2.1.5
  and 2.2.2.3, the deletion's place after a Progressive frame, a deletion
  under backpressure, and both refusals.
  
  The change is additive. It adds one public method.
  
  This is one part of the server side of the multi-codec pipeline that
  issue #1158 describes.

- Expire unacknowledged frames ([#2676](https://github.com/Devolutions/IronRDP/issues/2676)) ([11db6ed66f](https://github.com/Devolutions/IronRDP/commit/11db6ed66f3bd90677867972c0d8de4aabb86ea0)) 

  GraphicsPipelineServer counts a frame as in flight until the client
  acknowledges it. When an acknowledgement never arrives the frame stays
  there, and once such frames fill the window the server refuses every
  later one. Short of a resize, the only way I found to take one out is to
  feed the server an acknowledgement the client never sent.
  
  This adds GraphicsPipelineServer::expire_frames(sent_before). It takes
  the frames sent before that instant out of the window and returns them,
  so the caller can send their content again. MS-RDPEGFX 3.2.2 defines no
  server timers, so the library sets no time limit of its own, and nothing
  changes for a caller that doesn't call the method.
  
  Expiry sends nothing to the client and leaves queued output alone. A
  late acknowledgement of an expired frame is ignored like any other stale
  one, except that one carrying SUSPEND_FRAME_ACKNOWLEDGEMENT still
  suspends acknowledgements.
  
  This isn't a breaking change: It adds one method.

- Send Planar regions ([#2664](https://github.com/Devolutions/IronRDP/issues/2664)) ([ba9d36fb60](https://github.com/Devolutions/IronRDP/commit/ba9d36fb609ae5ac087c670299756b0c97bd98ac)) 

- Send SurfaceToSurface commands ([#2666](https://github.com/Devolutions/IronRDP/issues/2666)) ([04bc2feee3](https://github.com/Devolutions/IronRDP/commit/04bc2feee339750e88d4592b110fcf4a4ac49c12)) 

  GraphicsPipelineServer has no way to send RDPGFX_SURFACE_TO_SURFACE_PDU,
  which MS-RDPEGFX 2.2.2.5 uses "to instruct the client to copy bitmap
  data from a source surface to a destination surface or to replicate
  bitmap data within the same surface". SurfaceToSurfacePdu exists and
  encodes, but the output queue is private, so a server built on this
  crate can't queue one, and a scroll or a moved window has to go as
  encoded bitmaps or through the bitmap cache instead of as one copy of a
  few bytes. IronRDP's client already makes the copies on its composited
  surfaces and passes the PDU to
  GraphicsPipelineHandler::on_surface_to_surface, and FreeRDP's client
  makes them in gdi_SurfaceToSurface.
  
  I added
  GraphicsPipelineServer::try_send_surface_to_surface(source_surface_id,
  source_rectangle, destination_surface_id, destination_points,
  timestamp_ms). It queues StartFrame, the SurfaceToSurface and EndFrame,
  since 3.2.5.5 requires the PDU to be "part of a logical frame delineated
  by the RDPGFX_START_FRAME_PDU (section 2.2.2.11) and
  RDPGFX_END_FRAME_PDU (section 2.2.2.12) messages", and tracks the frame
  for acknowledgement (3.2.5.12). Each copy is a frame of its own. The
  destination can be the source surface, which is how a scroll is sent.
  With several points on that surface, clients differ on whether a later
  copy sees what an earlier one wrote (IronRDP's client copies every point
  from the source as it was, FreeRDP's from the surface as the earlier
  points left it), so the documentation asks callers to keep each copy
  clear of the source rectangle.
  
  It follows try_send_uncompressed_region. 3.2.5.5 also says "the source
  and target surfaces identified in the surfaceIdSrc and surfaceIdDest
  fields, respectively, MUST exist on the client", so an unknown one of
  either is refused with UnknownSurface and its ID. An empty source
  rectangle or point list, a source rectangle that isn't inside the source
  surface and a point whose copy isn't inside the destination surface are
  refused with InvalidFrame, and a channel that isn't ready and
  backpressure return the same typed errors as the other senders.
  FreeRDP's client fails the whole command for a source rectangle or a
  copy outside its surface. More than 65,535 points are refused, since
  destPtsCount is 16 bits wide and drain_output() expects every queued PDU
  to encode. So is a coordinate above 32,767, because 2.2.1.1 makes the x
  and y of RDPGFX_POINT16 signed integers while Point holds them as u16,
  so the client would read such a coordinate as negative, and nothing
  keeps a surface narrower or shorter than that. No capability is checked,
  since no set in 2.2.3 has a flag that concerns this command.
  
  The tests in ironrdp-testsuite-core check a copy between two surfaces of
  different sizes, a scroll within one surface, the 65,535 point limit and
  the 32,767 coordinate limit from both sides, and each refusal.
  
  The change is additive. It adds one public method.
  
  This is one part of the server side of the multi-codec pipeline that
  issue #1158 describes.

- Send SolidFill commands ([#2665](https://github.com/Devolutions/IronRDP/issues/2665)) ([aa5d1ab5f5](https://github.com/Devolutions/IronRDP/commit/aa5d1ab5f5a70eb2418cb5d9a726cbd96dd65653)) 

  GraphicsPipelineServer has no way to send RDPGFX_SOLIDFILL_PDU, which
  MS-RDPEGFX 2.2.2.4 uses "to instruct the client to fill a collection of
  rectangles on a destination surface with a solid color". SolidFillPdu
  exists and encodes, but the output queue is private, so a server built
  on this crate can't queue one and has to encode a bitmap for every area
  of one color, where the command costs eight bytes a rectangle. IronRDP's
  client already fills the rectangles on its composited surface and passes
  the PDU to GraphicsPipelineHandler::on_solid_fill, and FreeRDP's client
  fills them in gdi_SolidFill.
  
  I added GraphicsPipelineServer::try_send_solid_fill(surface_id,
  fill_pixel, rectangles, timestamp_ms). It queues StartFrame, the
  SolidFill and EndFrame, since 3.2.5.4 requires the PDU to be "part of a
  logical frame delineated by the RDPGFX_START_FRAME_PDU (section
  2.2.2.11) and RDPGFX_END_FRAME_PDU (section 2.2.2.12) messages", and
  tracks the frame for acknowledgement (3.2.5.12). Each fill is a frame of
  its own. 3.2.5.4 also says "The format of the data in the fillPixel
  field MUST match the pixel format of the target surface", so the
  documentation says the XA byte of fill_pixel is alpha on an ARGB surface
  and is ignored on an XRGB one (2.2.1.3).
  
  It follows try_send_uncompressed_region. An empty list, an empty
  rectangle and a rectangle that isn't on the surface are refused with
  InvalidFrame, and a channel that isn't ready, an unknown surface and
  backpressure return the same typed errors. FreeRDP's client fails a fill
  whose rectangle is inverted or starts past the surface's edge. More than
  65,535 rectangles are refused too. The fillRectCount field is 16 bits
  wide, so a longer list can't be encoded, and drain_output() expects
  every queued PDU to encode, so it would panic on such a fill. No
  capability is checked, since no set in 2.2.3 has a flag that concerns
  this command.
  
  The tests in ironrdp-testsuite-core check the frame, the color and the
  rectangles, the 65,535 limit from both sides, and each refusal.
  
  The change is additive. It adds one public method.
  
  This is one part of the server side of the multi-codec pipeline that
  issue #1158 describes.

- Send RemoteFX Codec regions ([#2655](https://github.com/Devolutions/IronRDP/issues/2655)) ([8491ec9c4d](https://github.com/Devolutions/IronRDP/commit/8491ec9c4dec9eb0d314cfd13d881ad029114952)) 

  GraphicsPipelineServer has no way to send RemoteFX Codec data.
  MS-RDPEGFX 2.2.2.1 defines RDPGFX_CODECID_CAVIDEO (0x0003) for it in
  RDPGFX_WIRE_TO_SURFACE_PDU_1, and 2.2.3.1 requires the RemoteFX Codec in
  place of RemoteFX Progressive for a client that sets
  RDPGFX_CAPS_FLAG_THINCLIENT, so a server built on this crate can't give
  such a client the codec the specification names.
  
  I added GraphicsPipelineServer::try_send_remotefx_region(surface_id,
  rfx_data, region, timestamp_ms). It queues StartFrame, a WireToSurface1
  with codec ID 0x0003 and the region as destRect, and EndFrame, as
  3.2.5.1 requires, and tracks the frame for acknowledgement (3.2.5.12).
  The caller supplies an encoded RemoteFX stream (MS-RDPRFX 2.2.2) of
  header messages and a frame, in the order 3.1.8.3.1 gives, sent as is.
  MS-RDPEGFX doesn't say whether each command starts a stream, so the
  documentation asks for the headers every time. 2.2.2.1 requires every
  TS_RFX_RECT to be relative to the region's top-left corner and gives the
  region the bitmap's dimensions, so the rectangles must lie inside it.
  For the same reason the stream carries one frame, and its single channel
  has the region's width and height.
  
  It follows try_send_uncompressed_region. An empty region, an empty
  payload and a region outside the surface are refused with InvalidFrame,
  and a channel that isn't ready, an unknown surface and backpressure
  return the same typed errors. No capability is checked, since no set in
  2.2.3 has a flag that turns the codec off.
  
  The tests in ironrdp-testsuite-core check the wire bytes against
  2.2.1.2, 2.2.1.5 and 2.2.2.1, the frame, THINCLIENT clients at 8.0 and
  8.1, and each refusal.
  
  The change is additive. It adds one public method.
  
  This is one part of the server side of the multi-codec pipeline that
  issue #1158 describes.

- Decode AVC444 with an asynchronous decoder ([#2644](https://github.com/Devolutions/IronRDP/issues/2644)) ([2104b05ab6](https://github.com/Devolutions/IronRDP/commit/2104b05ab6ff96982fa2d8ca8e3acfc987de0f36)) 

  The web client decodes H.264 with WebCodecs ([#2551](https://github.com/Devolutions/IronRDP/issues/2551)), but offered only
  graphics version 8.1 with AVC420: the pipeline combined AVC444's two
  views only from a decoder returning YUV planes at once
  (`H264Decoder::decode_yuv420`), and WebCodecs returns its pictures
  later, so every set implying AVC444 was left out. Windows Server 2025
  confirms version 8.1 without AVC420, so the web client got no H.264 at
  all.
  
  A decoder now says with `H264Decoder::submit_returns_yuv420` that the
  pictures it submits come back as YUV 4:2:0 planes. The pipeline then
  advertises AVC444, submits both views of an update in order, and holds
  them as one update, the commands behind it included, until both are out;
  it combines and paints them as the synchronous path does. A failed view
  drops the whole update. A main view returned as RGBA anyway, as from a
  browser that converts some pictures itself, is painted as returned (its
  4:2:0 picture) and the auxiliary view's chroma dropped. The WebCodecs
  decoder reports it, and copies each picture to its coded picture's
  edges: an AVC444v1 auxiliary view packs chroma rows into the macroblock
  rows a surface is padded to, which a stream whose SPS crops to the
  surface hides from the visible rectangle.
  
  Three faults in the asynchronous path, which AVC444 made common, are
  fixed in their own commits:
  
  - An H.264 update held as a command behind a stream end (a surface's
  creation) could be overtaken: once the stream end applied, a later
  update went to the decoder while the earlier one was still held behind
  another surface's pending picture. A new surface's IDR picture then
  reached its decoder after a delta referring to it, and Windows'
  RemoteApp popup menus drew black. A later update now waits behind any
  held undecoded.
  - Chrome on Windows reports full-range pictures as limited range but
  copies their samples as decoded, so the expansion meant for Chrome on
  macOS washed the colors out (a light grey 243 came out white). A picture
  is now expanded only while all its luma lies within limited range, which
  a converted picture always does; a sample outside it marks the decoder's
  pictures as copied.
  - A picture waiting 100 ms at the head of the queue flushes its decoder,
  which happens whenever the page is busy painting. After a flush
  WebCodecs needs a key chunk, and past the 300-unit replay history (ten
  seconds of AVC444) the decoder closed until Windows' next IDR picture, a
  minute or more later, freezing its window. A decoder that output a
  picture within 100 ms, or could not recover, is no longer flushed.
  
  Measured against Windows Server 2025 without a GPU, in Chrome on
  Windows, with a 1500×820 RemoteApp window drawing a rotating wireframe
  of one-pixel coloured lines beside a text panel, 30 seconds each:
  
  | | Mbit/s | Frames painted/s | Browser CPU |
  |---|---|---|---|
  | No H.264 | 25.5 | 18.7 | 1.21 cores |
  | H.264, server default (AVC420 for fast-changing regions) | 12.7 | 24.3
  | 1.09 cores |
  | H.264, "Prioritize H.264/AVC 444 graphics mode" policy | 4.7 | 13.1 |
  1.13 cores |
  
  Under AVC444 the frame rate is held by the page's main thread, which
  combines and converts the views in WASM; a WebGL path would lift it.

### <!-- 4 -->Bug Fixes

- Drop AVC444 updates whose views cannot combine ([#2286](https://github.com/Devolutions/IronRDP/issues/2286)) ([f01f9b5aab](https://github.com/Devolutions/IronRDP/commit/f01f9b5aabb4c102a7e45f7f86e5adaa200aff28)) 

  Follow-up to #2199, carrying over two guards from #2112.
  
  A chroma-only AVC444 update for a surface with no picture yet created a
  black picture and painted the chroma over it. An update whose main and
  auxiliary views differ in size combined two pictures into one, painting
  the wrong chroma over the main view.
  
  Both now return an error from `decode_avc444`, so they count as dropped
  updates with the usual rate-limited warning, and paint nothing. A
  mismatched update is dropped whole, main view included, rather than
  degraded to its main view.
  
  Frames are only cleared where the surface itself goes away (capability
  reset, `ResetGraphics`, create and delete surface), so a legitimate
  chroma-only update never arrives without a picture.

- Wait for new caps on a reopened channel ([#2296](https://github.com/Devolutions/IronRDP/issues/2296)) ([06cdca22f3](https://github.com/Devolutions/IronRDP/commit/06cdca22f36d0438c94d6b5b9fb5a3a327f554c4)) 

  A display control channel the server closes and reopens could send a
  monitor layout before the server's new capabilities arrived.
  
  Keep pre-registered channel processors available for reopening, but
  clear DisplayControl capabilities on close so layouts wait for fresh
  server capabilities. Custom listeners and factories retain control over
  subsequent opens. Release EGFX graphics state when the channel closes,
  after saving its persistent bitmap cache, and wait for pipe proxy
  workers and pending filesystem operations to finish before starting a
  replacement.
  
  ---------

- Read the DWT variant from REGION flags ([#2085](https://github.com/Devolutions/IronRDP/issues/2085)) ([43d75cd48e](https://github.com/Devolutions/IronRDP/commit/43d75cd48e8f2dee6ffa6388346dc53790fc7bb8)) 

  The Progressive decoder chose the DWT variant from bit 0 of the
  RFX_PROGRESSIVE_CONTEXT flags. MS-RDPEGFX 2.2.4.2.1.4 defines that bit
  as RFX_SUBBAND_DIFFING; the variant is bit 0 of each
  RFX_PROGRESSIVE_REGION's flags (RFX_DWT_REDUCE_EXTRAPOLATE,
  2.2.4.2.1.5). Tiles decoded correctly only while a server set both bits
  to the same value.
  
  Each REGION now selects its own variant. The decoder kept the CONTEXT
  value only for this choice, so its per-surface fallback and the
  MissingBlock("CONTEXT") error are removed; CONTEXT is optional per
  2.2.4.2.1.4. A stream without CONTEXT for an unseen codec context now
  decodes instead of failing.

- Give each surface its own H.264 decoder ([#2365](https://github.com/Devolutions/IronRDP/issues/2365)) ([e427425707](https://github.com/Devolutions/IronRDP/commit/e427425707d84c6ce83ae362a84ab65da3881eeb)) 

  GraphicsPipelineClient feeds the AVC420 and AVC444 updates of every
  surface to one H.264 decoder. A server that encodes each surface as its
  own stream interleaves independent streams into it, and decoding fails,
  because each stream replaces the other's parameter sets and reference
  pictures. Two interleaved OpenH264 streams fail with native error 2 and
  then error 18.
  
  This adds GraphicsPipelineClient::with_h264_decoder_factory. The decoder
  passed to new serves the first surface that sends H.264, so a session
  with one such surface creates nothing more. Each other surface gets a
  decoder from the factory when its first update arrives, and that decoder
  is freed when the surface is deleted or created again. ResetGraphics and
  a protocol reset free the ones from the factory. An update is dropped if
  the factory has no decoder, if the decoder can't start, or past 32
  decoders, which bounds what a server can make the client allocate by
  creating surfaces. A surface that can't get a decoder doesn't ask again
  until its stream ends.
  
  ironrdp-client passes its H264DecoderFactory, so it gets this by
  default. Other callers keep one shared decoder until they set a factory.

- Keep ack suspension across graphics reset ([#2378](https://github.com/Devolutions/IronRDP/issues/2378)) ([2139aacfd7](https://github.com/Devolutions/IronRDP/commit/2139aacfd71fb9875b959d904d0d8b4211a63e8b)) 

  After a client suspended frame acknowledgements, `resize` and
  `resize_with_monitors` ended the suspension along with the pending
  frames. The client sends SUSPEND_FRAME_ACKNOWLEDGEMENT once and does not
  send it again after RDPGFX_RESET_GRAPHICS_PDU: FreeRDP sends it for the
  first frame decoded after CapsConfirm and restarts that count only on
  CapsConfirm and channel close. So after a resize the server counted
  every new frame as in flight, no acknowledgement came, and once
  `max_frames_in_flight` frames were outstanding, backpressure held all
  further frames until the channel was reopened.
  
  Clearing pending frames for a graphics reset now keeps the suspension,
  along with the frames that can still resume it. A new capability
  exchange and a channel close still end it, because the client starts
  over after the next CapsConfirm.
  
  Tests in ironrdp-testsuite-core check that frames sent after a reset are
  not counted while the suspension holds, that an acknowledgement after
  the reset ends it, and that a new CapabilitiesAdvertise or a channel
  close also ends it.

- Handle input while a large write is in progress ([#2312](https://github.com/Devolutions/IronRDP/issues/2312)) ([2588733a1b](https://github.com/Devolutions/IronRDP/commit/2588733a1b3dc1ab38f02b434750bc20cc9097c7)) 

  The client loop now handles input and other client PDUs while it writes
  to a slow client.
  
  - The client loop queues its PDUs on one `OutboundQueue`, and one writer
  future writes them in queue order, next to the loop's `select!`. No
  branch of the loop waits for the socket, so `read_pdu` is still polled
  while a write waits for the link.
  - Display updates and server events are taken only when the queue is
  empty, so they do not produce faster than the client reads.
  - Replies to client PDUs, also those to UDP tunnel payloads, may fill at
  most 1 MiB of the queue. Above it, the loop reads no more client PDUs
  until the replies are written, so a client that sends requests and does
  not read cannot grow server memory. Other PDUs, such as a large frame,
  do not count, so input is still read while they are written.
  - `ServerEvent::StaticChannelWithCompletion` and
  `ServerEvent::DynamicChannelWithCompletion` keep their contract: the PDU
  is queued with its completion and permit, the writer checks `is_current`
  and cancellation when the PDU's turn to be written comes, and completes
  it after the transport write. `ServerEvent::ClipboardWithCompletion`
  completes after its PDUs are written, or at once when there are none.
  `ServerEvent::WindowingOrders` queues all fragments of a batch as one
  PDU and reports `Written` after the transport write. Their docs and the
  README no longer mention a writer lock. The `__test` exports
  `OutboundQueue` and `QueuedWriter` replace `SharedWriter`.
  - When the loop ends, also with an error, it writes what is still queued
  (a Deactivate All, a disconnect reason, a reply queued before the error)
  within 5 s, then ends the connection.
  - A stalled write logs a warning once per client loop; later stalls log
  at debug.
  - The heartbeat still counts the PDUs written to the transport, not the
  PDUs queued.

- Keep no Progressive tile state for surfaces the compositor refused ([#2133](https://github.com/Devolutions/IronRDP/issues/2133)) ([85e88c2424](https://github.com/Devolutions/IronRDP/commit/85e88c2424d8c36407f81540cc1f3cf8d3436a7d)) 

  The client decoded RFX Progressive into surfaces the compositor refused.
  Nothing was painted, and their tile state grew outside the 256 MiB
  budget.
  
  Those updates are now skipped without being parsed. A skipped update
  also discards the tile state the surface had before it was refused.
  
  #2085 removed the per-surface CONTEXT flag, so
  `ProgressiveDecoder::skip_bitmap` is gone and this PR no longer touches
  `ironrdp-graphics`.
  
  Behavior changes:
  - A refused surface gets no Progressive `on_bitmap_updated`.
  Uncompressed, Planar, ClearCodec, RemoteFX and AVC420 still call it;
  Alpha and AVC444 already did not.
  - A malformed update to a refused surface is not detected or counted.
  - A DIFFERENCE tile after a skipped update fails with
  `MissingTileReference` instead of using coefficients from before the
  refusal.
  - Re-creating a surface at over 16384 px drops its old pixels from the
  compositor (3880a754). On master they stayed, so the surface's updates
  were still decoded and painted.
  
  ---------

- Report a small cache for version 10.3 ([#2669](https://github.com/Devolutions/IronRDP/issues/2669)) ([ef83bb644f](https://github.com/Devolutions/IronRDP/commit/ef83bb644ffa62c3353699f6285ac8d2c8280579)) 

- No Progressive for THINCLIENT clients ([#2659](https://github.com/Devolutions/IronRDP/issues/2659)) ([bb701fc465](https://github.com/Devolutions/IronRDP/commit/bb701fc465c3380e8b12bb866667f622685aa7a4)) 

  This builds on my pull request that preserves THINCLIENT during
  negotiation, which makes the CapabilitiesConfirm carry a version 8.0 or
  8.1 client's THINCLIENT, and it's best read and merged after that one.
  Until that one is merged, this branch carries its commit first.
  
  MS-RDPEGFX 2.2.3.1 says of RDPGFX_CAPS_FLAG_THINCLIENT in
  RDPGFX_CAPSET_VERSION8 that the RemoteFX Codec "MUST be used in place of
  the RemoteFX Progressive Codec", and 2.2.3.2 gives the flag the same
  meaning in RDPGFX_CAPSET_VERSION81. GraphicsPipelineServer sends such a
  client Progressive data anyway.
  
  send_remotefx_progressive_frame and send_mixed_frame with a Progressive
  tile now return None and queue nothing when the confirmed capability set
  has the flag, as send_mixed_frame already does for an AVC420 tile the
  client can't take. Section 1.7 says "Only the flags of the selected
  capability set that are sent in the RDPGFX_CAPS_CONFIRM_PDU (section
  2.2.2.19) message apply to the connection", so the confirmed set is
  where I read it. I added CodecCapabilities::remotefx_progressive and
  GraphicsPipelineServer::supports_remotefx_progressive(), so a caller can
  pick another codec first.

- Keep only client constraints on fallback ([#2661](https://github.com/Devolutions/IronRDP/issues/2661)) ([d657bb9c46](https://github.com/Devolutions/IronRDP/commit/d657bb9c4625713cb0a13f6b5e2eafbdf6facdc5)) 

  When none of the client's capability versions is in the server's
  preferred list, the server falls back to the client's highest version
  and confirms the client's flags as sent, apart from sanitizing. A client
  that advertises only version 8.1 with AVC420_ENABLED gets AVC420
  confirmed by a server that offered no 8.1 set, and bits MS-RDPEGFX
  doesn't define go back to the client too.
  
  The fallback now drops AVC420_ENABLED, which would let the server send
  AVC420, and the undefined bits. It keeps THINCLIENT, SMALL_CACHE,
  AVC_DISABLED and SCALEDMAP_DISABLE, which only limit what the server
  sends, since only the flags in the confirm apply (MS-RDPEGFX 1.7). It
  also keeps AVC_THINCLIENT: 2.2.3.6 makes it a client preference that
  binds the server to nothing, and a FreeRDP thin client rejects a confirm
  that has neither SMALL_CACHE nor AVC_THINCLIENT.
  
  For a FreeRDP client on this fallback, only an 8.1 set with
  AVC420_ENABLED is confirmed differently: It loses AVC420 and keeps its
  other flags, so a thin client's 0x13 becomes 0x03, which it accepts.
  IronRDP's default list includes 8.1, so reaching this takes a custom
  list.
  
  The matched path already confirms an edited set (the intersection, the
  client's AVC_DISABLED from #1490 and its THINCLIENT, with the
  SMALL_CACHE sent beside it, from #2659), and the fallback now follows
  it. #1490 sanitized the fallback but kept the client's flags; this also
  drops the ones the server never offered. The matched path still
  intersects SCALEDMAP_DISABLE, and SMALL_CACHE without THINCLIENT, with
  the server's set, which this doesn't touch, and the server sends no
  scaled mapping PDUs today.
  
  A follow-up, #2677, keeps the client's constraints on the matched path
  too.

- [**breaking**] Resize with the graphics pipeline instead of reactivating ([#2695](https://github.com/Devolutions/IronRDP/issues/2695)) ([8858824361](https://github.com/Devolutions/IronRDP/commit/8858824361c57f75bb7a59bf5854a7cf1e0a6f0c)) 

  Dynamic resizing from mstsc (RDP 8.1,
  `DISPLAYCONTROL_MONITOR_LAYOUT_PDU`) left the session scaled, cropped or
  black:
  
  - While EGFX carries the desktop, MS-RDPEDISP 1.3 has the server restart
  the graphics pipeline at the new size rather than run a
  Deactivation-Reactivation Sequence. The new
  `DisplayUpdate::GraphicsResize` gives the server the new size for its
  encoders without reactivating; the display implementation resets the
  pipeline itself (for example with `GraphicsPipelineServer::resize`).
  - Reset Graphics now describes one primary monitor covering the output.
  mstsc takes its desktop size from those monitors (MS-RDPEGFX 2.2.2.14);
  with none, it kept its old size and scaled or cropped the new output.
  - A reactivation no longer asks the display for an initial size. mstsc's
  Confirm Active carries the size it connected at, which resized the
  display back to it.
  
  `DisplayUpdate` gains a variant, so matching on it exhaustively breaks.

### <!-- 5 -->Performance

- Convert AVC444 pictures a row at a time ([#2532](https://github.com/Devolutions/IronRDP/issues/2532)) ([33902d7648](https://github.com/Devolutions/IronRDP/commit/33902d7648f604f43e46cd4d8c6d18e9c0828164)) 

- Decode H.264 pictures into reused YUV planes ([#2595](https://github.com/Devolutions/IronRDP/issues/2595)) ([cd80af3f37](https://github.com/Devolutions/IronRDP/commit/cd80af3f3709bf630ed061ca3e1166a72d60e916)) 



## [[0.5.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-egfx-v0.4.0...ironrdp-egfx-v0.5.0)] - 2026-10-27

### <!-- 1 -->Features

- [**breaking**] Composite surfaces that the server maps to RemoteApp windows, exposed as `WindowUpdate`s through `GraphicsPipelineClient::drain_window_updates` ([#2197](https://github.com/Devolutions/IronRDP/issues/2197)) ([6e54d5e9ec](https://github.com/Devolutions/IronRDP/commit/6e54d5e9ec58c69debaff96fa49bed4343348d3e))

- Ignore a window mapping larger than its surface, keeping the previous mapping ([#2197](https://github.com/Devolutions/IronRDP/issues/2197)) ([6e54d5e9ec](https://github.com/Devolutions/IronRDP/commit/6e54d5e9ec58c69debaff96fa49bed4343348d3e))

### <!-- 4 -->Bug Fixes

- Reject a Reset Graphics PDU shorter than its 340 bytes instead of skipping its trailing pad past the end of the buffer ([#2257](https://github.com/Devolutions/IronRDP/issues/2257)) ([7fc80c4dba](https://github.com/Devolutions/IronRDP/commit/7fc80c4dbada6fbfe0349ee01f3b0a5ba9457df0))

- Keep Progressive tile state when the server moves a surface to a new codec context, which left stale 64-pixel columns on screen ([#2117](https://github.com/Devolutions/IronRDP/issues/2117)) ([00820f6e47](https://github.com/Devolutions/IronRDP/commit/00820f6e4765b09721877264e461a2feeb32ac48))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.10

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.11

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11



## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-egfx-v0.3.0...ironrdp-egfx-v0.4.0)] - 2026-10-23

### <!-- 1 -->Features

- Decode ClearCodec, Planar, RFX Progressive, AVC444, AVC444v2, RemoteFX and Alpha surface commands in `GraphicsPipelineClient` ([#1175](https://github.com/Devolutions/IronRDP/issues/1175)) ([714dce4662](https://github.com/Devolutions/IronRDP/commit/714dce46627e299c57d82f4f6a5c18067a95bffa)) ([#1507](https://github.com/Devolutions/IronRDP/issues/1507)) ([66c8a81be0](https://github.com/Devolutions/IronRDP/commit/66c8a81be0a9f966e3cf4935ca2a0274d10b063f)) ([#1673](https://github.com/Devolutions/IronRDP/issues/1673)) ([f21f1979f4](https://github.com/Devolutions/IronRDP/commit/f21f1979f4ef7ce8756a4022d866c7f7fc150b0b)) ([#2199](https://github.com/Devolutions/IronRDP/issues/2199)) ([a0c8c0dc1e](https://github.com/Devolutions/IronRDP/commit/a0c8c0dc1e1296f428092d3158585cfc7d395efb)) ([#2194](https://github.com/Devolutions/IronRDP/issues/2194)) ([52476f3cee](https://github.com/Devolutions/IronRDP/commit/52476f3cee6015ddb04a62e0377b17b33ba78e19))

- Add the `compositor` module and `GraphicsPipelineClient::drain_output`, which composite surface commands, including scaled-output mappings, into output pixel updates ([#1460](https://github.com/Devolutions/IronRDP/issues/1460)) ([9cd36952ca](https://github.com/Devolutions/IronRDP/commit/9cd36952ca18196cf72c85dc42a79d5d1f5620d5)) ([#1699](https://github.com/Devolutions/IronRDP/issues/1699)) ([96e388eef2](https://github.com/Devolutions/IronRDP/commit/96e388eef27c121b5590da7a1a3fdfb1d47d11e9))

- Add `GraphicsPipelineClient::take_output_reset`, and reject a `ResetGraphics` whose output exceeds the compositor limits through the new `GraphicsPipelineHandler::on_reset_graphics_rejected`, which has a default implementation ([#1874](https://github.com/Devolutions/IronRDP/issues/1874)) ([2b44c62bdb](https://github.com/Devolutions/IronRDP/commit/2b44c62bdbd997f4aa33bdbaf4749ac4ecc85140))

- Add a persistent bitmap cache through the `cache` module's `PersistentCacheStore` and `GraphicsPipelineClient::with_persistent_cache` ([#2194](https://github.com/Devolutions/IronRDP/issues/2194)) ([52476f3cee](https://github.com/Devolutions/IronRDP/commit/52476f3cee6015ddb04a62e0377b17b33ba78e19))

- Add `GraphicsPipelineClient::request_protocol_reset` for client-initiated protocol reset at capability versions 10.3 to 10.7 ([#2207](https://github.com/Devolutions/IronRDP/issues/2207)) ([e4a0d17b8e](https://github.com/Devolutions/IronRDP/commit/e4a0d17b8e5b1b81758202dc131d8fa2aed58a23))

- Advertise capability versions 10.7 down to 10 ahead of 8.1 and 8 in the default client capabilities, omitting sets that imply AVC444 when the H.264 decoder returns no YUV planes ([#2199](https://github.com/Devolutions/IronRDP/issues/2199)) ([a0c8c0dc1e](https://github.com/Devolutions/IronRDP/commit/a0c8c0dc1e1296f428092d3158585cfc7d395efb))

- Add `H264Decoder::decode_yuv420`, `H264Decoder::supports_yuv420` and `H264Decoder::wait_until_ready` with default implementations, `decode::Yuv420Frame`, and the `avc444` module with `Yuv444Frame` and `Avc444Layout` ([#2199](https://github.com/Devolutions/IronRDP/issues/2199)) ([a0c8c0dc1e](https://github.com/Devolutions/IronRDP/commit/a0c8c0dc1e1296f428092d3158585cfc7d395efb))

- Add `YuvMatrix` and `OpenH264Decoder::with_yuv_matrix` ([#2185](https://github.com/Devolutions/IronRDP/issues/2185)) ([ed65759d4a](https://github.com/Devolutions/IronRDP/commit/ed65759d4ac670f661fbacfb5e15d14ea98d9b38))

- Add `pdu::avc_to_annex_b`, `pdu::avc_to_annex_b_into` and `pdu::is_avc_format` ([#1326](https://github.com/Devolutions/IronRDP/issues/1326)) ([cafbef1c9f](https://github.com/Devolutions/IronRDP/commit/cafbef1c9faba78acb3e33a39556eb4c4c78c6d4)) ([#1986](https://github.com/Devolutions/IronRDP/issues/1986)) ([dadacf54b9](https://github.com/Devolutions/IronRDP/commit/dadacf54b97368816ac0ffdf68907988ee5e83a8))

- Add the `encode` module with the `H264Encoder` trait and, behind the `openh264` feature, `OpenH264Encoder` ([#1852](https://github.com/Devolutions/IronRDP/issues/1852)) ([9609c9e93b](https://github.com/Devolutions/IronRDP/commit/9609c9e93b7e33d64e9daab3326dd4caa0407532))

- Add the `send_clearcodec_frame`, `send_planar_frame`, `send_avc444v2_frame` and `try_send_uncompressed_region` senders to `GraphicsPipelineServer` ([#1175](https://github.com/Devolutions/IronRDP/issues/1175)) ([714dce4662](https://github.com/Devolutions/IronRDP/commit/714dce46627e299c57d82f4f6a5c18067a95bffa)) ([#1498](https://github.com/Devolutions/IronRDP/issues/1498)) ([409b256b41](https://github.com/Devolutions/IronRDP/commit/409b256b4168b3a63d97998da311fa9e761bef3e)) ([#1788](https://github.com/Devolutions/IronRDP/issues/1788)) ([e0727394c0](https://github.com/Devolutions/IronRDP/commit/e0727394c0c5ef172a13617594e1b2db90e006f7)) ([#2125](https://github.com/Devolutions/IronRDP/issues/2125)) ([7997e6e051](https://github.com/Devolutions/IronRDP/commit/7997e6e051b6485ff9cf1d517044302a7cb2cbd1))

- Add `try_send_avc420_frame`, `try_send_avc444_frame`, `try_send_avc444v2_frame`, `avc420_submission_state` and `avc444_submission_state` to `GraphicsPipelineServer`, which report a `FrameSubmissionError` such as `Backpressured` ([#2102](https://github.com/Devolutions/IronRDP/issues/2102)) ([e4143f2630](https://github.com/Devolutions/IronRDP/commit/e4143f26306a6639a889d80c1c484ca69c365a8f))

- Add AVC444 and AVC444v2 tiles to mixed-codec frames with `MixedTilePayload::Avc444`, `MixedTilePayload::Avc444v2`, `Avc444Tile` and `Avc444SubStream`, and add `CodecCapabilities::avc420_in_mixed_frames` ([#2002](https://github.com/Devolutions/IronRDP/issues/2002)) ([44704e81a7](https://github.com/Devolutions/IronRDP/commit/44704e81a7a835ece00cfb5fd3c2f3609ddb2f67))

- Refuse AVC tiles in `send_mixed_frame` unless the client negotiated capability version 10.4 or later without `AVC_DISABLED`, and reject AVC420 quantization parameters above 63 when encoding ([#2002](https://github.com/Devolutions/IronRDP/issues/2002)) ([44704e81a7](https://github.com/Devolutions/IronRDP/commit/44704e81a7a835ece00cfb5fd3c2f3609ddb2f67))

- Clear server surfaces and frame tracking when a client sends `CapabilitiesAdvertise` mid-session, and add `Surfaces::reset_for_reinit` ([#1833](https://github.com/Devolutions/IronRDP/issues/1833)) ([b4ba2c2237](https://github.com/Devolutions/IronRDP/commit/b4ba2c2237a2269681256e82fc1797d22d6fe0e7))

- Send H.264 surface commands without ZGFX compression ([#2003](https://github.com/Devolutions/IronRDP/issues/2003)) ([2412bb1712](https://github.com/Devolutions/IronRDP/commit/2412bb17123632b717a8974d9627dbf31a810924))

### <!-- 4 -->Bug Fixes

- Keep the client's `AVC_DISABLED` flag in the confirmed capability set ([#1490](https://github.com/Devolutions/IronRDP/issues/1490)) ([c5bd574c8a](https://github.com/Devolutions/IronRDP/commit/c5bd574c8ac7e4ba92c31348187a196d3e84ae70))

- Declare every supported capability version in the default server preferences, so clients advertising only a mid-tier 10.x version negotiate it ([#1854](https://github.com/Devolutions/IronRDP/issues/1854)) ([8cdd788ce7](https://github.com/Devolutions/IronRDP/commit/8cdd788ce7643488ef06df743038815789fd122b))

- [**breaking**] Encode AVC420 region rectangles with exclusive right and bottom edges instead of one pixel short: `Avc420BitmapStream::rectangles` is now a `Vec<ExclusiveRectangle>` and `Avc420Region::to_rectangle` returns an `ExclusiveRectangle` ([#1788](https://github.com/Devolutions/IronRDP/issues/1788)) ([e0727394c0](https://github.com/Devolutions/IronRDP/commit/e0727394c0c5ef172a13617594e1b2db90e006f7))

- Compute the AVC444 destination rectangle from both streams ([#1788](https://github.com/Devolutions/IronRDP/issues/1788)) ([e0727394c0](https://github.com/Devolutions/IronRDP/commit/e0727394c0c5ef172a13617594e1b2db90e006f7))

- Zero `cbAvc420EncodedBitstream1` when encoding chroma-only AVC444 streams ([#1999](https://github.com/Devolutions/IronRDP/issues/1999)) ([bdf01f6b3a](https://github.com/Devolutions/IronRDP/commit/bdf01f6b3a68feb69038069999340590a5126946))

- Decode AVC420 with full-range BT.709 ([#1923](https://github.com/Devolutions/IronRDP/issues/1923)) ([9542e017da](https://github.com/Devolutions/IronRDP/commit/9542e017da4481ba4919b944f4e0742f23a83742))

- Decode AVC420 sent as an Annex B byte stream in `OpenH264Decoder` ([#1986](https://github.com/Devolutions/IronRDP/issues/1986)) ([dadacf54b9](https://github.com/Devolutions/IronRDP/commit/dadacf54b97368816ac0ffdf68907988ee5e83a8))

- Draw AVC420 partial updates from their region rectangles ([#2042](https://github.com/Devolutions/IronRDP/issues/2042)) ([#2052](https://github.com/Devolutions/IronRDP/issues/2052)) ([9f07fd4b20](https://github.com/Devolutions/IronRDP/commit/9f07fd4b2047ef6147454bace54f97bc45d2e9fb))

- Drop undecodable surface updates instead of failing the channel, and count them in `GraphicsPipelineClient::dropped_updates` ([#1789](https://github.com/Devolutions/IronRDP/issues/1789)) ([3f977f89f8](https://github.com/Devolutions/IronRDP/commit/3f977f89f87e42aa7cdc27956d30662fd90eddf3))

- Limit frames in flight to the client's Frame Acknowledge capability, with `GraphicsPipelineServer::set_client_frame_ack_limit`, `GraphicsPipelineServer::max_frames_in_flight` and `FrameTracker::max_in_flight` ([#2102](https://github.com/Devolutions/IronRDP/issues/2102)) ([e4143f2630](https://github.com/Devolutions/IronRDP/commit/e4143f26306a6639a889d80c1c484ca69c365a8f))

- Ignore unknown and stale frame acknowledgements, and do not track frames a suspended client cannot acknowledge ([#1912](https://github.com/Devolutions/IronRDP/issues/1912)) ([6ceb5387b5](https://github.com/Devolutions/IronRDP/commit/6ceb5387b546290b5d49c60e126ad07c69fe70ba)) ([#2102](https://github.com/Devolutions/IronRDP/issues/2102)) ([e4143f2630](https://github.com/Devolutions/IronRDP/commit/e4143f26306a6639a889d80c1c484ca69c365a8f))

- Report the client queue depth as unavailable in frame acknowledgements ([#2102](https://github.com/Devolutions/IronRDP/issues/2102)) ([e4143f2630](https://github.com/Devolutions/IronRDP/commit/e4143f26306a6639a889d80c1c484ca69c365a8f))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.9

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.10

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.10



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-egfx-v0.2.0...ironrdp-egfx-v0.3.0)] - 2026-07-10

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.8

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.9

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.9



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-egfx-v0.1.0...ironrdp-egfx-v0.2.0)] - 2026-06-05

### <!-- 1 -->Features

- [**breaking**] Surface total_frames_decoded on the frame-ack callback ([#1345](https://github.com/Devolutions/IronRDP/issues/1345)) ([cf51bdd1d5](https://github.com/Devolutions/IronRDP/commit/cf51bdd1d5ba062132039f5ed6d7871e00af6412)) 

- Cascade Arbitrary derives across ironrdp-egfx public PDU types ([#1334](https://github.com/Devolutions/IronRDP/issues/1334)) ([479a13aa49](https://github.com/Devolutions/IronRDP/commit/479a13aa49478e333ccdc4c8fdf03aa4f36d2cac)) 

### <!-- 4 -->Bug Fixes

- [**breaking**] Make DecodedFrame fields private with getters to enforce size invariant ([#1331](https://github.com/Devolutions/IronRDP/issues/1331)) ([1534d1b40e](https://github.com/Devolutions/IronRDP/commit/1534d1b40e902a404b020fbae8e970a65ca74458)) 



## [0.1.0] - 2026-06-01

### Added

- Initial release
- MS-RDPEGFX PDU types (all 23 PDUs)
- Client-side DVC processor
- Server-side implementation with:
  - Multi-surface management (Offscreen Surfaces ADM element)
  - Frame tracking with flow control (Unacknowledged Frames ADM element)
  - V8/V8.1/V10/V10.1-V10.7 capability negotiation
  - AVC420 and AVC444 frame sending
  - QoE metrics processing
  - Cache import handling
  - Resize coordination
