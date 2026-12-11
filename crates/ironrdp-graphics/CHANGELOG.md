# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.11.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.11.0...ironrdp-graphics-v0.11.1)] - 2026-12-11

### <!-- 1 -->Features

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

### <!-- 4 -->Bug Fixes

- Fix RemoteFX quantization, DWT rounding, and pointer alpha ([#2263](https://github.com/Devolutions/IronRDP/issues/2263)) ([cf15d041c3](https://github.com/Devolutions/IronRDP/commit/cf15d041c3f1f252d794b3e38e787302b170efed)) 

  Round RemoteFX wavelet coefficients during quantization using `(value +
  (1 << (factor - 1))) >> factor` with widened `i32` intermediates as
  specified in `[MS-RDPRFX]` 3.1.8.1.5 instead of unrounded arithmetic
  right-shifting, which floored negative coefficients in `[-(scale / 2),
  -1]` to `-1` and produced color speckles on smooth gradients and icons.
  
  Use ceiling average `(a + b + 1) >> 1` in forward DWT low-pass sub-bands
  to match the `[MS-RDPRFX]` 3.1.8.2.4 inverse DWT lifting step.
  
  Premultiply software pointer RGB channels by normalized alpha instead of
  squaring each color component.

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

- Draw an empty ClearCodec V-bar cache entry instead of failing ([#2433](https://github.com/Devolutions/IronRDP/issues/2433)) ([9265fde83f](https://github.com/Devolutions/IronRDP/commit/9265fde83fda05f08ad5870c2531441f62c1fcc4)) 

  A ClearCodec bands layer can refer to a V-bar cache entry that the
  decoder never stored. Windows servers do this, for example after a cache
  reset. The decoder returned an error for the whole update, so text-heavy
  regions from Windows hosts stayed unpainted.
  
  FreeRDP reads such an entry as an empty bar and keeps decoding. Now a
  full V-bar hit on an empty entry gives a column of zero pixels, and a
  short V-bar hit on an empty entry gives zero pixel rows, so the column
  is the band background. The yOn bound check still applies.
  
  Tested with new decoder tests in ironrdp-testsuite-core for both cache
  hit kinds and the yOn check; the first two fail without the change.

- Announce the alpha plane the planar encoder writes ([#2573](https://github.com/Devolutions/IronRDP/issues/2573)) ([34cf27eb0c](https://github.com/Devolutions/IronRDP/commit/34cf27eb0c12f1dd0a94cbcba20132282b83802c)) 

  encode_channels_stream_alpha and encode_bitmap_alpha write an alpha
  plane before the color planes, but the stream header said use_alpha:
  false, which sets the NA bit (MS-RDPEGDI 2.2.2.5.1). A decoder then
  skipped no alpha plane and read the alpha values as red, the red as
  green, and so on.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)

- Clip Progressive tiles by row ([#2548](https://github.com/Devolutions/IronRDP/issues/2548)) ([871ce63231](https://github.com/Devolutions/IronRDP/commit/871ce63231dcb37c2643a38e6fb3db718a161871)) 

  For each tile received in the frame, the Progressive decoder charged the
  clipping budget with every rectangle of the REGION, and
  `Region::intersect_rectangle` scanned all the rectangles above the tile.
  Windows splits a frame into several payloads, and each payload clips
  every tile of the frame so far: at 4400x2600 with a video playing,
  payloads of 650 to 1,615 rectangles against 1,205 to 1,643 tiles
  exceeded `MAX_REGION_CLIPPING_WORK`, and the EGFX client dropped them,
  leaving parts of the surface stale.
  
  A tile is now intersected only with the run of rectangles that can reach
  its rows, found with binary searches over the running maxima of the
  rectangles' top and bottom edges, and the budget is charged with that
  run. The resulting rectangles are the same as before. Building the
  region costs what it did.

- Run extrapolate forward DWT at 12.4 ([#2652](https://github.com/Devolutions/IronRDP/issues/2652)) ([7ba24e56ea](https://github.com/Devolutions/IronRDP/commit/7ba24e56ea0f83f8cdc928b04ddab152bf98e48c)) 

  encode_first_pass runs the reduce-extrapolate forward DWT on whole
  numbers, and each lifting step halves with integer division, so every
  level drops a fraction before quantization rounds anything. MS-RDPRFX
  3.1.8.1.3 gives the transform real-valued samples, and MS-RDPRFX 4.2.4.3
  says Microsoft RDP 7.1 and 8.0 run the inverse DWT on 11.5 fixed-point
  integers and RDP 8.1 on 12.4.
  
  I shift the samples left by four bits before the transform and fold the
  bits into the base quantization's single rounding; neither the base
  scale of MS-RDPRFX 3.1.8.1.5 nor the wire format changes. It's 12.4
  because MS-RDPEGFX 3.2.8.1.2.2 lets the extrapolated 65th coefficient
  leave the pixel range: In two dimensions the level-1 corner reaches nine
  times the sample range, which fits an i16 at 12.4 but not at 11.5. So
  encode_first_pass now states, debug-asserts and clamps its input range,
  the level-shifted YCbCr range of MS-RDPRFX 3.1.8.1.3. The original-DWT
  path, whose forward low-pass rounds to match the MS-RDPRFX 3.1.8.2.4
  inverse, keeps whole numbers; its largest gain, 2.85, would allow 12.4,
  but that's a separate change.
  
  Decoded with FreeRDP master 1845130fb5 (3.33.2-dev0) on 1280x800 clips,
  luma PSNR goes from 51.30 to 52.87 dB on natural video (VMAF 97.83 to
  99.37), from 43.00 to 43.66 dB on scrolling text and from 42.85 to 44.16
  dB on a colour page, for 3.9, 1.1 and 1.4 percent more bytes. IronRDP's
  current decoder gains too.
  
  One test checks a tile whose coefficients follow by hand from MS-RDPRFX
  Figure 6 with its floors at 1/16, where every value is a multiple of
  1/16. Another compares a full-contrast tile corner with Figure 6 in
  exact arithmetic, and both fail before this change. Four more pin the
  clamp's order, the colour conversion's range over every 24-bit colour,
  that a corner tile at quantization 0, which MS-RDPEGFX 2.2.4.2.1.5.2
  allows, doesn't saturate and decodes back to the nearest whole
  coefficients with the same table, and that no tile in the sample range
  can saturate that quantization.
  
  I haven't run a Microsoft decoder against these streams.



## [[0.11.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.10.0...ironrdp-graphics-v0.11.0)] - 2026-10-27

### <!-- 4 -->Bug Fixes

- RLGR3 decoding returns an error instead of overflowing when a value exceeds its remainder ([#2132](https://github.com/Devolutions/IronRDP/issues/2132)) ([e31f2b89ad](https://github.com/Devolutions/IronRDP/commit/e31f2b89adb6bd08c3cc240f9e357601323e1976))

- `ProgressiveDecoder` keeps one tile grid per surface, shared by every codec context, and `delete_context` no longer releases it ([#2117](https://github.com/Devolutions/IronRDP/issues/2117)) ([00820f6e47](https://github.com/Devolutions/IronRDP/commit/00820f6e4765b09721877264e461a2feeb32ac48))

### <!-- 5 -->Performance

- Decode RLGR1 and RLGR3 about twice as fast with a new bit reader ([#2150](https://github.com/Devolutions/IronRDP/issues/2150)) ([9353b49810](https://github.com/Devolutions/IronRDP/commit/9353b4981066b373e56adfd0910902a8c5ea1ada))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11



## [[0.10.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.9.0...ironrdp-graphics-v0.10.0)] - 2026-10-23

### <!-- 1 -->Features

- [**breaking**] Scope Progressive tile state to its surface: `ProgressiveDecoder::decode_bitmap` and `ProgressiveDecoder::delete_context` take a `surface_id`, `ProgressiveDecoder::delete_surface` releases a surface, and a context-less update for a surface without codec state is rejected ([#1673](https://github.com/Devolutions/IronRDP/issues/1673)) ([f21f1979f4](https://github.com/Devolutions/IronRDP/commit/f21f1979f4ef7ce8756a4022d866c7f7fc150b0b))

- [**breaking**] Clip decoded Progressive tiles to the REGION rectangles and surface bounds, reported in the new `DecodedTile::update_rectangles` field ([#1443](https://github.com/Devolutions/IronRDP/issues/1443)) ([11b10531de](https://github.com/Devolutions/IronRDP/commit/11b10531de491c67f5c8d6bb6972f6951bbeecc8))

- Add `ProgressiveDecoder::begin_frame` and `ProgressiveDecoder::end_frame` so REGION blocks split across payloads of one frame share tiles, and add `progressive::TILE_DIM` and `progressive::TILE_BYTES_PER_PIXEL` ([#1443](https://github.com/Devolutions/IronRDP/issues/1443)) ([11b10531de](https://github.com/Devolutions/IronRDP/commit/11b10531de491c67f5c8d6bb6972f6951bbeecc8))

- Add the `rfx` module with `TileDecoder` and `MessageDecoder` for RemoteFX surface commands ([#2194](https://github.com/Devolutions/IronRDP/issues/2194)) ([52476f3cee](https://github.com/Devolutions/IronRDP/commit/52476f3cee6015ddb04a62e0377b17b33ba78e19))

- Add the `alpha` module with `alpha::decode` for the raw and RLE Alpha codec ([#2194](https://github.com/Devolutions/IronRDP/issues/2194)) ([52476f3cee](https://github.com/Devolutions/IronRDP/commit/52476f3cee6015ddb04a62e0377b17b33ba78e19))

- Decode NSCodec regions in `ClearCodecDecoder` ([#1728](https://github.com/Devolutions/IronRDP/issues/1728)) ([2cac77e444](https://github.com/Devolutions/IronRDP/commit/2cac77e444a24f2bdcc96af18a551caf21c22a7a))

- Add `zgfx::wrap_uncompressed_recorded` to send a segment uncompressed while recording it in the compressor history ([#2003](https://github.com/Devolutions/IronRDP/issues/2003)) ([2412bb1712](https://github.com/Devolutions/IronRDP/commit/2412bb17123632b717a8974d9627dbf31a810924))

- Add `DecodedPointer::decode_pointer_attribute_with_palette` and `DecodedPointer::decode_large_pointer_attribute_with_palette` to decode 4 bpp and 8 bpp pointers with the session palette ([#1519](https://github.com/Devolutions/IronRDP/issues/1519)) ([ad19280762](https://github.com/Devolutions/IronRDP/commit/ad192807620bcc3a0467eaeb07173a79cb1da257))

### <!-- 4 -->Bug Fixes

- [**breaking**] Decode Progressive SRL refinements across DWT bands, including Windows streams without trailing zeros: `decode_srl`, `encode_srl`, `decode_upgrade_pass`, `encode_upgrade_pass` and `TileState::decode_upgrade` now return a `Result` with the new `SrlError`, `ProgressiveDecodeError` gains an `Srl` variant, and `SrlDecoder` and `SrlEncoder` are added ([#1696](https://github.com/Devolutions/IronRDP/issues/1696)) ([7824bc7503](https://github.com/Devolutions/IronRDP/commit/7824bc75034846e0b69e955aa671cd25527c8d1e)) ([#2134](https://github.com/Devolutions/IronRDP/issues/2134)) ([1f69e124e6](https://github.com/Devolutions/IronRDP/commit/1f69e124e6bf85608efce3495c12eaf5f6b5a95d))

- [**breaking**] Compose Progressive difference tiles with their retained surface reference, and reject one without a reference with the new `ProgressiveDecodeError::MissingTileReference` ([#1698](https://github.com/Devolutions/IronRDP/issues/1698)) ([69e323ae47](https://github.com/Devolutions/IronRDP/commit/69e323ae473264e13b2bb3f70a356cd967debea8))

- [**breaking**] Correct the Progressive base quantization scale, including fractional factors, and add the `TileState::base_quant` field ([#1499](https://github.com/Devolutions/IronRDP/issues/1499)) ([ccfe5bb8b3](https://github.com/Devolutions/IronRDP/commit/ccfe5bb8b3b1ddf447776e056d27cd14e2399ab7))

- Accept a ClearCodec glyph hit whose destination has the same area as the cached glyph ([#1175](https://github.com/Devolutions/IronRDP/issues/1175)) ([714dce4662](https://github.com/Devolutions/IronRDP/commit/714dce46627e299c57d82f4f6a5c18067a95bffa))

- Consume a foreground pixel only in set-foreground RLE runs ([#1519](https://github.com/Devolutions/IronRDP/issues/1519)) ([ad19280762](https://github.com/Devolutions/IronRDP/commit/ad192807620bcc3a0467eaeb07173a79cb1da257))

- Correct the RLGR3 exhausted-pair default and the RLGR1 GR-mode `kp` update in the RLGR encoder ([#1179](https://github.com/Devolutions/IronRDP/issues/1179)) ([f26d06da6f](https://github.com/Devolutions/IronRDP/commit/f26d06da6f16bfb7fa57f8d4f67658b33c01bc01))

- [**breaking**] Return `RlgrError::OutputTooSmall` instead of panicking when the RLGR output buffer is too small ([#1558](https://github.com/Devolutions/IronRDP/issues/1558)) ([71903c5509](https://github.com/Devolutions/IronRDP/commit/71903c550929dbbd1b1b881cc403a6a693b6e233))

- Ignore Progressive REGION blocks outside the first `FRAME_BEGIN`/`FRAME_END` pair ([#1443](https://github.com/Devolutions/IronRDP/issues/1443)) ([11b10531de](https://github.com/Devolutions/IronRDP/commit/11b10531de491c67f5c8d6bb6972f6951bbeecc8))

- Decode Progressive streams from Windows hosts: full-quality tiles sent with an empty quantization table, and a new codec context that arrives without SYNC and CONTEXT blocks ([#1443](https://github.com/Devolutions/IronRDP/issues/1443)) ([11b10531de](https://github.com/Devolutions/IronRDP/commit/11b10531de491c67f5c8d6bb6972f6951bbeecc8))

- [**breaking**] Reject malformed ZGFX input instead of panicking or decompressing without bound: `ZgfxError` is now `#[non_exhaustive]` and has new variants ([#1333](https://github.com/Devolutions/IronRDP/issues/1333)) ([42320260a2](https://github.com/Devolutions/IronRDP/commit/42320260a2cdfb32eeab646af3d565e88bd3b655))

- Prevent overflow in the Progressive YCbCr-to-RGB conversion ([#1703](https://github.com/Devolutions/IronRDP/issues/1703)) ([fb0c041350](https://github.com/Devolutions/IronRDP/commit/fb0c041350a5922a4c5d61fc43ac904300044fa6))

- [**breaking**] Cap RLE decoder dimensions and add `RleError::DimensionsTooLarge` ([#1962](https://github.com/Devolutions/IronRDP/issues/1962)) ([9b151c4c2e](https://github.com/Devolutions/IronRDP/commit/9b151c4c2e47c6014e1e8e55909d4180aa8bdb99))

- Keep ZGFX segments within 65535 bytes of uncompressed data by sending larger input as multipart ([#2136](https://github.com/Devolutions/IronRDP/issues/2136)) ([41b28b4676](https://github.com/Devolutions/IronRDP/commit/41b28b467682fe031a61eced06ddf6e2effbe57a))

- Check Planar sizes before allocating ([#2176](https://github.com/Devolutions/IronRDP/issues/2176)) ([a8b4aaa814](https://github.com/Devolutions/IronRDP/commit/a8b4aaa8144f900d6b9dce1eb8a38cbe396d11b9))

### <!-- 5 -->Performance

- Use portable SIMD for the inverse DWT ([#1383](https://github.com/Devolutions/IronRDP/issues/1383)) ([629154026d](https://github.com/Devolutions/IronRDP/commit/629154026de0eaaf16b93352b4cecbae49a87511))

- Keep ZGFX compression linear once the history is full ([#2001](https://github.com/Devolutions/IronRDP/issues/2001)) ([3257adb691](https://github.com/Devolutions/IronRDP/commit/3257adb691fa74eaec302af1e9a77f9b5d633d4b))

### <!-- 7 -->Build

- Bump MSRV to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.10



## [[0.9.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.8.1...ironrdp-graphics-v0.9.0)] - 2026-07-10

### <!-- 4 -->Bug Fixes

- Don't require CONTEXT block on every progressive frame ([#1395](https://github.com/Devolutions/IronRDP/issues/1395)) ([368fe8e68b](https://github.com/Devolutions/IronRDP/commit/368fe8e68b2d5d72da2e15dcf99469b98e965a2b)) 

  Fixes progressive RemoteFX (MS-RDPEGFX) decoding by no longer requiring a CONTEXT block on every WireToSurface2 progressive frame once a codec context has already been established (keyed by codec_context_id). This aligns the decoder with real-world server behavior and the spec’s “establish once, then reference” model for progressive contexts.

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.9



## [[0.8.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.8.0...ironrdp-graphics-v0.8.1)] - 2026-06-05

### <!-- 4 -->Bug Fixes

- Bound ZGFX compressor hash table size ([#1344](https://github.com/Devolutions/IronRDP/issues/1344)) ([4e11a17617](https://github.com/Devolutions/IronRDP/commit/4e11a1761750bb706f5c3cef370589d0eb63fc45)) 

  Bounds the ZGFX compressor's hash table to prevent O(n·table_size) per-frame compaction on incompressible payloads (e.g., already-encoded H.264). Previously, `compact_hash_table` only halved per-prefix position lists without reducing prefix count, so high-entropy input kept the table above the cap and triggered compaction on every literal byte. The fix evicts whole least-recently-seen prefixes down to a low watermark (half the cap), amortizing compaction to O(1) per byte while preserving reachable matches (distance is already capped at `MAX_MATCH_DISTANCE`).



## [[0.8.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.7.0...ironrdp-graphics-v0.8.0)] - 2026-05-27

### <!-- 1 -->Features

- Add segment wrapping utilities ([#1076](https://github.com/Devolutions/IronRDP/issues/1076)) ([5fa4964807](https://github.com/Devolutions/IronRDP/commit/5fa4964807fa15bbf1a5e3c23b365344758961aa)) 

  Adds ZGFX segment wrapping utilities for encoding data in RDP8 format.

- Add LZ77 compression support ([#1097](https://github.com/Devolutions/IronRDP/issues/1097)) ([48715483a3](https://github.com/Devolutions/IronRDP/commit/48715483a36c824af034a51f4db0580c34825d63)) 

  Adds ZGFX (RDP8) LZ77 compression to complement the existing
  decompressor, plus a high-level API for EGFX PDU preparation with
  auto/always/never mode selection.
  
  The compressor uses a hash table mapping 3-byte prefixes to history
  positions for O(1) match candidate lookup against the 2.5 MB sliding
  window.

- Complete pixel format support for bitmap updates ([#1134](https://github.com/Devolutions/IronRDP/issues/1134)) ([a6b41093ce](https://github.com/Devolutions/IronRDP/commit/a6b41093ce4ece081d2538c157f6bc547c3b2607)) 

  Wires missing bitmap pixel formats (8/15/24bpp) into the session rendering
  pipeline so bitmap updates at those depths are rendered instead of being
  dropped, and adds fast-path palette update parsing to support 8bpp indexed
  color sessions.

- Add RemoteFX Progressive codec primitives ([#1196](https://github.com/Devolutions/IronRDP/issues/1196)) ([49099f0c31](https://github.com/Devolutions/IronRDP/commit/49099f0c3136c25b67801fb1b07f78542dc796de)) 

  Add wire-format types for RemoteFX Progressive Codec (MS-RDPRFX
  Progressive Extension) and the computational primitives required for progressive refinement.

- Add progressive RFX decode and EGFX integration ([#1197](https://github.com/Devolutions/IronRDP/issues/1197)) ([a142799d1d](https://github.com/Devolutions/IronRDP/commit/a142799d1dcbdcd6546ec6e75173fbfe66f0ea67)) 

- Add progressive RFX server encode and mixed-codec frames ([#1198](https://github.com/Devolutions/IronRDP/issues/1198)) ([6d43d2692d](https://github.com/Devolutions/IronRDP/commit/6d43d2692d206b7557f722f294d3e51d7eac8ab1)) 

- Add ClearCodec bitmap compression codec ([#1174](https://github.com/Devolutions/IronRDP/issues/1174)) ([059ca902a5](https://github.com/Devolutions/IronRDP/commit/059ca902a5518113163042225bc5d2088869933a)) 

### <!-- 4 -->Bug Fixes

- Fix pixel format handling in bitmap decoders ([#1101](https://github.com/Devolutions/IronRDP/issues/1101)) ([75863245ab](https://github.com/Devolutions/IronRDP/commit/75863245ab376f15e35c00df434860c93b123633)) 

- Replace all from_bits_truncate with from_bits_retain ([#1144](https://github.com/Devolutions/IronRDP/issues/1144)) ([353e30ddfd](https://github.com/Devolutions/IronRDP/commit/353e30ddfdaafc897db10b8663e364ef7775a7fd)) 

  from_bits_truncate silently discards unknown bits, which breaks the
  encode/decode round-trip property. This matters for fuzzing because a
  PDU that decodes and re-encodes should produce identical bytes.
  from_bits_retain preserves all bits, including those not yet defined in
  our bitflags types, so the round-trip property holds.

### <!-- 7 -->Build

- Bump the patch group across 1 directory with 2 updates ([#1222](https://github.com/Devolutions/IronRDP/issues/1222)) ([3fe6d157e0](https://github.com/Devolutions/IronRDP/commit/3fe6d157e0b55bddfdac20af290a6cfa6e550576)) 


## [[0.7.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.6.0...ironrdp-graphics-v0.7.0)] - 2025-12-18

### Added

- [**breaking**] `InvalidIntegralConversion` variant in `RlgrError` and `ZgfxError`

### <!-- 7 -->Build

- Bump bytemuck from 1.23.2 to 1.24.0 ([#1008](https://github.com/Devolutions/IronRDP/issues/1008)) ([a24a1fa9e8](https://github.com/Devolutions/IronRDP/commit/a24a1fa9e8f1898b2fcdd41d87660ab9e38f89ed)) 

## [[0.6.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.5.0...ironrdp-graphics-v0.6.0)] - 2025-06-27

### <!-- 4 -->Bug Fixes

- `to_64x64_ycbcr_tile` now returns a `Result`

## [[0.4.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.4.0...ironrdp-graphics-v0.4.1)] - 2025-06-27

### <!-- 7 -->Build

- Bump the patch group across 1 directory with 3 updates (#816) ([5c5f441bdd](https://github.com/Devolutions/IronRDP/commit/5c5f441bdd514d3fe6a29b4df872709167a9916d)) 

## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.3.0...ironrdp-graphics-v0.4.0)] - 2025-05-27

### <!-- 1 -->Features

- Add helper to find diff between images ([20581bb6f1](https://github.com/Devolutions/IronRDP/commit/20581bb6f12561e22031ce0e233daeada836ea67)) 

  Add some helper to find "damaged" regions, as 64x64 tiles.

## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.2.0...ironrdp-graphics-v0.3.0)] - 2025-03-12

### <!-- 7 -->Build

- Bump ironrdp-pdu

## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.1.2...ironrdp-graphics-v0.2.0)] - 2025-03-07

### Performance

- Replace hand-coded yuv/rgb with yuvutils ([5f1c44027a](https://github.com/Devolutions/IronRDP/commit/5f1c44027a7f6da5271565461764dd3f61729ee4)) 

  cargo bench:
  to_ycbcr                time:   [2.2988 µs 2.3251 µs 2.3517 µs]
                          change: [-83.643% -83.534% -83.421%] (p = 0.00 < 0.05)
                          Performance has improved.

## [[0.1.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.1.1...ironrdp-graphics-v0.1.2)] - 2025-01-28

### <!-- 6 -->Documentation

- Use CDN URLs instead of the blob storage URLs for Devolutions logo (#631) ([dd249909a8](https://github.com/Devolutions/IronRDP/commit/dd249909a894004d4f728d30b3a4aa77a0f8193b)) 

## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-graphics-v0.1.0...ironrdp-graphics-v0.1.1)] - 2024-12-14

### Other

- Symlinks to license files in packages ([#604](https://github.com/Devolutions/IronRDP/pull/604)) ([6c2de344c2](https://github.com/Devolutions/IronRDP/commit/6c2de344c2dd93ce9621834e0497ed7c3bfaf91a)) 
