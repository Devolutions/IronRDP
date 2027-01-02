use std::time::Instant;

use ironrdp_core::{Decode as _, Encode, ReadCursor, WriteCursor, encode_vec};
use ironrdp_dvc::{DvcMessage, DvcProcessor as _};
use ironrdp_egfx::pdu::{
    Avc420Region, Avc444BitmapStream, CacheEntryMetadata, CacheImportOfferPdu, CapabilitiesAdvertisePdu,
    CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV11Flags, CapabilitiesV81Flags, CapabilitiesV103Flags,
    CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet, Codec1Type, Codec2Type, Encoding, FrameAcknowledgePdu,
    GfxPdu, PixelFormat, Point, QueueDepth, ResetGraphicsPdu,
};
use ironrdp_egfx::server::{
    Avc444SubStream, Avc444Tile, FrameSubmissionError, GraphicsPipelineHandler, GraphicsPipelineServer,
    MixedTilePayload, PlanarRegion, QoeMetrics, Surface, SurfaceTiles,
};
use ironrdp_graphics::alpha::AlphaRun;
use ironrdp_graphics::zgfx::{CompressionMode, Decompressor};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use proptest::prelude::*;
use rstest::rstest;

use super::capabilities::{GLOBAL_CONTEXT, LOCAL_CONTEXT};

// ============================================================================
// Test Handler
// ============================================================================

struct TestHandler {
    ready_called: bool,
    negotiated: Option<CapabilitySet>,
    frame_acks: Vec<(u32, u32, u32)>,
    surfaces_created: Vec<u16>,
    surfaces_deleted: Vec<u16>,
}

impl TestHandler {
    fn new() -> Self {
        Self {
            ready_called: false,
            negotiated: None,
            frame_acks: Vec::new(),
            surfaces_created: Vec::new(),
            surfaces_deleted: Vec::new(),
        }
    }
}

impl GraphicsPipelineHandler for TestHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, negotiated: &CapabilitySet) {
        self.ready_called = true;
        self.negotiated = Some(negotiated.clone());
    }

    fn on_frame_ack(&mut self, frame_id: u32, queue_depth: u32, total_frames_decoded: u32) {
        self.frame_acks.push((frame_id, queue_depth, total_frames_decoded));
    }

    fn on_qoe_metrics(&mut self, _metrics: QoeMetrics) {}

    fn on_surface_created(&mut self, surface: &Surface) {
        self.surfaces_created.push(surface.id);
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        self.surfaces_deleted.push(surface_id);
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Encode a PDU to bytes for sending to server's process() method
fn encode_pdu<T: Encode>(pdu: &T) -> Vec<u8> {
    let mut buf = vec![0u8; pdu.size()];
    let mut cursor = WriteCursor::new(&mut buf);
    pdu.encode(&mut cursor).expect("encode failed");
    buf
}

// ============================================================================
// Tests
// ============================================================================

fn ack_pdu(frame_id: u32, queue_depth: QueueDepth) -> GfxPdu {
    GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        frame_id,
        queue_depth,
        total_frames_decoded: 1,
    })
}

#[test]
fn test_server_creation() {
    let handler = Box::new(TestHandler::new());
    let server = GraphicsPipelineServer::new(handler);

    assert!(!server.is_ready());
    assert_eq!(server.frames_in_flight(), 0);
    assert!(!server.supports_avc420());
    assert!(!server.supports_avc444());
}

#[test]
fn test_capability_negotiation_v8() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // Simulate client sending CapabilitiesAdvertise
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));

    let payload = encode_pdu(&client_caps_pdu);
    let output = server.process(0, &payload).expect("process failed");

    // Server should be ready now
    assert!(server.is_ready());

    // Should output CapabilitiesConfirm
    assert_eq!(output.len(), 1);
}

#[test]
fn test_capability_negotiation_v81_avc420() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
    }]));

    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    assert!(server.is_ready());
    assert!(server.supports_avc420());
    assert!(!server.supports_avc444());
}

#[test]
fn test_capability_negotiation_v10_avc444() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));

    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    assert!(server.is_ready());
    assert!(server.supports_avc420());
    assert!(server.supports_avc444());
}

// ============================================================================
// THINCLIENT in the Capabilities Confirm
// ============================================================================

struct PreferredCapsHandler(Vec<CapabilitySet>);

impl GraphicsPipelineHandler for PreferredCapsHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, _negotiated: &CapabilitySet) {}

    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        self.0.clone()
    }
}

/// The server after it answered `advertised`, and what it sent in answer.
fn server_after_advertising(
    handler: Box<dyn GraphicsPipelineHandler>,
    advertised: CapabilitySet,
) -> (GraphicsPipelineServer, Vec<DvcMessage>) {
    let mut server = GraphicsPipelineServer::new(handler);
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[advertised]));
    let sent = server
        .process(0, &encode_pdu(&advertise))
        .expect("process capabilities");
    (server, sent)
}

/// The capability set the CapabilitiesConfirm carries on the wire.
fn confirm_on_the_wire(handler: Box<dyn GraphicsPipelineHandler>, advertised: CapabilitySet) -> CapabilitySet {
    let (_server, sent) = server_after_advertising(handler, advertised);
    let pdus = decode_pdus(&sent);
    let [GfxPdu::CapabilitiesConfirm(confirm)] = pdus.as_slice() else {
        panic!("expected one CapabilitiesConfirm, got {pdus:?}");
    };
    confirm
        .0
        .parsed()
        .expect("parse the confirmed set")
        .expect("a known capability version")
}

// oracle: reference FreeRDP/FreeRDP@2d83e7295878:server/shadow/shadow_client.c (confirms the client's own version 8 and 8.1 flags)
// oracle: reference microsoft/WindowsProtocolTestSuites@29ddb4238a54:TestSuites/RDP/Client/src/TestSuite/RDPEGFX/RdpegfxTestSuite.cs (confirms the client's own flags)
#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT })]
// oracle: spec MS-RDPEGFX §2.2.3.2 (SMALL_CACHE | AVC420_ENABLED | THINCLIENT is a combination a version 8.1 set may hold)
#[case::v8_1_with_avc420(CapabilitySet::V8_1 {
    flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
})]
fn a_thinclient_client_gets_thinclient_confirmed(#[case] advertised: CapabilitySet) {
    assert_eq!(
        confirm_on_the_wire(Box::new(TestHandler::new()), advertised.clone()),
        advertised
    );
}

// oracle: reference FreeRDP/FreeRDP@2d83e7295878:server/shadow/shadow_client.c (confirms the client's own version 8 and 8.1 flags, clearing only an AVC420_ENABLED it can't serve)
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:channels/rdpgfx/client/rdpgfx_main.c (aborts on a confirm without SMALL_CACHE when its small-cache or thin-client setting is on)
#[rstest]
#[case::v8(
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE },
)]
#[case::v8_server_without_small_cache(
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE },
)]
#[case::v8_1(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE },
)]
#[case::v8_1_server_without_avc420(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE },
    CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
    },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.2 (SMALL_CACHE | AVC420_ENABLED | THINCLIENT is a combination a version 8.1 set may hold)
#[case::v8_1_server_without_small_cache(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED },
    CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
    },
    CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
    },
)]
#[case::no_matching_server_set(
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE },
)]
fn small_cache_the_client_sent_beside_thinclient_is_confirmed(
    #[case] offered: CapabilitySet,
    #[case] advertised: CapabilitySet,
    #[case] confirmed: CapabilitySet,
) {
    let handler = PreferredCapsHandler(vec![offered]);
    assert_eq!(confirm_on_the_wire(Box::new(handler), advertised), confirmed);
}

// oracle: spec MS-RDPEGFX §1.7 (only the flags sent in the confirm apply, so a constraint dropped from it no longer binds the server)
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:channels/rdpgfx/client/rdpgfx_main.c (aborts on a confirm without SMALL_CACHE or AVC_THINCLIENT when its small-cache or thin-client setting is on)
#[rstest]
// oracle: spec MS-RDPEGFX §2.2.3.1 (SMALL_CACHE constrains the bitmap cache to 16 MB)
#[case::small_cache_v8(
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.2 (SMALL_CACHE | AVC420_ENABLED is a combination a version 8.1 set may hold)
#[case::small_cache_v8_1(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.3 (SMALL_CACHE, as 2.2.3.1 defines it, constrains the bitmap cache)
#[case::small_cache_v10(
    CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() },
    CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE },
    CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.5 (SMALL_CACHE, as 2.2.3.1 defines it, constrains the bitmap cache)
#[case::small_cache_v10_2(
    CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::empty() },
    CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE },
    CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.6 (AVC_THINCLIENT is a client preference, which binds the server to nothing)
#[case::avc_thinclient_v10_3(
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() },
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT },
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT },
)]
// oracle: spec MS-RDPEGFX §2.2.3.7 (defines SMALL_CACHE and AVC_THINCLIENT as 2.2.3.1 and 2.2.3.6 do)
#[case::small_cache_and_avc_thinclient_v10_4(
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() },
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_THIN_CLIENT },
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_THIN_CLIENT },
)]
// oracle: spec MS-RDPEGFX §2.2.3.8 (SMALL_CACHE, as 2.2.3.1 defines it, constrains the bitmap cache)
#[case::small_cache_v10_5(
    CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::empty() },
    CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::SMALL_CACHE },
    CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.9 (SMALL_CACHE, as 2.2.3.1 defines it, constrains the bitmap cache)
#[case::small_cache_v10_6(
    CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::empty() },
    CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::SMALL_CACHE },
    CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::SMALL_CACHE },
)]
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:include/freerdp/channels/rdpgfx.h (RDPGFX_CAPVERSION_106_ERR is 0x000A0601)
// oracle: spec MS-RDPEGFX §2.2.3.9 (SMALL_CACHE, as 2.2.3.1 defines it, constrains the bitmap cache)
#[case::small_cache_v10_6_err(
    CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::empty() },
    CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::SMALL_CACHE },
    CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.10 (SCALEDMAP_DISABLE rules out the scaled surface mapping PDUs)
#[case::every_constraint_v10_7(
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() },
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE
            | CapabilitiesV107Flags::AVC_THIN_CLIENT
            | CapabilitiesV107Flags::SCALEDMAP_DISABLE,
    },
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE
            | CapabilitiesV107Flags::AVC_THIN_CLIENT
            | CapabilitiesV107Flags::SCALEDMAP_DISABLE,
    },
)]
fn a_matched_confirm_keeps_the_client_constraints(
    #[case] offered: CapabilitySet,
    #[case] advertised: CapabilitySet,
    #[case] confirmed: CapabilitySet,
) {
    let handler = PreferredCapsHandler(vec![offered]);
    assert_eq!(confirm_on_the_wire(Box::new(handler), advertised), confirmed);
}

// oracle: spec MS-RDPEGFX §2.2.2.19 (the confirm carries the set the server selected from the client's advertisement)
// oracle: mutant confirming every flag the client sent, which keeps these flags too
#[rstest]
// oracle: spec MS-RDPEGFX §2.2.3.2 (AVC420_ENABLED lets the server send AVC420, and this server's set doesn't have it)
#[case::avc420_beside_thinclient_and_small_cache_v8_1(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::empty() },
    CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
    },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.10 (defines only SMALL_CACHE, AVC_DISABLED, AVC_THINCLIENT and SCALEDMAP_DISABLE)
#[case::undefined_bit_beside_constraints_v10_7(
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() },
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE
            | CapabilitiesV107Flags::SCALEDMAP_DISABLE
            | CapabilitiesV107Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::SCALEDMAP_DISABLE },
)]
// The spec doesn't say which flag a client that breaks that MUST NOT gets, so the one kept is this server's choice.
// It's the one the fallback confirm keeps: AVC_DISABLED is a limit the server has to honor, and AVC_THINCLIENT binds it to nothing.
// oracle: spec MS-RDPEGFX §2.2.3.6 (if AVC_THINCLIENT is set, AVC_DISABLED MUST NOT be set)
// oracle: mutant keeping AVC_THINCLIENT in place of AVC_DISABLED, which frees the server to send AVC the client ruled out
#[case::avc_thinclient_beside_avc_disabled_v10_4(
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() },
    CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE
            | CapabilitiesV104Flags::AVC_DISABLED
            | CapabilitiesV104Flags::AVC_THIN_CLIENT,
    },
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_DISABLED },
)]
fn a_matched_confirm_keeps_no_more_than_the_client_constraints(
    #[case] offered: CapabilitySet,
    #[case] advertised: CapabilitySet,
    #[case] confirmed: CapabilitySet,
) {
    let handler = PreferredCapsHandler(vec![offered]);
    assert_eq!(confirm_on_the_wire(Box::new(handler), advertised), confirmed);
}

/// The server's own constraint flags limit only what it offers, so a client that didn't send them doesn't get them.
// oracle: spec MS-RDPEGFX §2.2.2.19 (the confirm carries the set the server selected from the client's advertisement)
// oracle: mutant keeping the server's constraint flags in place of the client's
#[test]
fn a_matched_confirm_takes_no_constraint_from_the_server() {
    let handler = PreferredCapsHandler(vec![CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE
            | CapabilitiesV107Flags::AVC_THIN_CLIENT
            | CapabilitiesV107Flags::SCALEDMAP_DISABLE,
    }]);
    let advertised = CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    };
    assert_eq!(confirm_on_the_wire(Box::new(handler), advertised.clone()), advertised);
}

// oracle: spec MS-RDPEGFX §3.3.1.4 (SMALL_CACHE in the confirm caps the cache at 16 MB, with "4,096 in the case of a 16 MB cache" as the maximum number of slots, and a bitmap is "stored in a variable-length slot (identified by a one-based slot index)", so slot 4,096 is the last one and 4,097 is past it)
// oracle: spec MS-RDPEGFX §2.2.2.6 (the cacheSlot field of RDPGFX_SURFACE_TO_CACHE_PDU "is constrained as specified in section 3.3.1.4")
// The spec decides that slot 4,097 is rejected, not with which error: InvalidFrame is the one the documentation of try_send_surface_to_cache gives for a slot above the number the cache has.
#[test]
fn a_server_set_without_small_cache_still_fills_only_the_small_cache_the_client_asked_for() {
    let handler = PreferredCapsHandler(vec![CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    }]);
    let advertised = CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE,
    };
    let (mut server, _sent) = server_after_advertising(Box::new(handler), advertised);
    let source = server.create_surface(64, 64).expect("create source surface");
    server.drain_output();

    assert!(matches!(
        server.try_send_surface_to_cache(source, CACHED_PIXEL, 4097, 0xBEEF, 0),
        Err(FrameSubmissionError::InvalidFrame)
    ));
    server
        .try_send_surface_to_cache(source, CACHED_PIXEL, 4096, 0xBEEF, 0)
        .expect("store into the last slot of a small cache");
}

// oracle: spec MS-RDPEGFX §2.2.2.19 (the confirm carries the set the server selected from the client's advertisement)
// oracle: spec MS-RDPEGFX §1.7 (only the flags of the selected set that the confirm sends apply, so each constraint the client sent has to be there)
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:channels/rdpgfx/client/rdpgfx_main.c (aborts when its small-cache or thin-client setting is on and the confirm has neither SMALL_CACHE nor AVC_THINCLIENT, so a confirm that drops the only one the client sent breaks it)
// oracle: spec MS-RDPEGFX §2.2.3.10 (SMALL_CACHE, AVC_DISABLED and SCALEDMAP_DISABLE only rule out what the server may send)
// oracle: spec MS-RDPEGFX §2.2.3.6 (AVC_THINCLIENT is a client preference, and a client MUST NOT set it beside AVC_DISABLED)
// The generated clients keep to that MUST NOT, since the spec doesn't decide the confirm for one that breaks it.
// The case avc_thinclient_beside_avc_disabled_v10_4 pins the choice this server makes for such a client.
proptest! {
    #[test]
    fn a_matched_confirm_holds_only_client_flags_and_every_client_constraint(
        client in any::<u32>(),
        server in any::<u32>(),
    ) {
        let mut client = CapabilitiesV107Flags::from_bits_retain(client);
        if client.contains(CapabilitiesV107Flags::AVC_DISABLED) {
            client.remove(CapabilitiesV107Flags::AVC_THIN_CLIENT);
        }
        let handler = PreferredCapsHandler(vec![CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::from_bits_retain(server),
        }]);
        let confirmed = confirm_on_the_wire(Box::new(handler), CapabilitySet::V10_7 { flags: client });
        let CapabilitySet::V10_7 { flags: confirmed } = confirmed else {
            panic!("expected a version 10.7 confirm, got {confirmed:?}");
        };

        prop_assert!(client.contains(confirmed));
        prop_assert!(confirmed.contains(
            client
                & (CapabilitiesV107Flags::SMALL_CACHE
                    | CapabilitiesV107Flags::AVC_DISABLED
                    | CapabilitiesV107Flags::SCALEDMAP_DISABLE)
        ));
        prop_assert_eq!(
            confirmed.contains(CapabilitiesV107Flags::AVC_THIN_CLIENT),
            client.contains(CapabilitiesV107Flags::AVC_THIN_CLIENT)
        );
    }
}

// oracle: mutant confirming only the flags both sets have, which drops a thin client flag the server's set lacks and reports the client as no thin client
#[rstest]
#[case::v8(
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT },
)]
#[case::v8_1(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::empty() },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT },
)]
#[case::v10_3(
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() },
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT },
)]
#[case::v10_4(
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() },
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_THIN_CLIENT },
)]
#[case::v10_7(
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() },
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_THIN_CLIENT },
)]
fn a_matched_confirm_reports_the_thin_client_the_server_set_lacks(
    #[case] offered: CapabilitySet,
    #[case] advertised: CapabilitySet,
) {
    let (server, _sent) = server_after_advertising(Box::new(PreferredCapsHandler(vec![offered])), advertised);
    assert!(server.codec_capabilities().thin_client);
}

/// THINCLIENT limits the client, so a server that offers it can't confirm it to a client that didn't advertise it.
// oracle: spec MS-RDPEGFX §2.2.2.19 (the confirm carries the set the server selected from the client's advertisement)
// oracle: mutant keeping the server's THINCLIENT
#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED })]
fn a_client_without_thinclient_gets_neither_thinclient_nor_a_dropped_small_cache(#[case] advertised: CapabilitySet) {
    let handler = PreferredCapsHandler(vec![
        CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::THIN_CLIENT
                | CapabilitiesV81Flags::SMALL_CACHE
                | CapabilitiesV81Flags::AVC420_ENABLED,
        },
        CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE,
        },
    ]);
    assert_eq!(confirm_on_the_wire(Box::new(handler), advertised.clone()), advertised);
}

// oracle: spec MS-RDPEGFX §3.3.1.4 (THINCLIENT or SMALL_CACHE in the confirm caps the bitmap cache at 16 MB)
#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT })]
#[case::v8_with_small_cache(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE })]
#[case::v8_1_with_small_cache(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE })]
#[case::v8_small_cache_alone(CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE })]
#[case::v8_1_small_cache_alone(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE })]
fn a_confirmed_thinclient_or_small_cache_is_reported_as_a_small_cache(#[case] advertised: CapabilitySet) {
    let (server, _sent) = server_after_advertising(Box::new(TestHandler::new()), advertised);
    assert!(server.codec_capabilities().small_cache);
}

fn v12_1() -> CapabilitySet {
    CapabilitySet::V12_1 {
        global_context: GLOBAL_CONTEXT,
        local_context: LOCAL_CONTEXT,
    }
}

// oracle: mutant a version 12 set preferred over a documented version both sides share
#[test]
fn a_version_12_set_is_confirmed_only_when_nothing_else_matches() {
    let handler = PreferredCapsHandler(vec![
        v12_1(),
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        },
    ]);
    let mut server = GraphicsPipelineServer::new(Box::new(handler));
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[
        v12_1(),
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        },
    ]));

    server
        .process(0, &encode_pdu(&advertise))
        .expect("process capabilities");

    assert!(matches!(
        server.negotiated_capabilities(),
        Some(CapabilitySet::V10_7 { .. })
    ));
}

// oracle: spec MS-RDPEGFX §2.2.2.19 (the confirm carries the set the server selected from the client's advertisement)
#[test]
fn a_version_12_set_is_confirmed_as_the_client_sent_it() {
    let handler = PreferredCapsHandler(vec![v12_1()]);

    assert_eq!(confirm_on_the_wire(Box::new(handler), v12_1()), v12_1());
}

// oracle: mutant a confirmed version 12 set assumed to allow AVC, progressive RemoteFX, or the full cache
#[test]
fn a_confirmed_version_12_set_assumes_no_avc_no_progressive_and_the_small_cache() {
    let (server, _sent) = server_after_advertising(Box::new(PreferredCapsHandler(vec![v12_1()])), v12_1());
    let caps = server.codec_capabilities();
    assert!(!caps.avc420);
    assert!(!caps.avc444);
    assert!(!caps.remotefx_progressive);
    assert!(caps.small_cache);
}

#[test]
fn test_server_not_ready_before_capabilities() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // Server should not accept frames before capability negotiation
    let h264_data = vec![0x00, 0x00, 0x00, 0x01, 0x67];
    let regions = vec![Avc420Region::full_frame(1920, 1080, 22)];

    assert_eq!(
        server.try_send_avc420_frame(0, &h264_data, &regions, 0),
        Err(FrameSubmissionError::NotReady)
    );
    assert!(server.send_avc420_frame(0, &h264_data, &regions, 0).is_none());
}

#[test]
fn avc420_sender_preserves_exclusive_metadata_and_destination_rectangles() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server
        .process(0, &encode_pdu(&client_caps_pdu))
        .expect("process capabilities");
    let surface_id = server.create_surface(64, 64).expect("create surface");
    server.drain_output();

    let data = [0x00, 0x00, 0x00, 0x01, 0x67];
    let regions = [Avc420Region::new(4, 6, 20, 22, 22, 78)];
    server
        .send_avc420_frame(surface_id, &data, &regions, 42)
        .expect("queue AVC420 frame");

    let output = server.drain_output();
    let mut decompressor = Decompressor::new();
    let encoded = encode_vec(output[1].as_ref()).expect("encode DVC message");
    let mut decoded = Vec::new();
    decompressor
        .decompress(&encoded, &mut decoded)
        .expect("decompress WireToSurface1");
    let mut cursor = ReadCursor::new(&decoded);
    let GfxPdu::WireToSurface1(wire) = GfxPdu::decode(&mut cursor).expect("decode WireToSurface1") else {
        panic!("expected WireToSurface1");
    };
    assert_eq!(wire.destination_rectangle.left, 4);
    assert_eq!(wire.destination_rectangle.top, 6);
    assert_eq!(wire.destination_rectangle.right, 20);
    assert_eq!(wire.destination_rectangle.bottom, 22);

    let mut cursor = ReadCursor::new(&wire.bitmap_data);
    let stream = ironrdp_egfx::pdu::Avc420BitmapStream::decode(&mut cursor).expect("decode AVC420 bitmap stream");
    assert_eq!(stream.rectangles[0], wire.destination_rectangle);
}

#[test]
fn avc444v2_sender_preserves_codec_and_lc_wire_shape() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    server.process(0, &payload).expect("process capabilities");
    let surface_id = server.create_surface(64, 64).expect("create surface");
    server.drain_output();

    let stream1_data = [0x00, 0x00, 0x00, 0x01, 0x67];
    let stream2_data = [0x00, 0x00, 0x00, 0x01, 0x68];
    let stream1_regions = [Avc420Region::new(0, 0, 32, 32, 22, 78)];
    let stream2_regions = [Avc420Region::new(16, 8, 64, 48, 24, 76)];
    let cases = [
        (
            Encoding::LUMA_AND_CHROMA,
            Some(stream2_data.as_slice()),
            Some(stream2_regions.as_slice()),
        ),
        (Encoding::LUMA, None, None),
        (Encoding::CHROMA, None, None),
    ];

    for (encoding, second_data, second_regions) in cases {
        server
            .send_avc444v2_frame(
                surface_id,
                encoding,
                &stream1_data,
                &stream1_regions,
                second_data,
                second_regions,
                42,
            )
            .expect("queue AVC444v2 frame");

        let output = server.drain_output();
        let mut decompressor = Decompressor::new();
        let encoded = encode_vec(output[1].as_ref()).expect("encode DVC message");
        let mut decoded = Vec::new();
        decompressor
            .decompress(&encoded, &mut decoded)
            .expect("decompress WireToSurface1");
        let mut cursor = ReadCursor::new(&decoded);
        let GfxPdu::WireToSurface1(wire) = GfxPdu::decode(&mut cursor).expect("decode WireToSurface1") else {
            panic!("expected WireToSurface1");
        };
        assert_eq!(wire.codec_id, Codec1Type::Avc444v2);

        let mut cursor = ReadCursor::new(&wire.bitmap_data);
        let stream = Avc444BitmapStream::decode(&mut cursor).expect("decode AVC444v2 bitmap stream");
        assert_eq!(stream.encoding, encoding);
        assert_eq!(stream.stream2.is_some(), encoding == Encoding::LUMA_AND_CHROMA);

        // MS-RDPEGFX 2.2.4.6 (2.2.4.5 for the v1 stream, which words the field the
        // same way): cbAvc420EncodedBitstream1 is the size of the YUV420 frame in the
        // first sub-stream, zero when that sub-stream holds only chroma.
        let stream_info = u32::from_le_bytes(wire.bitmap_data[..4].try_into().expect("stream info"));
        let stream1_len = stream_info & 0x3FFF_FFFF;
        if encoding == Encoding::CHROMA {
            assert_eq!(stream1_len, 0);
        } else {
            let expected = u32::try_from(stream.stream1.size()).expect("stream1 size");
            assert_eq!(stream1_len, expected);
        }
        let expected_right = if encoding == Encoding::LUMA_AND_CHROMA { 64 } else { 32 };
        let expected_bottom = if encoding == Encoding::LUMA_AND_CHROMA { 48 } else { 32 };
        assert_eq!(wire.destination_rectangle.right, expected_right);
        assert_eq!(wire.destination_rectangle.bottom, expected_bottom);
        assert_eq!(stream.stream1.rectangles[0].right, 32);
        assert_eq!(stream.stream1.rectangles[0].bottom, 32);
        if let Some(stream2) = stream.stream2 {
            assert_eq!(stream2.rectangles[0].right, 64);
            assert_eq!(stream2.rectangles[0].bottom, 48);
        }
    }
}

#[test]
fn avc444_sender_preserves_existing_codec_and_stream_selection() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    server.process(0, &payload).expect("process capabilities");
    let surface_id = server.create_surface(64, 64).expect("create surface");
    server.drain_output();

    let luma_data = [0x00, 0x00, 0x00, 0x01, 0x67];
    let chroma_data = [0x00, 0x00, 0x00, 0x01, 0x68];
    let luma_regions = [Avc420Region::full_frame(64, 64, 22)];
    let chroma_regions = [Avc420Region::full_frame(64, 64, 24)];
    for (expected_encoding, second_data, second_regions) in [
        (Encoding::LUMA, None, None),
        (
            Encoding::LUMA_AND_CHROMA,
            Some(chroma_data.as_slice()),
            Some(chroma_regions.as_slice()),
        ),
    ] {
        server
            .send_avc444_frame(surface_id, &luma_data, &luma_regions, second_data, second_regions, 42)
            .expect("queue AVC444 frame");

        let output = server.drain_output();
        let mut decompressor = Decompressor::new();
        let encoded = encode_vec(output[1].as_ref()).expect("encode DVC message");
        let mut decoded = Vec::new();
        decompressor
            .decompress(&encoded, &mut decoded)
            .expect("decompress WireToSurface1");
        let mut cursor = ReadCursor::new(&decoded);
        let GfxPdu::WireToSurface1(wire) = GfxPdu::decode(&mut cursor).expect("decode WireToSurface1") else {
            panic!("expected WireToSurface1");
        };
        assert_eq!(wire.codec_id, Codec1Type::Avc444);

        let mut cursor = ReadCursor::new(&wire.bitmap_data);
        let stream = Avc444BitmapStream::decode(&mut cursor).expect("decode AVC444 bitmap stream");
        assert_eq!(stream.encoding, expected_encoding);
        assert_eq!(stream.stream2.is_some(), expected_encoding == Encoding::LUMA_AND_CHROMA);
    }
}

#[test]
fn avc444v2_sender_rejects_invalid_stream_shapes_without_queueing() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    server.process(0, &payload).expect("process capabilities");
    let surface_id = server.create_surface(64, 64).expect("create surface");
    server.drain_output();

    let data = [0x00, 0x00, 0x00, 0x01, 0x67];
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    for (encoding, second_data, second_regions) in [
        (Encoding::LUMA_AND_CHROMA, None, None),
        (Encoding::LUMA, Some(data.as_slice()), Some(regions.as_slice())),
        (Encoding::CHROMA, Some(data.as_slice()), Some(regions.as_slice())),
        (Encoding::LUMA, Some(data.as_slice()), None),
        (Encoding::LUMA, None, Some(regions.as_slice())),
        (Encoding::from_bits_retain(3), None, None),
    ] {
        assert!(
            server
                .send_avc444v2_frame(surface_id, encoding, &data, &regions, second_data, second_regions, 42,)
                .is_none()
        );
        assert!(!server.has_pending_output());
        assert_eq!(server.frames_in_flight(), 0);
    }
}

// ============================================================================
// ZGFX Output Tests
// ============================================================================

/// Whether the first ZGFX segment of a wrapped DVC message is compressed
/// (MS-RDPEGFX 2.2.5.1 to 2.2.5.3; PACKET_COMPRESSED is 0x20).
fn first_segment_is_compressed(wrapped: &[u8]) -> bool {
    match wrapped[0] {
        0xE0 => wrapped[1] & 0x20 != 0,
        0xE1 => wrapped[1 + 2 + 4 + 4] & 0x20 != 0,
        descriptor => panic!("unexpected ZGFX descriptor {descriptor:#x}"),
    }
}

/// H.264 surface commands go out uncompressed in both compressing modes, for each of the three
/// H.264 codecs, and the receiver's history stays in step with the sender's. 70,000 bytes is
/// above the 65,535 of a single ZGFX segment, so that case is multipart and records one large push.
#[rstest]
fn zgfx_sends_h264_uncompressed_and_keeps_history_in_step(
    #[values(CompressionMode::Auto, CompressionMode::Always)] mode: CompressionMode,
    #[values(Codec1Type::Avc420, Codec1Type::Avc444, Codec1Type::Avc444v2)] h264_codec: Codec1Type,
    #[values(8_000, 70_000)] h264_len: usize,
) {
    let (mut server, surface_id, mut decompressor) = server_with_compression(mode, None);
    let mut decode_all = |server: &mut GraphicsPipelineServer| -> Vec<(bool, GfxPdu)> {
        server
            .drain_output()
            .iter()
            .map(|message| {
                let wrapped = encode_vec(message.as_ref()).expect("encode DVC message");
                let mut decoded = Vec::new();
                decompressor.decompress(&wrapped, &mut decoded).expect("decompress PDU");
                let pdu = GfxPdu::decode(&mut ReadCursor::new(&decoded)).expect("decode PDU");
                (first_segment_is_compressed(&wrapped), pdu)
            })
            .collect()
    };

    let clearcodec_data = b"lossless tile bytes that repeat ".repeat(64);
    let h264_data: Vec<u8> = (0..=u8::MAX).cycle().skip(3).step_by(7).take(h264_len).collect();
    let destination = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 16,
        bottom: 16,
    };

    // ClearCodec, then H.264, then ClearCodec again: the last one only
    // decodes if both sides recorded the H.264 bytes in their histories.
    server
        .send_clearcodec_frame(surface_id, destination.clone(), clearcodec_data.clone(), 42)
        .expect("queue ClearCodec frame");
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    match h264_codec {
        Codec1Type::Avc420 => server.send_avc420_frame(surface_id, &h264_data, &regions, 42),
        Codec1Type::Avc444 => server.send_avc444_frame(surface_id, &h264_data, &regions, None, None, 42),
        Codec1Type::Avc444v2 => {
            server.send_avc444v2_frame(surface_id, Encoding::LUMA, &h264_data, &regions, None, None, 42)
        }
        other => panic!("not an H.264 codec: {other:?}"),
    }
    .expect("queue H.264 frame");
    server
        .send_clearcodec_frame(surface_id, destination, clearcodec_data.clone(), 42)
        .expect("queue ClearCodec frame");

    let mut codecs = Vec::new();
    for (compressed, pdu) in decode_all(&mut server) {
        let GfxPdu::WireToSurface1(wire) = pdu else {
            continue;
        };
        match wire.codec_id {
            Codec1Type::ClearCodec => {
                assert!(compressed, "ClearCodec PDU should be compressed");
                assert_eq!(wire.bitmap_data, clearcodec_data);
            }
            codec if codec == h264_codec => assert!(!compressed, "H.264 PDU should be sent uncompressed"),
            other => panic!("unexpected codec {other:?}"),
        }
        codecs.push(wire.codec_id);
    }
    assert_eq!(codecs, [Codec1Type::ClearCodec, h264_codec, Codec1Type::ClearCodec]);
}

/// HEVC surface commands go out uncompressed in both compressing modes and keep the ZGFX history
/// in step for subsequent compressed ClearCodec frames (both single-segment and multipart).
#[rstest]
fn zgfx_sends_hevc_uncompressed_and_keeps_history_in_step(
    #[values(CompressionMode::Auto, CompressionMode::Always)] mode: CompressionMode,
    #[values(Codec1Type::Hevc420, Codec1Type::Hevc444)] hevc_codec: Codec1Type,
    #[values(8_000, 70_000)] hevc_payload_len: usize,
) {
    let flags = CapabilitiesV11Flags::HEVC_ENABLE | CapabilitiesV11Flags::HEVC_I444;
    let mut server = GraphicsPipelineServer::with_compression(
        Box::new(PreferredCapsHandler(vec![CapabilitySet::V11_5 { flags }])),
        mode,
    );
    let advertise =
        GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V11_5 { flags }]));
    server.process(0, &encode_pdu(&advertise)).expect("negotiate V11.5");
    let surface_id = server.create_surface(64, 64).expect("create surface");
    let mut decompressor = Decompressor::new();
    for message in server.drain_output() {
        let wrapped = encode_vec(message.as_ref()).expect("encode setup message");
        let mut decoded = Vec::new();
        decompressor
            .decompress(&wrapped, &mut decoded)
            .expect("sync setup history");
    }

    let clearcodec_data = b"lossless tile bytes that repeat ".repeat(64);
    let mut hevc_data = vec![0x00, 0x00, 0x00, 0x01, 0x26, 0x01];
    hevc_data.extend((0..=u8::MAX).cycle().skip(5).step_by(11).take(hevc_payload_len));
    let destination = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 16,
        bottom: 16,
    };
    let regions = [Avc420Region::full_frame(64, 64, 22)];

    server
        .send_clearcodec_frame(surface_id, destination.clone(), clearcodec_data.clone(), 42)
        .expect("queue ClearCodec frame");
    match hevc_codec {
        Codec1Type::Hevc420 => server
            .try_send_hevc420_frame(surface_id, &hevc_data, &regions, true, 42)
            .expect("queue HEVC420 frame"),
        Codec1Type::Hevc444 => server
            .try_send_hevc444_frame(surface_id, &hevc_data, &regions, true, 42)
            .expect("queue HEVC444 frame"),
        other => unreachable!("unexpected test codec {other:?}"),
    };
    server
        .send_clearcodec_frame(surface_id, destination, clearcodec_data.clone(), 42)
        .expect("queue second ClearCodec frame");

    let mut codecs = Vec::new();
    for message in server.drain_output() {
        let wrapped = encode_vec(message.as_ref()).expect("encode DVC message");
        let compressed = first_segment_is_compressed(&wrapped);
        let mut decoded = Vec::new();
        decompressor.decompress(&wrapped, &mut decoded).expect("decompress PDU");
        let pdu = GfxPdu::decode(&mut ReadCursor::new(&decoded)).expect("decode PDU");
        let GfxPdu::WireToSurface1(wire) = pdu else {
            continue;
        };
        match wire.codec_id {
            Codec1Type::ClearCodec => {
                assert!(compressed, "ClearCodec PDU should be compressed");
                assert_eq!(wire.bitmap_data, clearcodec_data);
            }
            codec if codec == hevc_codec => assert!(!compressed, "HEVC PDU should be sent uncompressed"),
            other => panic!("unexpected codec {other:?}"),
        }
        codecs.push(wire.codec_id);
    }
    assert_eq!(codecs, [Codec1Type::ClearCodec, hevc_codec, Codec1Type::ClearCodec]);
}

/// Whether each ZGFX segment of a wrapped DVC message is compressed.
fn segments_compressed(wrapped: &[u8]) -> Vec<bool> {
    if wrapped[0] == 0xE0 {
        return vec![first_segment_is_compressed(wrapped)];
    }
    // The 7 bytes before the first segment are the descriptor, segmentCount and uncompressedSize.
    let mut rest = &wrapped[7..];
    let mut compressed = Vec::new();
    while let Some((size, after_size)) = rest.split_first_chunk::<4>() {
        let size = usize::try_from(u32::from_le_bytes(*size)).expect("segment size");
        compressed.push(after_size[0] & 0x20 != 0);
        rest = &after_size[size..];
    }
    compressed
}

/// Data of which ZGFX removes some, but not most: Every other run of 64 bytes is noise.
fn half_noise(len: usize) -> Vec<u8> {
    let mut state = 1u32;
    (0..len)
        .map(|index| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            if (index / 64) % 2 == 0 {
                0x55
            } else {
                state.to_le_bytes()[0]
            }
        })
        .collect()
}

/// How each segment of the ClearCodec PDUs of one `drain_output()` call was sent.
///
/// Checks that the receiver decodes `expected` from each of them.
fn drain_clearcodec(
    server: &mut GraphicsPipelineServer,
    decompressor: &mut Decompressor,
    expected: &[u8],
) -> Vec<Vec<bool>> {
    let mut drained = Vec::new();
    for message in server.drain_output() {
        let wrapped = encode_vec(message.as_ref()).expect("encode DVC message");
        let mut decoded = Vec::new();
        decompressor.decompress(&wrapped, &mut decoded).expect("decompress PDU");
        let pdu = GfxPdu::decode(&mut ReadCursor::new(&decoded)).expect("decode PDU");
        if let GfxPdu::WireToSurface1(wire) = pdu {
            // oracle: spec MS-RDPEGFX §3.1.9.1.2 (uncompressed segments enter the history as well)
            assert!(wire.bitmap_data == expected, "receiver decoded other data");
            drained.push(segments_compressed(&wrapped));
        }
    }
    drained
}

/// A server with one surface, and the decompressor of a client that has received all of its output so far.
fn server_with_compression(
    mode: CompressionMode,
    budget: Option<usize>,
) -> (GraphicsPipelineServer, u16, Decompressor) {
    let mut server = GraphicsPipelineServer::with_compression(Box::new(TestHandler::new()), mode);
    server.set_compression_budget(budget);
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    server
        .process(0, &encode_pdu(&client_caps_pdu))
        .expect("process capabilities");
    let surface_id = server.create_surface(64, 64).expect("create surface");
    let mut decompressor = Decompressor::new();
    drain_clearcodec(&mut server, &mut decompressor, &[]);
    (server, surface_id, decompressor)
}

const BUDGET_TEST_DESTINATION: ExclusiveRectangle = ExclusiveRectangle {
    left: 0,
    top: 0,
    right: 16,
    bottom: 16,
};

// oracle: mutant the budget is ignored in one of the modes, or a drain starts with what the one before it left
#[rstest]
fn zgfx_budget_leaves_the_rest_of_a_drain_uncompressed_and_starts_afresh_in_the_next(
    #[values(CompressionMode::Auto, CompressionMode::Always)] mode: CompressionMode,
) {
    let (mut server, surface_id, mut decompressor) = server_with_compression(mode, Some(10_000));
    let data = half_noise(30_000);
    let queue = |server: &mut GraphicsPipelineServer| {
        server
            .send_clearcodec_frame(surface_id, BUDGET_TEST_DESTINATION, data.clone(), 42)
            .expect("queue ClearCodec frame")
    };

    queue(&mut server);
    queue(&mut server);
    let first = drain_clearcodec(&mut server, &mut decompressor, &data);
    queue(&mut server);
    let second = drain_clearcodec(&mut server, &mut decompressor, &data);

    assert_eq!(first, [[true], [false]]);
    assert_eq!(second, [[true]]);
}

// oracle: mutant the budget is checked between PDUs only, so one large PDU is compressed whole
#[test]
fn zgfx_budget_ends_compression_inside_a_large_pdu() {
    let (mut server, surface_id, mut decompressor) = server_with_compression(CompressionMode::Auto, Some(10_000));
    let data = half_noise(200_000);

    server
        .send_clearcodec_frame(surface_id, BUDGET_TEST_DESTINATION, data.clone(), 42)
        .expect("queue ClearCodec frame");

    assert_eq!(
        drain_clearcodec(&mut server, &mut decompressor, &data),
        [[true, false, false, false]]
    );
}

// oracle: mutant only the output counts, so data that shrinks to almost nothing is compressed without a limit
#[test]
fn zgfx_budget_counts_the_input_of_data_that_shrinks_to_almost_nothing() {
    let (mut server, surface_id, mut decompressor) = server_with_compression(CompressionMode::Auto, Some(10_000));
    let data = vec![0x55; 250_000];

    server
        .send_clearcodec_frame(surface_id, BUDGET_TEST_DESTINATION, data.clone(), 42)
        .expect("queue ClearCodec frame");

    // Each full segment takes 6,553 from the budget for its input.
    assert_eq!(
        drain_clearcodec(&mut server, &mut decompressor, &data),
        [[true, true, false, false]]
    );
}

// ============================================================================
// Mixed-Codec Frame Tests
// ============================================================================

/// A server whose client negotiated `caps`.
///
/// Mixed frames that carry AVC420 beside another codec need capability version
/// 10.4 or later, so the tests of the per-tile checks negotiate 10.4.
fn mixed_frame_server(caps: CapabilitySet) -> (GraphicsPipelineServer, u16) {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[caps]));
    server
        .process(0, &encode_pdu(&client_caps_pdu))
        .expect("process capabilities");
    let surface_id = server.create_surface(64, 64).expect("create surface");
    server.drain_output();
    (server, surface_id)
}

fn decode_drained_pdus(server: &mut GraphicsPipelineServer) -> Vec<GfxPdu> {
    decode_pdus(&server.drain_output())
}

fn decode_pdus(messages: &[DvcMessage]) -> Vec<GfxPdu> {
    let mut decompressor = Decompressor::new();
    messages
        .iter()
        .map(|message| {
            let encoded = encode_vec(message.as_ref()).expect("encode DVC message");
            let mut decoded = Vec::new();
            decompressor.decompress(&encoded, &mut decoded).expect("decompress PDU");
            GfxPdu::decode(&mut ReadCursor::new(&decoded)).expect("decode PDU")
        })
        .collect()
}

fn clearcodec_tile(left: u16, top: u16, right: u16, bottom: u16) -> MixedTilePayload {
    MixedTilePayload::ClearCodec {
        destination: ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        },
        bitmap_data: vec![0x00, 0x00, 0x00, 0x00],
    }
}

fn avc420_tile(region: Avc420Region) -> MixedTilePayload {
    MixedTilePayload::Avc420 {
        regions: vec![region],
        h264_data: vec![0x00, 0x00, 0x00, 0x01, 0x67],
    }
}

#[test]
fn mixed_frame_sends_each_tile_in_order_inside_one_frame() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE,
    });

    let tiles = vec![
        clearcodec_tile(0, 0, 16, 16),
        MixedTilePayload::RemoteFxProgressive {
            codec_context_id: 7,
            progressive_data: vec![0xCC, 0xC0, 0x06, 0x00, 0x00, 0x00],
        },
        avc420_tile(Avc420Region::new(16, 8, 48, 40, 22, 78)),
    ];
    let frame_id = server
        .send_mixed_frame(surface_id, tiles, 42)
        .expect("queue mixed frame");

    let pdus = decode_drained_pdus(&mut server);
    assert_eq!(pdus.len(), 5);
    let GfxPdu::StartFrame(start) = &pdus[0] else {
        panic!("expected StartFrame, got {:?}", pdus[0]);
    };
    assert_eq!(start.frame_id, frame_id);

    let GfxPdu::WireToSurface1(clearcodec) = &pdus[1] else {
        panic!("expected ClearCodec WireToSurface1");
    };
    assert_eq!(clearcodec.codec_id, Codec1Type::ClearCodec);
    assert_eq!(clearcodec.destination_rectangle.right, 16);
    assert_eq!(clearcodec.destination_rectangle.bottom, 16);

    let GfxPdu::WireToSurface2(progressive) = &pdus[2] else {
        panic!("expected Progressive WireToSurface2");
    };
    assert_eq!(progressive.codec_id, Codec2Type::RemoteFxProgressive);
    assert_eq!(progressive.codec_context_id, 7);

    let GfxPdu::WireToSurface1(avc420) = &pdus[3] else {
        panic!("expected AVC420 WireToSurface1");
    };
    assert_eq!(avc420.codec_id, Codec1Type::Avc420);
    assert_eq!(avc420.destination_rectangle.left, 16);
    assert_eq!(avc420.destination_rectangle.top, 8);
    assert_eq!(avc420.destination_rectangle.right, 48);
    assert_eq!(avc420.destination_rectangle.bottom, 40);

    let GfxPdu::EndFrame(end) = &pdus[4] else {
        panic!("expected EndFrame, got {:?}", pdus[4]);
    };
    assert_eq!(end.frame_id, frame_id);
    assert_eq!(server.frames_in_flight(), 1);
}

#[rstest]
#[case::empty_clearcodec_destination(clearcodec_tile(8, 8, 8, 16))]
#[case::clearcodec_destination_past_the_surface(clearcodec_tile(0, 0, 65, 16))]
#[case::empty_avc420_region(avc420_tile(Avc420Region::new(0, 8, 32, 8, 22, 78)))]
#[case::avc420_region_past_the_surface(avc420_tile(Avc420Region::new(0, 0, 32, 65, 22, 78)))]
#[case::avc420_tile_with_no_regions(MixedTilePayload::Avc420 {
    regions: Vec::new(),
    h264_data: vec![0x00, 0x00, 0x00, 0x01, 0x67],
})]
#[case::avc420_qp_above_51(avc420_tile(Avc420Region::new(0, 0, 32, 32, 52, 78)))]
#[case::avc420_qp_too_large_for_the_field(avc420_tile(Avc420Region::new(0, 0, 32, 32, 64, 78)))]
#[case::avc420_quality_above_100(avc420_tile(Avc420Region::new(0, 0, 32, 32, 22, 101)))]
// oracle: mutant accepting an empty list, so a fill that draws nothing is sent
#[case::a_fill_of_no_rectangles(fill_tile(&[]))]
// oracle: mutant checking only the first rectangle of a fill, so an empty one after it is sent
#[case::a_fill_with_an_empty_rectangle(fill_tile(&[(0, 0, 16, 16), (8, 8, 8, 16)]))]
// oracle: mutant checking only the first rectangle of a fill, so one past the surface after it is sent
#[case::a_fill_past_the_surface(fill_tile(&[(0, 0, 16, 16), (0, 0, 65, 16)]))]
fn mixed_frame_rejects_invalid_tiles_without_queueing(#[case] bad_tile: MixedTilePayload) {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE,
    });
    let tiles = vec![clearcodec_tile(0, 0, 16, 16), bad_tile];

    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// A fill of `rectangles`, each given as left, top, right and bottom.
fn fill_tile(rectangles: &[(u16, u16, u16, u16)]) -> MixedTilePayload {
    MixedTilePayload::SolidFill {
        fill_pixel: FILL_COLOR,
        rectangles: rectangles
            .iter()
            .map(|&(left, top, right, bottom)| ExclusiveRectangle {
                left,
                top,
                right,
                bottom,
            })
            .collect(),
    }
}

fn surface_copy(source_surface_id: u16, right: u16, x: u16) -> MixedTilePayload {
    MixedTilePayload::SurfaceCopy {
        source_surface_id,
        source_rectangle: ExclusiveRectangle {
            left: 0,
            top: 0,
            right,
            bottom: 16,
        },
        destination_points: vec![Point { x, y: 8 }],
    }
}

/// Catches a tile sent to another part's surface, and parts sent as frames of their own.
// oracle: spec MS-RDPEGFX §3.3.5.12 (one RDPGFX_END_FRAME_PDU composites every updated mapped surface and is acknowledged once)
// oracle: spec MS-RDPEGFX §2.2.2.5 (the fields of the copy)
#[test]
fn mixed_frame_on_two_surfaces_decodes_on_one_and_copies_to_the_other() {
    let (mut server, desktop) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE,
    });
    let video = server.create_surface(32, 16).expect("create surface");
    server.drain_output();

    let parts = vec![
        SurfaceTiles {
            surface_id: video,
            tiles: vec![avc420_tile(Avc420Region::new(0, 0, 32, 16, 22, 78))],
        },
        SurfaceTiles {
            surface_id: desktop,
            tiles: vec![surface_copy(video, 32, 20), clearcodec_tile(0, 0, 16, 16)],
        },
    ];
    let frame_id = server
        .send_mixed_frame_on_surfaces(parts, 42)
        .expect("queue mixed frame");

    let pdus = decode_drained_pdus(&mut server);
    let [
        GfxPdu::StartFrame(start),
        GfxPdu::WireToSurface1(picture),
        GfxPdu::SurfaceToSurface(copy),
        GfxPdu::WireToSurface1(tile),
        GfxPdu::EndFrame(end),
    ] = pdus.as_slice()
    else {
        panic!("unexpected frame: {pdus:?}");
    };
    assert_eq!((start.frame_id, end.frame_id), (frame_id, frame_id));
    assert_eq!((picture.surface_id, picture.codec_id), (video, Codec1Type::Avc420));
    assert_eq!((copy.source_surface_id, copy.destination_surface_id), (video, desktop));
    assert_eq!(copy.source_rectangle.right, 32);
    assert_eq!(copy.destination_points, [Point { x: 20, y: 8 }]);
    assert_eq!((tile.surface_id, tile.codec_id), (desktop, Codec1Type::ClearCodec));
    assert_eq!(server.frames_in_flight(), 1);
}

#[rstest]
// oracle: spec MS-RDPEGFX §3.2.5.1 (the target surface of an RDPGFX_WIRE_TO_SURFACE_PDU_1 MUST exist on the client)
#[case::a_surface_that_does_not_exist(|_: u16| vec![SurfaceTiles { surface_id: 999, tiles: vec![clearcodec_tile(0, 0, 16, 16)] }])]
// oracle: spec MS-RDPEGFX §3.2.5.5 (the source surface of an RDPGFX_SURFACE_TO_SURFACE_PDU MUST exist on the client)
#[case::a_copy_from_a_surface_that_does_not_exist(|desktop: u16| vec![SurfaceTiles { surface_id: desktop, tiles: vec![surface_copy(999, 16, 0)] }])]
// oracle: mutant accepting an empty source rectangle, so a copy of no pixels is sent
#[case::a_copy_of_nothing(|desktop: u16| vec![SurfaceTiles { surface_id: desktop, tiles: vec![surface_copy(desktop, 0, 0)] }])]
// oracle: mutant accepting an empty list of points, so a copy to nowhere is sent
#[case::a_copy_to_no_points(|desktop: u16| vec![SurfaceTiles { surface_id: desktop, tiles: vec![MixedTilePayload::SurfaceCopy {
    source_surface_id: desktop,
    source_rectangle: ExclusiveRectangle { left: 0, top: 0, right: 16, bottom: 16 },
    destination_points: Vec::new(),
}] }])]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceToSurface fails the command when is_rect_valid fails rectSrc, which isn't within the source surface)
#[case::a_copy_past_the_source(|desktop: u16| vec![SurfaceTiles { surface_id: desktop, tiles: vec![surface_copy(desktop, 65, 0)] }])]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceToSurface fails the command when the copy at a destination point isn't within the destination surface)
#[case::a_copy_past_the_destination(|desktop: u16| vec![SurfaceTiles { surface_id: desktop, tiles: vec![surface_copy(desktop, 32, 33)] }])]
fn mixed_frame_on_surfaces_rejects_a_bad_part_without_queueing(#[case] bad_part: fn(u16) -> Vec<SurfaceTiles>) {
    let (mut server, desktop) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE,
    });
    let mut parts = vec![SurfaceTiles {
        surface_id: desktop,
        tiles: vec![clearcodec_tile(0, 0, 16, 16)],
    }];
    parts.extend(bad_part(desktop));

    assert!(server.send_mixed_frame_on_surfaces(parts, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// Catches an empty part whose surface is looked up all the same.
// oracle: mutant refusing the whole frame because one of its parts has no tiles
#[test]
fn a_part_without_tiles_is_left_out_of_a_mixed_frame() {
    let (mut server, desktop) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE,
    });
    let empty = |surface_id| SurfaceTiles {
        surface_id,
        tiles: Vec::new(),
    };
    let drawn = SurfaceTiles {
        surface_id: desktop,
        tiles: vec![clearcodec_tile(0, 0, 16, 16)],
    };

    let sent = server.send_mixed_frame_on_surfaces(vec![empty(999), drawn, empty(desktop)], 42);

    assert!(sent.is_some());
    let pdus = decode_drained_pdus(&mut server);
    let [GfxPdu::StartFrame(_), GfxPdu::WireToSurface1(tile), GfxPdu::EndFrame(_)] = pdus.as_slice() else {
        panic!("unexpected frame: {pdus:?}");
    };
    assert_eq!(tile.surface_id, desktop);
}

// oracle: mutant queueing a frame that draws nothing
#[test]
fn a_mixed_frame_without_any_tiles_is_not_sent() {
    let (mut server, desktop) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE,
    });
    let empty = SurfaceTiles {
        surface_id: desktop,
        tiles: Vec::new(),
    };

    for parts in [Vec::new(), vec![empty]] {
        assert!(server.send_mixed_frame_on_surfaces(parts, 42).is_none());
        assert!(!server.has_pending_output());
        assert_eq!(server.frames_in_flight(), 0);
    }
}

// oracle: spec MS-RDPEGFX §2.2.3.7 (the restriction is on codecs, and an RDPGFX_SURFACE_TO_SURFACE_PDU has none)
#[test]
fn a_surface_copy_beside_avc420_is_no_codec_mix() {
    let (mut server, desktop) = mixed_frame_server(CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    });
    let tiles = vec![
        avc420_tile(Avc420Region::new(0, 0, 32, 16, 22, 78)),
        surface_copy(desktop, 16, 40),
    ];

    assert!(server.send_mixed_frame(desktop, tiles, 42).is_some());
}

/// Catches a fill counted as a codec of its own, and one sent out of its place among the tiles.
// oracle: spec MS-RDPEGFX §2.2.3.7 (the restriction is on codecs, and an RDPGFX_SOLIDFILL_PDU has none)
// oracle: spec MS-RDPEGFX §2.2.2.4 (the fields of the fill)
#[test]
fn a_solid_fill_beside_avc420_is_no_codec_mix_and_keeps_its_place() {
    let (mut server, desktop) = mixed_frame_server(CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    });
    let tiles = vec![
        avc420_tile(Avc420Region::new(0, 0, 32, 16, 22, 78)),
        fill_tile(&[(0, 16, 64, 32), (32, 0, 64, 16)]),
        surface_copy(desktop, 16, 40),
    ];

    let frame_id = server.send_mixed_frame(desktop, tiles, 42).expect("queue mixed frame");

    let pdus = decode_drained_pdus(&mut server);
    let [
        GfxPdu::StartFrame(start),
        GfxPdu::WireToSurface1(_),
        GfxPdu::SolidFill(fill),
        GfxPdu::SurfaceToSurface(_),
        GfxPdu::EndFrame(end),
    ] = pdus.as_slice()
    else {
        panic!("unexpected frame: {pdus:?}");
    };
    assert_eq!((start.frame_id, end.frame_id), (frame_id, frame_id));
    assert_eq!((fill.surface_id, &fill.fill_pixel), (desktop, &FILL_COLOR));
    let bounds: Vec<_> = fill
        .rectangles
        .iter()
        .map(|rect| (rect.left, rect.top, rect.right, rect.bottom))
        .collect();
    assert_eq!(bounds, [(0, 16, 64, 32), (32, 0, 64, 16)]);
    assert_eq!(server.frames_in_flight(), 1);
}

/// Catches the codecs being compared within each part only.
// oracle: spec MS-RDPEGFX §2.2.3.7 (a client has to take AVC420 and another codec in one frame from version 10.4)
#[test]
fn mixed_frame_on_surfaces_rejects_avc420_on_one_and_another_codec_on_the_other_below_10_4() {
    let (mut server, desktop) = mixed_frame_server(CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    });
    let video = server.create_surface(32, 16).expect("create surface");
    server.drain_output();
    let video_part = || SurfaceTiles {
        surface_id: video,
        tiles: vec![avc420_tile(Avc420Region::new(0, 0, 32, 16, 22, 78))],
    };
    let desktop_part = || SurfaceTiles {
        surface_id: desktop,
        tiles: vec![clearcodec_tile(0, 0, 16, 16)],
    };

    for parts in [vec![video_part(), desktop_part()], vec![desktop_part(), video_part()]] {
        assert!(server.send_mixed_frame_on_surfaces(parts, 42).is_none());
        assert!(!server.has_pending_output());
        assert_eq!(server.frames_in_flight(), 0);
    }
    // Each part alone is one codec.
    assert!(server.send_mixed_frame_on_surfaces(vec![video_part()], 42).is_some());
}

#[test]
fn mixed_frame_rejects_avc420_tiles_when_avc_is_disabled() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::AVC_DISABLED,
    });
    assert!(!server.supports_avc420());

    let tiles = vec![
        clearcodec_tile(0, 0, 16, 16),
        avc420_tile(Avc420Region::new(0, 0, 32, 32, 22, 78)),
    ];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);

    // With no other codec in the frame the codec mix rule is out of the way, so
    // the AVC420 support check is what refuses it.
    let tiles = vec![avc420_tile(Avc420Region::new(0, 0, 32, 32, 22, 78))];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);

    let tiles = vec![clearcodec_tile(0, 0, 16, 16)];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_some());
}

#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT })]
#[case::v8_1_with_avc420(CapabilitySet::V8_1 {
    flags: CapabilitiesV81Flags::SMALL_CACHE
        .union(CapabilitiesV81Flags::AVC420_ENABLED)
        .union(CapabilitiesV81Flags::THIN_CLIENT),
})]
fn a_thinclient_client_is_not_sent_a_progressive_frame(#[case] client_caps: CapabilitySet) {
    let (mut server, surface_id) = mixed_frame_server(client_caps);

    let sent = server.send_remotefx_progressive_frame(surface_id, 1, vec![0; 4], 0);

    // oracle: spec MS-RDPEGFX §2.2.3.1 (RDPGFX_CAPS_FLAG_THINCLIENT indicates that the RemoteFX Codec MUST be used in place of the RemoteFX Progressive Codec)
    // oracle: spec MS-RDPEGFX §2.2.3.2 (RDPGFX_CAPSET_VERSION81 takes the definition of RDPGFX_CAPS_FLAG_THINCLIENT from §2.2.3.1)
    let pdus = decode_drained_pdus(&mut server);
    assert!(
        !pdus.iter().any(is_progressive_data),
        "expected no Progressive data, got {pdus:?}"
    );
    // oracle: mutant reporting a frame, or tracking one, for data that isn't sent
    assert!(sent.is_none());
    assert_eq!(server.frames_in_flight(), 0);
    // oracle: mutant reporting Progressive as available to a client the senders refuse it to
    assert!(!server.supports_remotefx_progressive());
}

#[test]
fn a_thinclient_client_is_not_sent_a_progressive_tile_in_a_mixed_frame() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::THIN_CLIENT,
    });
    let tiles = vec![
        clearcodec_tile(0, 0, 16, 16),
        MixedTilePayload::RemoteFxProgressive {
            codec_context_id: 1,
            progressive_data: vec![0; 4],
        },
    ];

    let sent = server.send_mixed_frame(surface_id, tiles, 0);

    // oracle: spec MS-RDPEGFX §2.2.3.1 (RDPGFX_CAPS_FLAG_THINCLIENT indicates that the RemoteFX Codec MUST be used in place of the RemoteFX Progressive Codec)
    let pdus = decode_drained_pdus(&mut server);
    assert!(
        !pdus.iter().any(is_progressive_data),
        "expected no Progressive data, got {pdus:?}"
    );
    // oracle: mutant queuing the frame without its Progressive tile, or tracking a frame that isn't sent
    assert!(sent.is_none());
    assert_eq!(server.frames_in_flight(), 0);

    // oracle: mutant refusing every mixed frame for such a client, not only one with a Progressive tile
    let tiles = vec![clearcodec_tile(0, 0, 16, 16)];
    assert!(server.send_mixed_frame(surface_id, tiles, 0).is_some());
}

// Each case is a client that may be sent Progressive, so it catches a guard that withholds it from more clients than
// RDPGFX_CAPS_FLAG_THINCLIENT covers.
#[rstest]
// oracle: mutant withholding Progressive from every 8.0 client
#[case::v8_small_cache(
    vec![CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE }],
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
)]
// oracle: mutant withholding Progressive from every 8.1 client
#[case::v8_1_small_cache_avc420(
    vec![CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE.union(CapabilitiesV81Flags::AVC420_ENABLED) }],
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE.union(CapabilitiesV81Flags::AVC420_ENABLED) },
)]
// oracle: mutant withholding Progressive from every 10.1 client
#[case::v10_1(vec![CapabilitySet::V10_1], CapabilitySet::V10_1)]
// oracle: mutant treating RDPGFX_CAPS_FLAG_AVC_THINCLIENT, a preference for AVC in YUV444 mode (MS-RDPEGFX §2.2.3.6), as THINCLIENT
#[case::v10_3_avc_thinclient(
    vec![CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT }],
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT },
)]
// oracle: mutant treating RDPGFX_CAPS_FLAG_AVC_THINCLIENT, a preference for AVC in YUV444 mode (MS-RDPEGFX §2.2.3.6), as THINCLIENT
#[case::v10_4_avc_thinclient(
    vec![CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_THIN_CLIENT }],
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_THIN_CLIENT },
)]
// oracle: mutant treating RDPGFX_CAPS_FLAG_AVC_THINCLIENT, a preference for AVC in YUV444 mode (MS-RDPEGFX §2.2.3.6), as THINCLIENT
#[case::v10_7_avc_thinclient(
    vec![CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_THIN_CLIENT }],
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_THIN_CLIENT },
)]
// oracle: mutant reading THINCLIENT from a set that isn't confirmed (RDPGFX_CAPSET_VERSION10 has no such flag, MS-RDPEGFX §2.2.3.3)
#[case::v8_1_thinclient_beside_a_confirmed_v10(
    vec![
        CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT },
        CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() },
    ],
    CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() },
)]
fn progressive_stays_available_without_thinclient_at_8_0_or_8_1(
    #[case] client_caps: Vec<CapabilitySet>,
    #[case] confirmed: CapabilitySet,
) {
    // The server offers AVC_THINCLIENT, so the confirm keeps it where the client sets it.
    let handler = PreferredCapsHandler(vec![
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_THIN_CLIENT,
        },
        CapabilitySet::V10_4 {
            flags: CapabilitiesV104Flags::AVC_THIN_CLIENT,
        },
        CapabilitySet::V10_3 {
            flags: CapabilitiesV103Flags::AVC_THIN_CLIENT,
        },
        CapabilitySet::V10_1,
        CapabilitySet::V10 {
            flags: CapabilitiesV10Flags::empty(),
        },
        CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
        },
        CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        },
    ]);
    let mut server = GraphicsPipelineServer::new(Box::new(handler));
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&client_caps));
    server
        .process(0, &encode_pdu(&advertise))
        .expect("process capabilities");
    let surface_id = server.create_surface(64, 64).expect("create surface");

    // oracle: spec MS-RDPEGFX §3.2.5.19 (the server confirms the highest capability set it supports from the advertisement)
    // oracle: mutant dropping a flag both sides offer, which would leave the AVC_THINCLIENT rows unable to catch their faults
    assert_eq!(server.negotiated_capabilities(), Some(&confirmed));
    assert!(server.supports_remotefx_progressive());
    assert!(
        server
            .send_remotefx_progressive_frame(surface_id, 1, vec![0; 4], 0)
            .is_some()
    );
}

fn is_progressive_data(pdu: &GfxPdu) -> bool {
    matches!(pdu, GfxPdu::WireToSurface2(wire) if matches!(wire.codec_id, Codec2Type::RemoteFxProgressive))
}

/// MS-RDPEGFX 2.2.3.7 promises AVC420 in the same frame as other codecs only from
/// capability version 10.4, so an earlier client gets no such frame. Each case
/// allows AVC420, so it's refused for the reason under test and not because AVC is
/// off.
#[rstest]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED })]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE })]
#[case::v10_1(CapabilitySet::V10_1)]
#[case::v10_2(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE })]
#[case::v10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() })]
fn mixed_frame_with_avc420_and_another_codec_is_refused_before_10_4(#[case] caps: CapabilitySet) {
    let (mut server, surface_id) = mixed_frame_server(caps);
    assert!(server.supports_avc420());

    let tiles = vec![
        clearcodec_tile(0, 0, 16, 16),
        avc420_tile(Avc420Region::new(0, 0, 32, 32, 22, 78)),
    ];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// From capability version 10.4 the same mix is queued.
#[test]
fn mixed_frame_with_avc420_and_another_codec_is_allowed_at_10_4() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::empty(),
    });
    let tiles = vec![
        clearcodec_tile(0, 0, 16, 16),
        avc420_tile(Avc420Region::new(0, 0, 32, 32, 22, 78)),
    ];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_some());
}

/// The promise is about AVC420 beside another codec, so tiles that are all AVC420,
/// or none of them AVC420, are not held to it on an earlier version.
#[rstest]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED })]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE })]
#[case::v10_1(CapabilitySet::V10_1)]
#[case::v10_2(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE })]
#[case::v10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() })]
fn mixed_frame_without_a_codec_mix_is_allowed_before_10_4(#[case] caps: CapabilitySet) {
    let (mut server, surface_id) = mixed_frame_server(caps.clone());
    let tiles = vec![
        avc420_tile(Avc420Region::new(0, 0, 32, 32, 22, 78)),
        avc420_tile(Avc420Region::new(32, 32, 64, 64, 22, 78)),
    ];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_some());

    let (mut server, surface_id) = mixed_frame_server(caps);
    let tiles = vec![clearcodec_tile(0, 0, 16, 16)];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_some());
}

/// What the server reports for `caps`, after checking that it confirmed exactly them.
fn negotiated_avc420_in_mixed_frames(caps: CapabilitySet) -> bool {
    let (server, _surface_id) = mixed_frame_server(caps.clone());
    assert_eq!(server.negotiated_capabilities(), Some(&caps));

    server.codec_capabilities().avc420_in_mixed_frames
}

#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED })]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_1(CapabilitySet::V10_1)]
#[case::v10_2(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() })]
fn avc420_is_not_promised_beside_other_codecs_before_10_4(#[case] caps: CapabilitySet) {
    assert!(!negotiated_avc420_in_mixed_frames(caps));
}

#[rstest]
#[case::v10_4(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_5(CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6(CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6_err(CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_7(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() })]
fn avc420_is_promised_beside_other_codecs_from_10_4(#[case] caps: CapabilitySet) {
    assert!(negotiated_avc420_in_mixed_frames(caps));
}

#[rstest]
#[case::v10_4(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_DISABLED })]
#[case::v10_5(CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::AVC_DISABLED })]
#[case::v10_6(CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::AVC_DISABLED })]
#[case::v10_6_err(CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::AVC_DISABLED })]
#[case::v10_7(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_DISABLED })]
fn avc420_is_not_promised_beside_other_codecs_when_the_client_disabled_avc(#[case] caps: CapabilitySet) {
    assert!(!negotiated_avc420_in_mixed_frames(caps));
}

/// A handler that prefers exactly the capability set it is given, so every flag the client advertises reaches the
/// confirm.
struct ExactSetHandler(CapabilitySet);

impl GraphicsPipelineHandler for ExactSetHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, _negotiated: &CapabilitySet) {}

    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        vec![self.0.clone()]
    }
}

/// What the server reports as a small cache, after checking that it confirmed exactly `caps`.
fn small_cache_after_confirming(caps: CapabilitySet) -> bool {
    let mut server = GraphicsPipelineServer::new(Box::new(ExactSetHandler(caps.clone())));
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(core::slice::from_ref(&caps)));
    server
        .process(0, &encode_pdu(&advertise))
        .expect("process capabilities");
    assert_eq!(server.negotiated_capabilities(), Some(&caps));

    server.codec_capabilities().small_cache
}

// oracle: spec MS-RDPEGFX §2.2.3.6 (selection of the RDPGFX_CAPSET_VERSION103 capability set implies that the bitmap cache MUST be constrained to 16MB in size)
// oracle: spec MS-RDPEGFX §3.3.1.4 (the size of the bitmap cache is constrained to 16MB in size when the RDPGFX_CAPSET_VERSION103 structure is encapsulated in the RDPGFX_CAPS_CONFIRM_PDU message)
#[rstest]
#[case::no_flags(CapabilitiesV103Flags::empty())]
#[case::avc_disabled(CapabilitiesV103Flags::AVC_DISABLED)]
#[case::avc_thin_client(CapabilitiesV103Flags::AVC_THIN_CLIENT)]
fn version_10_3_is_reported_as_a_small_cache_whatever_its_flags(#[case] flags: CapabilitiesV103Flags) {
    assert!(small_cache_after_confirming(CapabilitySet::V10_3 { flags }));
}

// oracle: spec MS-RDPEGFX §2.2.3.1 (if neither the RDPGFX_CAPS_FLAG_THINCLIENT nor the RDPGFX_CAPS_FLAG_SMALL_CACHE capability flag is specified, then the bitmap cache size is assumed to be 100 MB in size, if it is used)
// oracle: spec MS-RDPEGFX §2.2.3.2 (if neither the RDPGFX_CAPS_FLAG_THINCLIENT nor the RDPGFX_CAPS_FLAG_SMALL_CACHE capability flag is specified, the bitmap cache size is assumed to be 100 MB in size, if it is used)
#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::empty() })]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_1(CapabilitySet::V10_1)]
#[case::v10_2(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_4(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() })]
// oracle: spec MS-RDPEGFX §2.2.3.6 (RDPGFX_CAPS_FLAG_AVC_THINCLIENT indicates that the client prefers the MPEG-4 AVC/H.264 Codec in YUV444 mode, and says nothing about the bitmap cache)
#[case::v10_4_with_avc_thin_client(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_THIN_CLIENT })]
#[case::v10_5(CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6(CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6_err(CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_7(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() })]
// oracle: spec MS-RDPEGFX §2.2.3.6 (RDPGFX_CAPS_FLAG_AVC_THINCLIENT indicates that the client prefers the MPEG-4 AVC/H.264 Codec in YUV444 mode, and says nothing about the bitmap cache)
#[case::v10_7_with_avc_thin_client(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_THIN_CLIENT })]
fn the_other_versions_without_the_flag_are_not_reported_as_a_small_cache(#[case] caps: CapabilitySet) {
    assert!(!small_cache_after_confirming(caps));
}

fn avc444_tile(
    v2: bool,
    encoding: Encoding,
    stream1_regions: Vec<Avc420Region>,
    stream2_regions: Option<Vec<Avc420Region>>,
) -> MixedTilePayload {
    let stream1_data = vec![0x00, 0x00, 0x00, 0x01, 0x67];
    let stream2 = stream2_regions.map(|regions| Avc444SubStream {
        regions,
        data: vec![0x00, 0x00, 0x00, 0x01, 0x68],
    });
    let tile = Avc444Tile {
        encoding,
        stream1_regions,
        stream1_data,
        stream2,
    };
    if v2 {
        MixedTilePayload::Avc444v2(tile)
    } else {
        MixedTilePayload::Avc444(tile)
    }
}

fn avc444_region() -> Vec<Avc420Region> {
    vec![Avc420Region::new(0, 0, 32, 32, 22, 78)]
}

/// A server whose client negotiated 10.4, where an AVC tile may share a frame with another codec.
fn server_at_10_4() -> (GraphicsPipelineServer, u16) {
    mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::empty(),
    })
}

#[rstest]
fn mixed_frame_carries_avc444_tiles_next_to_clearcodec(
    #[values(false, true)] v2: bool,
    #[values(Encoding::LUMA_AND_CHROMA, Encoding::LUMA, Encoding::CHROMA)] encoding: Encoding,
) {
    use ironrdp_graphics::clearcodec::{ClearCodecDecoder, ClearCodecEncoder};

    let pixels: Vec<u8> = (0..=u8::MAX)
        .flat_map(|i| [0x10 ^ i, 0x20 ^ i, 0x30 ^ i, 0xFF])
        .collect();
    let clearcodec_data = ClearCodecEncoder::new().encode(&pixels, 16, 16);

    let (mut server, surface_id) = server_at_10_4();
    let stream2_regions =
        (encoding == Encoding::LUMA_AND_CHROMA).then(|| vec![Avc420Region::new(16, 8, 64, 48, 24, 76)]);

    let tiles = vec![
        avc444_tile(v2, encoding, avc444_region(), stream2_regions),
        MixedTilePayload::ClearCodec {
            destination: ExclusiveRectangle {
                left: 48,
                top: 48,
                right: 64,
                bottom: 64,
            },
            bitmap_data: clearcodec_data,
        },
    ];
    server
        .send_mixed_frame(surface_id, tiles, 42)
        .expect("queue mixed frame");

    let pdus = decode_drained_pdus(&mut server);
    assert_eq!(pdus.len(), 4);
    assert!(matches!(pdus[0], GfxPdu::StartFrame(_)));
    assert!(matches!(pdus[3], GfxPdu::EndFrame(_)));

    let GfxPdu::WireToSurface1(avc444) = &pdus[1] else {
        panic!("expected AVC444 WireToSurface1");
    };
    let expected_codec = if v2 { Codec1Type::Avc444v2 } else { Codec1Type::Avc444 };
    assert_eq!(avc444.codec_id, expected_codec);

    let stream = Avc444BitmapStream::decode(&mut ReadCursor::new(&avc444.bitmap_data)).expect("decode AVC444");
    assert_eq!(stream.encoding, encoding);
    assert_eq!(stream.stream1.rectangles[0].right, 32);
    assert_eq!(stream.stream1.rectangles[0].bottom, 32);
    if encoding == Encoding::LUMA_AND_CHROMA {
        let stream2 = stream.stream2.expect("second sub-stream");
        assert_eq!(stream2.rectangles[0].left, 16);
        assert_eq!(stream2.rectangles[0].bottom, 48);
        // destRect is the bounding box of both sub-streams.
        assert_eq!(avc444.destination_rectangle.right, 64);
        assert_eq!(avc444.destination_rectangle.bottom, 48);
    } else {
        assert!(stream.stream2.is_none());
        assert_eq!(avc444.destination_rectangle.right, 32);
        assert_eq!(avc444.destination_rectangle.bottom, 32);
    }

    let GfxPdu::WireToSurface1(clearcodec) = &pdus[2] else {
        panic!("expected ClearCodec WireToSurface1");
    };
    assert_eq!(clearcodec.codec_id, Codec1Type::ClearCodec);
    let decoded = ClearCodecDecoder::new()
        .decode(&clearcodec.bitmap_data, 16, 16)
        .expect("decode ClearCodec tile");
    assert_eq!(decoded.len(), 16 * 16 * 4);
}

#[rstest]
#[case::lc0_without_a_second_sub_stream(avc444_tile(false, Encoding::LUMA_AND_CHROMA, avc444_region(), None))]
#[case::lc1_with_a_second_sub_stream(avc444_tile(true, Encoding::LUMA, avc444_region(), Some(avc444_region())))]
#[case::lc2_with_a_second_sub_stream(avc444_tile(false, Encoding::CHROMA, avc444_region(), Some(avc444_region())))]
#[case::lc3(avc444_tile(true, Encoding::from_bits_retain(3), avc444_region(), None))]
#[case::second_sub_stream_region_past_the_surface(avc444_tile(
    true,
    Encoding::LUMA_AND_CHROMA,
    avc444_region(),
    Some(vec![Avc420Region::new(0, 0, 80, 32, 22, 78)]),
))]
#[case::degenerate_first_sub_stream_region(avc444_tile(
    false,
    Encoding::LUMA,
    vec![Avc420Region::new(4, 4, 4, 32, 22, 78)],
    None,
))]
#[case::no_first_sub_stream_regions(avc444_tile(false, Encoding::LUMA, Vec::new(), None))]
#[case::no_second_sub_stream_regions(avc444_tile(true, Encoding::LUMA_AND_CHROMA, avc444_region(), Some(Vec::new())))]
#[case::qp_above_51_in_the_second_sub_stream(avc444_tile(
    false,
    Encoding::LUMA_AND_CHROMA,
    avc444_region(),
    Some(vec![Avc420Region::new(0, 0, 32, 32, 52, 78)]),
))]
#[case::quality_above_100_in_the_first_sub_stream(avc444_tile(
    false,
    Encoding::LUMA,
    vec![Avc420Region::new(0, 0, 32, 32, 22, 101)],
    None,
))]
fn mixed_frame_rejects_invalid_avc444_tiles_without_queueing(#[case] bad_tile: MixedTilePayload) {
    let (mut server, surface_id) = server_at_10_4();
    let tiles = vec![clearcodec_tile(0, 0, 16, 16), bad_tile];

    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

#[test]
fn mixed_frame_rejects_avc444_tiles_without_avc444_support() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    });
    assert!(server.supports_avc420());
    assert!(!server.supports_avc444());

    let tiles = vec![avc444_tile(true, Encoding::LUMA, avc444_region(), None)];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// MS-RDPEGFX 2.2.3.7 promises no version at which AVC444 decodes next to other codecs, so
/// the mixed path holds it to the 10.4 floor it applies to AVC420. Each case allows AVC444
/// and AVC420, so the refusal is for the version and not because AVC is off.
#[rstest]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE })]
#[case::v10_1(CapabilitySet::V10_1)]
#[case::v10_2(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE })]
#[case::v10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() })]
fn mixed_frame_with_avc444_and_another_codec_is_refused_before_10_4(
    #[case] caps: CapabilitySet,
    #[values(false, true)] v2: bool,
) {
    for other_tile in [
        clearcodec_tile(48, 48, 64, 64),
        avc420_tile(Avc420Region::new(32, 32, 64, 64, 22, 78)),
    ] {
        let (mut server, surface_id) = mixed_frame_server(caps.clone());
        assert!(server.supports_avc444());
        assert!(server.supports_avc420());

        let tiles = vec![avc444_tile(v2, Encoding::LUMA, avc444_region(), None), other_tile];
        assert!(server.send_mixed_frame(surface_id, tiles, 42).is_none());
        assert!(!server.has_pending_output());
        assert_eq!(server.frames_in_flight(), 0);
    }
}

/// Tiles that all use one codec are no mix, so on an earlier version a frame of AVC444 tiles
/// is queued.
#[test]
fn mixed_frame_of_avc444_tiles_alone_is_allowed_before_10_4() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    });
    let tiles = vec![
        avc444_tile(false, Encoding::LUMA, avc444_region(), None),
        avc444_tile(
            true,
            Encoding::LUMA,
            vec![Avc420Region::new(32, 32, 64, 64, 22, 78)],
            None,
        ),
    ];
    assert!(server.send_mixed_frame(surface_id, tiles, 42).is_some());
}

// ============================================================================
// Planar Frame Tests
// ============================================================================

#[test]
fn avc444v2_submission_preserves_typed_rejections() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    assert_eq!(server.avc444_submission_state(0), Err(FrameSubmissionError::NotReady));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::empty(),
    }]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    server.drain_output();
    let regions = vec![Avc420Region::full_frame(64, 64, 22)];
    assert_eq!(
        server.try_send_avc444v2_frame(surface, Encoding::LUMA_AND_CHROMA, &[1], &regions, None, None, 1),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
    assert_eq!(server.avc444_submission_state(surface), Ok(()));
    assert_eq!(
        server.avc444_submission_state(u16::MAX),
        Err(FrameSubmissionError::UnknownSurface { surface_id: u16::MAX })
    );
    server.set_max_frames_in_flight(1);
    assert!(
        server
            .try_send_avc444v2_frame(surface, Encoding::LUMA, &[1], &regions, None, None, 2)
            .is_ok()
    );
    server.drain_output();
    assert!(matches!(
        server.try_send_avc444v2_frame(surface, Encoding::LUMA, &[2], &regions, None, None, 3),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    ));
    assert_eq!(
        server.avc444_submission_state(surface),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
    assert!(!server.has_pending_output());
}

#[test]
fn test_planar_frame_round_trip() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // V10 client with AVC disabled: Planar remains usable.
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::AVC_DISABLED,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    assert!(server.is_ready());
    assert!(!server.supports_avc420());
    assert!(!server.supports_avc444());

    let surface_id = server
        .create_surface_with_format(1280, 720, PixelFormat::ARgb)
        .expect("surface creation failed");
    server.drain_output();

    let planar_data = [0x20, 0x00, 0x01, 0x02];
    let frame_id = server
        .send_planar_frame(surface_id, &planar_data, 1280, 720, 42)
        .expect("Planar frame should be queued");

    let output = server.drain_output();
    assert_eq!(output.len(), 3);

    let mut decompressor = Decompressor::new();
    let mut pdus = Vec::with_capacity(output.len());
    for message in output {
        let encoded = encode_vec(message.as_ref()).expect("encode should succeed");
        let mut decoded = Vec::new();
        decompressor
            .decompress(&encoded, &mut decoded)
            .expect("ZGFX decode should succeed");
        let mut cursor = ReadCursor::new(&decoded);
        pdus.push(GfxPdu::decode(&mut cursor).expect("PDU decode should succeed"));
    }

    match pdus.as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::WireToSurface1(wire),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(start.frame_id, frame_id);
            assert_eq!(wire.surface_id, surface_id);
            assert_eq!(wire.codec_id, Codec1Type::Planar);
            assert_eq!(wire.pixel_format, PixelFormat::ARgb);
            assert_eq!(wire.destination_rectangle.left, 0);
            assert_eq!(wire.destination_rectangle.top, 0);
            assert_eq!(wire.destination_rectangle.right, 1280);
            assert_eq!(wire.destination_rectangle.bottom, 720);
            assert_eq!(wire.bitmap_data, planar_data);
            assert_eq!(end.frame_id, frame_id);
        }
        pdus => panic!("expected StartFrame, WireToSurface1, EndFrame; got {pdus:?}"),
    }
}

#[test]
fn test_planar_frame_rejects_oversized_destination() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::AVC_DISABLED,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    let surface_id = server.create_surface(1280, 720).expect("surface creation failed");
    server.drain_output();

    assert_eq!(server.frames_in_flight(), 0);
    assert!(server.send_planar_frame(surface_id, &[0x20], 1281, 720, 42).is_none());
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

const PLANAR_REGION: ExclusiveRectangle = ExclusiveRectangle {
    left: 5,
    top: 3,
    right: 8,
    bottom: 5,
};

/// An `RDP6_BITMAP_STREAM` (MS-RDPEGDI 2.2.2.5.1) of a 3x2 bitmap, the size of `PLANAR_REGION`.
fn planar_stream_3x2() -> Vec<u8> {
    // The FormatHeader sets NA (no alpha plane), CLL 0 (ARGB) and no RLE, so three raw planes and a pad byte follow.
    let mut stream = vec![0x20];
    stream.extend([0x11; 6]); // Red plane
    stream.extend([0x22; 6]); // Green plane
    stream.extend([0x33; 6]); // Blue plane
    stream.push(0); // Pad
    stream
}

fn planar_server() -> (GraphicsPipelineServer, u16) {
    mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    })
}

// oracle: spec MS-RDPEGFX §2.2.2.1 (destRect specifies the target point to copy the decoded bitmap to and the dimensions of the bitmap data)
// oracle: spec MS-RDPEGFX §3.2.5.1 (an RDPGFX_WIRE_TO_SURFACE_PDU_1 MUST be part of a logical frame delineated by RDPGFX_START_FRAME_PDU and RDPGFX_END_FRAME_PDU)
// oracle: spec MS-RDPEGFX §2.2.2.12 (the frameId of RDPGFX_END_FRAME_PDU is the ID assigned to the frame in RDPGFX_START_FRAME_PDU)
#[rstest]
// oracle: spec MS-RDPEGFX §2.2.3.1 (RDPGFX_CAPSET_VERSION8 has no flag for H.264 or Planar)
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() })]
// oracle: spec MS-RDPEGFX §2.2.3.1 (RDPGFX_CAPS_FLAG_THINCLIENT constrains the bitmap cache and replaces RemoteFX Progressive, not Planar)
#[case::v8_thin_client(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT })]
// oracle: spec MS-RDPEGFX §2.2.3.3 (RDPGFX_CAPS_FLAG_AVC_DISABLED concerns only the MPEG-4 AVC/H.264 Codec)
#[case::v10_avc_disabled(CapabilitySet::V10 { flags: CapabilitiesV10Flags::AVC_DISABLED })]
fn a_planar_region_is_sent_at_its_rectangle(#[case] client_caps: CapabilitySet) {
    let (mut server, surface_id) = mixed_frame_server(client_caps);

    server
        .try_send_planar_region(surface_id, planar_stream_3x2(), PLANAR_REGION, 42)
        .expect("queue Planar region");

    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::WireToSurface1(wire),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(end.frame_id, start.frame_id);
            assert_eq!(wire.surface_id, surface_id);
            assert_eq!(wire.codec_id, Codec1Type::Planar);
            assert_eq!(wire.destination_rectangle, PLANAR_REGION);
            assert_eq!(wire.bitmap_data, planar_stream_3x2());
        }
        pdus => panic!("expected StartFrame, WireToSurface1, EndFrame; got {pdus:?}"),
    }
}

// oracle: spec MS-RDPEGFX §2.2.2.5 (SurfaceToSurface fields) and §3.3.5.1 (WireToSurface1 Planar and Alpha)
// oracle: mutant splitting copy, Planar regions, and Alpha across separate frames or reordering them
#[test]
fn planar_update_combines_copy_planar_regions_and_alpha_in_one_frame() {
    let (mut server, _) = planar_server();
    let surface = server.create_surface_with_format(16, 12, PixelFormat::ARgb).unwrap();
    server.drain_output();

    let copy_src = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 8,
        bottom: 6,
    };
    let copy_dst = Point { x: 4, y: 2 };
    let alpha = vec![0x00, 0x40, 0x80, 0xC0, 0xE0, 0xFF];
    let second_region = ExclusiveRectangle {
        left: 8,
        top: 6,
        right: 11,
        bottom: 8,
    };

    let frame_id = server
        .try_send_planar_update(
            surface,
            Some((copy_src.clone(), copy_dst.clone())),
            vec![
                PlanarRegion {
                    destination: PLANAR_REGION,
                    bitmap_data: planar_stream_3x2(),
                    alpha: Some(alpha.clone()),
                },
                PlanarRegion {
                    destination: second_region.clone(),
                    bitmap_data: planar_stream_3x2(),
                    alpha: None,
                },
            ],
            55,
        )
        .expect("queue combined Planar update");

    assert_eq!(server.frames_in_flight(), 1);
    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::SurfaceToSurface(copy),
            GfxPdu::WireToSurface1(first_color),
            GfxPdu::WireToSurface1(first_alpha),
            GfxPdu::WireToSurface1(second_color),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(start.frame_id, frame_id);
            assert_eq!(end.frame_id, frame_id);
            assert_eq!(copy.source_surface_id, surface);
            assert_eq!(copy.destination_surface_id, surface);
            assert_eq!(copy.source_rectangle, copy_src);
            assert_eq!(copy.destination_points, vec![copy_dst]);
            assert_eq!(first_color.surface_id, surface);
            assert_eq!(first_color.codec_id, Codec1Type::Planar);
            assert_eq!(first_color.pixel_format, PixelFormat::ARgb);
            assert_eq!(first_color.destination_rectangle, PLANAR_REGION);
            assert_eq!(first_color.bitmap_data, planar_stream_3x2());
            assert_eq!(first_alpha.surface_id, surface);
            assert_eq!(first_alpha.codec_id, Codec1Type::Alpha);
            assert_eq!(first_alpha.pixel_format, PixelFormat::ARgb);
            assert_eq!(first_alpha.destination_rectangle, PLANAR_REGION);
            assert_eq!(decode_alpha(&first_alpha.bitmap_data, &PLANAR_REGION), alpha);
            assert_eq!(second_color.surface_id, surface);
            assert_eq!(second_color.codec_id, Codec1Type::Planar);
            assert_eq!(second_color.destination_rectangle, second_region);
            assert_eq!(second_color.bitmap_data, planar_stream_3x2());
        }
        pdus => panic!("expected StartFrame, SurfaceToSurface, Planar, Alpha, Planar, EndFrame; got {pdus:?}"),
    }
}

fn decode_alpha(stream: &[u8], region: &ExclusiveRectangle) -> Vec<u8> {
    let width = region.right - region.left;
    let height = region.bottom - region.top;
    let mut decoded = vec![0u8; usize::from(width) * usize::from(height)];
    ironrdp_graphics::alpha::decode(stream, width, height, |first_pixel, run| match run {
        AlphaRun::Values(values) => decoded[first_pixel..first_pixel + values.len()].copy_from_slice(values),
        AlphaRun::Fill { value, len } => decoded[first_pixel..first_pixel + len].fill(value),
    })
    .expect("valid ALPHACODEC_BITMAP_STREAM");
    decoded
}

// oracle: mutant empty update (copy: None, regions: empty) queues an empty frame or consumes a frame slot
#[test]
fn planar_update_rejects_empty_update_without_queuing() {
    let (mut server, _) = planar_server();
    let surface = server.create_surface_with_format(8, 5, PixelFormat::ARgb).unwrap();
    server.drain_output();

    assert_eq!(
        server.try_send_planar_update(surface, None, Vec::new(), 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.1.1 and §2.2.2.5 (invalid or out-of-bounds copies are invalid)
// oracle: mutant a rejected copy queues nothing and consumes no frame slot
#[rstest]
#[case::empty_copy_source(
    ExclusiveRectangle { left: 2, top: 0, right: 2, bottom: 2 },
    Point { x: 0, y: 0 },
)]
#[case::inverted_copy_source(
    ExclusiveRectangle { left: 4, top: 0, right: 2, bottom: 2 },
    Point { x: 0, y: 0 },
)]
#[case::copy_dst_above_i16_max(
    ExclusiveRectangle { left: 0, top: 0, right: 2, bottom: 2 },
    Point { x: i16::MAX.unsigned_abs() + 1, y: 0 },
)]
#[case::copy_past_right_edge(
    ExclusiveRectangle { left: 0, top: 0, right: 4, bottom: 2 },
    Point { x: 6, y: 0 },
)]
fn planar_update_rejects_invalid_copy_without_queuing(#[case] src: ExclusiveRectangle, #[case] dst: Point) {
    let (mut server, _) = planar_server();
    let surface = server.create_surface_with_format(8, 5, PixelFormat::ARgb).unwrap();
    server.drain_output();

    assert_eq!(
        server.try_send_planar_update(surface, Some((src, dst)), Vec::new(), 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant validating copy arguments after prepare_with lets backpressure mask InvalidFrame
#[test]
fn planar_update_rejects_argument_invalid_copy_before_backpressure() {
    let (mut server, surface) = planar_server();
    server.set_max_frames_in_flight(1);
    server
        .try_send_planar_region(surface, planar_stream_3x2(), PLANAR_REGION, 0)
        .expect("fill the single frame slot");
    server.drain_output();
    assert!(server.should_backpressure());

    let inverted_copy = Some((
        ExclusiveRectangle {
            left: 4,
            top: 0,
            right: 2,
            bottom: 2,
        },
        Point { x: 0, y: 0 },
    ));
    assert_eq!(
        server.try_send_planar_update(surface, inverted_copy, Vec::new(), 1),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §2.2.4.3 (the decoded alpha pixel count must equal the bitmap area)
// oracle: spec MS-RDPEGFX §2.2.1.4 (XRGB has no valid alpha)
// oracle: mutant a rejected opacity plane queues the color update or consumes a frame slot
#[rstest]
#[case::short(PixelFormat::ARgb, 5)]
#[case::long(PixelFormat::ARgb, 7)]
#[case::opaque(PixelFormat::XRgb, 6)]
fn invalid_planar_opacity_is_rejected_before_queuing_color(#[case] format: PixelFormat, #[case] count: usize) {
    let (mut server, _) = planar_server();
    let surface = server.create_surface_with_format(8, 5, format).unwrap();
    server.drain_output();
    assert_eq!(
        server.try_send_planar_update(
            surface,
            Some((PLANAR_REGION, Point { x: 0, y: 0 })),
            vec![PlanarRegion {
                destination: PLANAR_REGION,
                bitmap_data: planar_stream_3x2(),
                alpha: Some(vec![128; count]),
            }],
            0
        ),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

#[rstest]
// oracle: mutant accepting an empty region, so a frame that draws nothing is sent
#[case::empty_width(ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 })]
// oracle: mutant accepting an empty region, so a frame that draws nothing is sent
#[case::empty_height(ExclusiveRectangle { left: 0, top: 4, right: 8, bottom: 4 })]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (is_rect_valid fails a rectangle whose left is past its right, so gdi_SurfaceCommand_Planar returns ERROR_INVALID_DATA)
#[case::inverted(ExclusiveRectangle { left: 8, top: 0, right: 4, bottom: 4 })]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceCommand_Planar returns ERROR_INVALID_DATA for a rectangle that isn't within the surface)
#[case::past_the_right_edge(ExclusiveRectangle { left: 60, top: 0, right: 65, bottom: 4 })]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceCommand_Planar returns ERROR_INVALID_DATA for a rectangle that isn't within the surface)
#[case::past_the_bottom_edge(ExclusiveRectangle { left: 0, top: 60, right: 4, bottom: 65 })]
fn a_planar_region_the_client_cannot_place_is_refused(#[case] region: ExclusiveRectangle) {
    let (mut server, surface_id) = planar_server();

    assert_eq!(
        server.try_send_planar_region(surface_id, planar_stream_3x2(), region, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGDI §2.2.2.5.1 (an RDP6_BITMAP_STREAM starts with a one-byte FormatHeader)
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/codec/planar.c (freerdp_bitmap_decompress_planar fails a source of less than one byte)
#[test]
fn an_empty_planar_stream_is_refused() {
    let (mut server, surface_id) = planar_server();

    assert_eq!(
        server.try_send_planar_region(surface_id, Vec::new(), PLANAR_REGION, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §1.7 (the capability exchange takes place before any graphics messages flow on the wire)
#[test]
fn a_planar_region_is_not_sent_before_the_capabilities_are_confirmed() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));

    assert_eq!(
        server.try_send_planar_region(0, planar_stream_3x2(), PLANAR_REGION, 0),
        Err(FrameSubmissionError::NotReady)
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.2.5.1 (the target surface identified in the surfaceId field MUST exist on the client)
#[test]
fn a_planar_region_of_an_unknown_surface_is_refused() {
    let (mut server, surface_id) = planar_server();

    assert_eq!(
        server.try_send_planar_region(surface_id + 1, planar_stream_3x2(), PLANAR_REGION, 0),
        Err(FrameSubmissionError::UnknownSurface {
            surface_id: surface_id + 1
        })
    );
    assert!(!server.has_pending_output());
}

/// A server whose acknowledgement window of one frame is full.
fn backpressured_planar_server() -> (GraphicsPipelineServer, u16) {
    let (mut server, surface_id) = planar_server();
    server.set_max_frames_in_flight(1);
    server
        .try_send_planar_region(surface_id, planar_stream_3x2(), PLANAR_REGION, 0)
        .expect("first region");
    server.drain_output();
    (server, surface_id)
}

// oracle: mutant dropping the backpressure check, so a client that is behind is sent more frames
#[test]
fn a_planar_region_is_refused_under_backpressure() {
    let (mut server, surface_id) = backpressured_planar_server();

    assert_eq!(
        server.try_send_planar_region(surface_id, planar_stream_3x2(), PLANAR_REGION, 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
    assert!(!server.has_pending_output());
}

// oracle: mutant moving the empty-region and empty-stream check after the backpressure check, so a malformed argument is reported as backpressure
#[rstest]
#[case::empty_region(ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 }, planar_stream_3x2())]
#[case::empty_stream(PLANAR_REGION, Vec::new())]
fn a_malformed_planar_region_is_refused_even_when_backpressured(
    #[case] region: ExclusiveRectangle,
    #[case] planar_data: Vec<u8>,
) {
    let (mut server, surface_id) = backpressured_planar_server();

    assert_eq!(
        server.try_send_planar_region(surface_id, planar_data, region, 16),
        Err(FrameSubmissionError::InvalidFrame)
    );
}

#[test]
fn test_surface_lifecycle() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // Negotiate capabilities first
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    assert!(server.is_ready());

    // Create surface
    let surface_id = server.create_surface(1920, 1080);
    assert!(surface_id.is_some());
    let sid = surface_id.unwrap();

    // Verify surface exists
    let surface = server.get_surface(sid);
    assert!(surface.is_some());
    assert_eq!(surface.unwrap().width, 1920);
    assert_eq!(surface.unwrap().height, 1080);

    // Map to output
    assert!(server.map_surface_to_output(sid, 0, 0));

    // Delete surface
    assert!(server.delete_surface(sid));
    assert!(server.get_surface(sid).is_none());

    // Drain output: ResetGraphics (auto-sent before first surface), CreateSurface,
    // MapSurfaceToOutput, DeleteSurface
    let output = server.drain_output();
    assert_eq!(output.len(), 4);
}

#[test]
fn test_resize() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // Negotiate capabilities
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    // Create a surface
    let surface_id = server.create_surface(1920, 1080).unwrap();

    // Resize
    server.resize(2560, 1440);

    // Surface should be deleted
    assert!(server.get_surface(surface_id).is_none());

    // Output dimensions should be updated
    assert_eq!(server.output_dimensions(), (2560, 1440));

    // Should have output PDUs
    assert!(server.has_pending_output());
}

/// A server whose pipeline finished its capability exchange, with its output drained.
fn ready_server() -> GraphicsPipelineServer {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    server
        .process(0, &encode_pdu(&client_caps_pdu))
        .expect("process capabilities");
    server.drain_output();
    server
}

/// A [`ready_server`] with a 1920x1080 surface, with its output drained.
fn ready_server_with_surface() -> GraphicsPipelineServer {
    let mut server = ready_server();
    server.create_surface(1920, 1080).expect("create surface");
    server.drain_output();
    server
}

/// The Reset Graphics PDU among the PDUs `server` has queued.
fn drained_reset_graphics(server: &mut GraphicsPipelineServer) -> ResetGraphicsPdu {
    let pdus = decode_drained_pdus(server);
    pdus.into_iter()
        .find_map(|pdu| match pdu {
            GfxPdu::ResetGraphics(reset) => Some(reset),
            _ => None,
        })
        .expect("a Reset Graphics PDU")
}

// oracle: reference mstsc (it sizes its desktop from the Reset Graphics PDU's monitors, so one primary monitor must
// cover the output); spec MS-RDPEGFX §2.2.2.14 (monitorDefArray is the session's monitor layout) and MS-RDPBCGR
// §2.2.1.3.6.1 (the primary monitor's upper-left corner is (0, 0), its right and bottom edges are inclusive,
// TS_MONITOR_PRIMARY marks it)
#[test]
fn resize_describes_one_primary_monitor_covering_the_output() {
    // mutant: a resize's Reset Graphics PDU describes no monitor, and mstsc keeps its previous desktop size.
    let mut server = ready_server_with_surface();

    server.resize(1024, 700);

    let reset = drained_reset_graphics(&mut server);
    assert_eq!((reset.width, reset.height), (1024, 700));
    assert_eq!(
        reset.monitors,
        [Monitor {
            left: 0,
            top: 0,
            right: 1023,
            bottom: 699,
            flags: MonitorFlags::PRIMARY,
        }]
    );
}

// oracle: reference mstsc (it sizes its desktop from the Reset Graphics PDU's monitors, so one primary monitor must
// cover the output); spec MS-RDPEGFX §2.2.2.14 (monitorDefArray is the session's monitor layout) and MS-RDPBCGR
// §2.2.1.3.6.1 (the primary monitor's upper-left corner is (0, 0), its right and bottom edges are inclusive,
// TS_MONITOR_PRIMARY marks it)
#[test]
fn pipeline_start_describes_one_primary_monitor_covering_the_output() {
    // mutant: the Reset Graphics PDU that starts the pipeline, before its first surface, describes no monitor.
    let mut server = ready_server();

    server.create_surface(1920, 1080).expect("create surface");

    let reset = drained_reset_graphics(&mut server);
    assert_eq!((reset.width, reset.height), (1920, 1080));
    assert_eq!(
        reset.monitors,
        [Monitor {
            left: 0,
            top: 0,
            right: 1919,
            bottom: 1079,
            flags: MonitorFlags::PRIMARY,
        }]
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.3.6.1 (a monitor's right and bottom edges are inclusive, so none covers an empty
// output); MS-RDPEGFX §2.2.2.14 bounds the output's width and height only above, at 32766
#[test]
fn resize_to_an_empty_output_describes_no_monitor() {
    // mutant: an empty output gets a monitor whose right or bottom edge is -1, before its left or top edge.
    let mut server = ready_server_with_surface();

    server.resize(0, 700);

    let reset = drained_reset_graphics(&mut server);
    assert_eq!((reset.width, reset.height), (0, 700));
    assert!(reset.monitors.is_empty(), "{:?}", reset.monitors);
}

#[test]
fn test_frame_flow_control() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    server.set_max_frames_in_flight(3);
    assert_eq!(server.max_frames_in_flight(), 3);
    assert_eq!(
        server.set_client_frame_ack_limit(Some(core::num::NonZeroU32::new(1).expect("one is non-zero"))),
        1
    );

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server
        .process(0, &encode_pdu(&client_caps_pdu))
        .expect("process capabilities");
    let surface_id = server.create_surface(1920, 1080).expect("create surface");
    server.drain_output();

    let h264_data = vec![0x00, 0x00, 0x00, 0x01, 0x67];
    let regions = vec![Avc420Region::full_frame(1920, 1080, 22)];

    let frame1 = server
        .try_send_avc420_frame(surface_id, &h264_data, &regions, 0)
        .expect("first frame should be accepted");
    assert!(server.should_backpressure());
    assert_eq!(server.frames_in_flight(), 1);
    assert_eq!(
        server.avc420_submission_state(surface_id),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1,
        })
    );
    assert_eq!(
        server.try_send_avc420_frame(surface_id, &h264_data, &regions, 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1,
        })
    );

    let ack_pdu = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        frame_id: frame1,
        queue_depth: QueueDepth::AvailableBytes(1),
        total_frames_decoded: 1,
    });
    server.process(0, &encode_pdu(&ack_pdu)).expect("process ACK");
    assert_eq!(server.frames_in_flight(), 0);
    assert_eq!(server.avc420_submission_state(surface_id), Ok(()));
    assert!(
        server
            .try_send_avc420_frame(surface_id, &h264_data, &regions, 33)
            .is_ok()
    );
}

#[test]
fn negotiated_ceiling_can_be_refreshed_after_resize() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    server.set_max_frames_in_flight(3);
    server.set_client_frame_ack_limit(core::num::NonZeroU32::new(1));
    server.resize(64, 64);
    assert_eq!(server.max_frames_in_flight(), 1);
    assert_eq!(server.set_client_frame_ack_limit(core::num::NonZeroU32::new(2)), 2);
    assert_eq!(server.set_client_frame_ack_limit(None), 3);
}

#[test]
fn new_connection_replaces_the_previous_client_ceiling() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    server.set_max_frames_in_flight(3);
    assert_eq!(server.set_client_frame_ack_limit(core::num::NonZeroU32::new(1)), 1);
    server.close(7);
    assert_eq!(server.set_client_frame_ack_limit(core::num::NonZeroU32::new(2)), 2);
    assert_eq!(server.set_client_frame_ack_limit(None), 3);
    server.set_max_frames_in_flight(0);
    assert_eq!(server.set_client_frame_ack_limit(core::num::NonZeroU32::new(1)), 1);
    assert_eq!(server.set_client_frame_ack_limit(None), 0);
}

#[test]
fn test_close_reopen_clears_stale_frame_window_and_output() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    server.set_max_frames_in_flight(3);
    server.start(7).expect("initial DVC start");
    server.set_client_frame_ack_limit(Some(core::num::NonZeroU32::new(1).expect("one is non-zero")));

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server
        .process(7, &encode_pdu(&client_caps_pdu))
        .expect("initial capabilities");
    let surface = server.create_surface(1920, 1080).expect("initial surface");
    server.drain_output();

    let h264_data = vec![0x00, 0x00, 0x00, 0x01, 0x67];
    let regions = vec![Avc420Region::full_frame(1920, 1080, 22)];
    server
        .try_send_avc420_frame(surface, &h264_data, &regions, 0)
        .expect("initial frame");
    assert_eq!(server.frames_in_flight(), 1);
    assert!(server.has_pending_output());

    server.close(7);
    assert_eq!(server.frames_in_flight(), 0);
    assert!(!server.has_pending_output());
    assert_eq!(server.max_frames_in_flight(), 1);

    server.start(8).expect("reopened DVC start");
    // No new core capability exchange occurs when only the DVC reopens.
    assert_eq!(server.max_frames_in_flight(), 1);
    server
        .process(8, &encode_pdu(&client_caps_pdu))
        .expect("reopened capabilities");
    let surface = server.create_surface(1920, 1080).expect("reopened surface");
    server.drain_output();

    let stale_ack = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        frame_id: u32::MAX,
        queue_depth: QueueDepth::Suspend,
        total_frames_decoded: 1,
    });
    server
        .process(8, &encode_pdu(&stale_ack))
        .expect("stale ACK processing");
    assert_eq!(server.client_queue_depth(), 0);

    assert!(server.try_send_avc420_frame(surface, &h264_data, &regions, 16).is_ok());
    assert!(
        server.should_backpressure(),
        "stale suspend ACK must not disable the current frame ceiling"
    );
}

fn avc420_server(width: u16, height: u16) -> (GraphicsPipelineServer, u16) {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(width, height).unwrap();
    server.drain_output();
    (server, surface)
}

// oracle: mutant try_send_avc420_frame skips region validation, queuing invalid regions or panicking on QP 64
#[rstest]
#[case::out_of_bounds_width(Avc420Region::new(0, 0, 40, 16, 22, 100))]
#[case::empty_rect(Avc420Region::new(4, 0, 4, 16, 22, 100))]
#[case::inverted_rect(Avc420Region::new(16, 0, 4, 16, 22, 100))]
// oracle: spec MS-RDPEGFX §2.2.4.4.2 and ITU-H.264 §§7.4.2.1.1/7.4.3 (8-bit QP 0..=51)
#[case::qp_above_max(Avc420Region::new(0, 0, 32, 32, 52, 100))]
// oracle: spec MS-RDPEGFX §2.2.4.4.2 and ITU-H.264 §§7.4.2.1.1/7.4.3 (8-bit QP 0..=51; QP 64 also overflows the 6-bit field)
#[case::qp_64(Avc420Region::new(0, 0, 32, 32, 64, 100))]
// oracle: spec MS-RDPEGFX §2.2.4.4.2 (quality 0..=100)
#[case::quality_above_max(Avc420Region::new(0, 0, 32, 32, 22, 101))]
fn try_send_avc420_frame_rejects_invalid_and_out_of_bounds_regions(#[case] region: Avc420Region) {
    let (mut server, surface) = avc420_server(32, 32);

    assert_eq!(
        server.try_send_avc420_frame(surface, &[0, 0, 0, 1, 0x65], &[region], 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.4.4.2 and ITU-H.264 §§7.4.2.1.1/7.4.3 (8-bit QP 0..=51)
#[test]
fn try_send_avc420_frame_accepts_max_qp() {
    let (mut server, surface) = avc420_server(32, 32);
    let max_qp_region = Avc420Region::new(0, 0, 32, 32, 51, 100);

    server
        .try_send_avc420_frame(surface, &[0, 0, 0, 1, 0x65], &[max_qp_region], 0)
        .expect("QP 51 is the valid maximum for 8-bit H.264");
    assert!(server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 1);
}

// oracle: mutant rejecting empty regions breaks callers relying on full-surface fallback
#[test]
fn try_send_avc420_frame_preserves_empty_regions_full_surface_fallback() {
    let (mut server, surface) = avc420_server(32, 24);

    server
        .try_send_avc420_frame(surface, &[0, 0, 0, 1, 0x65], &[], 16)
        .expect("empty AVC420 regions fall back to full surface");

    let pdus = decode_drained_pdus(&mut server);
    assert!(matches!(
        &pdus[1],
        GfxPdu::WireToSurface1(pdu)
            if pdu.codec_id == Codec1Type::Avc420
                && pdu.destination_rectangle == ExclusiveRectangle { left: 0, top: 0, right: 32, bottom: 24 }
    ));
}

#[derive(Clone, Copy, Debug)]
enum Avc444RegionSeam {
    Avc444Stream1,
    Avc444Stream2,
    Avc444v2Stream1,
    Avc444v2Stream2,
}

fn avc444_server(width: u16, height: u16) -> (GraphicsPipelineServer, u16) {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::empty(),
    }]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(width, height).unwrap();
    server.drain_output();
    (server, surface)
}

fn submit_avc444_regions(
    server: &mut GraphicsPipelineServer,
    surface: u16,
    seam: Avc444RegionSeam,
    regions: &[Avc420Region],
) -> Result<u32, FrameSubmissionError> {
    let valid = [Avc420Region::full_frame(32, 32, 22)];
    let nal = [0, 0, 0, 1, 0x65];
    match seam {
        Avc444RegionSeam::Avc444Stream1 => server.try_send_avc444_frame(surface, &nal, regions, None, None, 0),
        Avc444RegionSeam::Avc444Stream2 => {
            server.try_send_avc444_frame(surface, &nal, &valid, Some(&nal), Some(regions), 0)
        }
        Avc444RegionSeam::Avc444v2Stream1 => {
            server.try_send_avc444v2_frame(surface, Encoding::LUMA, &nal, regions, None, None, 0)
        }
        Avc444RegionSeam::Avc444v2Stream2 => server.try_send_avc444v2_frame(
            surface,
            Encoding::LUMA_AND_CHROMA,
            &nal,
            &valid,
            Some(&nal),
            Some(regions),
            0,
        ),
    }
}

// oracle: mutant AVC444 and AVC444v2 skip region validation, queuing invalid regions or panicking on QP 64
#[rstest]
#[case::out_of_bounds_width(Avc420Region::new(0, 0, 40, 16, 22, 100))]
#[case::empty_rect(Avc420Region::new(4, 0, 4, 16, 22, 100))]
#[case::inverted_rect(Avc420Region::new(16, 0, 4, 16, 22, 100))]
// oracle: spec MS-RDPEGFX §2.2.4.4.2 and ITU-H.264 §§7.4.2.1.1/7.4.3 (8-bit QP 0..=51)
#[case::qp_above_max(Avc420Region::new(0, 0, 32, 32, 52, 100))]
// oracle: spec MS-RDPEGFX §2.2.4.4.2 and ITU-H.264 §§7.4.2.1.1/7.4.3 (8-bit QP 0..=51; QP 64 also overflows the 6-bit field)
#[case::qp_64(Avc420Region::new(0, 0, 32, 32, 64, 100))]
// oracle: spec MS-RDPEGFX §2.2.4.4.2 (quality 0..=100)
#[case::quality_above_max(Avc420Region::new(0, 0, 32, 32, 22, 101))]
fn try_send_avc444_frames_reject_invalid_and_out_of_bounds_regions(
    #[case] bad_region: Avc420Region,
    #[values(
        Avc444RegionSeam::Avc444Stream1,
        Avc444RegionSeam::Avc444Stream2,
        Avc444RegionSeam::Avc444v2Stream1,
        Avc444RegionSeam::Avc444v2Stream2
    )]
    seam: Avc444RegionSeam,
) {
    let (mut server, surface) = avc444_server(32, 32);

    assert_eq!(
        submit_avc444_regions(&mut server, surface, seam, &[bad_region]),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant accepting empty AVC444 region lists queues a frame clients paint nothing for
#[rstest]
fn try_send_avc444_frames_reject_empty_region_lists(
    #[values(
        Avc444RegionSeam::Avc444Stream1,
        Avc444RegionSeam::Avc444Stream2,
        Avc444RegionSeam::Avc444v2Stream1,
        Avc444RegionSeam::Avc444v2Stream2
    )]
    seam: Avc444RegionSeam,
) {
    let (mut server, surface) = avc444_server(32, 32);

    assert_eq!(
        submit_avc444_regions(&mut server, surface, seam, &[]),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant half-specified chroma arguments silently downgrade to luma-only instead of rejecting
#[rstest]
#[case::data_without_regions(true, false)]
#[case::regions_without_data(false, true)]
fn try_send_avc444_frame_rejects_half_specified_chroma(#[case] has_data: bool, #[case] has_regions: bool) {
    let (mut server, surface) = avc444_server(32, 32);
    let nal = [0, 0, 0, 1, 0x65];
    let regions = [Avc420Region::full_frame(32, 32, 22)];

    assert_eq!(
        server.try_send_avc444_frame(
            surface,
            &nal,
            &regions,
            has_data.then_some(&nal[..]),
            has_regions.then_some(&regions[..]),
            0,
        ),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.4.4.2 and ITU-H.264 §§7.4.2.1.1/7.4.3 (8-bit QP 0..=51)
#[rstest]
fn try_send_avc444_frames_accept_max_qp(
    #[values(
        Avc444RegionSeam::Avc444Stream1,
        Avc444RegionSeam::Avc444Stream2,
        Avc444RegionSeam::Avc444v2Stream1,
        Avc444RegionSeam::Avc444v2Stream2
    )]
    seam: Avc444RegionSeam,
) {
    let (mut server, surface) = avc444_server(32, 32);
    let max_qp_region = Avc420Region::new(0, 0, 32, 32, 51, 100);

    submit_avc444_regions(&mut server, surface, seam, &[max_qp_region])
        .expect("QP 51 is the valid maximum for 8-bit H.264");
    assert!(server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 1);
}

fn avc420_alpha_server(
    client_caps: CapabilitySet,
    width: u16,
    height: u16,
    format: PixelFormat,
) -> (GraphicsPipelineServer, u16) {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[client_caps]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface_with_format(width, height, format).unwrap();
    server.drain_output();
    (server, surface)
}

// oracle: spec MS-RDPEGFX §2.2.3.7, §2.2.4.3, and §3.3.5.1 (V10.4+ allows AVC420 and Alpha in one ARgb frame)
// oracle: mutant splitting AVC420 and Alpha into separate frames or dropping the alpha command
#[test]
fn avc420_with_alpha_sends_color_and_opacity_in_one_frame() {
    let (mut server, surface) = avc420_alpha_server(
        CapabilitySet::V10_4 {
            flags: CapabilitiesV104Flags::empty(),
        },
        32,
        32,
        PixelFormat::ARgb,
    );

    let regions = [Avc420Region::full_frame(32, 32, 22)];
    let alpha_rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 20,
        bottom: 18,
    };
    let alpha = vec![0xFFu8; 20 * 18];
    server
        .try_send_avc420_frame_with_alpha(surface, &[0, 0, 0, 1, 0x65], &regions, &alpha, alpha_rect.clone(), 16)
        .unwrap();
    assert_eq!(server.frames_in_flight(), 1);

    let messages = server.drain_output();
    let pdus = decode_pdus(&messages);
    assert_eq!(pdus.len(), 4);
    assert!(matches!(pdus[0], GfxPdu::StartFrame(_)));
    assert!(matches!(
        &pdus[1],
        GfxPdu::WireToSurface1(pdu)
            if pdu.surface_id == surface
                && pdu.codec_id == Codec1Type::Avc420
                && pdu.pixel_format == PixelFormat::ARgb
    ));
    assert!(matches!(
        &pdus[2],
        GfxPdu::WireToSurface1(pdu)
            if pdu.surface_id == surface
                && pdu.codec_id == Codec1Type::Alpha
                && pdu.pixel_format == PixelFormat::ARgb
                && pdu.destination_rectangle == alpha_rect
    ));
    assert!(matches!(pdus[3], GfxPdu::EndFrame(_)));
}

// oracle: spec MS-RDPEGFX §2.2.3.7 (mixed AVC420 frames require V10.4+)
// oracle: mutant pre-V10.4 capability sets accept mixed AVC420+Alpha frames or consume a frame slot
#[rstest]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED })]
#[case::v10(CapabilitySet::V10 { flags: CapabilitiesV10Flags::empty() })]
#[case::v10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() })]
fn avc420_with_alpha_rejects_pre_v10_4_caps(#[case] client_caps: CapabilitySet) {
    let (mut server, surface) = avc420_alpha_server(client_caps, 32, 32, PixelFormat::ARgb);
    let regions = [Avc420Region::full_frame(32, 32, 22)];
    let alpha_rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 16,
        bottom: 16,
    };
    assert_eq!(
        server.try_send_avc420_frame_with_alpha(
            surface,
            &[0, 0, 0, 1, 0x65],
            &regions,
            &[0xFF; 16 * 16],
            alpha_rect,
            0,
        ),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.3.7 (AVC_DISABLED disables AVC420 on V10.4+)
#[test]
fn avc420_with_alpha_rejects_avc_disabled() {
    let (mut server, surface) = avc420_alpha_server(
        CapabilitySet::V10_4 {
            flags: CapabilitiesV104Flags::AVC_DISABLED,
        },
        32,
        32,
        PixelFormat::ARgb,
    );
    let regions = [Avc420Region::full_frame(32, 32, 22)];
    let alpha_rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 16,
        bottom: 16,
    };
    assert_eq!(
        server.try_send_avc420_frame_with_alpha(
            surface,
            &[0, 0, 0, 1, 0x65],
            &regions,
            &[0xFF; 16 * 16],
            alpha_rect,
            0,
        ),
        Err(FrameSubmissionError::Avc420Unsupported)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.4.3 and §2.2.1.4 (alpha length/bounds must match and XRGB has no alpha)
// oracle: mutant a rejected alpha plane still queues the AVC420 color update or consumes a frame slot
#[rstest]
#[case::xrgb_surface(PixelFormat::XRgb, 16, 16, 16 * 16)]
#[case::short_alpha(PixelFormat::ARgb, 16, 16, 16 * 16 - 1)]
#[case::out_of_bounds(PixelFormat::ARgb, 40, 16, 40 * 16)]
#[case::empty_rect(PixelFormat::ARgb, 0, 16, 0)]
fn invalid_avc420_alpha_is_rejected_before_queuing_color(
    #[case] format: PixelFormat,
    #[case] right: u16,
    #[case] bottom: u16,
    #[case] count: usize,
) {
    let (mut server, surface) = avc420_alpha_server(
        CapabilitySet::V10_4 {
            flags: CapabilitiesV104Flags::empty(),
        },
        32,
        32,
        format,
    );

    let regions = [Avc420Region::full_frame(32, 32, 22)];
    let rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right,
        bottom,
    };
    assert_eq!(
        server.try_send_avc420_frame_with_alpha(surface, &[0, 0, 0, 1, 0x65], &regions, &vec![0xFF; count], rect, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.4.4.2 (AVC420 region bounds, QP 0..=51, quality 0..=100)
// oracle: mutant QP 64 panics encode_avc420_bitmap_stream after consuming a frame slot, or invalid regions are queued
#[rstest]
#[case::empty_region(Avc420Region::new(4, 0, 4, 16, 22, 100))]
#[case::inverted_region(Avc420Region::new(16, 0, 4, 16, 22, 100))]
#[case::out_of_bounds_region(Avc420Region::new(0, 0, 40, 16, 22, 100))]
#[case::qp_above_max(Avc420Region::new(0, 0, 32, 32, 52, 100))]
#[case::qp_64(Avc420Region::new(0, 0, 32, 32, 64, 100))]
#[case::quality_above_max(Avc420Region::new(0, 0, 32, 32, 22, 101))]
fn invalid_avc420_regions_are_rejected_before_queuing_frame(#[case] region: Avc420Region) {
    let (mut server, surface) = avc420_alpha_server(
        CapabilitySet::V10_4 {
            flags: CapabilitiesV104Flags::empty(),
        },
        32,
        32,
        PixelFormat::ARgb,
    );

    let alpha_rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 16,
        bottom: 16,
    };
    assert_eq!(
        server.try_send_avc420_frame_with_alpha(
            surface,
            &[0, 0, 0, 1, 0x65],
            &[region],
            &[0xFF; 16 * 16],
            alpha_rect,
            0,
        ),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant rejecting empty regions breaks callers relying on full-surface fallback
#[test]
fn avc420_with_alpha_preserves_empty_regions_full_surface_fallback() {
    let (mut server, surface) = avc420_alpha_server(
        CapabilitySet::V10_4 {
            flags: CapabilitiesV104Flags::empty(),
        },
        32,
        24,
        PixelFormat::ARgb,
    );

    let alpha_rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 8,
        bottom: 8,
    };
    server
        .try_send_avc420_frame_with_alpha(surface, &[0, 0, 0, 1, 0x65], &[], &[0xFF; 8 * 8], alpha_rect, 16)
        .expect("empty AVC420 regions fall back to full surface");

    let pdus = decode_drained_pdus(&mut server);
    assert!(matches!(
        &pdus[1],
        GfxPdu::WireToSurface1(pdu)
            if pdu.codec_id == Codec1Type::Avc420
                && pdu.destination_rectangle == ExclusiveRectangle { left: 0, top: 0, right: 32, bottom: 24 }
    ));
}

#[test]
fn acknowledged_duplicates_cannot_resume_a_later_suspension() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let ack = ack_pdu;
    let outstanding = server.send_avc420_frame(surface, &[1], &regions, 1).unwrap();
    let already_acked = server.send_avc420_frame(surface, &[2], &regions, 2).unwrap();
    let suspending = server.send_avc420_frame(surface, &[3], &regions, 3).unwrap();
    server
        .process(0, &encode_pdu(&ack(already_acked, QueueDepth::AvailableBytes(12))))
        .unwrap();
    server
        .process(0, &encode_pdu(&ack(suspending, QueueDepth::Suspend)))
        .unwrap();
    // This duplicate is newer than an outstanding frame, so a broad ID range is insufficient.
    server
        .process(0, &encode_pdu(&ack(already_acked, QueueDepth::AvailableBytes(99))))
        .unwrap();
    server
        .process(0, &encode_pdu(&ack(suspending, QueueDepth::AvailableBytes(99))))
        .unwrap();
    assert_eq!(server.client_queue_depth(), 0);
    server.send_avc420_frame(surface, &[4], &regions, 4).unwrap();
    assert_eq!(server.frames_in_flight(), 0);
    // A frame outstanding at suspension is still allowed to resume.
    server
        .process(0, &encode_pdu(&ack(outstanding, QueueDepth::AvailableBytes(8))))
        .unwrap();
    assert_eq!(server.client_queue_depth(), 8);
    let next = server.send_avc420_frame(surface, &[5], &regions, 5).unwrap();
    assert_eq!(server.frames_in_flight(), 1);
    server.process(0, &encode_pdu(&ack(next, QueueDepth::Suspend))).unwrap();
    // Eligibility was cleared on the previous resume; it must not carry into this pause.
    server
        .process(0, &encode_pdu(&ack(outstanding, QueueDepth::AvailableBytes(99))))
        .unwrap();
    assert_eq!(server.client_queue_depth(), 0);
    server.send_avc420_frame(surface, &[6], &regions, 6).unwrap();
    assert_eq!(server.frames_in_flight(), 0);
}

#[rstest]
#[case(false)]
#[case(true)]
fn delayed_suspend_ack_survives_graphics_reset(#[case] readvertise: bool) {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.start(7).unwrap();
    server.process(7, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let before_reset = server.send_avc420_frame(surface, &[1], &regions, 1).unwrap();
    server.set_max_frames_in_flight(1);
    if readvertise {
        server.process(7, &encode_pdu(&caps)).unwrap();
    } else {
        server.resize(64, 64);
    }
    let surface = server.create_surface(64, 64).unwrap();
    let after_reset = server.send_avc420_frame(surface, &[2], &regions, 2).unwrap();
    assert!(server.should_backpressure());
    let suspend = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        frame_id: before_reset,
        queue_depth: QueueDepth::Suspend,
        total_frames_decoded: 1,
    });
    server.process(7, &encode_pdu(&suspend)).unwrap();
    assert_eq!(server.frames_in_flight(), 0);
    assert!(
        !server.should_backpressure(),
        "graphics reset must not invalidate an issued suspend ACK"
    );
    server.send_avc420_frame(surface, &[3], &regions, 3).unwrap();
    let resume = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        frame_id: after_reset,
        queue_depth: QueueDepth::Unavailable,
        total_frames_decoded: 2,
    });
    server.process(7, &encode_pdu(&resume)).unwrap();
    server.send_avc420_frame(surface, &[4], &regions, 4).unwrap();
    assert_eq!(server.frames_in_flight(), 1);
    assert!(server.should_backpressure());
}

// oracle: spec MS-RDPEGFX §2.2.2.13 (a suspended client sends no further acknowledgement until it opts back in)
// oracle: reference FreeRDP/FreeRDP@97eff6ddfbbf:channels/rdpgfx/client/rdpgfx_main.c (sends SUSPEND_FRAME_ACKNOWLEDGEMENT for the first frame after CapsConfirm only, not after RDPGFX_RESET_GRAPHICS_PDU)
#[test]
fn suspension_survives_graphics_reset() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    server.set_max_frames_in_flight(1);
    let surface = server.create_surface(64, 64).unwrap();
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let first = server.send_avc420_frame(surface, &[1], &regions, 1).unwrap();
    server
        .process(0, &encode_pdu(&ack_pdu(first, QueueDepth::Suspend)))
        .unwrap();

    server.resize(64, 64);
    let surface = server.create_surface(64, 64).unwrap();
    server.send_avc420_frame(surface, &[2], &regions, 2).unwrap();

    assert_eq!(server.frames_in_flight(), 0);
    assert!(!server.should_backpressure());
}

// oracle: mutant keeping a suspension across a new capability exchange, so a client that acknowledges again is never throttled
#[test]
fn capability_readvertise_ends_suspension() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    server.set_max_frames_in_flight(1);
    let surface = server.create_surface(64, 64).unwrap();
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let first = server.send_avc420_frame(surface, &[1], &regions, 1).unwrap();
    server
        .process(0, &encode_pdu(&ack_pdu(first, QueueDepth::Suspend)))
        .unwrap();

    server.process(0, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    server.send_avc420_frame(surface, &[2], &regions, 2).unwrap();

    assert_eq!(server.frames_in_flight(), 1);
    assert!(server.should_backpressure());
}

enum ResumingFrame {
    OutstandingAtSuspension,
    SentAfterReset,
}

// oracle: spec MS-RDPEGFX §2.2.2.13 (an acknowledgement with a queueDepth other than SUSPEND_FRAME_ACKNOWLEDGEMENT opts the client back in)
#[rstest]
#[case::outstanding_at_suspension(ResumingFrame::OutstandingAtSuspension)]
#[case::sent_after_reset(ResumingFrame::SentAfterReset)]
fn acknowledgement_after_graphics_reset_ends_suspension(#[case] resuming: ResumingFrame) {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.process(0, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let outstanding = server.send_avc420_frame(surface, &[1], &regions, 1).unwrap();
    let suspending = server.send_avc420_frame(surface, &[2], &regions, 2).unwrap();
    server
        .process(0, &encode_pdu(&ack_pdu(suspending, QueueDepth::Suspend)))
        .unwrap();
    server.set_max_frames_in_flight(1);

    server.resize(64, 64);
    let surface = server.create_surface(64, 64).unwrap();
    let after_reset = server.send_avc420_frame(surface, &[3], &regions, 3).unwrap();
    let frame_id = match resuming {
        ResumingFrame::OutstandingAtSuspension => outstanding,
        ResumingFrame::SentAfterReset => after_reset,
    };
    server
        .process(0, &encode_pdu(&ack_pdu(frame_id, QueueDepth::AvailableBytes(8))))
        .unwrap();
    server.send_avc420_frame(surface, &[4], &regions, 4).unwrap();

    assert_eq!(server.client_queue_depth(), 8);
    assert_eq!(server.frames_in_flight(), 1);
    assert!(server.should_backpressure());
}

// oracle: mutant keeping a suspension across a channel close, so a reopened channel that acknowledges frames is never throttled
#[test]
fn channel_close_ends_suspension() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.start(7).unwrap();
    server.process(7, &encode_pdu(&caps)).unwrap();
    server.set_max_frames_in_flight(1);
    let surface = server.create_surface(64, 64).unwrap();
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let first = server.send_avc420_frame(surface, &[1], &regions, 1).unwrap();
    server
        .process(7, &encode_pdu(&ack_pdu(first, QueueDepth::Suspend)))
        .unwrap();

    server.close(7);
    server.start(8).unwrap();
    server.process(8, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    server.send_avc420_frame(surface, &[2], &regions, 2).unwrap();

    assert_eq!(server.frames_in_flight(), 1);
    assert!(server.should_backpressure());
}

#[test]
fn closed_generation_cannot_resume_or_suspend_current_tracking() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let caps = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    server.start(7).unwrap();
    server.process(7, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let old_frame = server.send_avc420_frame(surface, &[1], &regions, 1).unwrap();
    let ack = ack_pdu;
    server
        .process(7, &encode_pdu(&ack(old_frame, QueueDepth::Unavailable)))
        .unwrap();
    assert!(server.qoe_snapshot().is_some());
    server.close(7);
    assert!(server.qoe_snapshot().is_none());
    server.start(8).unwrap();
    server.process(8, &encode_pdu(&caps)).unwrap();
    let surface = server.create_surface(64, 64).unwrap();
    server.set_max_frames_in_flight(1);
    let current = server.send_avc420_frame(surface, &[2], &regions, 2).unwrap();
    server
        .process(8, &encode_pdu(&ack(old_frame, QueueDepth::Suspend)))
        .unwrap();
    assert!(server.should_backpressure());
    server
        .process(8, &encode_pdu(&ack(current, QueueDepth::Suspend)))
        .unwrap();
    server
        .process(8, &encode_pdu(&ack(old_frame, QueueDepth::Unavailable)))
        .unwrap();
    let during_suspend = server.send_avc420_frame(surface, &[3], &regions, 3).unwrap();
    assert_eq!(
        server.frames_in_flight(),
        0,
        "old ACK must not resume the current generation"
    );
    server
        .process(8, &encode_pdu(&ack(during_suspend, QueueDepth::Unavailable)))
        .unwrap();
    server.send_avc420_frame(surface, &[4], &regions, 4).unwrap();
    assert!(server.should_backpressure());
}

#[test]
fn test_qoe_snapshot_none_before_data() {
    let handler = Box::new(TestHandler::new());
    let server = GraphicsPipelineServer::new(handler);

    // No QoE reports yet.
    assert!(server.qoe_snapshot().is_none());
}

#[test]
fn test_qoe_snapshot_after_frame_ack() {
    use ironrdp_egfx::pdu::{FrameAcknowledgePdu, QueueDepth};

    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // Negotiate capabilities.
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::AVC420_ENABLED,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    // Create surface and send a frame.
    let surface_id = server.create_surface(1920, 1080).unwrap();
    server.drain_output();

    let h264_data = vec![0x00, 0x00, 0x00, 0x01, 0x67];
    let regions = vec![Avc420Region::full_frame(1920, 1080, 22)];
    let frame_id = server.send_avc420_frame(surface_id, &h264_data, &regions, 0);
    assert!(frame_id.is_some());

    // Simulate client frame acknowledgment.
    let ack_pdu = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        frame_id: frame_id.unwrap(),
        queue_depth: QueueDepth::AvailableBytes(1),
        total_frames_decoded: 1,
    });
    let ack_payload = encode_pdu(&ack_pdu);
    let _output = server.process(0, &ack_payload).expect("process failed");

    // QoE snapshot should now have RTT data (no QoE reports, but RTT from ack).
    let snapshot = server.qoe_snapshot();
    assert!(snapshot.is_some());

    let snap = snapshot.unwrap();
    assert_eq!(snap.total_rtt_samples, 1);
    // RTT should be some small value (frame was just sent).
    assert!(snap.avg_rtt_ms < 1000.0);
    // No QoE reports yet.
    assert_eq!(snap.total_qoe_reports, 0);
}

#[test]
fn test_qoe_snapshot_after_qoe_report() {
    use ironrdp_egfx::pdu::QoeFrameAcknowledgePdu;

    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // Negotiate capabilities (V10 for QoE support).
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    // Simulate QoE report.
    let qoe_pdu = GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
        frame_id: 0,
        timestamp: 12345,
        time_diff_se: 100,
        time_diff_dr: 4500,
    });
    let qoe_payload = encode_pdu(&qoe_pdu);
    let _output = server.process(0, &qoe_payload).expect("process failed");

    let snapshot = server.qoe_snapshot();
    assert!(snapshot.is_some());

    let snap = snapshot.unwrap();
    assert_eq!(snap.total_qoe_reports, 1);
    assert_eq!(snap.latest_decode_render_us, 4500);
    assert!((snap.avg_decode_render_us - 4500.0).abs() < 0.1);
    assert_eq!(snap.min_decode_render_us, 4500);
    assert_eq!(snap.max_decode_render_us, 4500);
}

#[test]
fn test_qoe_reset() {
    use ironrdp_egfx::pdu::QoeFrameAcknowledgePdu;

    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // Negotiate.
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    // Add a QoE report.
    let qoe_pdu = GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
        frame_id: 0,
        timestamp: 1000,
        time_diff_se: 50,
        time_diff_dr: 3000,
    });
    let qoe_payload = encode_pdu(&qoe_pdu);
    let _output = server.process(0, &qoe_payload).expect("process failed");
    assert!(server.qoe_snapshot().is_some());

    // Reset clears all statistics.
    server.reset_qoe();
    assert!(server.qoe_snapshot().is_none());
}

#[test]
fn mixed_and_progressive_senders_count_backpressure_in_qoe() {
    use ironrdp_egfx::pdu::QoeFrameAcknowledgePdu;

    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::empty(),
    });
    server.set_max_frames_in_flight(1);

    // The snapshot only exists once there is a QoE report or an RTT sample.
    let qoe_pdu = GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
        frame_id: 0,
        timestamp: 1000,
        time_diff_se: 50,
        time_diff_dr: 3000,
    });
    server.process(0, &encode_pdu(&qoe_pdu)).expect("process QoE report");
    assert_eq!(server.qoe_snapshot().expect("QoE snapshot").backpressure_count, 0);

    // One frame in flight is the limit, so the senders refuse everything after it.
    let tiles = vec![clearcodec_tile(0, 0, 16, 16)];
    assert!(server.send_mixed_frame(surface_id, tiles, 0).is_some());
    assert!(server.should_backpressure());

    let tiles = vec![clearcodec_tile(0, 0, 16, 16)];
    assert!(server.send_mixed_frame(surface_id, tiles, 16).is_none());
    assert_eq!(server.qoe_snapshot().expect("QoE snapshot").backpressure_count, 1);

    assert!(
        server
            .send_remotefx_progressive_frame(surface_id, 1, vec![0; 4], 33)
            .is_none()
    );
    assert_eq!(server.qoe_snapshot().expect("QoE snapshot").backpressure_count, 2);
}

// ============================================================================
// Solid Fill Tests
// ============================================================================

/// Distinct bytes, so a swapped or dropped component shows.
const FILL_COLOR: ironrdp_egfx::pdu::Color = ironrdp_egfx::pdu::Color {
    b: 0x10,
    g: 0x20,
    r: 0x30,
    xa: 0xFF,
};

fn one_pixel() -> ExclusiveRectangle {
    ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 1,
        bottom: 1,
    }
}

fn fill_rectangles() -> Vec<ExclusiveRectangle> {
    vec![
        ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 64,
            bottom: 2,
        },
        ExclusiveRectangle {
            left: 10,
            top: 20,
            right: 30,
            bottom: 40,
        },
    ]
}

fn solid_fill_server() -> (GraphicsPipelineServer, u16) {
    mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    })
}

// oracle: spec MS-RDPEGFX §2.2.2.4 (surfaceId is the destination surface, fillPixel the color and fillRects the rectangles to be filled)
// oracle: spec MS-RDPEGFX §3.2.5.4 (an RDPGFX_SOLIDFILL_PDU MUST be part of a logical frame delineated by RDPGFX_START_FRAME_PDU and RDPGFX_END_FRAME_PDU)
// oracle: spec MS-RDPEGFX §2.2.2.12 (the frameId of RDPGFX_END_FRAME_PDU is the ID assigned to the frame in RDPGFX_START_FRAME_PDU)
// oracle: spec MS-RDPEGFX §2.2.3.1 (RDPGFX_CAPSET_VERSION8 has no flag that concerns a solid fill)
#[test]
fn a_solid_fill_is_sent_with_its_color_and_rectangles() {
    let (mut server, surface_id) = solid_fill_server();

    let frame_id = server
        .try_send_solid_fill(surface_id, FILL_COLOR, fill_rectangles(), 42)
        .expect("queue solid fill");

    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::SolidFill(fill),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(start.frame_id, frame_id);
            assert_eq!(end.frame_id, start.frame_id);
            assert_eq!(fill.surface_id, surface_id);
            assert_eq!(fill.fill_pixel, FILL_COLOR);
            assert_eq!(fill.rectangles, fill_rectangles());
        }
        pdus => panic!("expected StartFrame, SolidFill, EndFrame; got {pdus:?}"),
    }
}

#[rstest]
// oracle: mutant accepting an empty rectangle, so a fill that draws nothing there is sent
#[case::empty_width(ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 })]
// oracle: mutant accepting an empty rectangle, so a fill that draws nothing there is sent
#[case::empty_height(ExclusiveRectangle { left: 0, top: 4, right: 8, bottom: 4 })]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (intersect_rect fails a rectangle whose left is past its right, so gdi_SolidFill fails the command)
#[case::inverted(ExclusiveRectangle { left: 8, top: 0, right: 4, bottom: 4 })]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (intersect_rect fails a rectangle whose left is past the surface's width, so gdi_SolidFill fails the command)
#[case::starting_past_the_right_edge(ExclusiveRectangle { left: 65, top: 0, right: 70, bottom: 4 })]
// oracle: spec MS-RDPEGFX §2.2.2.4 (fillRects specifies rectangles on the destination surface)
#[case::past_the_right_edge(ExclusiveRectangle { left: 60, top: 0, right: 65, bottom: 4 })]
// oracle: spec MS-RDPEGFX §2.2.2.4 (fillRects specifies rectangles on the destination surface)
#[case::past_the_bottom_edge(ExclusiveRectangle { left: 0, top: 60, right: 4, bottom: 65 })]
fn a_solid_fill_with_a_rectangle_the_client_cannot_fill_is_refused(#[case] bad: ExclusiveRectangle) {
    let (mut server, surface_id) = solid_fill_server();
    // The bad rectangle comes last, so a check of only the first ones lets it through.
    let mut rectangles = fill_rectangles();
    rectangles.push(bad);

    assert_eq!(
        server.try_send_solid_fill(surface_id, FILL_COLOR, rectangles, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant accepting an empty list, so a frame that draws nothing is sent
#[test]
fn a_solid_fill_of_no_rectangles_is_refused() {
    let (mut server, surface_id) = solid_fill_server();

    assert_eq!(
        server.try_send_solid_fill(surface_id, FILL_COLOR, Vec::new(), 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.2.4 (fillRectCount is a 16-bit unsigned integer that specifies the number of rectangles)
#[test]
fn a_solid_fill_of_as_many_rectangles_as_the_count_can_hold_is_sent() {
    let (mut server, surface_id) = solid_fill_server();
    let pixel = one_pixel();

    server
        .try_send_solid_fill(surface_id, FILL_COLOR, vec![pixel; usize::from(u16::MAX)], 0)
        .expect("queue solid fill");

    match decode_drained_pdus(&mut server).as_slice() {
        [_, GfxPdu::SolidFill(fill), _] => assert_eq!(fill.rectangles.len(), usize::from(u16::MAX)),
        pdus => panic!("expected StartFrame, SolidFill, EndFrame; got {} PDUs", pdus.len()),
    }
}

// oracle: spec MS-RDPEGFX §2.2.2.4 (fillRectCount is a 16-bit unsigned integer that specifies the number of rectangles)
#[test]
fn a_solid_fill_of_more_rectangles_than_the_count_can_hold_is_refused() {
    let (mut server, surface_id) = solid_fill_server();
    let pixel = one_pixel();

    assert_eq!(
        server.try_send_solid_fill(surface_id, FILL_COLOR, vec![pixel; usize::from(u16::MAX) + 1], 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §1.7 (the capability exchange takes place before any graphics messages flow on the wire)
#[test]
fn a_solid_fill_is_not_sent_before_the_capabilities_are_confirmed() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));

    assert_eq!(
        server.try_send_solid_fill(0, FILL_COLOR, fill_rectangles(), 0),
        Err(FrameSubmissionError::NotReady)
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.2.5.4 (the target surface identified in the surfaceId field MUST exist on the client)
#[test]
fn a_solid_fill_of_an_unknown_surface_is_refused() {
    let (mut server, surface_id) = solid_fill_server();

    assert_eq!(
        server.try_send_solid_fill(surface_id + 1, FILL_COLOR, fill_rectangles(), 0),
        Err(FrameSubmissionError::UnknownSurface {
            surface_id: surface_id + 1
        })
    );
    assert!(!server.has_pending_output());
}

/// A server whose acknowledgement window of one frame is full.
fn backpressured_solid_fill_server() -> (GraphicsPipelineServer, u16) {
    let (mut server, surface_id) = solid_fill_server();
    server.set_max_frames_in_flight(1);
    server
        .try_send_solid_fill(surface_id, FILL_COLOR, fill_rectangles(), 0)
        .expect("first fill");
    server.drain_output();
    (server, surface_id)
}

// oracle: mutant dropping the backpressure check, so a client that is behind is sent more frames
#[test]
fn a_solid_fill_is_refused_under_backpressure() {
    let (mut server, surface_id) = backpressured_solid_fill_server();

    assert_eq!(
        server.try_send_solid_fill(surface_id, FILL_COLOR, fill_rectangles(), 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
    assert!(!server.has_pending_output());
}

// oracle: mutant a refused solid fill left out of the QoE backpressure count, or a malformed one counted in it
#[test]
fn a_refused_solid_fill_is_counted_as_backpressure_in_qoe() {
    use ironrdp_egfx::pdu::QoeFrameAcknowledgePdu;

    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::empty(),
    });
    server.set_max_frames_in_flight(1);
    // The snapshot only exists once there is a QoE report or an RTT sample.
    let qoe_pdu = GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
        frame_id: 0,
        timestamp: 1000,
        time_diff_se: 50,
        time_diff_dr: 3000,
    });
    server.process(0, &encode_pdu(&qoe_pdu)).expect("process QoE report");
    server
        .try_send_solid_fill(surface_id, FILL_COLOR, fill_rectangles(), 0)
        .expect("queue the one frame allowed in flight");

    assert!(
        server
            .try_send_solid_fill(surface_id, FILL_COLOR, Vec::new(), 16)
            .is_err()
    );
    assert_eq!(server.qoe_snapshot().expect("QoE snapshot").backpressure_count, 0);

    assert!(
        server
            .try_send_solid_fill(surface_id, FILL_COLOR, fill_rectangles(), 33)
            .is_err()
    );
    assert_eq!(server.qoe_snapshot().expect("QoE snapshot").backpressure_count, 1);
}

// oracle: mutant moving the empty-list and empty-rectangle check after the backpressure check, so a malformed argument is reported as backpressure
#[rstest]
#[case::empty_list(Vec::new())]
#[case::empty_rectangle(vec![ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 }])]
fn a_malformed_solid_fill_is_refused_even_when_backpressured(#[case] rectangles: Vec<ExclusiveRectangle>) {
    let (mut server, surface_id) = backpressured_solid_fill_server();

    assert_eq!(
        server.try_send_solid_fill(surface_id, FILL_COLOR, rectangles, 16),
        Err(FrameSubmissionError::InvalidFrame)
    );
}

// ============================================================================
// Uncompressed Frame Tests
// ============================================================================

#[test]
fn test_send_uncompressed_frame_queues_correctly() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    // V8 client: EGFX but no H.264
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    let surface_id = server.create_surface(64, 64).unwrap();
    server.map_surface_to_output(surface_id, 0, 0);
    server.drain_output(); // Clear setup PDUs

    // 64x64 XRGB = 16384 bytes
    let pixel_data = vec![0xFFu8; 64 * 64 * 4];
    let frame_id = server.send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 0);
    assert!(frame_id.is_some());

    // Output: StartFrame + WireToSurface1 + EndFrame
    let output = server.drain_output();
    assert_eq!(output.len(), 3);
}

#[test]
fn test_send_uncompressed_frame_backpressure() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    server.set_max_frames_in_flight(1);

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    let surface_id = server.create_surface(64, 64).unwrap();
    server.drain_output();

    let pixel_data = vec![0xFFu8; 64 * 64 * 4];

    // First frame succeeds
    let frame1 = server.send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 0);
    assert!(frame1.is_some());

    // Second frame blocked by backpressure
    let frame2 = server.send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 16);
    assert!(frame2.is_none());
}

#[test]
fn uncompressed_region_is_placed_at_its_rectangle() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    let region = ExclusiveRectangle {
        left: 4,
        top: 6,
        right: 20,
        bottom: 14,
    };
    let pixels = vec![0xABu8; 16 * 8 * 4];

    server
        .try_send_uncompressed_region(surface_id, &pixels, region.clone(), 42)
        .expect("queue region");

    let pdus = decode_drained_pdus(&mut server);
    assert_eq!(pdus.len(), 3, "StartFrame, WireToSurface1 and EndFrame");
    let GfxPdu::WireToSurface1(wire) = &pdus[1] else {
        panic!("expected WireToSurface1");
    };
    assert_eq!(wire.surface_id, surface_id);
    assert_eq!(wire.codec_id, Codec1Type::Uncompressed);
    assert_eq!(wire.destination_rectangle, region);
    assert_eq!(wire.bitmap_data, pixels);
    assert_eq!(server.frames_in_flight(), 1);
}

#[test]
fn bgra_region_sends_uncompressed_color_and_extracted_alpha_in_one_frame() {
    // oracle: spec MS-RDPEGFX §2.2.1.3 (RDPGFX_COLOR32 stores alpha in byte 3) and §3.3.5.1 (Alpha sets window opacity)
    // oracle: mutant splitting Uncompressed and Alpha into separate frames or extracting the wrong BGRA byte
    let (mut server, _) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    let surface_id = server
        .create_surface_with_format(16, 16, PixelFormat::ARgb)
        .expect("create ARGB surface");
    server.drain_output();

    let region = ExclusiveRectangle {
        left: 2,
        top: 1,
        right: 4,
        bottom: 3,
    };
    let bgra = [
        0x10, 0x20, 0x30, 0x00, // pixel (0, 0): alpha 0x00
        0x11, 0x21, 0x31, 0x55, // pixel (1, 0): alpha 0x55
        0x12, 0x22, 0x32, 0xAA, // pixel (0, 1): alpha 0xAA
        0x13, 0x23, 0x33, 0xFF, // pixel (1, 1): alpha 0xFF
    ];
    let expected_alpha = [0x00, 0x55, 0xAA, 0xFF];

    let frame_id = server
        .try_send_bgra_region(surface_id, &bgra, region.clone(), 19)
        .expect("queue BGRA region");

    assert_eq!(server.frames_in_flight(), 1);
    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::WireToSurface1(color),
            GfxPdu::WireToSurface1(alpha),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(start.frame_id, frame_id);
            assert_eq!(end.frame_id, frame_id);
            assert_eq!(color.surface_id, surface_id);
            assert_eq!(color.codec_id, Codec1Type::Uncompressed);
            assert_eq!(color.pixel_format, PixelFormat::ARgb);
            assert_eq!(color.destination_rectangle, region);
            assert_eq!(color.bitmap_data, bgra);
            assert_eq!(alpha.surface_id, surface_id);
            assert_eq!(alpha.codec_id, Codec1Type::Alpha);
            assert_eq!(alpha.pixel_format, PixelFormat::ARgb);
            assert_eq!(alpha.destination_rectangle, region);
            assert_eq!(decode_alpha(&alpha.bitmap_data, &region), expected_alpha);
        }
        pdus => panic!("expected StartFrame, Uncompressed, Alpha, EndFrame; got {pdus:?}"),
    }
}

#[test]
fn bgra_region_rejects_an_opaque_surface_without_queuing_color() {
    // oracle: spec MS-RDPEGFX §2.2.1.4 (XRGB has no valid alpha)
    // oracle: mutant a rejected BGRA update queues color or consumes the last frame slot
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 1,
        bottom: 1,
    };
    assert_eq!(
        server.try_send_bgra_region(surface_id, &[1, 2, 3, 128], region, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 0);
}

#[test]
fn alpha_region_goes_through_the_alpha_codec() {
    // oracle: spec MS-RDPEGFX §3.3.5.1 (only the Alpha codec sets a window surface's alpha)
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    let region = ExclusiveRectangle {
        left: 2,
        top: 3,
        right: 6,
        bottom: 5,
    };
    let alpha = [0, 0, 0x80, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

    server
        .try_send_alpha_region(surface_id, &alpha, region.clone(), 7)
        .expect("queue alpha");

    let pdus = decode_drained_pdus(&mut server);
    assert_eq!(pdus.len(), 3, "StartFrame, WireToSurface1 and EndFrame");
    let GfxPdu::WireToSurface1(wire) = &pdus[1] else {
        panic!("expected WireToSurface1");
    };
    assert_eq!(wire.codec_id, Codec1Type::Alpha);
    assert_eq!(wire.destination_rectangle, region);
    assert_eq!(wire.bitmap_data, ironrdp_graphics::alpha::encode(&alpha));
}

#[test]
fn alpha_region_rejects_a_wrong_pixel_count() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };

    assert_eq!(
        server.try_send_alpha_region(surface_id, &[0xFF; 15], region, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(server.drain_output().is_empty(), "a rejected region queues nothing");
}

#[rstest]
#[case::empty_width(ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 }, 0)]
#[case::empty_height(ExclusiveRectangle { left: 0, top: 4, right: 8, bottom: 4 }, 0)]
#[case::inverted(ExclusiveRectangle { left: 8, top: 0, right: 4, bottom: 4 }, 16)]
#[case::past_the_right_edge(ExclusiveRectangle { left: 60, top: 0, right: 65, bottom: 4 }, 5 * 4 * 4)]
#[case::past_the_bottom_edge(ExclusiveRectangle { left: 0, top: 60, right: 4, bottom: 65 }, 4 * 5 * 4)]
#[case::payload_too_short(ExclusiveRectangle { left: 0, top: 0, right: 4, bottom: 4 }, 4 * 4 * 4 - 1)]
#[case::payload_too_long(ExclusiveRectangle { left: 0, top: 0, right: 4, bottom: 4 }, 4 * 4 * 4 + 4)]
fn uncompressed_region_rejects_what_the_client_cannot_place(#[case] region: ExclusiveRectangle, #[case] len: usize) {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });

    assert_eq!(
        server.try_send_uncompressed_region(surface_id, &vec![0u8; len], region, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(server.drain_output().is_empty(), "a rejected region queues nothing");
    assert_eq!(server.frames_in_flight(), 0);
}

#[test]
fn uncompressed_region_reports_why_it_wasn_t_sent() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };
    let pixels = vec![0u8; 4 * 4 * 4];
    assert_eq!(
        server.try_send_uncompressed_region(0, &pixels, region.clone(), 0),
        Err(FrameSubmissionError::NotReady)
    );

    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    assert_eq!(
        server.try_send_uncompressed_region(surface_id + 1, &pixels, region.clone(), 0),
        Err(FrameSubmissionError::UnknownSurface {
            surface_id: surface_id + 1
        })
    );

    server.set_max_frames_in_flight(1);
    server
        .try_send_uncompressed_region(surface_id, &pixels, region.clone(), 0)
        .expect("first region");
    assert_eq!(
        server.try_send_uncompressed_region(surface_id, &pixels, region, 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
}

#[rstest]
#[case::empty_region(ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 }, 0)]
#[case::payload_too_short(ExclusiveRectangle { left: 0, top: 0, right: 4, bottom: 4 }, 4 * 4 * 4 - 1)]
fn uncompressed_region_reports_a_malformed_argument_even_when_backpressured(
    #[case] region: ExclusiveRectangle,
    #[case] len: usize,
) {
    use ironrdp_egfx::pdu::QoeFrameAcknowledgePdu;

    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    server.set_max_frames_in_flight(1);
    // The snapshot only exists once there is a QoE report or an RTT sample.
    let qoe_pdu = GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
        frame_id: 0,
        timestamp: 1000,
        time_diff_se: 50,
        time_diff_dr: 3000,
    });
    server.process(0, &encode_pdu(&qoe_pdu)).expect("process QoE report");
    let valid = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };
    server
        .try_send_uncompressed_region(surface_id, &[0u8; 4 * 4 * 4], valid, 0)
        .expect("first region");
    assert!(server.should_backpressure());
    let before = server.qoe_snapshot().expect("QoE snapshot").backpressure_count;

    assert_eq!(
        server.try_send_uncompressed_region(surface_id, &vec![0u8; len], region, 16),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert_eq!(
        server.qoe_snapshot().expect("QoE snapshot").backpressure_count,
        before,
        "a malformed region isn't a backpressure rejection"
    );

    // Whether a well-formed region lies inside the surface needs the surface, so
    // backpressure is reported first for one that doesn't.
    let outside = ExclusiveRectangle {
        left: 60,
        top: 0,
        right: 65,
        bottom: 4,
    };
    assert!(matches!(
        server.try_send_uncompressed_region(surface_id, &[0u8; 5 * 4 * 4], outside, 16),
        Err(FrameSubmissionError::Backpressured { .. })
    ));
    assert_eq!(
        server.qoe_snapshot().expect("QoE snapshot").backpressure_count,
        before + 1
    );
}

// oracle: spec MS-RDPEGFX §2.2.2.1 (RDPGFX_CODECID_CAVIDEO is 0x0003, then pixelFormat, destRect, bitmapDataLength and bitmapData)
// oracle: spec MS-RDPEGFX §2.2.1.5 (cmdId 0x0001 for RDPGFX_WIRE_TO_SURFACE_PDU_1, flags zero, pduLength includes the 8 bytes of the header)
// oracle: spec MS-RDPEGFX §2.2.1.2 (left, top, right and bottom, with exclusive right and bottom bounds)
// oracle: spec MS-RDPEGFX §2.2.1.4 (PIXEL_FORMAT_XRGB_8888 is 0x20)
// oracle: spec MS-RDPEGFX §3.2.5.1 (an RDPGFX_WIRE_TO_SURFACE_PDU_1 MUST be part of a logical frame delineated by RDPGFX_START_FRAME_PDU and RDPGFX_END_FRAME_PDU)
#[test]
fn a_remotefx_region_is_sent_with_the_cavideo_codec_id() {
    let (mut server, _) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    // A second surface, so that the surface ID on the wire isn't zero.
    let surface_id = server.create_surface(64, 64).expect("create surface");
    server.drain_output();
    let region = ExclusiveRectangle {
        left: 16,
        top: 8,
        right: 48,
        bottom: 40,
    };

    // The server doesn't read the RemoteFX message, so any bytes stand in for one.
    server
        .try_send_remotefx_region(surface_id, vec![0xA1, 0xB2, 0xC3], region, 0)
        .expect("queue the RemoteFX region");

    let output = server.drain_output();
    assert_eq!(output.len(), 3, "StartFrame, WireToSurface1 and EndFrame");
    let encoded = encode_vec(output[1].as_ref()).expect("encode DVC message");
    let mut pdu = Vec::new();
    Decompressor::new()
        .decompress(&encoded, &mut pdu)
        .expect("decompress WireToSurface1");
    assert_eq!(
        pdu,
        [
            0x01, 0x00, // cmdId
            0x00, 0x00, // flags
            0x1C, 0x00, 0x00, 0x00, // pduLength
            0x01, 0x00, // surfaceId
            0x03, 0x00, // codecId
            0x20, // pixelFormat
            0x10, 0x00, // destRect.left
            0x08, 0x00, // destRect.top
            0x30, 0x00, // destRect.right
            0x28, 0x00, // destRect.bottom
            0x03, 0x00, 0x00, 0x00, // bitmapDataLength
            0xA1, 0xB2, 0xC3, // bitmapData
        ]
    );
}

// oracle: spec MS-RDPEGFX §3.2.5.1 (an RDPGFX_WIRE_TO_SURFACE_PDU_1 MUST be part of a logical frame delineated by RDPGFX_START_FRAME_PDU and RDPGFX_END_FRAME_PDU)
// oracle: spec MS-RDPEGFX §3.2.5.12 (once the RDPGFX_END_FRAME_PDU is sent, the frame ID MUST be added to the Unacknowledged Frames)
#[test]
fn a_remotefx_region_is_a_frame_the_client_acknowledges() {
    let (mut server, surface_id) = server_at_10_4();
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 64,
        bottom: 64,
    };

    let frame_id = server
        .try_send_remotefx_region(surface_id, vec![0xA1], region, 0)
        .expect("queue the RemoteFX region");

    let pdus = decode_drained_pdus(&mut server);
    let [
        GfxPdu::StartFrame(start),
        GfxPdu::WireToSurface1(_),
        GfxPdu::EndFrame(end),
    ] = pdus.as_slice()
    else {
        panic!("expected StartFrame, WireToSurface1 and EndFrame, got {pdus:?}");
    };
    assert_eq!((start.frame_id, end.frame_id), (frame_id, frame_id));
    assert_eq!(server.frames_in_flight(), 1);
}

// oracle: spec MS-RDPEGFX §2.2.3.1 (for a client that sets RDPGFX_CAPS_FLAG_THINCLIENT the RemoteFX Codec MUST be used in place of the RemoteFX Progressive Codec)
// oracle: spec MS-RDPEGFX §2.2.3.2 (RDPGFX_CAPSET_VERSION81 takes the definition of RDPGFX_CAPS_FLAG_THINCLIENT from §2.2.3.1)
// oracle: spec MS-RDPEGFX §3.2.5.12 (once the RDPGFX_END_FRAME_PDU is sent, the frame ID MUST be added to the Unacknowledged Frames)
#[rstest]
#[case::v8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT })]
#[case::v8_1(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT })]
#[case::v8_1_with_avc420(CapabilitySet::V8_1 {
    flags: CapabilitiesV81Flags::SMALL_CACHE
        .union(CapabilitiesV81Flags::AVC420_ENABLED)
        .union(CapabilitiesV81Flags::THIN_CLIENT),
})]
fn a_thinclient_client_is_sent_remotefx(#[case] client_caps: CapabilitySet) {
    let (mut server, surface_id) = mixed_frame_server(client_caps);
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 64,
        bottom: 64,
    };

    assert!(
        server
            .try_send_remotefx_region(surface_id, vec![0xA1], region, 0)
            .is_ok()
    );
    server.drain_output();
    assert_eq!(server.frames_in_flight(), 1);
}

// oracle: mutant dropping the region checks, so a bitmap the client can't place on the surface is sent
#[rstest]
#[case::empty_width(ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 })]
#[case::empty_height(ExclusiveRectangle { left: 0, top: 4, right: 8, bottom: 4 })]
#[case::inverted(ExclusiveRectangle { left: 8, top: 0, right: 4, bottom: 4 })]
#[case::past_the_right_edge(ExclusiveRectangle { left: 60, top: 0, right: 65, bottom: 4 })]
#[case::past_the_bottom_edge(ExclusiveRectangle { left: 0, top: 60, right: 4, bottom: 65 })]
fn a_remotefx_region_the_client_cannot_place_is_refused(#[case] region: ExclusiveRectangle) {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });

    assert_eq!(
        server.try_send_remotefx_region(surface_id, vec![0xA1], region, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPRFX §3.1.8.3.1 (the first message in a RemoteFX stream MUST be the TS_RFX_SYNC message, so an empty payload isn't a stream)
#[test]
fn an_empty_remotefx_payload_is_refused() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };

    assert_eq!(
        server.try_send_remotefx_region(surface_id, Vec::new(), region, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §1.7 (the capability exchange takes place before any graphics messages flow on the wire)
#[test]
fn a_remotefx_region_is_not_sent_before_the_capabilities_are_confirmed() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };

    assert_eq!(
        server.try_send_remotefx_region(0, vec![0xA1], region, 0),
        Err(FrameSubmissionError::NotReady)
    );
    assert!(server.drain_output().is_empty());
}

// oracle: spec MS-RDPEGFX §3.2.5.1 (the target surface identified in the surfaceId field MUST exist on the client)
#[test]
fn a_remotefx_region_of_an_unknown_surface_is_refused() {
    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };

    assert_eq!(
        server.try_send_remotefx_region(surface_id + 1, vec![0xA1], region, 0),
        Err(FrameSubmissionError::UnknownSurface {
            surface_id: surface_id + 1
        })
    );
    assert!(server.drain_output().is_empty());
}

// oracle: mutant dropping the backpressure check or its count, so a client that is behind is sent more frames unrecorded
#[test]
fn a_remotefx_region_is_refused_and_counted_under_backpressure() {
    use ironrdp_egfx::pdu::QoeFrameAcknowledgePdu;

    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    server.set_max_frames_in_flight(1);
    // The snapshot only exists once there is a QoE report or an RTT sample.
    let qoe_pdu = GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
        frame_id: 0,
        timestamp: 1000,
        time_diff_se: 50,
        time_diff_dr: 3000,
    });
    server.process(0, &encode_pdu(&qoe_pdu)).expect("process QoE report");
    let region = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };
    server
        .try_send_remotefx_region(surface_id, vec![0xA1], region.clone(), 0)
        .expect("first region");
    server.drain_output();
    let before = server.qoe_snapshot().expect("QoE snapshot").backpressure_count;

    assert_eq!(
        server.try_send_remotefx_region(surface_id, vec![0xA1], region, 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
    assert!(server.drain_output().is_empty());
    assert_eq!(
        server.qoe_snapshot().expect("QoE snapshot").backpressure_count,
        before + 1
    );
}

// oracle: mutant dropping the early empty-region and empty-payload check, so a malformed argument under backpressure is reported and counted as backpressure
#[rstest]
#[case::empty_region(ExclusiveRectangle { left: 8, top: 0, right: 8, bottom: 4 }, vec![0xA1])]
#[case::empty_payload(ExclusiveRectangle { left: 0, top: 0, right: 4, bottom: 4 }, Vec::new())]
fn a_malformed_remotefx_region_is_refused_even_when_backpressured(
    #[case] region: ExclusiveRectangle,
    #[case] rfx_data: Vec<u8>,
) {
    use ironrdp_egfx::pdu::QoeFrameAcknowledgePdu;

    let (mut server, surface_id) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    });
    server.set_max_frames_in_flight(1);
    // The snapshot only exists once there is a QoE report or an RTT sample.
    let qoe_pdu = GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
        frame_id: 0,
        timestamp: 1000,
        time_diff_se: 50,
        time_diff_dr: 3000,
    });
    server.process(0, &encode_pdu(&qoe_pdu)).expect("process QoE report");
    let valid = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };
    server
        .try_send_remotefx_region(surface_id, vec![0xA1], valid, 0)
        .expect("first region");
    assert!(server.should_backpressure());
    let before = server.qoe_snapshot().expect("QoE snapshot").backpressure_count;

    assert_eq!(
        server.try_send_remotefx_region(surface_id, rfx_data, region, 16),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert_eq!(
        server.qoe_snapshot().expect("QoE snapshot").backpressure_count,
        before,
        "a malformed argument isn't a backpressure rejection"
    );

    // Whether a well-formed region lies inside the surface needs the surface, so backpressure is reported first for one
    // that doesn't.
    let outside = ExclusiveRectangle {
        left: 60,
        top: 0,
        right: 65,
        bottom: 4,
    };
    assert!(matches!(
        server.try_send_remotefx_region(surface_id, vec![0xA1], outside, 16),
        Err(FrameSubmissionError::Backpressured { .. })
    ));
    assert_eq!(
        server.qoe_snapshot().expect("QoE snapshot").backpressure_count,
        before + 1
    );
}

#[test]
fn test_frames_sent_while_acknowledgement_is_suspended_do_not_hold_backpressure() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    server.set_max_frames_in_flight(1);

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    let surface_id = server.create_surface(64, 64).unwrap();
    server.drain_output();

    let pixel_data = vec![0xFFu8; 64 * 64 * 4];

    let frame1 = server
        .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 0)
        .expect("first frame");

    // [MS-RDPEGFX] 2.2.2.13: a queue depth of SUSPEND_FRAME_ACKNOWLEDGEMENT
    // means the client stops sending Frame Acknowledge until it says otherwise.
    let suspend = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        queue_depth: QueueDepth::Suspend,
        frame_id: frame1,
        total_frames_decoded: 1,
    });
    let _output = server.process(0, &encode_pdu(&suspend)).expect("suspend ack");

    // The pause outlasts the in-flight window by a wide margin, and none of
    // these frames will be acknowledged.
    let mut last_frame = frame1;
    for index in 1..=5 {
        last_frame = server
            .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, index * 16)
            .expect("a suspended client must not throttle the encoder");
    }
    server.drain_output();

    // The client comes back and acknowledges normally.
    let resume = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        queue_depth: QueueDepth::AvailableBytes(8),
        frame_id: last_frame,
        total_frames_decoded: 6,
    });
    let _output = server.process(0, &encode_pdu(&resume)).expect("resume ack");

    assert!(
        server
            .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 96)
            .is_some(),
        "frames counted during the pause hold backpressure on for good: with no \
         frame going out there is no End Frame left for the client to acknowledge"
    );
    assert_eq!(server.frames_in_flight(), 1, "resume must restore tracking");
    assert!(server.should_backpressure());
}

#[test]
fn test_suspension_does_not_shrink_the_window_for_the_rest_of_the_connection() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);
    server.set_max_frames_in_flight(3);

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    let surface_id = server.create_surface(64, 64).unwrap();
    server.drain_output();
    let pixel_data = vec![0xFFu8; 64 * 64 * 4];

    // Fill the window, then suspend. The frames already in flight will not be
    // acknowledged either -- the suspension covers them as much as the ones
    // that follow.
    let mut first = None;
    let mut last = 0;
    for index in 0..3 {
        let id = server
            .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, index * 16)
            .expect("window not yet full");
        first.get_or_insert(id);
        last = id;
    }

    let suspend = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        queue_depth: QueueDepth::Suspend,
        frame_id: first.expect("a frame went out"),
        total_frames_decoded: 1,
    });
    let _output = server.process(0, &encode_pdu(&suspend)).expect("suspend ack");

    // The client opts back in by acknowledging a frame it actually decoded
    // ([MS-RDPEGFX] 2.2.2.13 -- the resume ack names an END_FRAME), not a
    // fabricated id. That frame was cleared from tracking by the suspension,
    // so this exercises the untracked-but-issued path.
    let resume = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        queue_depth: QueueDepth::AvailableBytes(8),
        frame_id: last,
        total_frames_decoded: 2,
    });
    let _output = server.process(0, &encode_pdu(&resume)).expect("resume ack");
    server.drain_output();

    // The whole window has to be available again. Frames stranded by the
    // suspension are never acknowledged, so leaving them tracked shrinks the
    // window permanently -- here to one frame instead of three.
    for index in 0..3 {
        assert!(
            server
                .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 100 + index * 16)
                .is_some(),
            "frame {index} after resume was held back by a frame stranded in the pause"
        );
    }
    assert_eq!(server.frames_in_flight(), 3);
    assert!(server.should_backpressure());
}

#[test]
fn test_a_suspending_acknowledgement_still_acknowledges_its_frame() {
    let handler = Box::new(TestHandler::new());
    let mut server = GraphicsPipelineServer::new(handler);

    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    let payload = encode_pdu(&client_caps_pdu);
    let _output = server.process(0, &payload).expect("process failed");

    let surface_id = server.create_surface(64, 64).unwrap();
    server.drain_output();
    let pixel_data = vec![0xFFu8; 64 * 64 * 4];

    let frame_id = server
        .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 0)
        .expect("first frame");

    // The PDU that suspends also acknowledges a frame, and that frame carries
    // the round-trip sample the QoE report is built from. Dropping it because
    // the same PDU happens to suspend loses the measurement.
    let suspend = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        queue_depth: QueueDepth::Suspend,
        frame_id,
        total_frames_decoded: 1,
    });
    let _output = server.process(0, &encode_pdu(&suspend)).expect("suspend ack");

    assert!(
        server.qoe_snapshot().is_some(),
        "the suspending acknowledgement was not counted, so no round-trip sample exists"
    );
}

// oracle: mutant keeping an expired frame in the window, or expiring a frame sent after the cutoff
// oracle: mutant dropping queued output on expiry, or a late acknowledgement releasing a frame or setting queue depth
#[test]
fn test_expiring_a_frame_makes_room_for_another() {
    let (mut server, _) = server_after_advertising(
        Box::new(TestHandler::new()),
        CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        },
    );
    server.set_max_frames_in_flight(2);
    let surface_id = server.create_surface(64, 64).unwrap();
    let pixel_data = vec![0xFFu8; 64 * 64 * 4];

    let first = server
        .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 0)
        .expect("first frame");
    let cutoff = Instant::now();
    server
        .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 16)
        .expect("second frame");
    assert!(server.should_backpressure());

    let expired: Vec<u32> = server
        .expire_frames(cutoff)
        .iter()
        .map(|frame| frame.frame_id)
        .collect();

    assert_eq!(expired, [first]);
    assert_eq!(server.frames_in_flight(), 1);
    assert!(!server.should_backpressure());

    let queued_frames = decode_drained_pdus(&mut server)
        .iter()
        .filter(|pdu| matches!(pdu, GfxPdu::EndFrame(_)))
        .count();
    assert_eq!(queued_frames, 2);

    let late = ack_pdu(first, QueueDepth::AvailableBytes(4096));
    server.process(0, &encode_pdu(&late)).expect("late ack");
    assert_eq!(server.frames_in_flight(), 1);
    assert_eq!(server.client_queue_depth(), 0);
}

// oracle: spec MS-RDPEGFX §3.2.5.13 (a suspended server must not wait on unacknowledged frames)
#[test]
fn test_a_suspension_naming_an_expired_frame_still_suspends() {
    let (mut server, _) = server_after_advertising(
        Box::new(TestHandler::new()),
        CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        },
    );
    server.set_max_frames_in_flight(1);
    let surface_id = server.create_surface(64, 64).unwrap();
    let pixel_data = vec![0xFFu8; 64 * 64 * 4];

    let frame_id = server
        .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, 0)
        .expect("first frame");
    assert_eq!(server.expire_frames(Instant::now()).len(), 1);

    let suspend = ack_pdu(frame_id, QueueDepth::Suspend);
    server.process(0, &encode_pdu(&suspend)).expect("suspend ack");

    for index in 1..=3 {
        server
            .send_uncompressed_frame(surface_id, &pixel_data, 64, 64, index * 16)
            .expect("a suspended client must not throttle the encoder");
    }
}

// ============================================================================
// Surface To Surface Tests
// ============================================================================

fn point(x: u16, y: u16) -> Point {
    Point { x, y }
}

/// A server with a 64x64 source surface and a 32x16 destination, so a copy checked against the wrong surface shows.
fn surface_copy_server() -> (GraphicsPipelineServer, u16, u16) {
    let (mut server, source) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    });
    let destination = server.create_surface(32, 16).expect("create destination surface");
    server.drain_output();
    (server, source, destination)
}

/// A 16x4 rectangle of the source surface.
const COPY_SOURCE: ExclusiveRectangle = ExclusiveRectangle {
    left: 8,
    top: 8,
    right: 24,
    bottom: 12,
};

/// The origin of the destination, and the point whose copy ends at its bottom-right corner.
fn copy_points() -> Vec<Point> {
    vec![point(0, 0), point(16, 12)]
}

// oracle: spec MS-RDPEGFX §2.2.2.5 (surfaceIdSrc, surfaceIdDest, rectSrc bounding the source bitmap and destPts, the target points on the destination surface)
// oracle: spec MS-RDPEGFX §3.2.5.5 (an RDPGFX_SURFACE_TO_SURFACE_PDU MUST be part of a logical frame delineated by RDPGFX_START_FRAME_PDU and RDPGFX_END_FRAME_PDU)
// oracle: spec MS-RDPEGFX §2.2.2.12 (the frameId of RDPGFX_END_FRAME_PDU is the ID assigned to the frame in RDPGFX_START_FRAME_PDU)
// oracle: spec MS-RDPEGFX §2.2.3.1 (RDPGFX_CAPSET_VERSION8 has no flag that concerns a surface copy)
#[test]
fn a_surface_copy_is_sent_with_its_rectangle_and_points() {
    let (mut server, source, destination) = surface_copy_server();

    let frame_id = server
        .try_send_surface_to_surface(source, COPY_SOURCE, destination, copy_points(), 42)
        .expect("queue surface copy");

    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::SurfaceToSurface(copy),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(start.frame_id, frame_id);
            assert_eq!(end.frame_id, start.frame_id);
            assert_eq!(copy.source_surface_id, source);
            assert_eq!(copy.destination_surface_id, destination);
            assert_eq!(copy.source_rectangle, COPY_SOURCE);
            assert_eq!(copy.destination_points, copy_points());
        }
        pdus => panic!("expected StartFrame, SurfaceToSurface, EndFrame; got {pdus:?}"),
    }
}

// oracle: spec MS-RDPEGFX §2.2.2.5 (the message can "replicate bitmap data within the same surface")
#[test]
fn a_scroll_within_one_surface_is_sent() {
    let (mut server, source, _) = surface_copy_server();
    let below_the_first_rows = ExclusiveRectangle {
        left: 0,
        top: 8,
        right: 64,
        bottom: 64,
    };

    server
        .try_send_surface_to_surface(source, below_the_first_rows.clone(), source, vec![point(0, 0)], 0)
        .expect("queue scroll");

    match decode_drained_pdus(&mut server).as_slice() {
        [_, GfxPdu::SurfaceToSurface(copy), _] => {
            assert_eq!(copy.source_surface_id, source);
            assert_eq!(copy.destination_surface_id, source);
            assert_eq!(copy.source_rectangle, below_the_first_rows);
            assert_eq!(copy.destination_points, vec![point(0, 0)]);
        }
        pdus => panic!("expected StartFrame, SurfaceToSurface, EndFrame; got {pdus:?}"),
    }
}

#[rstest]
// oracle: mutant accepting an empty source rectangle, so a copy of no pixels is sent
#[case::empty_source(ExclusiveRectangle { left: 8, top: 8, right: 8, bottom: 12 }, copy_points())]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceToSurface fails the command when is_rect_valid fails rectSrc, whose left is past its right)
#[case::inverted_source(ExclusiveRectangle { left: 24, top: 8, right: 8, bottom: 12 }, copy_points())]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceToSurface fails the command when is_rect_valid fails rectSrc, which isn't within the source surface)
#[case::source_past_the_source_surface(ExclusiveRectangle { left: 60, top: 8, right: 70, bottom: 12 }, copy_points())]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceToSurface fails the command when the copy at a destination point isn't within the destination surface)
#[case::copy_past_the_destination_right_edge(COPY_SOURCE, vec![point(0, 0), point(17, 0)])]
// oracle: reference FreeRDP/FreeRDP@cc7229b0e479:libfreerdp/gdi/gfx.c (gdi_SurfaceToSurface fails the command when the copy at a destination point isn't within the destination surface)
#[case::copy_past_the_destination_bottom_edge(COPY_SOURCE, vec![point(0, 0), point(0, 13)])]
fn a_surface_copy_the_client_cannot_make_is_refused(
    #[case] source_rectangle: ExclusiveRectangle,
    #[case] points: Vec<Point>,
) {
    let (mut server, source, destination) = surface_copy_server();

    assert_eq!(
        server.try_send_surface_to_surface(source, source_rectangle, destination, points, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant accepting an empty list, so a frame that copies nothing is sent
#[test]
fn a_surface_copy_to_no_points_is_refused() {
    let (mut server, source, destination) = surface_copy_server();

    assert_eq!(
        server.try_send_surface_to_surface(source, COPY_SOURCE, destination, Vec::new(), 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.2.5 (destPtsCount is a 16-bit unsigned integer that specifies the number of points)
#[test]
fn a_surface_copy_to_as_many_points_as_the_count_can_hold_is_sent() {
    let (mut server, source, destination) = surface_copy_server();

    server
        .try_send_surface_to_surface(
            source,
            COPY_SOURCE,
            destination,
            vec![point(0, 0); usize::from(u16::MAX)],
            0,
        )
        .expect("queue surface copy");

    match decode_drained_pdus(&mut server).as_slice() {
        [_, GfxPdu::SurfaceToSurface(copy), _] => assert_eq!(copy.destination_points.len(), usize::from(u16::MAX)),
        pdus => panic!(
            "expected StartFrame, SurfaceToSurface, EndFrame; got {} PDUs",
            pdus.len()
        ),
    }
}

// oracle: spec MS-RDPEGFX §2.2.2.5 (destPtsCount is a 16-bit unsigned integer that specifies the number of points)
#[test]
fn a_surface_copy_to_more_points_than_the_count_can_hold_is_refused() {
    let (mut server, source, destination) = surface_copy_server();

    assert_eq!(
        server.try_send_surface_to_surface(
            source,
            COPY_SOURCE,
            destination,
            vec![point(0, 0); usize::from(u16::MAX) + 1],
            0
        ),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// A server with a 64x64 source surface and a 40000x40000 destination, wide and tall enough that a copy of one pixel
/// lies inside it at any coordinate a signed 16-bit point can carry and some it can't.
fn large_destination_server() -> (GraphicsPipelineServer, u16, u16) {
    let (mut server, source) = mixed_frame_server(CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    });
    let large = server.create_surface(40000, 40000).expect("create large surface");
    server.drain_output();
    (server, source, large)
}

const ONE_PIXEL: ExclusiveRectangle = ExclusiveRectangle {
    left: 0,
    top: 0,
    right: 1,
    bottom: 1,
};

// oracle: spec MS-RDPEGFX §2.2.1.1 (the x and y of an RDPGFX_POINT16 are 16-bit signed integers, so 32,767 is the largest)
#[rstest]
#[case::x(point(32767, 0))]
#[case::y(point(0, 32767))]
fn a_point_at_the_largest_signed_coordinate_is_sent(#[case] largest: Point) {
    let (mut server, source, large) = large_destination_server();

    server
        .try_send_surface_to_surface(source, ONE_PIXEL, large, vec![largest.clone()], 0)
        .expect("queue surface copy");

    match decode_drained_pdus(&mut server).as_slice() {
        [_, GfxPdu::SurfaceToSurface(copy), _] => assert_eq!(copy.destination_points, vec![largest]),
        pdus => panic!("expected StartFrame, SurfaceToSurface, EndFrame; got {pdus:?}"),
    }
}

// oracle: spec MS-RDPEGFX §2.2.1.1 (the x and y of an RDPGFX_POINT16 are 16-bit signed integers)
#[rstest]
#[case::x(point(32768, 0))]
#[case::y(point(0, 32768))]
fn a_point_the_signed_coordinates_cannot_carry_is_refused(#[case] beyond: Point) {
    let (mut server, source, large) = large_destination_server();

    assert_eq!(
        server.try_send_surface_to_surface(source, ONE_PIXEL, large, vec![beyond], 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §1.7 (the capability exchange takes place before any graphics messages flow on the wire)
#[test]
fn a_surface_copy_is_not_sent_before_the_capabilities_are_confirmed() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));

    assert_eq!(
        server.try_send_surface_to_surface(0, COPY_SOURCE, 1, copy_points(), 0),
        Err(FrameSubmissionError::NotReady)
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.2.5.5 (the source and target surfaces identified in surfaceIdSrc and surfaceIdDest MUST exist on the client)
#[test]
fn a_surface_copy_from_an_unknown_surface_is_refused() {
    let (mut server, source, destination) = surface_copy_server();
    let unknown = source.max(destination) + 1;

    assert_eq!(
        server.try_send_surface_to_surface(unknown, COPY_SOURCE, destination, copy_points(), 0),
        Err(FrameSubmissionError::UnknownSurface { surface_id: unknown })
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.2.5.5 (the source and target surfaces identified in surfaceIdSrc and surfaceIdDest MUST exist on the client)
#[test]
fn a_surface_copy_to_an_unknown_surface_is_refused() {
    let (mut server, source, destination) = surface_copy_server();
    let unknown = source.max(destination) + 1;

    assert_eq!(
        server.try_send_surface_to_surface(source, COPY_SOURCE, unknown, copy_points(), 0),
        Err(FrameSubmissionError::UnknownSurface { surface_id: unknown })
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// A server whose acknowledgement window of one frame is full.
fn backpressured_surface_copy_server() -> (GraphicsPipelineServer, u16, u16) {
    let (mut server, source, destination) = surface_copy_server();
    server.set_max_frames_in_flight(1);
    server
        .try_send_surface_to_surface(source, COPY_SOURCE, destination, copy_points(), 0)
        .expect("first copy");
    server.drain_output();
    (server, source, destination)
}

// oracle: mutant dropping the backpressure check, so a client that is behind is sent more frames
#[test]
fn a_surface_copy_is_refused_under_backpressure() {
    let (mut server, source, destination) = backpressured_surface_copy_server();

    assert_eq!(
        server.try_send_surface_to_surface(source, COPY_SOURCE, destination, copy_points(), 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
    assert!(!server.has_pending_output());
}

// oracle: mutant moving the argument checks after the backpressure check, so a malformed argument is reported as backpressure
#[rstest]
#[case::no_points(COPY_SOURCE, Vec::new())]
#[case::empty_source(ExclusiveRectangle { left: 8, top: 8, right: 8, bottom: 12 }, copy_points())]
#[case::source_with_no_height(ExclusiveRectangle { left: 8, top: 8, right: 24, bottom: 8 }, copy_points())]
fn a_malformed_surface_copy_is_refused_even_when_backpressured(
    #[case] source_rectangle: ExclusiveRectangle,
    #[case] points: Vec<Point>,
) {
    let (mut server, source, destination) = backpressured_surface_copy_server();

    assert_eq!(
        server.try_send_surface_to_surface(source, source_rectangle, destination, points, 16),
        Err(FrameSubmissionError::InvalidFrame)
    );
}

// oracle: mutant checking that a copy fits its surfaces before the backpressure check
#[rstest]
#[case::source_outside_its_surface(ExclusiveRectangle { left: 56, top: 8, right: 72, bottom: 12 }, copy_points())]
#[case::copy_outside_the_destination(COPY_SOURCE, vec![Point { x: 17, y: 0 }])]
fn a_surface_copy_that_does_not_fit_is_reported_as_backpressure_when_backpressured(
    #[case] source_rectangle: ExclusiveRectangle,
    #[case] points: Vec<Point>,
) {
    let (mut server, source, destination) = backpressured_surface_copy_server();

    assert_eq!(
        server.try_send_surface_to_surface(source, source_rectangle, destination, points, 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
}

// ============================================================================
// Bitmap Cache Tests
// ============================================================================

/// A handler that confirms exactly the capability set it is given.
/// It assigns the slots it is given to the entries of a cache import offer.
struct CacheHandler {
    capabilities: CapabilitySet,
    import_slots: Vec<u16>,
}

impl GraphicsPipelineHandler for CacheHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, _negotiated: &CapabilitySet) {}

    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        vec![self.capabilities.clone()]
    }

    fn on_cache_import_offer(&mut self, _offer: &CacheImportOfferPdu) -> Vec<u16> {
        self.import_slots.clone()
    }
}

fn cache_point(x: u16, y: u16) -> Point {
    Point { x, y }
}

fn advertise(server: &mut GraphicsPipelineServer, capabilities: CapabilitySet) {
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[capabilities]));
    server
        .process(0, &encode_pdu(&advertise))
        .expect("process capabilities");
}

/// A server that confirmed `capabilities`, with a 64x64 source surface and a 32x16 destination, so a paste checked
/// against the wrong surface shows.
fn cache_server_with(capabilities: CapabilitySet, import_slots: Vec<u16>) -> (GraphicsPipelineServer, u16, u16) {
    let mut server = GraphicsPipelineServer::new(Box::new(CacheHandler {
        capabilities: capabilities.clone(),
        import_slots,
    }));
    advertise(&mut server, capabilities);
    let source = server.create_surface(64, 64).expect("create source surface");
    let destination = server.create_surface(32, 16).expect("create destination surface");
    server.drain_output();
    (server, source, destination)
}

/// The capabilities that leave the bitmap cache at its full size of 100 MB and 25,600 slots.
fn full_cache_capabilities() -> CapabilitySet {
    CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    }
}

/// The capabilities that constrain the bitmap cache to 16 MB and 4,096 slots.
fn small_cache_capabilities() -> CapabilitySet {
    CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }
}

/// The bytes of the full cache.
const FULL_CACHE_BYTES: usize = 100 * 1024 * 1024;
/// The bytes of the cache constrained to 16 MB.
const SMALL_CACHE_BYTES: usize = 16 * 1024 * 1024;

fn cache_server() -> (GraphicsPipelineServer, u16, u16) {
    cache_server_with(full_cache_capabilities(), Vec::new())
}

/// A 16x4 rectangle of the source surface.
const CACHED_RECTANGLE: ExclusiveRectangle = ExclusiveRectangle {
    left: 8,
    top: 8,
    right: 24,
    bottom: 12,
};

/// A rectangle of one pixel at the origin.
const CACHED_PIXEL: ExclusiveRectangle = ExclusiveRectangle {
    left: 0,
    top: 0,
    right: 1,
    bottom: 1,
};

/// The origin of the destination, and the point whose paste of `CACHED_RECTANGLE` ends at its bottom-right corner.
fn paste_points() -> Vec<Point> {
    vec![cache_point(0, 0), cache_point(16, 12)]
}

/// Fill `slot` with `rectangle` of the source surface and acknowledge the frame, as the tests that go on to paste or
/// evict it do, so that none of them starts with a frame in flight.
fn fill_slot_with(server: &mut GraphicsPipelineServer, source: u16, rectangle: ExclusiveRectangle, slot: u16) {
    let frame_id = server
        .try_send_surface_to_cache(source, rectangle, slot, 0xFEED, 0)
        .expect("fill slot");
    server.drain_output();
    server
        .process(0, &encode_pdu(&ack_pdu(frame_id, QueueDepth::AvailableBytes(8))))
        .expect("acknowledge the store");
}

fn fill_slot(server: &mut GraphicsPipelineServer, source: u16, slot: u16) {
    fill_slot_with(server, source, CACHED_RECTANGLE, slot);
}

fn unknown_slot(cache_slot: u16) -> Result<(), FrameSubmissionError> {
    Err(FrameSubmissionError::UnknownCacheSlot { cache_slot })
}

// oracle: spec MS-RDPEGFX §2.2.2.6 (surfaceId is the surface containing the source bitmap, cacheKey a key to associate with the cache entry, cacheSlot the index of the cache entry in which the bitmap data MUST be stored and rectSrc the rectangle that bounds the source bitmap)
// oracle: spec MS-RDPEGFX §3.2.5.6 (an RDPGFX_SURFACE_TO_CACHE_PDU MUST be part of a logical frame delineated by RDPGFX_START_FRAME_PDU and RDPGFX_END_FRAME_PDU)
// oracle: spec MS-RDPEGFX §2.2.2.12 (the frameId of RDPGFX_END_FRAME_PDU is the ID assigned to the frame in RDPGFX_START_FRAME_PDU)
#[test]
fn a_surface_to_cache_copy_is_sent_with_its_slot_key_and_rectangle() {
    let (mut server, source, _) = cache_server();

    let frame_id = server
        .try_send_surface_to_cache(source, CACHED_RECTANGLE, 7, 0x0123_4567_89AB_CDEF, 42)
        .expect("queue cache store");

    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::SurfaceToCache(store),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(start.frame_id, frame_id);
            assert_eq!(end.frame_id, frame_id);
            assert_eq!(store.surface_id, source);
            assert_eq!(store.cache_key, 0x0123_4567_89AB_CDEF);
            assert_eq!(store.cache_slot, 7);
            assert_eq!(store.source_rectangle, CACHED_RECTANGLE);
        }
        pdus => panic!("expected StartFrame, SurfaceToCache, EndFrame; got {pdus:?}"),
    }
    assert_eq!(server.frames_in_flight(), 1);
}

// oracle: spec MS-RDPEGFX §3.3.5.6 (the pixels in the source rectangle MUST be copied to the slot identified by the cacheSlot field)
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_SurfaceToCache evicts what the slot held before it stores the new entry)
#[test]
fn a_filled_slot_is_overwritten() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 3);

    server
        .try_send_surface_to_cache(source, CACHED_PIXEL, 3, 0xBEEF, 0)
        .expect("overwrite slot");
    server.drain_output();

    // The slot now holds one pixel, so a paste that would not fit 16x4 lies inside the destination.
    server
        .try_send_cache_to_surface(3, destination, vec![cache_point(31, 15)], 0)
        .expect("paste the new entry");
}

#[rstest]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the bitmap cache is "capped at 100 MB or 16 MB", with a "maximum possible number of variable-length slots" of 25,600 for a 100 MB cache and 4,096 for a 16 MB cache)
#[case::version_8(CapabilitySet::V8 { flags: CapabilitiesV8Flags::empty() }, 25600, FULL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION8 structure)
#[case::version_8_small_cache(CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_THINCLIENT flag of an RDPGFX_CAPSET_VERSION8 structure)
#[case::version_8_thin_client(CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION81 structure)
#[case::version_8_1_small_cache(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_THINCLIENT flag of an RDPGFX_CAPSET_VERSION81 structure)
#[case::version_8_1_thin_client(CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION10 structure)
#[case::version_10_small_cache(CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION102 structure)
#[case::version_10_2_small_cache(CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the list of capability sets that constrain the cache by flag has no RDPGFX_CAPSET_VERSION101, so its cache keeps the size "assumed" without the flags)
#[case::version_10_1(CapabilitySet::V10_1, 25600, FULL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the size of the bitmap cache is constrained to 16MB in size when the RDPGFX_CAPSET_VERSION103 structure is encapsulated in the RDPGFX_CAPS_CONFIRM_PDU)
#[case::version_10_3(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the size of the bitmap cache is constrained to 16MB in size when the RDPGFX_CAPSET_VERSION103 structure is encapsulated in the RDPGFX_CAPS_CONFIRM_PDU)
#[case::version_10_3_with_avc_thin_client(CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the bitmap cache is "assumed to be 100 MB in size" when neither RDPGFX_CAPS_FLAG_THINCLIENT nor RDPGFX_CAPS_FLAG_SMALL_CACHE is specified)
// oracle: spec MS-RDPEGFX §2.2.3.7 (the flags of RDPGFX_CAPSET_VERSION104 are RDPGFX_CAPS_FLAG_SMALL_CACHE, RDPGFX_CAPS_FLAG_AVC_DISABLED and RDPGFX_CAPS_FLAG_AVC_THINCLIENT (0x00000040), with no RDPGFX_CAPS_FLAG_THINCLIENT)
#[case::version_10_4(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() }, 25600, FULL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §2.2.3.6 (RDPGFX_CAPS_FLAG_AVC_THINCLIENT indicates that the client prefers the MPEG-4 AVC/H.264 Codec in YUV444 mode, and says nothing about the bitmap cache)
#[case::version_10_4_with_avc_thin_client(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_THIN_CLIENT }, 25600, FULL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION104 structure)
#[case::version_10_4_small_cache(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION105 structure)
#[case::version_10_5_small_cache(CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION106 structure)
#[case::version_10_6_small_cache(CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION106 structure)
#[case::version_10_6_with_error_small_cache(CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the cache is constrained to 16 MB by the RDPGFX_CAPS_FLAG_SMALL_CACHE flag of an RDPGFX_CAPSET_VERSION107 structure)
#[case::version_10_7_small_cache(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE }, 4096, SMALL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (without the flags the cache is "assumed to be 100 MB in size")
#[case::version_10_7(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() }, 25600, FULL_CACHE_BYTES)]
fn the_cache_has_the_slots_and_bytes_its_confirmed_capabilities_allow(
    #[case] capabilities: CapabilitySet,
    #[case] slots: u16,
    #[case] cache_bytes: usize,
) {
    let side = side_of_a_full_cache(cache_bytes);
    let (mut server, source, _) = cache_server_with(capabilities, Vec::new());
    let big = server.create_surface(side, side).expect("create big surface");
    server.drain_output();

    server
        .try_send_surface_to_cache(source, CACHED_PIXEL, slots, 1, 0)
        .expect("fill the last slot");
    server.drain_output();
    assert_eq!(
        server.try_send_surface_to_cache(source, CACHED_PIXEL, slots + 1, 1, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());

    // A bitmap that takes exactly the bytes of the cache fits in the emptied cache, and no pixel more does.
    server.try_send_evict_cache_entry(slots).expect("empty the last slot");
    let whole = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: side,
        bottom: side,
    };
    server
        .try_send_surface_to_cache(big, whole, 1, 1, 0)
        .expect("fill the cache");
    server.drain_output();
    assert_eq!(
        server.try_send_surface_to_cache(source, CACHED_PIXEL, 2, 1, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.3.1.4 (each bitmap is stored in a variable-length slot "identified by a one-based slot index")
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:channels/rdpgfx/client/rdpgfx_main.c (rdpgfx_set_cache_slot_data rejects a cacheSlot of 0 with "must be between 1 and" the number of slots)
#[test]
fn the_first_slot_of_the_cache_is_one() {
    let (mut server, source, _) = cache_server();

    server
        .try_send_surface_to_cache(source, CACHED_PIXEL, 1, 1, 0)
        .expect("fill slot 1");
    server.drain_output();
    assert_eq!(
        server.try_send_surface_to_cache(source, CACHED_PIXEL, 0, 1, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
}

/// The side of a square that takes the whole of a cache of `bytes` bytes at four bytes a pixel.
fn side_of_a_full_cache(bytes: usize) -> u16 {
    let pixels = bytes / 4;
    (0..=u16::MAX)
        .find(|side| usize::from(*side) * usize::from(*side) == pixels)
        .expect("the cache holds a square number of pixels")
}

#[rstest]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the size of the bitmap data stored across all of the in-use slots MUST NOT exceed the total size of the cache, 100 MB)
#[case::full_cache(full_cache_capabilities(), FULL_CACHE_BYTES)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the size of the bitmap data stored across all of the in-use slots MUST NOT exceed the total size of the cache, 16 MB)
#[case::small_cache(small_cache_capabilities(), SMALL_CACHE_BYTES)]
fn the_bitmap_data_in_the_slots_is_held_to_the_size_of_the_cache(
    #[case] capabilities: CapabilitySet,
    #[case] cache_bytes: usize,
) {
    let side = side_of_a_full_cache(cache_bytes);
    let (mut server, _, _) = cache_server_with(capabilities, Vec::new());
    let big = server.create_surface(side + 1, side).expect("create big surface");
    server.drain_output();
    let whole = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: side,
        bottom: side,
    };
    let one_pixel_too_many = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: side + 1,
        bottom: side,
    };

    // The bitmap that takes exactly the cache fits, and so does the same bitmap in the slot it already fills.
    server
        .try_send_surface_to_cache(big, whole.clone(), 1, 1, 0)
        .expect("fill the cache");
    server
        .try_send_surface_to_cache(big, whole, 1, 1, 0)
        .expect("replace the entry that fills the cache");
    server.drain_output();

    // Nothing more does, not a pixel in another slot and not a bitmap that is wider than the cache.
    assert_eq!(
        server.try_send_surface_to_cache(big, CACHED_PIXEL, 2, 1, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert_eq!(
        server.try_send_surface_to_cache(big, one_pixel_too_many, 1, 1, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());

    // Evicting the entry frees its bytes.
    server.try_send_evict_cache_entry(1).expect("evict the entry");
    server
        .try_send_surface_to_cache(big, CACHED_PIXEL, 2, 1, 0)
        .expect("fill a slot of the emptied cache");
}

#[rstest]
// oracle: mutant accepting an empty source rectangle, so a copy of no pixels is cached
#[case::empty_source(ExclusiveRectangle { left: 8, top: 8, right: 8, bottom: 12 }, 1)]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_SurfaceToCache fails the command when is_rect_valid fails rectSrc, whose left is past its right)
#[case::inverted_source(ExclusiveRectangle { left: 24, top: 8, right: 8, bottom: 12 }, 1)]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_SurfaceToCache fails the command when is_rect_valid fails rectSrc, which isn't within the source surface)
#[case::source_past_the_source_surface(ExclusiveRectangle { left: 60, top: 8, right: 70, bottom: 12 }, 1)]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_SurfaceToCache fails the command when is_rect_valid fails rectSrc, which isn't within the source surface)
#[case::source_below_the_source_surface(ExclusiveRectangle { left: 8, top: 60, right: 12, bottom: 70 }, 1)]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:channels/rdpgfx/client/rdpgfx_main.c (rdpgfx_set_cache_slot_data rejects a cacheSlot of 0)
#[case::slot_zero(CACHED_RECTANGLE, 0)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the maximum possible number of variable-length slots is 25,600 in the case of a 100 MB cache)
#[case::slot_past_the_cache(CACHED_RECTANGLE, 25601)]
fn a_cache_store_the_client_cannot_make_is_refused(
    #[case] source_rectangle: ExclusiveRectangle,
    #[case] cache_slot: u16,
) {
    let (mut server, source, _) = cache_server();

    assert_eq!(
        server.try_send_surface_to_cache(source, source_rectangle, cache_slot, 1, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
    // Nothing was recorded for the slot.
    assert_eq!(server.try_send_evict_cache_entry(cache_slot), unknown_slot(cache_slot));
}

// oracle: spec MS-RDPEGFX §1.7 (the capability exchange takes place before any graphics messages flow on the wire)
#[test]
fn the_cache_commands_are_not_sent_before_the_capabilities_are_confirmed() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));

    assert_eq!(
        server.try_send_surface_to_cache(0, CACHED_RECTANGLE, 1, 1, 0),
        Err(FrameSubmissionError::NotReady)
    );
    assert_eq!(
        server.try_send_cache_to_surface(1, 0, paste_points(), 0),
        Err(FrameSubmissionError::NotReady)
    );
    assert_eq!(
        server.try_send_evict_cache_entry(1),
        Err(FrameSubmissionError::NotReady)
    );
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.2.5.6 (the source surface identified in the surfaceId field MUST exist on the client)
#[test]
fn a_cache_store_from_an_unknown_surface_is_refused() {
    let (mut server, source, destination) = cache_server();
    let unknown = source.max(destination) + 1;

    assert_eq!(
        server.try_send_surface_to_cache(unknown, CACHED_RECTANGLE, 1, 1, 0),
        Err(FrameSubmissionError::UnknownSurface { surface_id: unknown })
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// A server whose acknowledgement window of one frame is full.
fn backpressured_cache_server() -> (GraphicsPipelineServer, u16, u16) {
    let (mut server, source, destination) = cache_server();
    server.set_max_frames_in_flight(1);
    server
        .try_send_surface_to_cache(source, CACHED_RECTANGLE, 1, 1, 0)
        .expect("first store");
    server.drain_output();
    (server, source, destination)
}

// oracle: mutant dropping the backpressure check, so a client that is behind is sent more frames
#[test]
fn a_cache_store_is_refused_under_backpressure() {
    let (mut server, source, _) = backpressured_cache_server();

    assert_eq!(
        server.try_send_surface_to_cache(source, CACHED_RECTANGLE, 2, 1, 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
    assert!(!server.has_pending_output());
    // A refusal fills no slot.
    assert_eq!(server.try_send_evict_cache_entry(2), unknown_slot(2));
}

// oracle: mutant moving the argument checks after the backpressure check, so a malformed argument is reported as backpressure
#[rstest]
#[case::empty_source(ExclusiveRectangle { left: 8, top: 8, right: 8, bottom: 12 }, 2)]
#[case::slot_zero(CACHED_RECTANGLE, 0)]
fn a_malformed_cache_store_is_refused_even_when_backpressured(
    #[case] source_rectangle: ExclusiveRectangle,
    #[case] cache_slot: u16,
) {
    let (mut server, source, _) = backpressured_cache_server();

    assert_eq!(
        server.try_send_surface_to_cache(source, source_rectangle, cache_slot, 1, 16),
        Err(FrameSubmissionError::InvalidFrame)
    );
}

// oracle: spec MS-RDPEGFX §2.2.2.7 (cacheSlot is the index of the cache entry that contains the source bitmap, surfaceId the ID of the destination surface and destPts the target points on the destination surface)
// oracle: spec MS-RDPEGFX §3.2.5.7 (an RDPGFX_CACHE_TO_SURFACE_PDU MUST be part of a logical frame delineated by RDPGFX_START_FRAME_PDU and RDPGFX_END_FRAME_PDU)
// oracle: spec MS-RDPEGFX §2.2.2.12 (the frameId of RDPGFX_END_FRAME_PDU is the ID assigned to the frame in RDPGFX_START_FRAME_PDU)
#[test]
fn a_cache_paste_is_sent_with_its_slot_surface_and_points() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 7);

    let frame_id = server
        .try_send_cache_to_surface(7, destination, paste_points(), 42)
        .expect("queue cache paste");

    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::CacheToSurface(paste),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(start.frame_id, frame_id);
            assert_eq!(end.frame_id, frame_id);
            assert_eq!(paste.cache_slot, 7);
            assert_eq!(paste.surface_id, destination);
            assert_eq!(paste.destination_points, paste_points());
        }
        pdus => panic!("expected StartFrame, CacheToSurface, EndFrame; got {pdus:?}"),
    }
    assert_eq!(server.frames_in_flight(), 1);
}

// oracle: spec MS-RDPEGFX §3.3.5.7 (the bitmap retrieved from the cache MUST be copied to the target surface at each of the points specified in the destPts field)
#[test]
fn a_cache_entry_is_pasted_to_the_surface_it_was_copied_from() {
    let (mut server, source, _) = cache_server();
    fill_slot(&mut server, source, 1);

    server
        .try_send_cache_to_surface(1, source, vec![cache_point(40, 40)], 0)
        .expect("queue cache paste");
}

#[rstest]
// oracle: spec MS-RDPEGFX §3.2.5.7 (the bitmap cache slot identified by the cacheSlot field MUST contain a valid bitmap entry on the client), here a slot nothing was stored in
#[case::empty_slot(2)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (each bitmap is stored in a variable-length slot "identified by a one-based slot index", so slot 0 holds none)
#[case::slot_zero(0)]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_CacheToSurface fails the command when the cache slot holds no entry)
#[case::slot_past_the_cache(25601)]
fn a_cache_paste_from_an_empty_slot_is_refused(#[case] cache_slot: u16) {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);

    assert_eq!(
        server.try_send_cache_to_surface(cache_slot, destination, paste_points(), 0),
        Err(FrameSubmissionError::UnknownCacheSlot { cache_slot })
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §3.2.5.8 (once the RDPGFX_EVICT_CACHE_ENTRY_PDU message has been sent, the key and slot index associated with the bitmap MUST be removed from the Bitmap Cache Map)
#[test]
fn a_cache_paste_from_an_evicted_slot_is_refused() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);
    fill_slot(&mut server, source, 2);
    server.try_send_evict_cache_entry(1).expect("evict slot 1");
    server.drain_output();

    assert_eq!(
        server.try_send_cache_to_surface(1, destination, paste_points(), 0),
        Err(FrameSubmissionError::UnknownCacheSlot { cache_slot: 1 })
    );
    // The other slot is still filled.
    server
        .try_send_cache_to_surface(2, destination, paste_points(), 0)
        .expect("paste from slot 2");
}

// oracle: spec MS-RDPEGFX §3.2.5.7 (the target surface identified in the surfaceId field MUST exist on the client)
#[test]
fn a_cache_paste_to_an_unknown_surface_is_refused() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);
    let unknown = source.max(destination) + 1;

    assert_eq!(
        server.try_send_cache_to_surface(1, unknown, paste_points(), 0),
        Err(FrameSubmissionError::UnknownSurface { surface_id: unknown })
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

#[rstest]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_CacheToSurface fails the command when the paste at a destination point isn't within the destination surface)
#[case::past_the_right_edge(vec![cache_point(0, 0), cache_point(17, 0)])]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_CacheToSurface fails the command when the paste at a destination point isn't within the destination surface)
#[case::past_the_bottom_edge(vec![cache_point(0, 0), cache_point(0, 13)])]
fn a_cache_paste_the_client_cannot_make_is_refused(#[case] points: Vec<Point>) {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);
    // A second entry of one pixel, so the check shows to use the size of the entry in the slot that is pasted.
    fill_slot_with(&mut server, source, CACHED_PIXEL, 2);

    assert_eq!(
        server.try_send_cache_to_surface(1, destination, points.clone(), 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
    server
        .try_send_cache_to_surface(2, destination, points, 0)
        .expect("paste the one-pixel entry at the same points");
}

// oracle: mutant accepting an empty list, so a frame that pastes nothing is sent
#[test]
fn a_cache_paste_to_no_points_is_refused() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);

    assert_eq!(
        server.try_send_cache_to_surface(1, destination, Vec::new(), 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.2.7 (destPtsCount is a 16-bit unsigned integer that specifies the number of RDPGFX_POINT16 structures in the destPts field)
#[test]
fn a_cache_paste_to_as_many_points_as_the_count_can_hold_is_sent() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);

    server
        .try_send_cache_to_surface(1, destination, vec![cache_point(0, 0); usize::from(u16::MAX)], 0)
        .expect("queue cache paste");

    match decode_drained_pdus(&mut server).as_slice() {
        [_, GfxPdu::CacheToSurface(paste), _] => assert_eq!(paste.destination_points.len(), usize::from(u16::MAX)),
        pdus => panic!("expected StartFrame, CacheToSurface, EndFrame; got {} PDUs", pdus.len()),
    }
}

// oracle: spec MS-RDPEGFX §2.2.2.7 (destPtsCount is a 16-bit unsigned integer that specifies the number of RDPGFX_POINT16 structures in the destPts field)
#[test]
fn a_cache_paste_to_more_points_than_the_count_can_hold_is_refused() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);

    assert_eq!(
        server.try_send_cache_to_surface(1, destination, vec![cache_point(0, 0); usize::from(u16::MAX) + 1], 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
    assert_eq!(server.frames_in_flight(), 0);
}

/// A server with a 40000x40000 destination, wide and tall enough that a paste of one pixel lies inside it at any
/// coordinate a signed 16-bit point can carry and some it can't, and a one-pixel entry in slot 1.
fn large_paste_server() -> (GraphicsPipelineServer, u16) {
    let (mut server, source, _) = cache_server();
    let large = server.create_surface(40000, 40000).expect("create large surface");
    server
        .try_send_surface_to_cache(source, CACHED_PIXEL, 1, 1, 0)
        .expect("fill slot 1");
    server.drain_output();
    (server, large)
}

// oracle: spec MS-RDPEGFX §2.2.1.1 (the x and y of an RDPGFX_POINT16 are 16-bit signed integers, so 32,767 is the largest)
#[rstest]
#[case::x(cache_point(32767, 0))]
#[case::y(cache_point(0, 32767))]
fn a_cache_paste_at_the_largest_signed_coordinate_is_sent(#[case] largest: Point) {
    let (mut server, large) = large_paste_server();

    server
        .try_send_cache_to_surface(1, large, vec![largest.clone()], 0)
        .expect("queue cache paste");

    match decode_drained_pdus(&mut server).as_slice() {
        [_, GfxPdu::CacheToSurface(paste), _] => assert_eq!(paste.destination_points, vec![largest]),
        pdus => panic!("expected StartFrame, CacheToSurface, EndFrame; got {pdus:?}"),
    }
}

// oracle: spec MS-RDPEGFX §2.2.1.1 (the x and y of an RDPGFX_POINT16 are 16-bit signed integers)
#[rstest]
#[case::x(cache_point(32768, 0))]
#[case::y(cache_point(0, 32768))]
fn a_cache_paste_at_a_coordinate_the_signed_point_cannot_carry_is_refused(#[case] beyond: Point) {
    let (mut server, large) = large_paste_server();

    assert_eq!(
        server.try_send_cache_to_surface(1, large, vec![beyond], 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(!server.has_pending_output());
}

// oracle: mutant dropping the backpressure check, so a client that is behind is sent more frames
#[test]
fn a_cache_paste_is_refused_under_backpressure() {
    let (mut server, _, destination) = backpressured_cache_server();

    assert_eq!(
        server.try_send_cache_to_surface(1, destination, paste_points(), 16),
        Err(FrameSubmissionError::Backpressured {
            frames_in_flight: 1,
            max_frames_in_flight: 1
        })
    );
    assert!(!server.has_pending_output());
}

// oracle: mutant moving the argument checks after the backpressure check, so a malformed argument is reported as backpressure
#[test]
fn a_malformed_cache_paste_is_refused_even_when_backpressured() {
    let (mut server, _, destination) = backpressured_cache_server();

    assert_eq!(
        server.try_send_cache_to_surface(1, destination, Vec::new(), 16),
        Err(FrameSubmissionError::InvalidFrame)
    );
}

// oracle: spec MS-RDPEGFX §2.2.2.8 (cacheSlot is the index of the bitmap cache entry to delete from the bitmap cache)
// oracle: spec MS-RDPEGFX §3.2.5.8 (unlike §3.2.5.6 and §3.2.5.7 it does not require the RDPGFX_EVICT_CACHE_ENTRY_PDU message to be part of a logical frame)
#[test]
fn a_cache_eviction_is_sent_without_a_frame() {
    let (mut server, source, _) = cache_server();
    fill_slot(&mut server, source, 9);

    server.try_send_evict_cache_entry(9).expect("queue cache eviction");

    match decode_drained_pdus(&mut server).as_slice() {
        [GfxPdu::EvictCacheEntry(evict)] => assert_eq!(evict.cache_slot, 9),
        pdus => panic!("expected EvictCacheEntry alone; got {pdus:?}"),
    }
    assert_eq!(server.frames_in_flight(), 0);
}

#[rstest]
// oracle: spec MS-RDPEGFX §3.2.5.8 (the bitmap cache slot identified by the cacheSlot field MUST contain a valid bitmap entry on the client), here a slot nothing was stored in
#[case::empty_slot(2)]
// oracle: spec MS-RDPEGFX §3.3.1.4 (each bitmap is stored in a variable-length slot "identified by a one-based slot index", so slot 0 holds none)
#[case::slot_zero(0)]
fn a_cache_eviction_of_an_empty_slot_is_refused(#[case] cache_slot: u16) {
    let (mut server, source, _) = cache_server();
    fill_slot(&mut server, source, 1);

    assert_eq!(server.try_send_evict_cache_entry(cache_slot), unknown_slot(cache_slot));
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.2.5.8 (once the RDPGFX_EVICT_CACHE_ENTRY_PDU message has been sent, the key and slot index associated with the bitmap MUST be removed from the Bitmap Cache Map)
#[test]
fn a_slot_can_be_evicted_once() {
    let (mut server, source, _) = cache_server();
    fill_slot(&mut server, source, 1);

    server.try_send_evict_cache_entry(1).expect("first eviction");
    server.drain_output();

    assert_eq!(server.try_send_evict_cache_entry(1), unknown_slot(1));
    assert!(!server.has_pending_output());
}

// oracle: spec MS-RDPEGFX §3.3.1.4 (a bitmap is stored in a slot of the cache, which an evicted entry has left)
#[test]
fn an_evicted_slot_can_be_filled_again() {
    let (mut server, source, destination) = cache_server();
    fill_slot(&mut server, source, 1);
    server.try_send_evict_cache_entry(1).expect("evict slot 1");

    server
        .try_send_surface_to_cache(source, CACHED_RECTANGLE, 1, 2, 0)
        .expect("fill slot 1 again");
    server
        .try_send_cache_to_surface(1, destination, paste_points(), 0)
        .expect("paste from slot 1");
}

// oracle: mutant dropping the backpressure exemption, so a cache entry can't be evicted while the client is behind
#[test]
fn a_cache_eviction_is_not_refused_under_backpressure() {
    let (mut server, _, _) = backpressured_cache_server();

    server.try_send_evict_cache_entry(1).expect("evict under backpressure");
}

// oracle: spec MS-RDPEGFX §3.3.5.14 (once an RDPGFX_RESET_GRAPHICS_PDU message has been decoded, the client MUST resize the Graphics Output Buffer)
// oracle: spec MS-RDPEGFX §3.3.5.10 (once an RDPGFX_DELETE_SURFACE_PDU message has been decoded, the surface identified by the surfaceId field MUST be deleted from the Offscreen Surface ADM element)
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_ResetGraphics clears the surfaces and resets the codecs, and does not touch the bitmap cache)
#[test]
fn the_cache_outlives_the_surface_it_was_filled_from_and_a_resize() {
    let (mut server, source, _) = cache_server();
    fill_slot(&mut server, source, 1);
    assert!(server.delete_surface(source));
    server.resize(64, 64);
    let surface = server.create_surface(64, 64).expect("create surface after the resize");
    server.drain_output();

    server
        .try_send_cache_to_surface(1, surface, paste_points(), 0)
        .expect("paste from the cache after the resize");
}

// oracle: spec MS-RDPEGFX §3.2.5.18 (if the RDPGFX_CAPS_ADVERTISE_PDU is received again during the session after the RDPGFX_CAPS_CONFIRM_PDU has been sent with version RDPGFX_CAPSET_VERSION103 or later, the server MUST assume that the client has disregarded all the messages sent by the server prior to RDPGFX_CAPS_CONFIRM_PDU)
#[test]
fn a_new_capabilities_advertise_empties_the_record_of_the_cache() {
    let capabilities = CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::empty(),
    };
    let (mut server, source, _) = cache_server_with(capabilities.clone(), Vec::new());
    fill_slot(&mut server, source, 1);

    advertise(&mut server, capabilities);

    assert_eq!(server.try_send_evict_cache_entry(1), unknown_slot(1));
}

// oracle: spec MS-RDPEGFX §3.2.5.18 (if the RDPGFX_CAPS_ADVERTISE_PDU is received again during the session after the RDPGFX_CAPS_CONFIRM_PDU has been sent with version RDPGFX_CAPSET_VERSION103 or later, the server MUST assume that the client has disregarded all the messages sent by the server prior to RDPGFX_CAPS_CONFIRM_PDU)
#[test]
fn a_new_capabilities_advertise_frees_the_bytes_of_the_cache() {
    let capabilities = CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::empty(),
    };
    let side = side_of_a_full_cache(FULL_CACHE_BYTES);
    let whole = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: side,
        bottom: side,
    };
    let (mut server, _, _) = cache_server_with(capabilities.clone(), Vec::new());
    let big = server.create_surface(side, side).expect("create big surface");
    server
        .try_send_surface_to_cache(big, whole.clone(), 1, 1, 0)
        .expect("fill the cache");

    advertise(&mut server, capabilities);
    let big = server.create_surface(side, side).expect("create big surface again");
    server.drain_output();

    server
        .try_send_surface_to_cache(big, whole, 2, 1, 0)
        .expect("fill the cache again");
}

// oracle: spec MS-RDPEGFX §1.5 (the protocol is terminated by closing the underlying virtual channel, so the bitmap cache of that protocol instance is gone and a restarted channel starts with an empty one)
#[test]
fn closing_the_channel_empties_the_cache() {
    let side = side_of_a_full_cache(FULL_CACHE_BYTES);
    let whole = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: side,
        bottom: side,
    };
    let (mut server, _, _) = cache_server();
    let big = server.create_surface(side, side).expect("create big surface");
    server
        .try_send_surface_to_cache(big, whole.clone(), 1, 1, 0)
        .expect("fill the cache");

    server.close(0);
    server.start(0).expect("start the channel again");
    advertise(&mut server, full_cache_capabilities());
    let big = server.create_surface(side, side).expect("create big surface again");
    server.drain_output();

    // The slot is empty, and the bytes it took are free.
    assert_eq!(server.try_send_evict_cache_entry(1), unknown_slot(1));
    server
        .try_send_surface_to_cache(big, whole, 2, 1, 0)
        .expect("fill the cache again");
}

/// An offer of `lengths.len()` entries, the keys counting up from 100.
fn import_offer(lengths: &[u32]) -> GfxPdu {
    GfxPdu::CacheImportOffer(CacheImportOfferPdu {
        cache_entries: lengths
            .iter()
            .zip(100u64..)
            .map(|(&bitmap_len, cache_key)| CacheEntryMetadata { cache_key, bitmap_len })
            .collect(),
    })
}

// oracle: spec MS-RDPEGFX §3.2.5.16 (the cache keys specified in the cacheEntries field and the cache slot assigned by the server to each entry SHOULD be added to the Bitmap Cache Map)
// oracle: spec MS-RDPEGFX §2.2.2.17 (a value of N implies that the first N entries were imported into the bitmap cache, each integer of cacheSlots identifying the cache slot that an imported entry has been assigned)
#[test]
fn the_slots_assigned_to_imported_entries_can_be_pasted_and_evicted() {
    // Three entries are offered, the handler assigns slots to the first two.
    let (mut server, _, destination) = cache_server_with(full_cache_capabilities(), vec![5, 6]);
    server
        .process(0, &encode_pdu(&import_offer(&[4096, 8192, 4096])))
        .expect("process import offer");

    server
        .try_send_cache_to_surface(5, destination, paste_points(), 0)
        .expect("paste the first imported entry");
    server
        .try_send_evict_cache_entry(6)
        .expect("evict the second imported entry");
    // The third entry got no slot, and nothing was recorded for the slots nobody was assigned.
    assert_eq!(server.try_send_evict_cache_entry(7), unknown_slot(7));
    assert_eq!(server.try_send_evict_cache_entry(1), unknown_slot(1));
}

// oracle: spec MS-RDPEGFX §2.2.2.16.1 (an RDPGFX_CACHE_ENTRY_METADATA has a cacheKey and a bitmapLength, the size of the bitmap cache entry in bytes, and no width or height)
#[test]
fn a_paste_from_an_imported_entry_is_not_checked_against_the_surface() {
    let (mut server, _, destination) = cache_server_with(full_cache_capabilities(), vec![5]);
    server
        .process(0, &encode_pdu(&import_offer(&[4096])))
        .expect("process import offer");

    server
        .try_send_cache_to_surface(5, destination, vec![cache_point(30000, 30000)], 0)
        .expect("paste the imported entry");
}

#[rstest]
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/gdi/gfx.c (gdi_CacheImportReply skips a cacheSlot of 0)
#[case::slot_zero(vec![0])]
// oracle: spec MS-RDPEGFX §3.3.1.4 (the maximum possible number of variable-length slots is 25,600 in the case of a 100 MB cache)
#[case::slot_past_the_cache(vec![25601])]
fn a_slot_outside_the_cache_assigned_to_an_imported_entry_is_not_recorded(#[case] import_slots: Vec<u16>) {
    let slot = import_slots[0];
    let (mut server, _, destination) = cache_server_with(full_cache_capabilities(), import_slots);
    server
        .process(0, &encode_pdu(&import_offer(&[4096])))
        .expect("process import offer");

    assert_eq!(
        server.try_send_cache_to_surface(slot, destination, paste_points(), 0),
        Err(FrameSubmissionError::UnknownCacheSlot { cache_slot: slot })
    );
}

// oracle: spec MS-RDPEGFX §3.3.1.4 (the maximum possible number of variable-length slots is 4,096 in the case of a 16 MB cache, and slots are identified by a one-based index)
#[rstest]
#[case::first_slot(1)]
#[case::last_slot(4096)]
fn the_first_and_last_slots_of_the_cache_can_be_assigned_to_an_imported_entry(#[case] slot: u16) {
    let (mut server, _, destination) = cache_server_with(small_cache_capabilities(), vec![slot]);
    server
        .process(0, &encode_pdu(&import_offer(&[4096])))
        .expect("process import offer");

    server
        .try_send_cache_to_surface(slot, destination, paste_points(), 0)
        .expect("paste the imported entry");
}

// oracle: spec MS-RDPEGFX §3.3.1.4 (the size of the bitmap data stored across all of the in-use slots MUST NOT exceed the total size of the cache, 16 MB)
#[test]
fn imported_entries_count_against_the_size_of_the_cache() {
    let (mut server, source, _) = cache_server_with(small_cache_capabilities(), vec![1]);
    server
        .process(0, &encode_pdu(&import_offer(&[16 * 1024 * 1024])))
        .expect("process import offer");

    assert_eq!(
        server.try_send_surface_to_cache(source, CACHED_PIXEL, 2, 1, 0),
        Err(FrameSubmissionError::InvalidFrame)
    );
    // Evicting the imported entry frees its bytes.
    server.try_send_evict_cache_entry(1).expect("evict the imported entry");
    server
        .try_send_surface_to_cache(source, CACHED_PIXEL, 2, 1, 0)
        .expect("fill a slot of the emptied cache");
}

// oracle: mutant leaving GraphicsPipelineServer or GfxDvcBridge without a 256 KiB DVC message size bound.
#[test]
fn egfx_server_and_bridge_bound_inbound_dvc_messages() {
    use std::sync::{Arc, Mutex};

    use ironrdp_server::GfxDvcBridge;

    let server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let expected = server.max_message_size();
    assert_eq!(expected, Some(256 * 1024));

    let bridge = GfxDvcBridge::new(Arc::new(Mutex::new(server)));
    assert_eq!(bridge.max_message_size(), expected);
}

// oracle: spec MS-RDPEGFX §2.2.2.20
#[test]
fn surface_mapped_to_a_window_is_announced_with_its_window_and_size() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    server
        .process(0, &encode_pdu(&client_caps_pdu))
        .expect("process capabilities");
    let surface_id = server.create_surface(400, 300).expect("create surface");
    server.drain_output();

    assert!(server.map_surface_to_window(surface_id, 0x1_0000_0007, 400, 300));

    let output = server.drain_output();
    assert_eq!(output.len(), 1);
    let encoded = encode_vec(output[0].as_ref()).expect("encode DVC message");
    let mut decoded = Vec::new();
    Decompressor::new()
        .decompress(&encoded, &mut decoded)
        .expect("decompress MapSurfaceToWindow");
    let GfxPdu::MapSurfaceToWindow(map) = GfxPdu::decode(&mut ReadCursor::new(&decoded)).expect("decode PDU") else {
        panic!("expected MapSurfaceToWindow");
    };
    assert_eq!(
        (map.surface_id, map.window_id, map.mapped_width, map.mapped_height),
        (surface_id, 0x1_0000_0007, 400, 300)
    );
}

// oracle: spec MS-RDPEGFX §1.5.1 Client Implementation Requirements and §2.2.2.23 RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU
// oracle: mutant dropping StartFrame/EndFrame wrapping around MapSurfaceToScaledWindow or skipping frame-slot accounting
#[rstest]
#[case::v10_5(CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6(CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_6_err(CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::empty() })]
#[case::v10_7(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() })]
fn scaled_window_mapping_sends_a_frame_for_supported_capabilities(#[case] caps: CapabilitySet) {
    let (mut server, surface) = mixed_frame_server(caps);

    assert!(server.map_surface_to_scaled_window(surface, 0x1_0000_0007, 128, 96));
    assert_eq!(server.frames_in_flight(), 1);

    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::MapSurfaceToScaledWindow(map),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(end.frame_id, start.frame_id);
            assert_eq!(map.surface_id, surface);
            assert_eq!(map.window_id, 0x1_0000_0007);
            assert_eq!(map.mapped_width, 64);
            assert_eq!(map.mapped_height, 64);
            assert_eq!(map.target_width, 128);
            assert_eq!(map.target_height, 96);
        }
        pdus => panic!("expected StartFrame, MapSurfaceToScaledWindow, EndFrame; got {pdus:?}"),
    }
}

// oracle: spec MS-RDPEGFX §1.5.1 Client Implementation Requirements and §2.2.3.10 SCALEDMAP_DISABLE
#[rstest]
#[case::older_client(CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::empty() })]
#[case::opted_out(CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SCALEDMAP_DISABLE })]
fn scaled_window_mapping_requires_client_support(#[case] caps: CapabilitySet) {
    let (mut server, surface) = mixed_frame_server(caps);
    assert!(!server.map_surface_to_scaled_window(surface, 7, 128, 96));
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant queuing a scaled mapping with zero target dimensions or an unknown surface
#[rstest]
#[case::zero_width(0, 0, 96)]
#[case::zero_height(0, 128, 0)]
#[case::unknown_surface(99, 128, 96)]
fn scaled_window_mapping_rejects_empty_target_and_unknown_surface(
    #[case] surface_id: u16,
    #[case] target_width: u32,
    #[case] target_height: u32,
) {
    let (mut server, _) = mixed_frame_server(CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    });
    assert!(!server.map_surface_to_scaled_window(surface_id, 7, target_width, target_height));
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: mutant queuing a scaled mapping frame while backpressured
#[test]
fn scaled_window_mapping_rejects_backpressure() {
    let (mut server, surface) = mixed_frame_server(CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    });
    server.set_max_frames_in_flight(1);
    assert!(server.map_surface_to_scaled_window(surface, 7, 128, 96));
    server.drain_output();
    assert!(server.should_backpressure());

    assert!(!server.map_surface_to_scaled_window(surface, 7, 128, 96));
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 1);
}

// oracle: mutant queuing a scaled mapping frame after the channel is closed
#[test]
fn scaled_window_mapping_rejects_closed_channel() {
    let (mut server, surface) = mixed_frame_server(CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    });
    server.close(0);
    assert!(!server.is_ready());
    assert!(!server.map_surface_to_scaled_window(surface, 7, 128, 96));
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 0);
}

// oracle: spec MS-RDPEGFX §2.2.2.23 RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU (mappedWidth/mappedHeight may be a leading sub-region of an aligned surface)
#[test]
fn scaled_window_region_mapping_maps_subregion_and_rejects_out_of_bounds() {
    let (mut server, surface) = mixed_frame_server(CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    });

    assert!(!server.map_surface_region_to_scaled_window(surface, 7, 0, 50, 128, 96));
    assert!(!server.map_surface_region_to_scaled_window(surface, 7, 50, 0, 128, 96));
    assert!(!server.map_surface_region_to_scaled_window(surface, 7, 65, 50, 128, 96));
    assert!(!server.map_surface_region_to_scaled_window(surface, 7, 50, 65, 128, 96));
    assert!(server.drain_output().is_empty());
    assert_eq!(server.frames_in_flight(), 0);

    assert!(server.map_surface_region_to_scaled_window(surface, 0x1_0000_0007, 58, 50, 116, 100));
    assert_eq!(server.frames_in_flight(), 1);

    match decode_drained_pdus(&mut server).as_slice() {
        [
            GfxPdu::StartFrame(start),
            GfxPdu::MapSurfaceToScaledWindow(map),
            GfxPdu::EndFrame(end),
        ] => {
            assert_eq!(end.frame_id, start.frame_id);
            assert_eq!(map.surface_id, surface);
            assert_eq!(map.window_id, 0x1_0000_0007);
            assert_eq!(map.mapped_width, 58);
            assert_eq!(map.mapped_height, 50);
            assert_eq!(map.target_width, 116);
            assert_eq!(map.target_height, 100);
        }
        pdus => panic!("expected StartFrame, MapSurfaceToScaledWindow, EndFrame; got {pdus:?}"),
    }
}

#[test]
fn an_unknown_surface_is_not_mapped_to_a_window() {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));

    assert!(!server.map_surface_to_window(9, 1, 10, 10));
    assert!(server.drain_output().is_empty());
}

// oracle: mutant queuing any mapped size, which a client that keeps only sizes from 1 up to the surface size ignores
#[rstest]
#[case::zero_width(0, 300)]
#[case::zero_height(400, 0)]
#[case::wider_than_the_surface(401, 300)]
#[case::taller_than_the_surface(400, 301)]
fn a_mapping_the_client_would_reject_is_not_sent(#[case] mapped_width: u32, #[case] mapped_height: u32) {
    let mut server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    let client_caps_pdu = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE,
    }]));
    server
        .process(0, &encode_pdu(&client_caps_pdu))
        .expect("process capabilities");
    let surface_id = server.create_surface(400, 300).expect("create surface");
    server.drain_output();

    assert!(!server.map_surface_to_window(surface_id, 1, mapped_width, mapped_height));
    assert!(server.drain_output().is_empty());
}

// oracle: spec MS-RDPEGFX §2.2.2.3 (cmdId 0x0003 and flags zero, then surfaceId and codecContextId)
// oracle: spec MS-RDPEGFX §2.2.1.5 (pduLength includes the 8 bytes of the header)
#[test]
fn deleting_an_encoding_context_sends_its_surface_and_context() {
    let (mut server, _) = server_at_10_4();
    // A second surface, so that the surface ID on the wire isn't zero.
    let surface_id = server.create_surface(64, 64).expect("create surface");
    assert_eq!(surface_id, 1);
    server.drain_output();

    assert!(server.delete_encoding_context(surface_id, 0x0403_0201));

    let output = server.drain_output();
    assert_eq!(output.len(), 1);
    let encoded = encode_vec(output[0].as_ref()).expect("encode DVC message");
    let mut pdu = Vec::new();
    Decompressor::new()
        .decompress(&encoded, &mut pdu)
        .expect("decompress DeleteEncodingContext");
    assert_eq!(
        pdu,
        [
            0x03, 0x00, // cmdId
            0x00, 0x00, // flags
            0x0E, 0x00, 0x00, 0x00, // pduLength
            0x01, 0x00, // surfaceId
            0x01, 0x02, 0x03, 0x04, // codecContextId
        ]
    );
}

// oracle: spec MS-RDPEGFX §3.2.5.3 (the codec context MUST exist on the client, so the deletion follows the RDPGFX_WIRE_TO_SURFACE_PDU_2 that created it, §3.3.5.2)
// oracle: spec MS-RDPEGFX §3.2.5.12 (it is the RDPGFX_END_FRAME_PDU that adds a frame to the unacknowledged frames)
#[test]
fn an_encoding_context_deletion_follows_the_frame_and_is_not_a_frame() {
    let (mut server, surface_id) = server_at_10_4();
    server
        .send_remotefx_progressive_frame(surface_id, 7, vec![0; 4], 0)
        .expect("queue the Progressive frame");

    assert!(server.delete_encoding_context(surface_id, 7));

    let pdus = decode_drained_pdus(&mut server);
    let [
        GfxPdu::StartFrame(_),
        GfxPdu::WireToSurface2(_),
        GfxPdu::EndFrame(_),
        GfxPdu::DeleteEncodingContext(deletion),
    ] = pdus.as_slice()
    else {
        panic!("expected a whole frame and then the deletion, got {pdus:?}");
    };
    assert_eq!((deletion.surface_id, deletion.codec_context_id), (surface_id, 7));
    assert_eq!(server.frames_in_flight(), 1);
}

// oracle: mutant refusing a deletion while frames are unacknowledged, so a client that is behind keeps the context
#[test]
fn backpressure_does_not_refuse_an_encoding_context_deletion() {
    let (mut server, surface_id) = server_at_10_4();
    server.set_max_frames_in_flight(1);
    server
        .send_remotefx_progressive_frame(surface_id, 7, vec![0; 4], 0)
        .expect("queue the Progressive frame");
    assert!(server.should_backpressure());
    server.drain_output();

    assert!(server.delete_encoding_context(surface_id, 7));
    let pdus = decode_drained_pdus(&mut server);
    assert!(
        matches!(pdus.as_slice(), [GfxPdu::DeleteEncodingContext(_)]),
        "expected the deletion alone, got {pdus:?}"
    );
}

// oracle: spec MS-RDPEGFX §3.2.5.3 (the surface MUST exist on the client)
#[test]
fn an_encoding_context_of_a_deleted_surface_is_not_deleted() {
    let (mut server, surface_id) = server_at_10_4();
    assert!(server.delete_surface(surface_id));
    server.drain_output();

    assert!(!server.delete_encoding_context(surface_id, 7));
    assert!(server.drain_output().is_empty());
}

// oracle: mutant dropping the readiness check, so a deletion is queued for a client that hasn't confirmed capabilities
#[test]
fn an_encoding_context_is_not_deleted_before_the_server_is_ready() {
    let (mut server, surface_id) = server_at_10_4();
    // A channel that starts again without a close keeps its surfaces while it waits for capabilities.
    server.start(0).expect("start the channel again");
    assert!(!server.is_ready());
    assert!(server.get_surface(surface_id).is_some());

    assert!(!server.delete_encoding_context(surface_id, 7));
    assert!(server.drain_output().is_empty());
}

// ============================================================================
// Capabilities Confirm Without a Matching Server Set
// ============================================================================

/// No capability set in MS-RDPEGFX 2.2.3 defines this bit.
const UNDEFINED_CAPS_FLAG: u32 = 0x100;

/// A server that offers every capability version except the one the client advertises.
fn offering_every_version_but(advertised: &CapabilitySet) -> Box<dyn GraphicsPipelineHandler> {
    let offered = TestHandler::new()
        .preferred_capabilities()
        .into_iter()
        .filter(|offered| core::mem::discriminant(offered) != core::mem::discriminant(advertised))
        .collect();
    Box::new(PreferredCapsHandler(offered))
}

// oracle: spec MS-RDPEGFX §1.7 (only the flags sent in the confirm apply to the connection)
#[rstest]
// oracle: spec MS-RDPEGFX §2.2.3.1 (defines no flag but THINCLIENT and SMALL_CACHE)
#[case::v8(
    CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE | CapabilitiesV8Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.2 (AVC420_ENABLED lets the server send AVC420, and the server offered no 8.1 set)
#[case::v8_1(
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.3 (defines no flag but SMALL_CACHE and AVC_DISABLED)
#[case::v10(
    CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::SMALL_CACHE | CapabilitiesV10Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.5 (defines no flag but SMALL_CACHE and AVC_DISABLED)
#[case::v10_2(
    CapabilitySet::V10_2 {
        flags: CapabilitiesV10Flags::SMALL_CACHE | CapabilitiesV10Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.6 (defines no flag but AVC_DISABLED and AVC_THINCLIENT)
#[case::v10_3(
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::from_bits_retain(UNDEFINED_CAPS_FLAG) },
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::empty() },
)]
// oracle: spec MS-RDPEGFX §2.2.3.7 (defines no flag but SMALL_CACHE, AVC_DISABLED and AVC_THINCLIENT)
#[case::v10_4(
    CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.8 (defines no flag but SMALL_CACHE, AVC_DISABLED and AVC_THINCLIENT)
#[case::v10_5(
    CapabilitySet::V10_5 {
        flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_5 { flags: CapabilitiesV104Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.9 (defines no flag but SMALL_CACHE, AVC_DISABLED and AVC_THINCLIENT)
#[case::v10_6(
    CapabilitySet::V10_6 {
        flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_6 { flags: CapabilitiesV104Flags::SMALL_CACHE },
)]
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:include/freerdp/channels/rdpgfx.h (RDPGFX_CAPVERSION_106_ERR is 0x000A0601)
// oracle: spec MS-RDPEGFX §2.2.3.9 (defines no flag but SMALL_CACHE, AVC_DISABLED and AVC_THINCLIENT)
#[case::v10_6_err(
    CapabilitySet::V10_6Err {
        flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::SMALL_CACHE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.10 (defines only SMALL_CACHE, AVC_DISABLED, AVC_THINCLIENT and SCALEDMAP_DISABLE)
#[case::v10_7(
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE },
)]
fn a_fallback_confirm_drops_flags_the_server_never_offered(
    #[case] advertised: CapabilitySet,
    #[case] confirmed: CapabilitySet,
) {
    assert_eq!(
        confirm_on_the_wire(offering_every_version_but(&advertised), advertised),
        confirmed
    );
}

// oracle: spec MS-RDPEGFX §1.7 (only the flags in the confirm apply, so a dropped limit no longer binds the server)
#[rstest]
// oracle: spec MS-RDPEGFX §2.2.3.1 (THINCLIENT limits the bitmap cache and rules out RemoteFX Progressive)
#[case::thinclient_v8(
    CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V8 { flags: CapabilitiesV8Flags::THIN_CLIENT },
)]
// oracle: spec MS-RDPEGFX §2.2.3.2 (THINCLIENT, as 2.2.3.1 defines it, may be a version 8.1 set's only flag)
#[case::thinclient_v8_1(
    CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT },
)]
// oracle: spec MS-RDPEGFX §2.2.3.3 (AVC_DISABLED rules out AVC in any mode)
#[case::avc_disabled_v10(
    CapabilitySet::V10 {
        flags: CapabilitiesV10Flags::AVC_DISABLED | CapabilitiesV10Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10 { flags: CapabilitiesV10Flags::AVC_DISABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.5 (AVC_DISABLED rules out AVC in any mode)
#[case::avc_disabled_v10_2(
    CapabilitySet::V10_2 {
        flags: CapabilitiesV10Flags::AVC_DISABLED | CapabilitiesV10Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::AVC_DISABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.6 (AVC_DISABLED rules out AVC in any mode)
#[case::avc_disabled_v10_3(
    CapabilitySet::V10_3 {
        flags: CapabilitiesV103Flags::AVC_DISABLED | CapabilitiesV103Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_DISABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.7 (SMALL_CACHE limits the bitmap cache and AVC_DISABLED rules out AVC)
// oracle: mutant confirming the fallback as if the server offered the version with no flags, which drops this one
#[case::small_cache_and_avc_disabled_v10_4(
    CapabilitySet::V10_4 {
        flags: CapabilitiesV104Flags::SMALL_CACHE
            | CapabilitiesV104Flags::AVC_DISABLED
            | CapabilitiesV104Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_DISABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.10 (AVC_DISABLED, as 2.2.3.7 defines it, rules out AVC)
#[case::avc_disabled_v10_7(
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_DISABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.10 (SCALEDMAP_DISABLE rules out the scaled surface mapping PDUs)
// oracle: mutant confirming the fallback as if the server offered the version with no flags, which drops this one
#[case::scaledmap_disable_v10_7(
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SCALEDMAP_DISABLE | CapabilitiesV107Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SCALEDMAP_DISABLE },
)]
// oracle: spec MS-RDPEGFX §2.2.3.6 (AVC_THINCLIENT is a client preference, which binds the server to nothing)
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:channels/rdpgfx/client/rdpgfx_main.c (a thin client rejects a confirm without SMALL_CACHE or AVC_THINCLIENT)
// oracle: mutant confirming the fallback as if the server offered the version with no flags, which drops this one
#[case::avc_thinclient_v10_3(
    CapabilitySet::V10_3 {
        flags: CapabilitiesV103Flags::AVC_THIN_CLIENT | CapabilitiesV103Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT },
)]
// oracle: spec MS-RDPEGFX §2.2.3.9 (AVC_THINCLIENT, as 2.2.3.6 defines it, is a client preference)
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:channels/rdpgfx/client/rdpgfx_main.c (a thin client rejects a confirm without SMALL_CACHE or AVC_THINCLIENT)
// oracle: mutant confirming the fallback as if the server offered the version with no flags, which drops this one
#[case::avc_thinclient_v10_6_err(
    CapabilitySet::V10_6Err {
        flags: CapabilitiesV104Flags::AVC_THIN_CLIENT | CapabilitiesV104Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::AVC_THIN_CLIENT },
)]
// oracle: spec MS-RDPEGFX §2.2.3.10 (AVC_THINCLIENT, as 2.2.3.6 defines it, is a client preference)
// oracle: reference FreeRDP/FreeRDP@2d83e7295878:channels/rdpgfx/client/rdpgfx_main.c (a thin client rejects a confirm without SMALL_CACHE or AVC_THINCLIENT)
// oracle: mutant confirming the fallback as if the server offered the version with no flags, which drops this one
#[case::avc_thinclient_v10_7(
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::AVC_THIN_CLIENT | CapabilitiesV107Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    },
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_THIN_CLIENT },
)]
// oracle: spec MS-RDPEGFX §2.2.3.2 (AVC420_ENABLED lets the server send AVC420, while the other two flags limit it)
#[case::thinclient_and_small_cache_v8_1(
    CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::THIN_CLIENT
            | CapabilitiesV81Flags::SMALL_CACHE
            | CapabilitiesV81Flags::AVC420_ENABLED,
    },
    CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE },
)]
// The spec doesn't say which flag a client that breaks that MUST NOT gets, so the one kept is this server's choice.
// It keeps AVC_DISABLED, a limit the server has to honor, and drops AVC_THINCLIENT, which binds it to nothing.
// oracle: spec MS-RDPEGFX §2.2.3.6 (if AVC_THINCLIENT is set, AVC_DISABLED MUST NOT be set)
// oracle: mutant keeping AVC_THINCLIENT in place of AVC_DISABLED, which frees the server to send AVC the client ruled out
#[case::avc_disabled_beside_avc_thinclient_v10_3(
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_DISABLED | CapabilitiesV103Flags::AVC_THIN_CLIENT },
    CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_DISABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.7 (AVC_THINCLIENT, as 2.2.3.6 defines it, MUST NOT be set with AVC_DISABLED)
// oracle: mutant keeping AVC_THINCLIENT in place of AVC_DISABLED, which frees the server to send AVC the client ruled out
#[case::avc_disabled_beside_avc_thinclient_v10_4(
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::AVC_THIN_CLIENT },
    CapabilitySet::V10_4 { flags: CapabilitiesV104Flags::AVC_DISABLED },
)]
// oracle: spec MS-RDPEGFX §2.2.3.10 (AVC_THINCLIENT, as 2.2.3.6 defines it, MUST NOT be set with AVC_DISABLED)
// oracle: mutant keeping AVC_THINCLIENT in place of AVC_DISABLED, which frees the server to send AVC the client ruled out
#[case::avc_disabled_beside_avc_thinclient_v10_7(
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::AVC_THIN_CLIENT },
    CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_DISABLED },
)]
fn a_fallback_confirm_keeps_the_client_constraints(
    #[case] advertised: CapabilitySet,
    #[case] confirmed: CapabilitySet,
) {
    assert_eq!(
        confirm_on_the_wire(offering_every_version_but(&advertised), advertised),
        confirmed
    );
}

// oracle: spec MS-RDPEGFX §3.2.5.19 (the server confirms the highest supported capability set of the advertise)
#[test]
fn a_fallback_confirm_takes_the_highest_set_the_client_advertised() {
    let lower = CapabilitySet::V8_1 {
        flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
    };
    let higher = CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SCALEDMAP_DISABLE | CapabilitiesV107Flags::from_bits_retain(UNDEFINED_CAPS_FLAG),
    };
    let offered = TestHandler::new()
        .preferred_capabilities()
        .into_iter()
        .filter(|offered| !matches!(offered, CapabilitySet::V8_1 { .. } | CapabilitySet::V10_7 { .. }))
        .collect();
    let mut server = GraphicsPipelineServer::new(Box::new(PreferredCapsHandler(offered)));
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[lower, higher]));

    let sent = server
        .process(0, &encode_pdu(&advertise))
        .expect("process capabilities");

    let pdus = decode_pdus(&sent);
    let [GfxPdu::CapabilitiesConfirm(confirm)] = pdus.as_slice() else {
        panic!("expected one CapabilitiesConfirm, got {pdus:?}");
    };
    assert_eq!(
        confirm.0.parsed().expect("parse the confirmed set"),
        Some(CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::SCALEDMAP_DISABLE,
        })
    );
}

// oracle: reference crates/ironrdp-egfx/PROTOCOL.md#counted-version-11-sets (opt-in V11.5 with HEVC_ENABLE negotiates HEVC420 and frameAttributes, while default preferred_capabilities stays on V10.7)
#[test]
fn v11_negotiation_enables_hevc_only_when_server_and_client_both_offer_it() {
    let client_caps = [
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        },
        CapabilitySet::V11_5 {
            flags: CapabilitiesV11Flags::HEVC_ENABLE
                | CapabilitiesV11Flags::HEVC_I444
                | CapabilitiesV11Flags::SMALL_CACHE,
        },
    ];
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&client_caps));

    // Default server stops at V10_7 and does not enable HEVC.
    let mut default_server = GraphicsPipelineServer::new(Box::new(TestHandler::new()));
    default_server
        .process(0, &encode_pdu(&advertise))
        .expect("default server advertise");
    assert_eq!(
        default_server.negotiated_capabilities(),
        Some(&CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        })
    );
    assert!(!default_server.supports_hevc420());

    // Opt-in server offering V11_5 with HEVC_ENABLE keeps client's SMALL_CACHE and intersects HEVC flags.
    let hevc_handler = PreferredCapsHandler(vec![CapabilitySet::V11_5 {
        flags: CapabilitiesV11Flags::HEVC_ENABLE,
    }]);
    let mut hevc_server = GraphicsPipelineServer::new(Box::new(hevc_handler));
    let sent = hevc_server
        .process(0, &encode_pdu(&advertise))
        .expect("hevc server advertise");
    let pdus = decode_pdus(&sent);
    let [GfxPdu::CapabilitiesConfirm(confirm)] = pdus.as_slice() else {
        panic!("expected CapabilitiesConfirm, got {pdus:?}");
    };
    assert_eq!(
        confirm.0.parsed().expect("parse confirm"),
        Some(CapabilitySet::V11_5 {
            flags: CapabilitiesV11Flags::HEVC_ENABLE | CapabilitiesV11Flags::SMALL_CACHE,
        })
    );
    assert!(hevc_server.supports_hevc420());
    assert!(!hevc_server.supports_hevc444());
    assert!(hevc_server.codec_capabilities().hevc_frame_attributes);
}

// oracle: reference crates/ironrdp-egfx/PROTOCOL.md#hevc-bitmap-stream (V11.2 omits frameAttributes, V11.5 includes it; try_send_hevc420_frame rejects unsupported codec and malformed streams)
#[test]
fn try_send_hevc420_frame_queues_wire_to_surface_and_validates_inputs() {
    let hevc_stream = [
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, // VPS
        0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, // IDR
    ];
    let regions = [Avc420Region::full_frame(64, 64, 22)];

    // Without HEVC negotiated, submission returns Hevc420Unsupported.
    let (mut v10_server, _) = server_after_advertising(
        Box::new(TestHandler::new()),
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        },
    );
    let surface_id = v10_server.create_surface(64, 64).expect("create surface");
    assert_eq!(
        v10_server.try_send_hevc420_frame(surface_id, &hevc_stream, &regions, true, 100),
        Err(FrameSubmissionError::Hevc420Unsupported)
    );

    // With V11.5 + HEVC_ENABLE negotiated, valid frames queue StartFrame, WireToSurface1(Hevc420), EndFrame.
    let (mut v11_server, _) = server_after_advertising(
        Box::new(PreferredCapsHandler(vec![CapabilitySet::V11_5 {
            flags: CapabilitiesV11Flags::HEVC_ENABLE,
        }])),
        CapabilitySet::V11_5 {
            flags: CapabilitiesV11Flags::HEVC_ENABLE,
        },
    );
    let surface_id = v11_server.create_surface(64, 64).expect("create surface");
    let _ = v11_server.drain_output();

    assert_eq!(
        v11_server.try_send_hevc420_frame(surface_id, &[0x01, 0x02, 0x03, 0x04], &regions, true, 100),
        Err(FrameSubmissionError::InvalidFrame)
    );
    assert!(v11_server.drain_output().is_empty());

    let frame_id = v11_server
        .try_send_hevc420_frame(surface_id, &hevc_stream, &regions, true, 100)
        .expect("queue HEVC frame");
    let sent = v11_server.drain_output();
    let pdus = decode_pdus(&sent);
    assert_eq!(pdus.len(), 3);
    assert!(matches!(pdus[0], GfxPdu::StartFrame(ref sf) if sf.frame_id == frame_id));
    match &pdus[1] {
        GfxPdu::WireToSurface1(wts) => {
            assert_eq!(wts.surface_id, surface_id);
            assert_eq!(wts.codec_id, Codec1Type::Hevc420);
            assert!(wts.bitmap_data.ends_with(&hevc_stream));
            // 1-byte frameAttributes right before hevc_stream must be 0x01 for a keyframe on V11.5.
            assert_eq!(wts.bitmap_data[wts.bitmap_data.len() - hevc_stream.len() - 1], 0x01);
        }
        other => panic!("expected WireToSurface1, got {other:?}"),
    }
    assert!(matches!(pdus[2], GfxPdu::EndFrame(ref ef) if ef.frame_id == frame_id));
}

#[test]
fn hevc444_requires_v11_5_with_both_hevc_enable_and_hevc_i444() {
    let both = CapabilitiesV11Flags::HEVC_ENABLE | CapabilitiesV11Flags::HEVC_I444;

    // V11.5 with HEVC_ENABLE | HEVC_I444 on both sides enables HEVC 4:4:4.
    let (v11_5_both, _) = server_after_advertising(
        Box::new(PreferredCapsHandler(vec![CapabilitySet::V11_5 { flags: both }])),
        CapabilitySet::V11_5 { flags: both },
    );
    assert!(v11_5_both.supports_hevc420());
    assert!(v11_5_both.supports_hevc444());

    // HEVC_I444 without HEVC_ENABLE leaves both HEVC modes off.
    let (v11_5_only_i444, _) = server_after_advertising(
        Box::new(PreferredCapsHandler(vec![CapabilitySet::V11_5 { flags: both }])),
        CapabilitySet::V11_5 {
            flags: CapabilitiesV11Flags::HEVC_I444,
        },
    );
    assert!(!v11_5_only_i444.supports_hevc420());
    assert!(!v11_5_only_i444.supports_hevc444());

    // V11.3 never enables HEVC 4:4:4 even if HEVC_I444 is set in the flags.
    let (v11_3_both, _) = server_after_advertising(
        Box::new(PreferredCapsHandler(vec![CapabilitySet::V11_3 { flags: both }])),
        CapabilitySet::V11_3 { flags: both },
    );
    assert!(v11_3_both.supports_hevc420());
    assert!(!v11_3_both.supports_hevc444());
}

// oracle: reference crates/ironrdp-egfx/PROTOCOL.md#hevc-bitmap-stream (V11.5 with HEVC_ENABLE | HEVC_I444 queues Codec1Type::Hevc444 with 1-byte frameAttributes)
#[test]
fn try_send_hevc444_frame_queues_wire_to_surface_and_rejects_without_hevc_i444() {
    let hevc_stream = [
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, // VPS
        0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, // IDR
    ];
    let regions = [Avc420Region::full_frame(64, 64, 22)];
    let both = CapabilitiesV11Flags::HEVC_ENABLE | CapabilitiesV11Flags::HEVC_I444;

    // V11.5 with HEVC_ENABLE only (no HEVC_I444) rejects HEVC444 submission.
    let (mut hevc420_only, _) = server_after_advertising(
        Box::new(PreferredCapsHandler(vec![CapabilitySet::V11_5 { flags: both }])),
        CapabilitySet::V11_5 {
            flags: CapabilitiesV11Flags::HEVC_ENABLE,
        },
    );
    let surface_id = hevc420_only.create_surface(64, 64).expect("create surface");
    assert_eq!(
        hevc420_only.hevc444_submission_state(surface_id),
        Err(FrameSubmissionError::Hevc444Unsupported)
    );
    assert_eq!(
        hevc420_only.try_send_hevc444_frame(surface_id, &hevc_stream, &regions, true, 100),
        Err(FrameSubmissionError::Hevc444Unsupported)
    );

    // V11.5 with both flags queues StartFrame, WireToSurface1(Hevc444), EndFrame.
    let (mut hevc444_server, _) = server_after_advertising(
        Box::new(PreferredCapsHandler(vec![CapabilitySet::V11_5 { flags: both }])),
        CapabilitySet::V11_5 { flags: both },
    );
    let surface_id = hevc444_server.create_surface(64, 64).expect("create surface");
    let _ = hevc444_server.drain_output();
    assert_eq!(hevc444_server.hevc444_submission_state(surface_id), Ok(()));

    let frame_id = hevc444_server
        .try_send_hevc444_frame(surface_id, &hevc_stream, &regions, true, 100)
        .expect("queue HEVC444 frame");
    let sent = hevc444_server.drain_output();
    let pdus = decode_pdus(&sent);
    assert_eq!(pdus.len(), 3);
    assert!(matches!(pdus[0], GfxPdu::StartFrame(ref sf) if sf.frame_id == frame_id));
    match &pdus[1] {
        GfxPdu::WireToSurface1(wts) => {
            assert_eq!(wts.surface_id, surface_id);
            assert_eq!(wts.codec_id, Codec1Type::Hevc444);
            assert!(wts.bitmap_data.ends_with(&hevc_stream));
            assert_eq!(wts.bitmap_data[wts.bitmap_data.len() - hevc_stream.len() - 1], 0x01);
        }
        other => panic!("expected WireToSurface1, got {other:?}"),
    }
    assert!(matches!(pdus[2], GfxPdu::EndFrame(ref ef) if ef.frame_id == frame_id));
}
