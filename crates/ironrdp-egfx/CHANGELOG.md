# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [[0.6.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-egfx-v0.5.1...ironrdp-egfx-v0.6.0)] - 2026-12-18

### <!-- 1 -->Features

- [**breaking**] Add the version 12 extended capability sets that Windows App appends after the counted ones: `CapabilitiesAdvertisePdu` gains a second field for them, and the client sends them with `with_extended_capabilities` ([#2730](https://github.com/Devolutions/IronRDP/issues/2730)) ([7f1b3fb298](https://github.com/Devolutions/IronRDP/commit/7f1b3fb29814f1473b33015467afd9a297911e8a))

- Add `with_progressive_tile_executor`, which decodes Progressive tiles on threads the caller provides ([#2648](https://github.com/Devolutions/IronRDP/issues/2648)) ([ebde3bf3e7](https://github.com/Devolutions/IronRDP/commit/ebde3bf3e7cbc1668a82fd08c40a2ec3b74f620f))

- Add server helpers for scaled RemoteApp window mapping and for frames that update color and alpha together ([#2866](https://github.com/Devolutions/IronRDP/issues/2866)) ([ba4a351bea](https://github.com/Devolutions/IronRDP/commit/ba4a351bea74343f4ef0fba0334d4b68d2d9d68a))

### <!-- 4 -->Bug Fixes

- `try_send_avc420_frame`, `try_send_avc444_frame` and `try_send_avc444v2_frame` reject regions out of bounds and invalid quantization or quality values instead of sending them or panicking ([#2877](https://github.com/Devolutions/IronRDP/issues/2877)) ([899f1a2f28](https://github.com/Devolutions/IronRDP/commit/899f1a2f28821060eb2f9db065b60e2750b839c3))

- A Capabilities Confirm for the version the client picked keeps the client's constraints, such as `SMALL_CACHE`, `AVC_THINCLIENT` and `SCALEDMAP_DISABLE` ([#2677](https://github.com/Devolutions/IronRDP/issues/2677)) ([982aa03987](https://github.com/Devolutions/IronRDP/commit/982aa039875e3fa83256f438c603805454aa4f99))

- Keep window surfaces and their alpha across resets and reconnects ([#2639](https://github.com/Devolutions/IronRDP/issues/2639)) ([ba5e1dd554](https://github.com/Devolutions/IronRDP/commit/ba5e1dd55423d023f6a72382333ea9f097174d50))

- Encode AVC420 with full-range BT.709 ([#1976](https://github.com/Devolutions/IronRDP/issues/1976)) ([defaad6df3](https://github.com/Devolutions/IronRDP/commit/defaad6df378b25bd54665c022292b8ddd1dfa32))

- Log unhandled client GFX PDUs at debug instead of warn ([#2721](https://github.com/Devolutions/IronRDP/issues/2721)) ([92fc4d4688](https://github.com/Devolutions/IronRDP/commit/92fc4d4688ca02b275d7b15fb3f478957f19d019))

### <!-- 5 -->Performance

- Decode Planar directly to RGBA ([#2761](https://github.com/Devolutions/IronRDP/issues/2761)) ([2128e276cf](https://github.com/Devolutions/IronRDP/commit/2128e276cfb52344587f1229fe5233ef6bf8dd1d))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.12

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12



## [[0.5.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-egfx-v0.5.0...ironrdp-egfx-v0.5.1)] - 2026-12-11

### <!-- 0 -->Security

- Limit an inbound `GraphicsPipelineServer` dynamic channel message to 256 KiB while reassembling it ([#2441](https://github.com/Devolutions/IronRDP/issues/2441)) ([e05f890d0a](https://github.com/Devolutions/IronRDP/commit/e05f890d0a6db5121eda2767cb4ca812242461e8))

### <!-- 1 -->Features

- Decode H.264 asynchronously: `H264Decoder::submit` may return `DecodeStatus::Pending` and hand the picture back through `H264Decoder::poll_decoded`, and `GraphicsPipelineClient::poll_decoded` paints it with the commands held behind it and returns the frame acknowledgements, within the bounds of `DecodeTimeouts` ([#2551](https://github.com/Devolutions/IronRDP/issues/2551)) ([5d3130bdbc](https://github.com/Devolutions/IronRDP/commit/5d3130bdbc93cbaa2ee7fb1c8576bd3154dc25ac))

- Add the `annex_b` module, which splits H.264 Annex B access units, keeps parameter sets by id and reads the size, profile, level and full-range flag from an SPS ([#2551](https://github.com/Devolutions/IronRDP/issues/2551)) ([5d3130bdbc](https://github.com/Devolutions/IronRDP/commit/5d3130bdbc93cbaa2ee7fb1c8576bd3154dc25ac))

- Decode AVC444 with an asynchronous decoder whose `H264Decoder::submit_returns_yuv420` returns `true`, holding both views of an update and the commands behind it until they combine ([#2644](https://github.com/Devolutions/IronRDP/issues/2644)) ([2104b05ab6](https://github.com/Devolutions/IronRDP/commit/2104b05ab6ff96982fa2d8ca8e3acfc987de0f36))

- Add `GraphicsPipelineServer::map_surface_to_window` and `GraphicsPipelineServer::try_send_alpha_region` to present surfaces as RemoteApp windows, and `WindowUpdate::new` ([#2578](https://github.com/Devolutions/IronRDP/issues/2578)) ([5edba75d6a](https://github.com/Devolutions/IronRDP/commit/5edba75d6a7c753f67821f4c32d7e6b5243962b2))

- Add `GraphicsPipelineHandler::accept_capabilities`, which declines the graphics pipeline by sending no CapabilitiesConfirm when it returns `false`; the default accepts ([#2590](https://github.com/Devolutions/IronRDP/issues/2590)) ([173761a4a1](https://github.com/Devolutions/IronRDP/commit/173761a4a137f52199b4e4c58f3e31aa20b8ed6e))

- Add `GraphicsPipelineServer::try_send_surface_to_cache`, `GraphicsPipelineServer::try_send_cache_to_surface` and `GraphicsPipelineServer::try_send_evict_cache_entry`, which refuse a slot the client holds no bitmap in with the new `FrameSubmissionError::UnknownCacheSlot` ([#2668](https://github.com/Devolutions/IronRDP/issues/2668)) ([2453d0db2d](https://github.com/Devolutions/IronRDP/commit/2453d0db2d5a00dfcae8435951fd6a48dae85359))

- Add `GraphicsPipelineServer::delete_encoding_context` ([#2628](https://github.com/Devolutions/IronRDP/issues/2628)) ([d98fda4bf6](https://github.com/Devolutions/IronRDP/commit/d98fda4bf6e767e31ed06394094c46be1fde3ac3))

- Add `GraphicsPipelineServer::expire_frames`, which takes the frames sent before an instant out of the unacknowledged window and returns them ([#2676](https://github.com/Devolutions/IronRDP/issues/2676)) ([11db6ed66f](https://github.com/Devolutions/IronRDP/commit/11db6ed66f3bd90677867972c0d8de4aabb86ea0))

- Add `GraphicsPipelineServer::try_send_planar_region`, which places a Planar bitmap anywhere on a surface ([#2664](https://github.com/Devolutions/IronRDP/issues/2664)) ([ba9d36fb60](https://github.com/Devolutions/IronRDP/commit/ba9d36fb609ae5ac087c670299756b0c97bd98ac))

- Add `GraphicsPipelineServer::try_send_surface_to_surface` ([#2666](https://github.com/Devolutions/IronRDP/issues/2666)) ([04bc2feee3](https://github.com/Devolutions/IronRDP/commit/04bc2feee339750e88d4592b110fcf4a4ac49c12))

- Add `GraphicsPipelineServer::try_send_solid_fill` ([#2665](https://github.com/Devolutions/IronRDP/issues/2665)) ([aa5d1ab5f5](https://github.com/Devolutions/IronRDP/commit/aa5d1ab5f5a70eb2418cb5d9a726cbd96dd65653))

- Add `GraphicsPipelineServer::try_send_remotefx_region`, which sends RemoteFX Codec data ([#2655](https://github.com/Devolutions/IronRDP/issues/2655)) ([8491ec9c4d](https://github.com/Devolutions/IronRDP/commit/8491ec9c4dec9eb0d314cfd13d881ad029114952))

### <!-- 4 -->Bug Fixes

- Drop an AVC444 update whose views differ in size, or a chroma-only update to a surface with no picture yet, instead of painting the wrong chroma ([#2286](https://github.com/Devolutions/IronRDP/issues/2286)) ([f01f9b5aab](https://github.com/Devolutions/IronRDP/commit/f01f9b5aabb4c102a7e45f7f86e5adaa200aff28))

- Forget the surfaces, caches and frame count when the client channel closes, so a reopened channel waits for the server's new CapabilitiesConfirm ([#2296](https://github.com/Devolutions/IronRDP/issues/2296)) ([06cdca22f3](https://github.com/Devolutions/IronRDP/commit/06cdca22f36d0438c94d6b5b9fb5a3a327f554c4))

- Decode the H.264 updates of each surface with its own decoder, which `GraphicsPipelineClient::with_h264_decoder_factory` supplies, up to 32; without a factory one decoder stays shared ([#2365](https://github.com/Devolutions/IronRDP/issues/2365)) ([e427425707](https://github.com/Devolutions/IronRDP/commit/e427425707d84c6ce83ae362a84ab65da3881eeb))

- Keep a client's suspension of frame acknowledgements across `GraphicsPipelineServer::resize` and `GraphicsPipelineServer::resize_with_monitors`, which otherwise held every later frame under backpressure ([#2378](https://github.com/Devolutions/IronRDP/issues/2378)) ([2139aacfd7](https://github.com/Devolutions/IronRDP/commit/2139aacfd71fb9875b959d904d0d8b4211a63e8b))

- Skip RFX Progressive updates to surfaces the compositor refused, and discard their tile state ([#2133](https://github.com/Devolutions/IronRDP/issues/2133)) ([85e88c2424](https://github.com/Devolutions/IronRDP/commit/85e88c2424d8c36407f81540cc1f3cf8d3436a7d))

- Report `CodecCapabilities::small_cache` for a confirmed version 10.3 capability set ([#2669](https://github.com/Devolutions/IronRDP/issues/2669)) ([ef83bb644f](https://github.com/Devolutions/IronRDP/commit/ef83bb644ffa62c3353699f6285ac8d2c8280579))

- Send no RFX Progressive data to a client whose confirmed capability set has `THINCLIENT`: `send_remotefx_progressive_frame` and `send_mixed_frame` return `None`, and the new `CodecCapabilities::remotefx_progressive` and `GraphicsPipelineServer::supports_remotefx_progressive` tell beforehand ([#2659](https://github.com/Devolutions/IronRDP/issues/2659)) ([bb701fc465](https://github.com/Devolutions/IronRDP/commit/bb701fc465c3380e8b12bb866667f622685aa7a4))

- Confirm a client version the server does not prefer without `AVC420_ENABLED` or undefined flags, keeping only the client's constraints ([#2661](https://github.com/Devolutions/IronRDP/issues/2661)) ([d657bb9c46](https://github.com/Devolutions/IronRDP/commit/d657bb9c4625713cb0a13f6b5e2eafbdf6facdc5))

- Describe one primary monitor covering the output in the Reset Graphics PDU that `GraphicsPipelineServer::resize` and the first surface creation send, so mstsc resizes its desktop instead of scaling or cropping the new output ([#2695](https://github.com/Devolutions/IronRDP/issues/2695)) ([8858824361](https://github.com/Devolutions/IronRDP/commit/8858824361c57f75bb7a59bf5854a7cf1e0a6f0c))

### <!-- 5 -->Performance

- Convert AVC444 pictures to RGBA a row at a time ([#2532](https://github.com/Devolutions/IronRDP/issues/2532)) ([33902d7648](https://github.com/Devolutions/IronRDP/commit/33902d7648f604f43e46cd4d8c6d18e9c0828164))

- Decode H.264 pictures into reused YUV planes, through the new `H264Decoder::decode_yuv420_into` and `Yuv420Frame::refill` ([#2595](https://github.com/Devolutions/IronRDP/issues/2595)) ([cd80af3f37](https://github.com/Devolutions/IronRDP/commit/cd80af3f3709bf630ed061ca3e1166a72d60e916))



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
