use core::time::Duration;
use std::sync::{Arc, Mutex};

use ironrdp_core::{Decode as _, DecodeErrorKind, Encode, ReadCursor, WriteCursor, encode_vec};
use ironrdp_dvc::{DvcMessage, DvcProcessor as _};
use ironrdp_egfx::client::{
    BitmapUpdate, FrameQoe, GraphicsPipelineClient, GraphicsPipelineHandler, Surface, SurfaceCommand,
    SurfaceCommandCodec, SurfaceCommandOutcome, SurfaceCommandStats,
};
use ironrdp_egfx::decode::{DecodedFrame, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc420Region, Avc444BitmapStream, CacheToSurfacePdu, CapabilitiesAdvertisePdu,
    CapabilitiesConfirmPdu, CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV103Flags,
    CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet, CapabilityVersion, Codec1Type, Color,
    CreateSurfacePdu, DeleteSurfacePdu, Encoding, EndFramePdu, GfxPdu, MapSurfaceToOutputPdu,
    MapSurfaceToScaledWindowPdu, MapSurfaceToWindowPdu, PixelFormat, Point, RawCapabilitySet, ResetGraphicsPdu,
    SolidFillPdu, StartFramePdu, SurfaceToCachePdu, Timestamp, WireToSurface1Pdu, encode_avc420_bitmap_stream,
};
use ironrdp_graphics::clearcodec::ClearCodecEncoder;
use ironrdp_graphics::zgfx::{CompressionMode, Compressor, compress_and_wrap_egfx, wrap_uncompressed};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use proptest::prelude::*;
use rstest::rstest;

use super::capabilities::{GLOBAL_CONTEXT, LOCAL_CONTEXT};

// ============================================================================
// Test Handler
// ============================================================================

struct TestHandler {
    caps_confirmed: bool,
    bitmaps_received: Vec<(u16, Codec1Type)>,
    frames_completed: Vec<u32>,
    reset_count: u32,
}

impl TestHandler {
    fn new() -> Self {
        Self {
            caps_confirmed: false,
            bitmaps_received: Vec::new(),
            frames_completed: Vec::new(),
            reset_count: 0,
        }
    }
}

impl GraphicsPipelineHandler for TestHandler {
    fn on_capabilities_confirmed(&mut self, _caps: &CapabilitySet) {
        self.caps_confirmed = true;
    }

    fn on_reset_graphics(&mut self, _width: u32, _height: u32) {
        self.reset_count += 1;
    }

    fn on_surface_created(&mut self, _surface: &Surface) {}
    fn on_surface_deleted(&mut self, _surface_id: u16) {}
    fn on_surface_mapped(&mut self, _surface_id: u16, _x: u32, _y: u32) {}

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        self.bitmaps_received.push((update.surface_id, update.codec_id));
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        self.frames_completed.push(frame_id);
    }

    fn on_close(&mut self) {}
    fn on_unhandled_pdu(&mut self, _pdu: &GfxPdu) {}
}

// ============================================================================
// Mock H.264 Decoder
// ============================================================================

struct MockH264Decoder;

impl H264Decoder for MockH264Decoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        // Return a 16x16 solid red frame (macroblock-aligned minimum)
        let mut data = vec![0u8; 16 * 16 * 4];
        for pixel in data.chunks_exact_mut(4) {
            pixel[0] = 255; // R
            pixel[3] = 255; // A
        }
        Ok(DecodedFrame::new(data, 16, 16))
    }
}

// ============================================================================
// Helpers
// ============================================================================

fn encode_pdu<T: Encode>(pdu: &T) -> Vec<u8> {
    let mut buf = vec![0u8; pdu.size()];
    let mut cursor = WriteCursor::new(&mut buf);
    pdu.encode(&mut cursor).expect("encode failed");
    buf
}

/// Encode a GfxPdu and wrap in a ZGFX uncompressed segment descriptor.
/// The client's process() expects ZGFX-segmented input (it runs decompression first).
fn encode_for_process(pdu: &GfxPdu) -> Vec<u8> {
    let raw = encode_pdu(pdu);
    wrap_uncompressed(&raw)
}

fn decode_caps_from_message(msg: &DvcMessage) -> CapabilitiesAdvertisePdu {
    match decode_message(msg) {
        GfxPdu::CapabilitiesAdvertise(caps) => caps,
        other => panic!("expected CapabilitiesAdvertise, got {other:?}"),
    }
}

fn v107_confirm() -> GfxPdu {
    GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&v10_7()))
}

fn create_surface(surface_id: u16, width: u16, height: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width,
        height,
        pixel_format: PixelFormat::XRgb,
    })
}

/// Create a client, send CapabilitiesConfirm V8 through process(), and create a surface.
fn setup_active_client_with_surface(
    decoder: Option<Box<dyn H264Decoder>>,
    surface_id: u16,
    width: u16,
    height: u16,
) -> GraphicsPipelineClient {
    let handler = TestHandler::new();
    let mut client = GraphicsPipelineClient::new(Box::new(handler), decoder);

    // Activate via CapabilitiesConfirm
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    }));
    client
        .process(0, &encode_for_process(&confirm))
        .expect("confirm should succeed");

    // Create surface
    let create = GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width,
        height,
        pixel_format: PixelFormat::XRgb,
    });
    client
        .process(0, &encode_for_process(&create))
        .expect("create surface should succeed");

    client
}

// ============================================================================
// Tests: Capability Advertisement
// ============================================================================

#[test]
fn client_sends_capabilities_on_start() {
    let handler = TestHandler::new();
    let mut client = GraphicsPipelineClient::new(Box::new(handler), None);
    let messages = client.start(0).expect("start should succeed");
    assert_eq!(messages.len(), 1);
}

#[test]
fn client_filters_avc_caps_without_decoder() {
    let handler = TestHandler::new();
    let mut client = GraphicsPipelineClient::new(Box::new(handler), None);
    let messages = client.start(0).expect("start should succeed");
    assert_eq!(messages.len(), 1);

    let caps_pdu = decode_caps_from_message(&messages[0]);
    assert_eq!(
        caps_pdu.0.len(),
        1,
        "expected exactly one capability set when no decoder is present"
    );
    assert!(
        caps_pdu.0[0].version == CapabilityVersion::V8,
        "expected only V8 capability set without decoder, got {:?}",
        caps_pdu.0[0]
    );
}

// oracle: spec MS-RDPEGFX §2.2.3.3
#[test]
fn client_keeps_avc_caps_with_decoder() {
    let handler = TestHandler::new();
    let mut client = GraphicsPipelineClient::new(Box::new(handler), Some(Box::new(MockH264Decoder)));
    let messages = client.start(0).expect("start should succeed");
    assert_eq!(messages.len(), 1);

    let caps_pdu = decode_caps_from_message(&messages[0]);
    assert_eq!(
        caps_pdu.0.len(),
        2,
        "expected both capability sets with decoder present"
    );
    // V10.x is absent: those versions imply AVC444, which needs a decoder returning
    // YUV planes, and the server would then send only frames the client discards.
    assert_eq!(caps_pdu.0[0].version, CapabilityVersion::V8_1);
    assert_eq!(caps_pdu.0[1].version, CapabilityVersion::V8);
}

// oracle: spec MS-RDPEGFX §3.3.5.19 and §2.2.2.19.
#[test]
fn protocol_reset_ignores_old_graphics_until_confirmation() {
    let mut compressor = Compressor::new();
    let mut encode =
        |pdu: &GfxPdu| compress_and_wrap_egfx(&encode_pdu(pdu), &mut compressor, CompressionMode::Always).unwrap();
    let caps = CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::AVC_THIN_CLIENT,
    };
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&caps));
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(MockH264Decoder)));
    client.process(0, &encode(&confirm)).unwrap();
    let create = create_surface(7, 16, 16);
    client.process(0, &encode(&create)).unwrap();
    let end = GfxPdu::EndFrame(EndFramePdu { frame_id: 42 });
    client.process(0, &encode(&end)).unwrap();

    assert!(client.request_protocol_reset().is_some());
    assert!(!client.is_active());
    assert!(client.get_surface(7).is_none());
    client.process(0, &encode(&create)).unwrap();
    assert!(client.get_surface(7).is_none());
    assert!(client.process(0, &encode(&end)).unwrap().is_empty());

    client.process(0, &encode(&confirm)).unwrap();
    assert!(client.is_active());
    client.process(0, &encode(&create)).unwrap();
    assert!(client.get_surface(7).is_some());
    let responses = client.process(0, &encode(&end)).unwrap();
    assert_eq!(responses.len(), 1);
    let response = encode_vec(responses[0].as_ref()).unwrap();
    let GfxPdu::FrameAcknowledge(ack) = ironrdp_core::decode(&response).unwrap() else {
        panic!("fresh frames must be acknowledged after confirmation");
    };
    assert_eq!(ack.frame_id, 42);
}

// oracle: spec MS-RDPEGFX §3.3.5.19 permits reset only after capability confirmation.
#[test]
fn protocol_reset_requires_initial_confirmation() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    assert!(client.request_protocol_reset().is_none());
}

// oracle: mutant allowing reset requests after channel closure.
#[test]
fn protocol_reset_is_unavailable_after_close() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    client.process(0, &encode_for_process(&v107_confirm())).unwrap();
    client.close(0);
    assert!(client.request_protocol_reset().is_none());
}

// oracle: reference Windows ACK capture and rejection predicate in
// https://github.com/Devolutions/IronRDP/pull/2207#issuecomment-6352202047.
#[test]
fn protocol_reset_restarts_ack_count() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = v107_confirm();
    let end = GfxPdu::EndFrame(EndFramePdu { frame_id: 42 });
    for pdu in [&confirm, &end, &end] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    assert_eq!(client.total_frames_decoded(), 2);
    assert!(client.request_protocol_reset().is_some());
    assert_eq!(client.total_frames_decoded(), 0);
    client.process(0, &encode_for_process(&confirm)).unwrap();
    let responses = client.process(0, &encode_for_process(&end)).unwrap();
    assert_eq!(responses.len(), 1);
    let response = encode_vec(responses[0].as_ref()).unwrap();
    let GfxPdu::FrameAcknowledge(ack) = ironrdp_core::decode(&response).unwrap() else {
        panic!("fresh frames must be acknowledged after confirmation");
    };
    assert_eq!(ack.total_frames_decoded, 1);
}

// oracle: spec MS-RDPEGFX §3.3.5.19 requires ignoring every server message until confirmation.
#[test]
fn protocol_reset_ignores_resize_until_confirmation() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = v107_confirm();
    let initial = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 16,
        height: 16,
        monitors: vec![],
    });
    for pdu in [&confirm, &initial] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    assert_eq!(client.take_output_reset(), Some((16, 16)));
    assert!(client.request_protocol_reset().is_some());

    let resize = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 32,
        height: 16,
        monitors: vec![],
    });
    client.process(0, &encode_for_process(&resize)).unwrap();
    assert!(!client.is_active());
    assert!(client.take_output_reset().is_none());

    for pdu in [&confirm, &resize] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    assert!(client.is_active());
    assert_eq!(client.take_output_reset(), Some((32, 16)));
}

// oracle: spec MS-RDPEGFX §3.3.5.19 permits resets only with V10.3-V10.7.
#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::empty() })]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_1(CapabilitySet::V10_1)]
#[case::v10_2(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::empty() })]
fn protocol_reset_rejects_unsupported_capabilities(#[case] caps: CapabilitySet) {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&caps));
    client.process(0, &encode_for_process(&confirm)).unwrap();
    assert!(client.request_protocol_reset().is_none());
    assert!(client.is_active());
    assert_eq!(client.negotiated_capabilities(), Some(&caps));
}

// oracle: spec MS-RDPEGFX §3.3.5.19 permits resets with V10.3-V10.7.
#[rstest]
#[case::v10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() })]
#[case::v10_4(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_5(CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6(CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::empty() })]
// oracle: mutant rejecting the alternate V10.6 version already confirmed by the peer.
#[case::v10_6_err(CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_7(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::AVC_THIN_CLIENT })]
fn protocol_reset_readvertises_supported_capabilities(#[case] caps: CapabilitySet) {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&caps));
    client.process(0, &encode_for_process(&confirm)).unwrap();
    let Some(GfxPdu::CapabilitiesAdvertise(advertise)) = client.request_protocol_reset() else {
        panic!("supported versions must re-advertise capabilities");
    };
    assert!(!client.is_active());
    assert_eq!(advertise.0.len(), 1);
    assert_eq!(advertise.0[0].parsed().unwrap(), Some(caps));
}

// oracle: mutant accepting an unadvertised or malformed reset confirmation.
#[rstest]
#[case::unknown_version(RawCapabilitySet::new(CapabilityVersion(0xffff_ffff), vec![0; 4]))]
#[case::malformed(RawCapabilitySet::new(CapabilityVersion::V10_7, vec![0; 3]))]
#[case::different_version(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() }).0)]
fn protocol_reset_rejects_unoffered_confirmation(#[case] invalid: RawCapabilitySet) {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = v107_confirm();
    client.process(0, &encode_for_process(&confirm)).unwrap();
    assert!(client.request_protocol_reset().is_some());
    let invalid = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(invalid));
    assert!(client.process(0, &encode_for_process(&invalid)).is_err());
}

// oracle: regression https://github.com/Devolutions/IronRDP/pull/2207#discussion_r4354707352.
#[test]
fn protocol_reset_failed_confirmation_is_terminal() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = v107_confirm();
    client.process(0, &encode_for_process(&confirm)).unwrap();
    assert!(client.request_protocol_reset().is_some());
    let malformed = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet::new(
        CapabilityVersion::V10_7,
        vec![0; 3],
    )));
    assert!(client.process(0, &encode_for_process(&malformed)).is_err());
    assert!(
        client
            .process(0, &encode_for_process(&create_surface(7, 16, 16)))
            .is_err()
    );
    assert!(client.process(0, &encode_for_process(&confirm)).is_err());
    assert!(!client.is_active());
    assert!(client.request_protocol_reset().is_none());
    assert!(client.get_surface(7).is_none());
}

// oracle: regression https://github.com/Devolutions/IronRDP/pull/2207#discussion_r4354707352.
#[test]
fn protocol_reset_truncated_confirmation_is_terminal() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = encode_for_process(&v107_confirm());
    client.process(0, &confirm).unwrap();
    assert!(client.request_protocol_reset().is_some());

    let truncated = &confirm[..confirm.len() - 1];
    assert!(client.process(0, truncated).is_err());
    assert!(client.process(0, &confirm).is_err());
    assert!(!client.is_active());
}

// oracle: spec MS-RDPEGFX §2.2.2.14 fixes the PDU at 340 bytes, so the trailing pad is part of it.
#[test]
fn reset_graphics_truncated_in_padding_is_rejected() {
    let pdu = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 16,
        height: 16,
        monitors: vec![],
    });
    let encoded = encode_pdu(&pdu);

    let e = GfxPdu::decode(&mut ReadCursor::new(&encoded[..encoded.len() - 1])).unwrap_err();

    assert!(matches!(e.kind(), DecodeErrorKind::NotEnoughBytes { .. }), "{e:?}");
}

// oracle: spec MS-RDPEGFX §1.7 makes the server's confirmed flags authoritative.
#[test]
fn protocol_reset_accepts_changed_flags() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(MockH264Decoder)));
    let confirm = v107_confirm();
    client.process(0, &encode_for_process(&confirm)).unwrap();
    assert!(client.codec_capabilities().avc420);
    assert!(client.request_protocol_reset().is_some());

    let changed = CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::AVC_DISABLED,
    };
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&changed));
    client.process(0, &encode_for_process(&confirm)).unwrap();
    assert!(client.is_active());
    assert_eq!(client.negotiated_capabilities(), Some(&changed));
    assert!(!client.codec_capabilities().avc420);
}

// oracle: spec MS-RDPEGFX §3.3.5.19 discards cached pixels.
// oracle: mutant clearing the pending output extent during protocol reset.
#[test]
fn protocol_reset_retains_output_extent_but_discards_pixels() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = v107_confirm();
    let reset = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 16,
        height: 16,
        monitors: vec![],
    });
    let create = create_surface(7, 16, 16);
    let map = GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
        surface_id: 7,
        output_origin_x: 0,
        output_origin_y: 0,
    });
    let rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 16,
        bottom: 16,
    };
    let fill = GfxPdu::SolidFill(SolidFillPdu {
        surface_id: 7,
        fill_pixel: Color {
            r: 255,
            g: 0,
            b: 0,
            xa: 255,
        },
        rectangles: vec![rect.clone()],
    });
    let cache = GfxPdu::SurfaceToCache(SurfaceToCachePdu {
        surface_id: 7,
        cache_key: 1,
        cache_slot: 0,
        source_rectangle: rect,
    });
    let end = GfxPdu::EndFrame(EndFramePdu { frame_id: 1 });
    for pdu in [&confirm, &reset, &create, &map, &fill, &cache, &end] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    assert!(client.request_protocol_reset().is_some());
    assert_eq!(client.take_output_reset(), Some((16, 16)));
    assert!(client.drain_output().is_empty());

    let restore = GfxPdu::CacheToSurface(CacheToSurfacePdu {
        surface_id: 7,
        cache_slot: 0,
        destination_points: vec![Point { x: 0, y: 0 }],
    });
    for pdu in [&confirm, &create, &map, &restore, &end] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    let output = client.drain_output();
    assert!(!output.is_empty());
    for update in output {
        assert!(update.data.chunks_exact(4).all(|pixel| pixel[..3] != [255, 0, 0]));
    }
    assert!(client.take_output_reset().is_none());
}

// oracle: spec MS-RDPEGFX §3.3.5.19 requires the graphics decoder state to reset.
#[test]
fn protocol_reset_resets_h264_decoder() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Decoder(Arc<AtomicUsize>);
    impl H264Decoder for Decoder {
        fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
            MockH264Decoder.decode(data)
        }

        fn reset(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let resets = Arc::new(AtomicUsize::new(0));
    let mut client = GraphicsPipelineClient::new(
        Box::new(TestHandler::new()),
        Some(Box::new(Decoder(Arc::clone(&resets)))),
    );
    let confirm = v107_confirm();
    client.process(0, &encode_for_process(&confirm)).unwrap();
    assert!(client.request_protocol_reset().is_some());
    assert_eq!(resets.load(Ordering::Relaxed), 1);
    assert!(client.request_protocol_reset().is_none());
    assert_eq!(resets.load(Ordering::Relaxed), 1);
}

// oracle: spec MS-RDPEGFX §3.3.5.19 resets channel state, including the glyph storage in §3.3.1.9.
#[test]
fn protocol_reset_discards_clearcodec_glyphs() {
    use ironrdp_pdu::codecs::clearcodec::{FLAG_GLYPH_HIT, FLAG_GLYPH_INDEX};

    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = v107_confirm();
    let create = create_surface(1, 4, 4);
    let wire = |bitmap_data| {
        GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::ClearCodec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: ExclusiveRectangle {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            },
            bitmap_data,
        })
    };
    let pixels: Vec<u8> = (0..16).flat_map(|_| [0u8, 0, 255, 255]).collect();
    let seed = wire(ClearCodecEncoder::new().encode(&pixels, 4, 4));
    // GLYPH_HIT references glyph zero, populated by the first encoded bitmap.
    let hit = wire(vec![FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT, 0, 0, 0]);
    for pdu in [&confirm, &create, &seed, &hit] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    assert_eq!(client.dropped_updates(), 0);
    assert!(client.request_protocol_reset().is_some());
    for pdu in [&confirm, &create, &hit] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    assert_eq!(
        client.dropped_updates(),
        1,
        "a glyph from before reset must no longer resolve"
    );
    for pdu in [&seed, &hit] {
        client.process(0, &encode_for_process(pdu)).unwrap();
    }
    assert_eq!(
        client.dropped_updates(),
        1,
        "a fresh seed must make the glyph usable again"
    );
}

// oracle: mutant version 10 sets missing or reordered with a YUV decoder
#[test]
fn client_advertises_avc444_with_a_yuv_decoder() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)));
    let messages = client.start(0).expect("start should succeed");
    let caps_pdu = decode_caps_from_message(&messages[0]);
    let versions: Vec<_> = caps_pdu.0.iter().map(|cap| cap.version).collect();
    assert_eq!(
        versions,
        [
            CapabilityVersion::V10_7,
            CapabilityVersion::V10_6,
            CapabilityVersion::V10_5,
            CapabilityVersion::V10_4,
            CapabilityVersion::V10_3,
            CapabilityVersion::V10_2,
            CapabilityVersion::V10_1,
            CapabilityVersion::V10,
            CapabilityVersion::V8_1,
            CapabilityVersion::V8,
        ]
    );
}

struct YuvH264Decoder;

impl H264Decoder for YuvH264Decoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(DecodedFrame::new(vec![0; 16 * 16 * 4], 16, 16))
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

fn v12_sets() -> Vec<CapabilitySet> {
    vec![
        CapabilitySet::V12_1 {
            global_context: GLOBAL_CONTEXT,
            local_context: LOCAL_CONTEXT,
        },
        CapabilitySet::V12_2 {
            global_context: GLOBAL_CONTEXT,
            local_context: LOCAL_CONTEXT,
        },
    ]
}

// oracle: reference rdclientax.dll 2.0.1747.0 StartIO at 0x18071E390 (12.x sets appended after the counted ones)
#[test]
fn client_advertises_extended_sets_after_the_counted_ones() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)))
        .with_extended_capabilities(v12_sets());

    let messages = client.start(0).expect("start should succeed");

    let caps_pdu = decode_caps_from_message(&messages[0]);
    assert_eq!(caps_pdu.0[0].version, CapabilityVersion::V10_7);
    let extended: Vec<_> = caps_pdu.1.iter().map(|cap| cap.version).collect();
    assert_eq!(extended, [CapabilityVersion::V12_1, CapabilityVersion::V12_2]);
}

// oracle: mutant extended sets advertised without being asked for
#[test]
fn client_advertises_no_extended_set_by_default() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)));

    let messages = client.start(0).expect("start should succeed");

    assert!(decode_caps_from_message(&messages[0]).1.is_empty());
}

// oracle: mutant version 12 sets advertised without a YUV decoder for the AVC their confirmation turns on
#[test]
fn client_drops_extended_sets_without_a_yuv_decoder() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(MockH264Decoder)))
        .with_extended_capabilities(v12_sets());

    let messages = client.start(0).expect("start should succeed");

    assert!(decode_caps_from_message(&messages[0]).1.is_empty());
}

// oracle: reference rdclientax.dll 2.0.1747.0 DecodeCapsConfirm at 0x180720230 (a 12.x confirmation turns AVC on)
#[test]
fn v12_confirmation_turns_avc_on() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)))
        .with_extended_capabilities(v12_sets());
    client.start(0).expect("start should succeed");
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&v12_sets()[0]));

    client
        .process(0, &encode_for_process(&confirm))
        .expect("confirm should succeed");

    assert!(client.codec_capabilities().avc420);
    // oracle: mutant AVC444 left off after a version 12 confirmation with a YUV decoder
    assert!(client.codec_capabilities().avc444);
}

// oracle: spec MS-RDPEGFX §3.3.5.19 (a confirmed capability set the client does not know is ignored)
#[test]
fn client_ignores_a_confirmed_extended_version_it_did_not_advertise() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)));
    client.start(0).expect("start should succeed");
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&v12_sets()[0]));

    client
        .process(0, &encode_for_process(&confirm))
        .expect("an unadvertised version is ignored");

    assert!(client.is_active());
    assert_eq!(client.negotiated_capabilities(), None);
}

// oracle: mutant the advertised versions surviving a protocol reset, whose advertise carries no extended set
#[test]
fn a_protocol_reset_forgets_the_advertised_extended_versions() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)))
        .with_extended_capabilities(v12_sets());
    client.start(0).expect("start should succeed");
    client.process(0, &encode_for_process(&v107_confirm())).unwrap();
    assert!(client.request_protocol_reset().is_some());
    client.process(0, &encode_for_process(&v107_confirm())).unwrap();
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&v12_sets()[0]));

    client.process(0, &encode_for_process(&confirm)).unwrap();

    assert_eq!(client.negotiated_capabilities(), None);
}

// oracle: spec MS-RDPEGFX §3.3.5.19 (a confirmed capability set the client does not know is ignored)
#[test]
fn client_ignores_a_confirmed_version_past_the_version_12_family() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)))
        .with_extended_capabilities(v12_sets());
    client.start(0).expect("start should succeed");
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet {
        version: CapabilityVersion(0x000D_0100),
        data: vec![0; 4],
    }));

    client
        .process(0, &encode_for_process(&confirm))
        .expect("an unknown version is ignored");

    assert!(client.is_active());
    assert_eq!(client.negotiated_capabilities(), None);
}

// oracle: mutant a confirmed set the decoder filter dropped turning on AVC there is no YUV decoder for
#[test]
fn client_ignores_a_confirmed_extended_version_the_decoder_filter_dropped() {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(MockH264Decoder)))
        .with_extended_capabilities(v12_sets());
    client.start(0).expect("start should succeed");
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&v12_sets()[0]));

    client.process(0, &encode_for_process(&confirm)).unwrap();

    assert_eq!(client.negotiated_capabilities(), None);
    assert!(!client.codec_capabilities().avc420);
}

// oracle: spec MS-RDPEGFX §2.2.3.3
#[test]
fn client_advertises_no_avc_when_the_decoder_never_becomes_ready() {
    struct FailedStart;
    impl H264Decoder for FailedStart {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Ok(DecodedFrame::new(vec![0; 16 * 16 * 4], 16, 16))
        }

        fn supports_yuv420(&self) -> bool {
            true
        }

        fn wait_until_ready(&mut self) -> bool {
            false
        }
    }

    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(FailedStart)));
    let messages = client.start(0).expect("start should succeed");
    let caps_pdu = decode_caps_from_message(&messages[0]);
    let versions: Vec<_> = caps_pdu.0.iter().map(|cap| cap.version).collect();
    assert_eq!(versions, [CapabilityVersion::V8]);
}

// oracle: spec MS-RDPEGFX §2.2.3.10
#[test]
fn client_keeps_handler_caps_that_disable_avc_without_decoder() {
    struct AvcDisabledHandler;
    impl GraphicsPipelineHandler for AvcDisabledHandler {
        fn capabilities(&self) -> Vec<CapabilitySet> {
            vec![
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::AVC_DISABLED,
                },
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::empty(),
                },
            ]
        }
    }

    let mut client = GraphicsPipelineClient::new(Box::new(AvcDisabledHandler), None);
    let messages = client.start(0).expect("start should succeed");
    let caps_pdu = decode_caps_from_message(&messages[0]);
    assert_eq!(
        caps_pdu
            .0
            .iter()
            .map(|cap| cap.parsed().expect("valid set").expect("known version"))
            .collect::<Vec<_>>(),
        [CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_DISABLED,
        }]
    );
}

#[rstest]
// oracle: spec MS-RDPEGFX §2.2.3.1
#[case::v8_thin_client(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT }, false, false, true, true)]
// oracle: spec MS-RDPEGFX §2.2.3.2
#[case::v8_1_avc420(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED },
    true,
    false,
    false,
    false
)]
// oracle: spec MS-RDPEGFX §2.2.3.3
#[case::v10_avc_disabled(
    CapabilitySet::V10 { flags: CapabilitiesV10Flags::AVC_DISABLED | CapabilitiesV10Flags::SMALL_CACHE },
    false,
    false,
    true,
    false
)]
// oracle: spec MS-RDPEGFX §3.3.1.4
#[case::v10_3_always_small(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT }, true, true, true, true)]
// oracle: spec MS-RDPEGFX §2.2.3.10
#[case::v10_7_large_cache(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() }, true, true, false, false)]
fn client_reads_confirmed_flags(
    #[case] confirmed: CapabilitySet,
    #[case] avc420: bool,
    #[case] avc444: bool,
    #[case] small_cache: bool,
    #[case] thin_client: bool,
) {
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), None);
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&confirmed));
    client
        .process(0, &encode_for_process(&confirm))
        .expect("confirm should succeed");

    let codecs = client.codec_capabilities();
    assert_eq!(
        (codecs.avc420, codecs.avc444, codecs.small_cache, codecs.thin_client),
        (avc420, avc444, small_cache, thin_client)
    );
}

// ============================================================================
// Tests: Frame Flow (via process() with encoded PDUs)
// ============================================================================

#[test]
fn client_sends_frame_ack_on_end_frame() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);

    let end = GfxPdu::EndFrame(EndFramePdu { frame_id: 42 });
    let responses = client
        .process(0, &encode_for_process(&end))
        .expect("end frame should succeed");

    assert_eq!(responses.len(), 1, "should produce exactly one FrameAcknowledge");
    assert_eq!(client.total_frames_decoded(), 1);
}

const QOE: FrameQoe = FrameQoe {
    timestamp: 123_456,
    start_to_end: Duration::from_millis(7),
    end_to_rendered: Duration::from_millis(3),
};

/// A client whose server confirmed `caps`.
fn client_with_confirmed(caps: &CapabilitySet) -> GraphicsPipelineClient {
    // The version 12 sets are advertised only when asked for, and only with a decoder returning YUV planes.
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(Box::new(YuvH264Decoder)))
        .with_extended_capabilities(v12_sets());
    client.start(0).expect("start should succeed");
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(caps));
    client
        .process(0, &encode_for_process(&confirm))
        .expect("confirm should succeed");
    assert_eq!(client.negotiated_capabilities(), Some(caps));
    client
}

fn decode_message(message: &DvcMessage) -> GfxPdu {
    let bytes = encode_vec(message.as_ref()).expect("encodable message");
    ironrdp_core::decode::<GfxPdu>(&bytes).expect("a graphics PDU")
}

/// Ends frame `frame_id` and returns the messages the client sends for it.
fn end_frame(client: &mut GraphicsPipelineClient, frame_id: u32) -> Vec<GfxPdu> {
    let end = GfxPdu::EndFrame(EndFramePdu { frame_id });
    client
        .process(0, &encode_for_process(&end))
        .expect("end frame should succeed")
        .iter()
        .map(decode_message)
        .collect()
}

fn v10_7() -> CapabilitySet {
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    }
}

// oracle: spec MS-RDPEGFX §2.2.2.21 (frameId, timestamp, timeDiffSE and timeDiffEDR of the frame, from the client)
// oracle: spec MS-RDPEGFX §3.3.5.21 (the message SHOULD only be sent after the RDPGFX_FRAME_ACKNOWLEDGE_PDU)
#[test]
fn client_builds_the_qoe_acknowledgment_of_a_completed_frame() {
    let mut client = client_with_confirmed(&v10_7());

    // The frame's own acknowledgment goes out with the frame, before the embedder can have its timing.
    let sent = end_frame(&mut client, 42);
    assert!(
        sent.iter()
            .any(|pdu| matches!(pdu, GfxPdu::FrameAcknowledge(ack) if ack.frame_id == 42))
    );

    let message = client.qoe_acknowledge(42, QOE).expect("a QoE acknowledgment");
    let GfxPdu::QoeFrameAcknowledge(qoe) = decode_message(&message) else {
        panic!("expected a QoE acknowledgment");
    };
    assert_eq!(
        (qoe.frame_id, qoe.timestamp, qoe.time_diff_se, qoe.time_diff_dr),
        (42, QOE.timestamp, 7, 3)
    );
}

// oracle: spec MS-RDPEGFX §2.2.2.21 (timeDiffSE and timeDiffEDR SHOULD be 0 when the time is greater than 65 seconds)
#[rstest]
#[case::at_the_limit(Duration::from_secs(65), 65_000)]
#[case::above_the_limit(Duration::from_millis(65_001), 0)]
#[case::above_sixteen_bits(Duration::from_secs(70), 0)]
fn client_sends_a_qoe_time_longer_than_65_seconds_as_zero(#[case] time: Duration, #[case] sent: u16) {
    let mut client = client_with_confirmed(&v10_7());
    end_frame(&mut client, 42);

    let qoe = FrameQoe {
        start_to_end: time,
        end_to_rendered: time,
        ..QOE
    };
    let message = client.qoe_acknowledge(42, qoe).expect("a QoE acknowledgment");
    let GfxPdu::QoeFrameAcknowledge(qoe) = decode_message(&message) else {
        panic!("expected a QoE acknowledgment");
    };
    assert_eq!((qoe.time_diff_se, qoe.time_diff_dr), (sent, sent));
}

// oracle: spec MS-RDPEGFX §3.3.5.21 (frameId MUST be the ID of the most recently processed logical frame)
#[test]
fn client_builds_no_qoe_acknowledgment_for_a_frame_that_is_not_the_latest() {
    let mut client = client_with_confirmed(&v10_7());
    assert!(client.qoe_acknowledge(42, QOE).is_none(), "no frame has completed");

    end_frame(&mut client, 42);
    end_frame(&mut client, 43);

    assert!(client.qoe_acknowledge(42, QOE).is_none(), "frame 43 completed since");
    assert!(client.qoe_acknowledge(43, QOE).is_some());
}

// oracle: spec MS-RDPEGFX §3.3.5.21 (frameId is the most recently processed logical frame, which a reset of the
// graphics output does not change)
#[test]
fn client_builds_the_qoe_acknowledgment_of_a_frame_completed_before_a_graphics_reset() {
    let mut client = client_with_confirmed(&v10_7());

    end_frame(&mut client, 42);
    let reset = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 64,
        height: 64,
        monitors: Vec::new(),
    });
    client
        .process(0, &encode_for_process(&reset))
        .expect("reset should succeed");

    assert!(client.qoe_acknowledge(42, QOE).is_some());
}

// oracle: mutant building a second QoE acknowledgment for one frame, or one for a frame from before a protocol reset
#[test]
fn client_builds_one_qoe_acknowledgment_per_frame_and_none_across_a_protocol_reset() {
    let mut client = client_with_confirmed(&v10_7());

    end_frame(&mut client, 42);
    assert!(client.qoe_acknowledge(42, QOE).is_some());
    assert!(client.qoe_acknowledge(42, QOE).is_none(), "already built");

    end_frame(&mut client, 43);
    assert!(client.request_protocol_reset().is_some());
    client
        .process(0, &encode_for_process(&v107_confirm()))
        .expect("confirm should succeed");
    assert!(client.qoe_acknowledge(43, QOE).is_none(), "the protocol was reset");
}

// oracle: spec MS-RDPEGFX §2.2.2.21 (MUST NOT be transmitted unless version 10, or 10.2 to 10.7, was received;
// the 12.1 and 12.2 sets are not in that list)
#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::empty() })]
#[case::v10_1(CapabilitySet::V10_1)]
#[case::v12_1(v12_sets().remove(0))]
#[case::v12_2(v12_sets().remove(1))]
fn client_builds_no_qoe_acknowledgment_for_a_version_that_forbids_it(#[case] caps: CapabilitySet) {
    let mut client = client_with_confirmed(&caps);
    end_frame(&mut client, 42);

    assert!(client.qoe_acknowledge(42, QOE).is_none());
}

#[test]
fn client_builds_no_qoe_acknowledgment_before_a_reopened_channel_is_confirmed() {
    let mut client = client_with_confirmed(&v10_7());
    client.close(0);
    client.start(0).expect("start should succeed");

    end_frame(&mut client, 42);
    // oracle: mutant using the version confirmed on the channel that was closed
    assert!(client.qoe_acknowledge(42, QOE).is_none(), "nothing was confirmed since");

    client
        .process(0, &encode_for_process(&v107_confirm()))
        .expect("confirm should succeed");
    end_frame(&mut client, 43);
    // oracle: spec MS-RDPEGFX §2.2.2.21 (the message may be sent once a listed set was received)
    assert!(client.qoe_acknowledge(43, QOE).is_some());
}

// oracle: spec MS-RDPEGFX §2.2.2.21 (the versions after which the message may be sent)
#[rstest]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_2(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() })]
#[case::v10_4(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_5(CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6(CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_7(v10_7())]
// oracle: reference FreeRDP/FreeRDP@65bcca1913a28cbdd7eb913599f692bd2b707991:channels/rdpgfx/client/rdpgfx_main.c
// (tag 3.33.1), lines 1451 to 1483: `case RDPGFX_CAPVERSION_106_ERR:` at line 1462 is one of the labels of the
// `switch (gfx->ConnectionCaps.version)` whose body sends the QoE acknowledgment when GfxSendQoeAck is set
#[case::v10_6_err(CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::empty() })]
fn client_builds_the_qoe_acknowledgment_for_a_version_that_allows_it(#[case] caps: CapabilitySet) {
    let mut client = client_with_confirmed(&caps);
    end_frame(&mut client, 42);

    let message = client.qoe_acknowledge(42, QOE).expect("a QoE acknowledgment");
    assert!(matches!(decode_message(&message), GfxPdu::QoeFrameAcknowledge(qoe) if qoe.frame_id == 42));
}

#[test]
fn client_handles_uncompressed_via_process() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);

    let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        bitmap_data: vec![0u8; 4 * 4 * 4],
    });
    client
        .process(0, &encode_for_process(&pdu))
        .expect("uncompressed should succeed");
}

// oracle: mutant failing the channel on an AVC420 update.
#[test]
fn client_dispatches_avc420_via_process() {
    let mut client = setup_active_client_with_surface(Some(Box::new(MockH264Decoder)), 1, 16, 16);

    client
        .process(0, &encode_for_process(&avc420_update(1)))
        .expect("AVC420 should succeed");
}

// oracle: mutant failing the channel when no decoder is configured.
#[test]
fn client_skips_avc420_without_decoder() {
    let mut client = setup_active_client_with_surface(None, 1, 16, 16);

    client
        .process(0, &encode_for_process(&avc420_update(1)))
        .expect("should succeed without decoder");
}

// ============================================================================
// Tests: One H.264 Decoder per Surface
// ============================================================================

/// What the decoders made by [`DecoderProbe::decoder`] were asked to do, by creation order.
#[derive(Clone, Default)]
struct DecoderProbe(Arc<Mutex<DecoderLog>>);

#[derive(Clone, Default)]
struct DecoderLog {
    created: usize,
    decoded: Vec<usize>,
    reset: Vec<usize>,
    dropped: Vec<usize>,
}

impl DecoderProbe {
    fn decoder(&self) -> Box<dyn H264Decoder> {
        let mut log = self.0.lock().unwrap();
        let id = log.created;
        log.created += 1;
        Box::new(ProbeDecoder {
            id,
            probe: self.clone(),
        })
    }

    fn log(&self) -> DecoderLog {
        self.0.lock().unwrap().clone()
    }
}

struct ProbeDecoder {
    id: usize,
    probe: DecoderProbe,
}

impl H264Decoder for ProbeDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.decode_yuv420(data).map(|picture| picture.to_rgba())
    }

    fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.probe.0.lock().unwrap().decoded.push(self.id);
        Yuv420Frame::new(16, 16, vec![0; 256], 16, vec![128; 64], vec![128; 64], 8)
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.probe.0.lock().unwrap().reset.push(self.id);
    }
}

impl Drop for ProbeDecoder {
    fn drop(&mut self) {
        self.probe.0.lock().unwrap().dropped.push(self.id);
    }
}

fn client_with_decoder_factory(probe: &DecoderProbe) -> GraphicsPipelineClient {
    let factory_probe = probe.clone();
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(probe.decoder()))
        .with_h264_decoder_factory(Box::new(move || Some(factory_probe.decoder())));
    send_all(&mut client, &[v107_confirm()]);
    client
}

fn send_all(client: &mut GraphicsPipelineClient, pdus: &[GfxPdu]) {
    for pdu in pdus {
        client
            .process(0, &encode_for_process(pdu))
            .expect("the client should accept the PDU");
    }
}

fn delete_surface(surface_id: u16) -> GfxPdu {
    GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id })
}

fn reset_graphics() -> GfxPdu {
    GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 16,
        height: 16,
        monitors: vec![],
    })
}

fn avc420_update(surface_id: u16) -> GfxPdu {
    let region = Avc420Region::full_frame(16, 16, 22);
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 16,
            bottom: 16,
        },
        bitmap_data: encode_avc420_bitmap_stream(&[region], &[0x00, 0x00, 0x00, 0x01, 0x67]),
    })
}

/// Two surfaces interleaving updates reach two decoders, so neither stream's parameter sets or reference pictures
/// replace the other's.
// oracle: regression #2033
#[test]
fn each_surface_decodes_h264_on_its_own_decoder() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            create_surface(3, 16, 16),
            avc420_update(1),
            avc420_update(2),
            avc420_update(1),
            avc420_update(3),
            avc420_update(2),
        ],
    );

    let log = probe.log();
    assert_eq!(log.decoded, [0, 1, 0, 2, 1]);
    assert_eq!(log.created, 3);
}

// oracle: regression #2033
#[test]
fn each_surface_decodes_avc444_on_its_own_decoder() {
    let avc444_update = |surface_id| {
        let region = Avc420Region::full_frame(16, 16, 22);
        let stream = Avc444BitmapStream {
            encoding: Encoding::LUMA,
            stream1: Avc420BitmapStream {
                rectangles: vec![region.to_rectangle()],
                quant_qual_vals: vec![region.to_quant_quality()],
                data: &[0x00, 0x00, 0x00, 0x01, 0x67],
            },
            stream2: None,
        };
        GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id: Codec1Type::Avc444,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: ExclusiveRectangle {
                left: 0,
                top: 0,
                right: 16,
                bottom: 16,
            },
            bitmap_data: encode_vec(&stream).expect("the stream should encode"),
        })
    };

    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc444_update(1),
            avc444_update(2),
            avc420_update(1),
        ],
    );

    assert_eq!(probe.log().decoded, [0, 1, 0]);
}

// oracle: mutant creating a decoder from the factory for the first surface.
#[test]
fn one_surface_needs_no_decoder_from_the_factory() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[create_surface(1, 16, 16), avc420_update(1), avc420_update(1)],
    );

    let log = probe.log();
    assert_eq!(log.decoded, [0, 0]);
    assert_eq!(log.created, 1);
}

// oracle: mutant resetting the shared decoder when one of its surfaces is deleted.
#[test]
fn surfaces_share_the_decoder_without_a_factory() {
    let probe = DecoderProbe::default();
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(probe.decoder()));
    send_all(
        &mut client,
        &[
            v107_confirm(),
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(1),
            avc420_update(2),
            delete_surface(1),
        ],
    );

    let log = probe.log();
    assert_eq!(log.decoded, [0, 0]);
    assert!(log.reset.is_empty());
}

// oracle: mutant keeping a decoder after its surface is deleted.
#[test]
fn deleting_a_surface_frees_its_decoder() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(1),
            avc420_update(2),
            delete_surface(2),
        ],
    );
    assert_eq!(probe.log().dropped, [1]);

    send_all(&mut client, &[create_surface(2, 16, 16), avc420_update(2)]);
    let log = probe.log();
    assert_eq!(log.decoded, [0, 1, 2]);
    assert_eq!(log.created, 3);
}

/// A CreateSurface for a live id replaces that surface, so its stream's decoder goes with it.
// oracle: mutant continuing the old stream on a surface created again.
#[test]
fn creating_a_surface_again_restarts_its_stream() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(1),
            avc420_update(2),
            create_surface(2, 16, 16),
            avc420_update(2),
        ],
    );

    let log = probe.log();
    assert_eq!(log.dropped, [1]);
    assert_eq!(log.decoded, [0, 1, 2]);
}

/// The decoder passed to the constructor isn't dropped with its surface, since it also answers for the client's
/// capabilities.
/// It's reset and goes to the next surface that needs one.
// oracle: mutant dropping or never reassigning the first decoder.
#[test]
fn the_first_decoder_serves_another_surface_once_free() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            create_surface(3, 16, 16),
            avc420_update(1),
            avc420_update(2),
            delete_surface(1),
        ],
    );
    let log = probe.log();
    assert_eq!(log.reset, [0]);
    assert!(log.dropped.is_empty());

    send_all(&mut client, &[avc420_update(3), avc420_update(2)]);
    let log = probe.log();
    assert_eq!(log.decoded, [0, 1, 0, 1]);
    assert_eq!(log.created, 2);
}

/// A surface mid-stream stays on its decoder when the first decoder comes free, since its P-frames need its pictures.
// oracle: regression #2033
#[test]
fn a_surface_keeps_its_decoder_when_the_first_decoder_is_freed() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            create_surface(3, 16, 16),
            avc420_update(1),
            avc420_update(2),
            delete_surface(1),
            avc420_update(2),
            avc420_update(3),
        ],
    );

    let log = probe.log();
    assert_eq!(log.decoded, [0, 1, 1, 0]);
    assert_eq!(log.created, 2);
}

/// A reset keeps the surfaces, so each one's next update continues its stream on its decoder.
// oracle: spec MS-RDPEGFX §3.3.5.14 (a reset resizes only the Graphics Output Buffer)
// oracle: reference FreeRDP/FreeRDP@23aa571c67f5:libfreerdp/gdi/gfx.c gdi_ResetGraphics resets its shared codecs and
// keeps each surface's H.264 context
#[test]
fn reset_graphics_keeps_each_surfaces_h264_stream() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(1),
            avc420_update(2),
            reset_graphics(),
            avc420_update(1),
            avc420_update(2),
        ],
    );

    let log = probe.log();
    assert_eq!(log.decoded, [0, 1, 0, 1]);
    assert_eq!(log.created, 2, "the shared decoder and one from the factory");
    assert!(log.reset.is_empty());
    assert!(log.dropped.is_empty());
}

// oracle: mutant keeping the factory decoders of a restarted channel.
#[test]
fn protocol_reset_frees_the_decoders_from_the_factory() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    send_all(
        &mut client,
        &[
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(1),
            avc420_update(2),
        ],
    );
    assert!(client.request_protocol_reset().is_some());

    let log = probe.log();
    assert_eq!(log.reset, [0]);
    assert_eq!(log.dropped, [1]);
}

/// The first surface uses the decoder passed to the constructor, and 32 more use the factory's.
// oracle: mutant allocating a decoder for every surface a server creates.
#[test]
fn updates_past_the_decoder_limit_are_dropped() {
    let probe = DecoderProbe::default();
    let mut client = client_with_decoder_factory(&probe);
    for surface_id in 1..=34 {
        send_all(
            &mut client,
            &[create_surface(surface_id, 16, 16), avc420_update(surface_id)],
        );
    }
    let log = probe.log();
    assert_eq!(log.created, 33);
    assert_eq!(log.decoded.len(), 33);
    assert_eq!(client.dropped_updates(), 1);

    send_all(&mut client, &[delete_surface(2), avc420_update(34)]);
    let log = probe.log();
    assert_eq!(log.created, 34);
    assert_eq!(log.decoded.last(), Some(&33));
}

// oracle: mutant ending the session when the factory has no decoder.
#[test]
fn an_update_is_dropped_when_the_factory_has_no_decoder() {
    let probe = DecoderProbe::default();
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(probe.decoder()))
        .with_h264_decoder_factory(Box::new(|| None));
    send_all(
        &mut client,
        &[
            v107_confirm(),
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(1),
            avc420_update(2),
            avc420_update(1),
        ],
    );

    assert_eq!(probe.log().decoded, [0, 0]);
    assert_eq!(client.dropped_updates(), 1);
}

struct NeverReady;

impl H264Decoder for NeverReady {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        MockH264Decoder.decode(data)
    }

    fn wait_until_ready(&mut self) -> bool {
        false
    }
}

fn decoder_that_cannot_start() -> Option<Box<dyn H264Decoder>> {
    Some(Box::new(NeverReady))
}

fn no_decoder() -> Option<Box<dyn H264Decoder>> {
    None
}

// oracle: mutant decoding on a decoder that reported it cannot start.
#[test]
fn an_update_is_dropped_when_its_decoder_cannot_start() {
    let probe = DecoderProbe::default();
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(probe.decoder()))
        .with_h264_decoder_factory(Box::new(decoder_that_cannot_start));
    send_all(
        &mut client,
        &[
            v107_confirm(),
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(2),
            avc420_update(1),
        ],
    );

    assert_eq!(probe.log().decoded, [0]);
    assert_eq!(client.dropped_updates(), 1);
}

/// A start that hangs would otherwise block the channel on every update for the surface.
// oracle: mutant calling the factory again for each update of a surface whose decoder failed.
#[rstest]
#[case::factory_has_none(no_decoder)]
#[case::decoder_cannot_start(decoder_that_cannot_start)]
fn a_failed_decoder_is_tried_once_per_stream(#[case] create: fn() -> Option<Box<dyn H264Decoder>>) {
    let probe = DecoderProbe::default();
    let calls = Arc::new(Mutex::new(0));
    let factory_calls = Arc::clone(&calls);
    let mut client = GraphicsPipelineClient::new(Box::new(TestHandler::new()), Some(probe.decoder()))
        .with_h264_decoder_factory(Box::new(move || {
            *factory_calls.lock().unwrap() += 1;
            create()
        }));
    send_all(
        &mut client,
        &[
            v107_confirm(),
            create_surface(1, 16, 16),
            create_surface(2, 16, 16),
            avc420_update(1),
            avc420_update(2),
            avc420_update(2),
            avc420_update(2),
        ],
    );
    assert_eq!(*calls.lock().unwrap(), 1);

    send_all(
        &mut client,
        &[delete_surface(2), create_surface(2, 16, 16), avc420_update(2)],
    );
    assert_eq!(*calls.lock().unwrap(), 2);
}

#[derive(Clone, Copy, Debug)]
enum SurfaceOp {
    Create(u16),
    Delete(u16),
    Update(u16),
    Reset,
}

fn surface_op() -> impl Strategy<Value = SurfaceOp> {
    let surface_id = 1u16..=5;
    prop_oneof![
        2 => surface_id.clone().prop_map(SurfaceOp::Create),
        1 => surface_id.clone().prop_map(SurfaceOp::Delete),
        6 => surface_id.prop_map(SurfaceOp::Update),
        1 => Just(SurfaceOp::Reset),
    ]
}

// oracle: regression #2033 (each stream's decoder, and the reset before a decoder takes a new stream)
// oracle: mutant keeping a decoder after its stream ends (the count of live decoders)
proptest! {
    #[test]
    fn surface_streams_keep_their_own_decoders(ops in prop::collection::vec(surface_op(), 1..60)) {
        let probe = DecoderProbe::default();
        let mut client = client_with_decoder_factory(&probe);
        // The live surfaces, each with the decoder of its stream once it has sent an update.
        let mut surfaces = std::collections::BTreeMap::<u16, Option<usize>>::new();
        let mut resets_at_last_decode = std::collections::BTreeMap::<usize, usize>::new();

        for op in ops {
            match op {
                SurfaceOp::Create(surface_id) => {
                    send_all(&mut client, &[create_surface(surface_id, 16, 16)]);
                    surfaces.insert(surface_id, None);
                }
                SurfaceOp::Delete(surface_id) => {
                    send_all(&mut client, &[delete_surface(surface_id)]);
                    surfaces.remove(&surface_id);
                }
                SurfaceOp::Reset => {
                    // The surfaces outlive the reset, and each one's stream with it.
                    send_all(&mut client, &[reset_graphics()]);
                }
                SurfaceOp::Update(surface_id) => {
                    let Some(&stream) = surfaces.get(&surface_id) else {
                        continue;
                    };
                    send_all(&mut client, &[avc420_update(surface_id)]);

                    let log = probe.log();
                    let decoder = *log.decoded.last().expect("an update was decoded");
                    let resets = log.reset.iter().filter(|reset| **reset == decoder).count();
                    if let Some(held) = stream {
                        prop_assert_eq!(held, decoder);
                    } else {
                        prop_assert!(!surfaces.values().flatten().any(|held| *held == decoder));
                        if let Some(earlier) = resets_at_last_decode.get(&decoder) {
                            prop_assert!(*earlier < resets);
                        }
                        surfaces.insert(surface_id, Some(decoder));
                    }
                    resets_at_last_decode.insert(decoder, resets);
                }
            }

            prop_assert_eq!(client.dropped_updates(), 0);
            let log = probe.log();
            prop_assert!(log.created - log.dropped.len() <= surfaces.values().flatten().count() + 1);
        }
    }
}

#[test]
fn client_frame_ordering_via_process() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);

    // StartFrame
    let start = GfxPdu::StartFrame(StartFramePdu {
        timestamp: Timestamp {
            milliseconds: 0,
            seconds: 0,
            minutes: 0,
            hours: 0,
        },
        frame_id: 1,
    });
    client.process(0, &encode_for_process(&start)).expect("start frame");

    // WireToSurface1 (uncompressed)
    let wire = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        bitmap_data: vec![0u8; 4 * 4 * 4],
    });
    client.process(0, &encode_for_process(&wire)).expect("wire to surface");

    // EndFrame should produce FrameAcknowledge
    let end = GfxPdu::EndFrame(EndFramePdu { frame_id: 1 });
    let responses = client.process(0, &encode_for_process(&end)).expect("end frame");

    assert_eq!(responses.len(), 1);
    assert_eq!(client.total_frames_decoded(), 1);
}

// ============================================================================
// Tests: Surface Lifecycle (via process())
// ============================================================================

#[test]
fn client_creates_and_queries_surface() {
    let client = setup_active_client_with_surface(None, 7, 1920, 1080);

    let surface = client.get_surface(7);
    assert!(surface.is_some(), "surface 7 should exist after creation");
    assert_eq!(surface.unwrap().width, 1920);
    assert_eq!(surface.unwrap().height, 1080);

    // Nonexistent surface
    assert!(client.get_surface(99).is_none());
}

#[test]
fn client_deletes_surface_via_process() {
    let mut client = setup_active_client_with_surface(None, 5, 100, 100);
    assert!(client.get_surface(5).is_some());

    let delete = GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 5 });
    client
        .process(0, &encode_for_process(&delete))
        .expect("delete should succeed");

    assert!(client.get_surface(5).is_none(), "surface should be gone after delete");
}

/// A surface outlives `ResetGraphics` and takes commands after it, as Windows sends them to a
/// RemoteApp window's surface after a desktop resize; only `DeleteSurface` removes it.
// oracle: spec MS-RDPEGFX §3.3.5.14 - a reset only resizes the Graphics Output Buffer
// oracle: reference FreeRDP/FreeRDP@23aa571c67f5:libfreerdp/gdi/gfx.c gdi_ResetGraphics keeps every surface
#[test]
fn surfaces_outlive_reset_graphics_until_deleted() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);
    client
        .process(0, &encode_for_process(&create_surface(2, 8, 8)))
        .expect("create 2");

    let reset = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 1920,
        height: 1080,
        monitors: vec![],
    });
    client.process(0, &encode_for_process(&reset)).expect("reset");

    assert!(client.get_surface(1).is_some(), "surface 1 outlives the reset");
    assert!(client.get_surface(2).is_some(), "surface 2 outlives the reset");

    let wire = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        bitmap_data: vec![0u8; 4 * 4 * 4],
    });
    client
        .process(0, &encode_for_process(&wire))
        .expect("a surface kept through the reset takes commands");

    let delete = GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 2 });
    client.process(0, &encode_for_process(&delete)).expect("delete 2");
    assert!(client.get_surface(2).is_none(), "DeleteSurface removes it");
}

// ============================================================================
// Tests: Error Handling
// ============================================================================

#[test]
fn client_rejects_wire_to_unknown_surface() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);

    let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 99, // does not exist
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        bitmap_data: vec![0u8; 4 * 4 * 4],
    });
    let result = client.process(0, &encode_for_process(&pdu));
    assert!(result.is_err(), "should reject write to nonexistent surface");
}

#[test]
fn client_rejects_invalid_rectangle_ordering() {
    let mut client = setup_active_client_with_surface(None, 1, 100, 100);

    // left > right
    let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 50,
            top: 0,
            right: 10,
            bottom: 10,
        },
        bitmap_data: vec![0u8; 4],
    });
    let result = client.process(0, &encode_for_process(&pdu));
    assert!(result.is_err(), "left > right should be rejected");
}

#[test]
fn client_tolerates_out_of_bounds_rectangle() {
    let mut client = setup_active_client_with_surface(None, 1, 100, 100);

    // Rectangle exceeds surface dimensions. The client logs a warning
    // but continues processing (defensive: avoid disconnecting for a
    // recoverable server-side error).
    let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 200, // exceeds surface width of 100
            bottom: 50,
        },
        bitmap_data: vec![0u8; 200 * 50 * 4],
    });
    let result = client.process(0, &encode_for_process(&pdu));
    assert!(
        result.is_ok(),
        "out-of-bounds rectangle should be tolerated (warn, not error)"
    );
}

// ============================================================================
// Tests: ClearCodec Decode
// ============================================================================

#[test]
fn client_dispatches_clearcodec_via_process() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);

    // Encode a valid ClearCodec frame: 4x4 solid red (BGRA: B=0, G=0, R=255, A=255)
    let mut cc_enc = ClearCodecEncoder::new();
    let bgra: Vec<u8> = (0..16).flat_map(|_| [0x00u8, 0x00, 0xFF, 0xFF]).collect();
    let cc_data = cc_enc.encode(&bgra, 4, 4);

    let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::ClearCodec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        bitmap_data: cc_data,
    });
    client
        .process(0, &encode_for_process(&pdu))
        .expect("ClearCodec decode should succeed");
}

/// Capture a two-pixel XRGB update through the public DVC input and bitmap callback.
fn capture_xrgb_pair(codec_id: Codec1Type, bitmap_data: Vec<u8>) -> Vec<u8> {
    #[derive(Default)]
    struct CapturedBitmap {
        data: Option<Vec<u8>>,
        codec: Option<Codec1Type>,
    }

    struct CapturingHandler {
        captured: Arc<Mutex<CapturedBitmap>>,
    }

    impl GraphicsPipelineHandler for CapturingHandler {
        fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
            let mut cap = self.captured.lock().unwrap();
            cap.data = Some(update.data.clone());
            cap.codec = Some(update.codec_id);
        }
    }

    let captured = Arc::new(Mutex::new(CapturedBitmap::default()));
    let handler = CapturingHandler {
        captured: Arc::clone(&captured),
    };
    let mut client = GraphicsPipelineClient::new(Box::new(handler), None);

    // Activate and create surface
    let confirm = GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    }));
    client.process(0, &encode_for_process(&confirm)).expect("confirm");

    client
        .process(0, &encode_for_process(&create_surface(1, 2, 1)))
        .expect("create surface");

    let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 2,
            bottom: 1,
        },
        bitmap_data,
    });
    client
        .process(0, &encode_for_process(&pdu))
        .expect("WireToSurface1 should succeed");

    let mut cap = captured.lock().unwrap();
    assert_eq!(cap.codec, Some(codec_id));
    cap.data.take().expect("handler should have received bitmap")
}

// oracle: spec MS-RDPEGDI §2.2.2.5.1 for the raw A, R, G, B planes and padding.
// oracle: spec MS-RDPEGFX §2.2.1.4 for XRGB, where X carries no transparency.
#[test]
fn planar_xrgb_ignores_an_encoded_alpha_plane() {
    let planar = vec![0, 0, 1, 0x10, 0x40, 0x20, 0x50, 0x30, 0x60, 0];
    let bitmap = capture_xrgb_pair(Codec1Type::Planar, planar);
    assert_eq!(bitmap, [0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF]);
}

#[test]
fn client_clearcodec_produces_rgba_output() {
    // Encode a 2x1 frame: pixel 0 = blue (BGRA: FF,00,00,FF), pixel 1 = green (BGRA: 00,FF,00,FF)
    let mut cc_enc = ClearCodecEncoder::new();
    let bgra = vec![0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF];
    let cc_data = cc_enc.encode(&bgra, 2, 1);

    // Verify BGRA-to-RGBA conversion: blue (BGRA FF,00,00,FF) -> RGBA (00,00,FF,FF)
    let bitmap = capture_xrgb_pair(Codec1Type::ClearCodec, cc_data);
    assert_eq!(bitmap.len(), 8, "2 pixels * 4 bytes");
    assert_eq!(&bitmap[0..4], &[0x00, 0x00, 0xFF, 0xFF], "pixel 0: blue in RGBA");
    assert_eq!(&bitmap[4..8], &[0x00, 0xFF, 0x00, 0xFF], "pixel 1: green in RGBA");
}

/// A `ResetGraphics` must not drop the ClearCodec glyph cache. Per MS-RDPEGFX 3.3.5.14 it only
/// resizes the Graphics Output Buffer; cache lifetime is driven by the stream through
/// CLEARCODEC_FLAG_CACHE_RESET (2.2.4.1). A server may therefore send a GLYPH_HIT after a reset
/// for a glyph it cached before it, and the client has to still have it.
///
/// The encoder is reused across the reset on purpose: `ClearCodecEncoder::encode` emits a glyph
/// hit when it finds the same pixels in its own cache, so re-encoding the identical tile is what
/// produces the post-reset GLYPH_HIT. A fresh encoder would start with an empty cache and send a
/// full frame instead, which exercises nothing.
#[test]
fn client_clearcodec_glyph_cache_survives_reset() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);

    // Encode and decode a ClearCodec frame
    let mut cc_enc = ClearCodecEncoder::new();
    let bgra: Vec<u8> = (0..16).flat_map(|_| [0x00u8, 0x00, 0xFF, 0xFF]).collect();
    let cc_data = cc_enc.encode(&bgra, 4, 4);

    let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::ClearCodec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        bitmap_data: cc_data,
    });
    client
        .process(0, &encode_for_process(&pdu))
        .expect("pre-reset ClearCodec should succeed");

    // Reset graphics. Surfaces are cleared; the ClearCodec caches are not.
    let reset = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 1920,
        height: 1080,
        monitors: vec![],
    });
    client
        .process(0, &encode_for_process(&reset))
        .expect("reset should succeed");

    // Re-create surface and decode another frame
    let create = GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id: 2,
        width: 4,
        height: 4,
        pixel_format: PixelFormat::XRgb,
    });
    client
        .process(0, &encode_for_process(&create))
        .expect("create surface after reset");

    // Same encoder, same pixels: this hits its glyph cache and emits a GLYPH_HIT referencing the
    // index the decoder stored before the reset.
    let cc_data2 = cc_enc.encode(&bgra, 4, 4);

    let pdu2 = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 2,
        codec_id: Codec1Type::ClearCodec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        bitmap_data: cc_data2,
    });
    client
        .process(0, &encode_for_process(&pdu2))
        .expect("post-reset GLYPH_HIT should resolve against the surviving glyph cache");
}

// ============================================================================
// Tests: Multiple Frames
// ============================================================================

#[test]
fn client_tracks_frame_count_across_multiple_frames() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);

    for frame_id in 1..=5 {
        let end = GfxPdu::EndFrame(EndFramePdu { frame_id });
        client.process(0, &encode_for_process(&end)).expect("end frame");
    }

    assert_eq!(client.total_frames_decoded(), 5);
}

// ============================================================================
// Tests: Close
// ============================================================================

#[test]
fn client_close_transitions_to_inactive() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);
    assert!(client.is_active());

    client.close(0);
    assert!(!client.is_active(), "client should not be active after close");
}

#[test]
fn client_close_discards_surfaces_and_queued_pixels() {
    let mut client = client_with_output((4, 4), 1, (4, 4));
    map_and_settle(&mut client, map_to_output(1));
    fill_frame(
        &mut client,
        1,
        ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
    );
    assert!(client.get_surface(1).is_some());

    client.close(0);

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2296#discussion_r4408520753
    assert!(client.get_surface(1).is_none());
    assert!(client.drain_output().is_empty());
}

// ============================================================================
// Tests: RemoteApp window mapping (MS-RDPEGFX 2.2.2.20, 2.2.2.23)
// ============================================================================

const FILL_COLOR: Color = Color {
    b: 0x33,
    g: 0x22,
    r: 0x11,
    xa: 0,
};
const FILL_RGBA: [u8; 4] = [0x11, 0x22, 0x33, 0xFF];

fn fill_frame(client: &mut GraphicsPipelineClient, surface_id: u16, rectangle: ExclusiveRectangle) {
    for pdu in [
        GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id: 1,
        }),
        GfxPdu::SolidFill(SolidFillPdu {
            surface_id,
            fill_pixel: FILL_COLOR,
            rectangles: vec![rectangle],
        }),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
    ] {
        client.process(0, &encode_for_process(&pdu)).expect("frame PDU");
    }
}

/// Applies a mapping PDU, commits the frame and discards what the mapping itself exposed.
fn map_and_settle(client: &mut GraphicsPipelineClient, map: GfxPdu) {
    client.process(0, &encode_for_process(&map)).expect("map surface");
    client
        .process(0, &encode_for_process(&GfxPdu::EndFrame(EndFramePdu { frame_id: 0 })))
        .expect("end frame");
    let _ = client.drain_window_updates();
    let _ = client.drain_output();
}

/// A client with an `output_width` by `output_height` graphics output and one surface.
///
/// `ResetGraphics` deletes every surface, so the surface is created after it.
fn client_with_output(
    (output_width, output_height): (u32, u32),
    surface_id: u16,
    (width, height): (u16, u16),
) -> GraphicsPipelineClient {
    let mut client = setup_active_client_with_surface(None, surface_id, width, height);
    for pdu in [
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: output_width,
            height: output_height,
            monitors: vec![],
        }),
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id,
            width,
            height,
            pixel_format: PixelFormat::XRgb,
        }),
    ] {
        client.process(0, &encode_for_process(&pdu)).expect("output setup");
    }
    client
}

fn map_to_output(surface_id: u16) -> GfxPdu {
    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
        surface_id,
        output_origin_x: 0,
        output_origin_y: 0,
    })
}

fn map_to_window(surface_id: u16, window_id: u64, (mapped_width, mapped_height): (u32, u32)) -> GfxPdu {
    GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
        surface_id,
        window_id,
        mapped_width,
        mapped_height,
    })
}

// oracle: spec MS-RDPEGFX §3.3.5.20 (the surface's top-left mappedWidth x mappedHeight area is presented in the window)
#[test]
fn window_mapped_surface_paints_its_window_instead_of_the_output() {
    let mut client = setup_active_client_with_surface(None, 1, 8, 4);
    map_and_settle(&mut client, map_to_window(1, 0x42, (4, 2)));

    fill_frame(&mut client, 1, rect(0, 0, 8, 4));

    assert!(client.drain_output().is_empty());
    let updates = client.drain_window_updates();
    assert_eq!(updates.len(), 1);
    let update = &updates[0];
    assert_eq!(update.window_id, 0x42);
    assert_eq!((update.width, update.height), (4, 2));
    // Only the mapped top-left 4x2 area reaches the window.
    assert_eq!(update.region, rect(0, 0, 4, 2));
    assert_eq!(update.data, FILL_RGBA.repeat(8));
    assert!(client.drain_window_updates().is_empty(), "draining empties the queue");
}

// oracle: mutant output mapping left in force after a window remap
#[test]
fn remapping_an_output_surface_to_a_window_stops_painting_the_output() {
    let mut client = client_with_output((8, 4), 1, (8, 4));
    map_and_settle(&mut client, map_to_output(1));
    map_and_settle(&mut client, map_to_window(1, 7, (8, 4)));

    fill_frame(&mut client, 1, rect(0, 0, 8, 4));

    assert!(client.drain_output().is_empty());
    assert_eq!(client.drain_window_updates().len(), 1);
}

// oracle: mutant window mapping left in force after an output remap
#[test]
fn remapping_a_window_surface_to_the_output_stops_painting_the_window() {
    let mut client = client_with_output((8, 4), 1, (8, 4));
    map_and_settle(&mut client, map_to_window(1, 7, (8, 4)));
    map_and_settle(&mut client, map_to_output(1));

    fill_frame(&mut client, 1, rect(0, 0, 8, 4));

    assert!(client.drain_window_updates().is_empty());
    assert_eq!(client.drain_output().len(), 1);
}

// oracle: spec MS-RDPEGFX §3.3.5.23 (the mapped area is presented at targetWidth x targetHeight)
#[test]
fn scaled_window_mapping_scales_dirty_regions_to_the_target_size() {
    let mut client = setup_active_client_with_surface(None, 1, 2, 2);
    map_and_settle(
        &mut client,
        GfxPdu::MapSurfaceToScaledWindow(MapSurfaceToScaledWindowPdu {
            surface_id: 1,
            window_id: 7,
            mapped_width: 2,
            mapped_height: 2,
            target_width: 4,
            target_height: 4,
        }),
    );

    fill_frame(&mut client, 1, rect(1, 1, 2, 2));

    let updates = client.drain_window_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!((updates[0].width, updates[0].height), (4, 4));
    // oracle: mutant nearest-neighbor edge mapping (the spec does not fix the sampler)
    // Source pixel (1, 1) covers target pixels (2..4, 2..4) at a 2x scale.
    assert_eq!(updates[0].region, rect(2, 2, 4, 4));
    assert_eq!(updates[0].data, FILL_RGBA.repeat(4));
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/gdi/gfx.c (gdi_MapSurfaceToWindow refuses a mapped area larger than the surface)
#[test]
fn window_mapping_larger_than_the_surface_is_ignored() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);
    map_and_settle(&mut client, map_to_window(1, 7, (8, 8)));

    fill_frame(&mut client, 1, rect(0, 0, 4, 4));

    assert!(client.drain_window_updates().is_empty());
    assert!(client.drain_output().is_empty());
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/gdi/gfx.c (gdi_MapSurfaceToWindow refuses an oversized mapping without touching the surface's existing mapping)
#[test]
fn rejected_window_mapping_keeps_the_previous_window() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);
    map_and_settle(&mut client, map_to_window(1, 7, (4, 4)));
    map_and_settle(&mut client, map_to_window(1, 8, (8, 8)));

    fill_frame(&mut client, 1, rect(0, 0, 4, 4));

    let updates = client.drain_window_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].window_id, 7);
}

// oracle: mutant a window target too large for the compositor budget replaces a working mapping
#[test]
fn over_budget_window_target_keeps_the_previous_window() {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);
    map_and_settle(&mut client, map_to_window(1, 7, (4, 4)));
    map_and_settle(
        &mut client,
        GfxPdu::MapSurfaceToScaledWindow(MapSurfaceToScaledWindowPdu {
            surface_id: 1,
            window_id: 8,
            mapped_width: 1,
            mapped_height: 1,
            target_width: 10_000,
            target_height: 10_000,
        }),
    );

    fill_frame(&mut client, 1, rect(0, 0, 4, 4));

    let updates = client.drain_window_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].window_id, 7);
}

// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/gdi/gfx.c (gdi_MapSurfaceToWindow refuses an oversized mapping without touching the surface's existing mapping)
#[test]
fn rejected_window_mapping_keeps_the_output_mapping() {
    let mut client = client_with_output((4, 4), 1, (4, 4));
    map_and_settle(&mut client, map_to_output(1));
    map_and_settle(&mut client, map_to_window(1, 8, (8, 8)));

    fill_frame(&mut client, 1, rect(0, 0, 4, 4));

    assert!(client.drain_window_updates().is_empty());
    assert_eq!(client.drain_output().len(), 1);
}

// oracle: mutant empty or oversized target sizes reach the scaling arithmetic
#[rstest]
#[case::empty_target((0, 4))]
#[case::target_past_max_output_dim((32_767, 4))]
#[case::target_past_u16((70_000, 4))]
#[case::target_past_the_pixel_budget((10_000, 10_000))]
fn window_mapping_with_an_unpresentable_target_is_ignored(#[case] (target_width, target_height): (u32, u32)) {
    let mut client = setup_active_client_with_surface(None, 1, 4, 4);
    map_and_settle(
        &mut client,
        GfxPdu::MapSurfaceToScaledWindow(MapSurfaceToScaledWindowPdu {
            surface_id: 1,
            window_id: 7,
            mapped_width: 4,
            mapped_height: 4,
            target_width,
            target_height,
        }),
    );

    fill_frame(&mut client, 1, rect(0, 0, 4, 4));

    assert!(client.drain_window_updates().is_empty());
}

// oracle: spec MS-RDPEGFX §3.3.5.23 (window content is targetWidth x targetHeight, so every
// region lies inside it; window-mapped surfaces never reach the graphics output)
proptest! {
    #[test]
    fn window_updates_stay_inside_the_target_and_off_the_output(
        (surface_width, surface_height, mapped_width, mapped_height) in (1u16..=16, 1u16..=16)
            .prop_flat_map(|(width, height)| (Just(width), Just(height), 1u16..=width, 1u16..=height)),
        target_width in 1u16..=40,
        target_height in 1u16..=40,
        fill in (0u16..20, 0u16..20, 0u16..20, 0u16..20),
    ) {
        let mut client = client_with_output((64, 64), 1, (surface_width, surface_height));
        map_and_settle(
            &mut client,
            GfxPdu::MapSurfaceToScaledWindow(MapSurfaceToScaledWindowPdu {
                surface_id: 1,
                window_id: 7,
                mapped_width: u32::from(mapped_width),
                mapped_height: u32::from(mapped_height),
                target_width: u32::from(target_width),
                target_height: u32::from(target_height),
            }),
        );

        let (left, top) = (fill.0.min(fill.2), fill.1.min(fill.3));
        let (right, bottom) = (fill.0.max(fill.2), fill.1.max(fill.3));
        fill_frame(&mut client, 1, rect(left, top, right, bottom));

        prop_assert!(client.drain_output().is_empty());
        for update in client.drain_window_updates() {
            prop_assert_eq!((update.width, update.height), (target_width, target_height));
            let region = update.region;
            prop_assert!(region.left < region.right && region.top < region.bottom);
            prop_assert!(region.right <= target_width && region.bottom <= target_height);
            let area = usize::from(region.right - region.left) * usize::from(region.bottom - region.top);
            prop_assert_eq!(update.data.len(), area * 4);
        }
        prop_assert!(client.drain_window_updates().is_empty());
    }
}

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

// ============================================================================
// Tests: Surface Command Hooks
// ============================================================================

/// What a handler was told, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CommandEvent {
    FrameStarted(u32),
    Command {
        frame_id: Option<u32>,
        codec: SurfaceCommandCodec,
        data_len: usize,
    },
    Bitmap,
    Done(SurfaceCommandOutcome),
    Unhandled,
    FrameComplete(u32),
}

struct CommandRecorder(Arc<Mutex<Vec<CommandEvent>>>);

impl CommandRecorder {
    fn record(&self, event: CommandEvent) {
        self.0.lock().expect("event log").push(event);
    }
}

impl GraphicsPipelineHandler for CommandRecorder {
    fn on_frame_started(&mut self, frame_id: u32) {
        self.record(CommandEvent::FrameStarted(frame_id));
    }

    fn on_surface_command(&mut self, command: &SurfaceCommand) {
        self.record(CommandEvent::Command {
            frame_id: command.frame_id,
            codec: command.codec,
            data_len: command.data_len,
        });
    }

    fn on_bitmap_updated(&mut self, _update: &BitmapUpdate) {
        self.record(CommandEvent::Bitmap);
    }

    fn on_surface_command_done(&mut self, _command: &SurfaceCommand, outcome: SurfaceCommandOutcome) {
        self.record(CommandEvent::Done(outcome));
    }

    fn on_unhandled_pdu(&mut self, _pdu: &GfxPdu) {
        self.record(CommandEvent::Unhandled);
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        self.record(CommandEvent::FrameComplete(frame_id));
    }
}

/// An active client with a 16x16 surface 1, and the log of what its handler is told.
fn recording_client(decoder: Option<Box<dyn H264Decoder>>) -> (GraphicsPipelineClient, Arc<Mutex<Vec<CommandEvent>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = GraphicsPipelineClient::new(Box::new(CommandRecorder(Arc::clone(&events))), decoder);
    for pdu in [v107_confirm(), create_surface(1, 16, 16)] {
        client.process(0, &encode_for_process(&pdu)).expect("setup");
    }
    (client, events)
}

fn wire_to_surface1(codec_id: Codec1Type, right: u16, bottom: u16, bitmap_data: Vec<u8>) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: rect(0, 0, right, bottom),
        bitmap_data,
    })
}

fn start_frame(frame_id: u32) -> GfxPdu {
    GfxPdu::StartFrame(StartFramePdu {
        timestamp: Timestamp {
            milliseconds: 0,
            seconds: 0,
            minutes: 0,
            hours: 0,
        },
        frame_id,
    })
}

#[test]
fn handler_is_told_of_a_frame_and_of_each_surface_command_around_its_updates() {
    let (mut client, events) = recording_client(None);
    let codec = SurfaceCommandCodec::Codec1(Codec1Type::Uncompressed);

    for pdu in [
        start_frame(7),
        wire_to_surface1(Codec1Type::Uncompressed, 4, 4, vec![0u8; 4 * 4 * 4]),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 7 }),
    ] {
        client.process(0, &encode_for_process(&pdu)).expect("frame");
    }

    assert_eq!(
        *events.lock().expect("event log"),
        [
            CommandEvent::FrameStarted(7),
            CommandEvent::Command {
                frame_id: Some(7),
                codec,
                data_len: 64,
            },
            CommandEvent::Bitmap,
            CommandEvent::Done(SurfaceCommandOutcome::Applied),
            CommandEvent::FrameComplete(7),
        ]
    );
    let stats = client.surface_command_stats(codec);
    assert_eq!((stats.commands, stats.bytes, stats.dropped), (1, 64, 0));
}

#[test]
fn a_surface_command_outside_a_frame_has_no_frame_id() {
    let (mut client, events) = recording_client(None);

    let pdu = wire_to_surface1(Codec1Type::Uncompressed, 4, 4, vec![0u8; 4 * 4 * 4]);
    client.process(0, &encode_for_process(&pdu)).expect("command");

    assert!(matches!(
        events.lock().expect("event log")[0],
        CommandEvent::Command { frame_id: None, .. }
    ));
}

#[test]
fn an_undecodable_surface_command_is_reported_and_counted_as_dropped() {
    let (mut client, events) = recording_client(None);
    let codec = SurfaceCommandCodec::Codec1(Codec1Type::ClearCodec);

    // One byte is no ClearCodec bitmap stream.
    let pdu = wire_to_surface1(Codec1Type::ClearCodec, 16, 16, vec![0xff]);
    client
        .process(0, &encode_for_process(&pdu))
        .expect("a dropped update keeps the channel");

    assert_eq!(
        *events.lock().expect("event log"),
        [
            CommandEvent::Command {
                frame_id: None,
                codec,
                data_len: 1,
            },
            CommandEvent::Done(SurfaceCommandOutcome::Dropped),
        ]
    );
    let stats = client.surface_command_stats(codec);
    assert_eq!((stats.commands, stats.bytes, stats.dropped), (1, 1, 1));
    assert_eq!(client.dropped_updates(), 1);
}

#[test]
fn an_avc444_command_without_a_plane_decoder_is_reported_as_unhandled() {
    // MockH264Decoder returns RGBA only, so AVC444 goes to the handler undecoded.
    let (mut client, events) = recording_client(Some(Box::new(MockH264Decoder)));

    let pdu = wire_to_surface1(Codec1Type::Avc444, 16, 16, vec![0u8; 8]);
    client.process(0, &encode_for_process(&pdu)).expect("command");

    assert_eq!(
        events.lock().expect("event log")[1..],
        [
            CommandEvent::Unhandled,
            CommandEvent::Done(SurfaceCommandOutcome::Unhandled),
        ]
    );
}

// oracle: mutant reporting a command the client left undecoded as applied
#[test]
fn an_avc420_command_without_a_decoder_is_reported_as_skipped() {
    let (mut client, events) = recording_client(None);

    client
        .process(0, &encode_for_process(&avc420_update(1)))
        .expect("command");

    assert_eq!(
        events.lock().expect("event log")[1..],
        [CommandEvent::Done(SurfaceCommandOutcome::Skipped)]
    );
    assert_eq!(client.dropped_updates(), 0);
}

#[test]
fn surface_command_stats_are_kept_per_codec() {
    let (mut client, _events) = recording_client(None);

    for len in [64, 64] {
        let pdu = wire_to_surface1(Codec1Type::Uncompressed, 4, 4, vec![0u8; len]);
        client.process(0, &encode_for_process(&pdu)).expect("command");
    }
    let pdu = wire_to_surface1(Codec1Type::ClearCodec, 16, 16, vec![0xff]);
    client.process(0, &encode_for_process(&pdu)).expect("command");

    let uncompressed = client.surface_command_stats(SurfaceCommandCodec::Codec1(Codec1Type::Uncompressed));
    assert_eq!(
        (uncompressed.commands, uncompressed.bytes, uncompressed.dropped),
        (2, 128, 0)
    );
    let clearcodec = client.surface_command_stats(SurfaceCommandCodec::Codec1(Codec1Type::ClearCodec));
    assert_eq!((clearcodec.commands, clearcodec.bytes, clearcodec.dropped), (1, 1, 1));
    assert_eq!(
        client.surface_command_stats(SurfaceCommandCodec::Codec1(Codec1Type::Planar)),
        SurfaceCommandStats::default()
    );
}

#[rstest]
#[case::hevc420(Codec1Type::Hevc420)]
#[case::hevc444(Codec1Type::Hevc444)]
fn an_hevc_command_is_reported_as_unhandled(#[case] codec_id: Codec1Type) {
    let (mut client, events) = recording_client(None);

    let pdu = wire_to_surface1(codec_id, 16, 16, vec![0u8; 8]);
    client.process(0, &encode_for_process(&pdu)).expect("command");

    assert_eq!(
        events.lock().expect("event log")[1..],
        [
            CommandEvent::Unhandled,
            CommandEvent::Done(SurfaceCommandOutcome::Unhandled),
        ]
    );
}
