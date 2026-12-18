# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.15.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.14.1...ironrdp-session-v0.15.0)] - 2026-12-18

### <!-- 0 -->Security

- Encrypt and decrypt session traffic with Standard RDP Security when the connection negotiated it ([#2105](https://github.com/Devolutions/IronRDP/issues/2105)) ([0b6e29b62a](https://github.com/Devolutions/IronRDP/commit/0b6e29b62ab7f2fdd06ca5bfcc0eb067a1a4b307))

### <!-- 1 -->Features

- Render SaveBitmap, PolygonSC, PolygonCB, EllipseSC and EllipseCB orders, and cache Cache Bitmap Revision 3 bitmaps ([#2757](https://github.com/Devolutions/IronRDP/issues/2757)) ([7304e2216d](https://github.com/Devolutions/IronRDP/commit/7304e2216dd216b5b50ed01237a214aabb7f6dcb))

- Add `take_server_error_info`, which returns the Set Error Info code the server sent ([#2744](https://github.com/Devolutions/IronRDP/issues/2744)) ([7244c251a0](https://github.com/Devolutions/IronRDP/commit/7244c251a03396bdc94a29c8714974ed2b5ec2a9))

- Add `expect_reliable_udp_dvc_tunnel` and `settle_reliable_udp_dvc_tunnel` for the AVD Nano transport ([#2786](https://github.com/Devolutions/IronRDP/issues/2786)) ([87e3b738c4](https://github.com/Devolutions/IronRDP/commit/87e3b738c48ab6e37fbe1a773ca045cd50b66470))

### <!-- 4 -->Bug Fixes

- A graphics reset completes a resize on graphics pipeline connections, instead of timing out and reconnecting ([#2743](https://github.com/Devolutions/IronRDP/issues/2743)) ([f7d8a4dccf](https://github.com/Devolutions/IronRDP/commit/f7d8a4dccf82c115c342644a818405b560a7e5ae))

- Read the server redirection strings of `ironrdp-pdu` 0.12, which keeps them as UTF-16 ([#2821](https://github.com/Devolutions/IronRDP/issues/2821)) ([50d8b04758](https://github.com/Devolutions/IronRDP/commit/50d8b047583ae66841e104e42e1395b1ab0c40d6))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-displaycontrol` public dependency to 0.12

- [**breaking**] Update `ironrdp-dvc` public dependency to 0.11

- [**breaking**] Update `ironrdp-egfx` public dependency to 0.6

- [**breaking**] Update `ironrdp-rdpei` public dependency to 0.4

- [**breaking**] Update `ironrdp-svc` public dependency to 0.11

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.12

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.12



## [[0.14.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.14.0...ironrdp-session-v0.14.1)] - 2026-12-11

### <!-- 7 -->Build

- Update `ironrdp-graphics` public dependency to 0.11.2



## [[0.14.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-session-v0.13.0...ironrdp-session-v0.14.0)] - 2026-12-11

### <!-- 0 -->Security

- Set and Stream Surface Bits commands with an empty or inverted destination no longer crash the client: uncompressed and QOI bitmaps are placed at the destination's top-left corner with the bitmap's own size, and one with no pixels or past the 16-bit coordinate range is skipped ([#2490](https://github.com/Devolutions/IronRDP/issues/2490)) ([325dcd6e80](https://github.com/Devolutions/IronRDP/commit/325dcd6e80ac8d28df3fe2700ab4e2cb85d247b0))

### <!-- 1 -->Features

- [**breaking**] Add `ActiveStageOutput::KeyboardIndicators`, `KeyboardImeStatus`, `PlaySound` and `ServerStatus`, with matching `x224::ProcessorOutput` variants, for the server notification PDUs that previously ended the session or were dropped; client-to-server cache error and Persistent Key List PDUs sent by a server are now ignored ([#2673](https://github.com/Devolutions/IronRDP/issues/2673)) ([db11a07872](https://github.com/Devolutions/IronRDP/commit/db11a07872d4e5bd41cef241361ce87d00e02c32))

- Add `ActiveStage::set_drawing_orders` and `DrawingOrdersConfig` to render MS-RDPEGDI drawing orders from Fast-Path and slow-path Orders updates into the session image; rendering is off by default ([#2696](https://github.com/Devolutions/IronRDP/issues/2696)) ([44b9971749](https://github.com/Devolutions/IronRDP/commit/44b9971749a9f747986a450b054eadcf0c046548))

- Decode NSCodec bitmaps carried by Set and Stream Surface Bits commands into the session image ([#2674](https://github.com/Devolutions/IronRDP/issues/2674)) ([40d2e32cfd](https://github.com/Devolutions/IronRDP/commit/40d2e32cfd1970cf6c8a96c2b87003093baaa117))

- Add `ActiveStage::poll_graphics_pipeline` to paint the H.264 pictures an asynchronous EGFX decoder returns later, and send the acknowledgements of the frames they complete ([#2551](https://github.com/Devolutions/IronRDP/issues/2551)) ([5d3130bdbc](https://github.com/Devolutions/IronRDP/commit/5d3130bdbc93cbaa2ee7fb1c8576bd3154dc25ac))

- Add `ActiveStage::encode_suppress_output` to stop the server's display updates and resume them for the whole desktop ([#2366](https://github.com/Devolutions/IronRDP/issues/2366)) ([950b0b1093](https://github.com/Devolutions/IronRDP/commit/950b0b10933f2bdef7c3679a6af3f4660ad95149))

- Add `encode_fastpath_input` to encode Fast-Path input without an `ActiveStage`, so input can be sent while another thread processes server PDUs ([#2288](https://github.com/Devolutions/IronRDP/issues/2288)) ([cd6c224335](https://github.com/Devolutions/IronRDP/commit/cd6c224335dd83401308d66d4de4fcac28a080c7))

- Add `ActiveStage::process_pointer_update` to apply pointer updates received outside the Fast-Path and slow-path output, such as from the MS-RDPEMSC mouse cursor channel ([#2321](https://github.com/Devolutions/IronRDP/issues/2321)) ([bbd1b879ce](https://github.com/Devolutions/IronRDP/commit/bbd1b879cead8fbb8333f94fdebe337d0c0105e5))

- Add `ActiveStage::process_input_pointer` to redraw the software pointer for input sent on another channel, such as the MS-RDPECI core input channel ([#2319](https://github.com/Devolutions/IronRDP/issues/2319)) ([fbf2599863](https://github.com/Devolutions/IronRDP/commit/fbf25998630e1692dbea5479e33820cf0bd70acb))

- Add the `qoiz-zrip` feature to decompress QOIZ with the pure Rust `zrip` zstd implementation, for example on WASM; `qoiz` now enables `qoiz-zstd`, which keeps the `zstd-safe` backend ([#2477](https://github.com/Devolutions/IronRDP/issues/2477)) ([1e52787582](https://github.com/Devolutions/IronRDP/commit/1e52787582c0c812e66e49997ee2962d39f456db))

### <!-- 2 -->Improvements

- `ActiveStage::display_control_ready` takes `&self` instead of `&mut self` ([#2285](https://github.com/Devolutions/IronRDP/issues/2285)) ([851747a1c7](https://github.com/Devolutions/IronRDP/commit/851747a1c72b77cff9002ca3dbfdfda5ae200833))

### <!-- 4 -->Bug Fixes

- Compute RemoteFX tile and clip rectangles without overflowing `u16`, so a large tile index or a zero-sized rectangle no longer panics in debug builds or misplaces tiles ([#2096](https://github.com/Devolutions/IronRDP/issues/2096)) ([56d691e3ff](https://github.com/Devolutions/IronRDP/commit/56d691e3ff4f38b2ddd3c72b504a339f116f01d4))

- Accept the slow-path pointer shape updates of VirtualBox's VRDP server, whose Share Control Header under-declares `totalLength`, instead of ending the session ([#1536](https://github.com/Devolutions/IronRDP/issues/1536)) ([6cdd9cc206](https://github.com/Devolutions/IronRDP/commit/6cdd9cc206e8753b8462e0d045639215cc1bfb91))

- Decompress compressed static channel chunks before reassembly, so clipboard, drive and DVC traffic decodes on channels that negotiate `CHANNEL_OPTION_COMPRESS_RDP` ([#2602](https://github.com/Devolutions/IronRDP/issues/2602)) ([b327c18c7b](https://github.com/Devolutions/IronRDP/commit/b327c18c7bac00db8ab95397a067ff2608311e90))

### <!-- 5 -->Performance

- Copy RGBA32 updates into the image a row at a time instead of a pixel at a time ([#2297](https://github.com/Devolutions/IronRDP/issues/2297)) ([c3a782ff7b](https://github.com/Devolutions/IronRDP/commit/c3a782ff7b6fbd91adee0264ee5ed1a0f8cee554))

### <!-- 6 -->Documentation

- Describe the crate as client-side in its description and README ([#2550](https://github.com/Devolutions/IronRDP/issues/2550)) ([f633ea7a4f](https://github.com/Devolutions/IronRDP/commit/f633ea7a4f2598afc4683bfe75df2fb614ae8696))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-displaycontrol` public dependency to 0.11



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
