use std::borrow::Cow;

use ironrdp_connector::connection_activation::{ConnectionActivationSequence, ConnectionActivationState};
use ironrdp_connector::{
    ClientConnector, ClientConnectorState, ConnectionFinalizationSequence, ConnectionFinalizationState,
    ConnectionOutcome, Credentials, DesktopSize, MultitransportResult, Sequence as _, Written,
};
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_pdu::gcc;
use ironrdp_pdu::mcs::{McsMessage, SendDataIndication};
use ironrdp_pdu::rdp::capability_sets::{CapabilitySet, Codec, GeneralExtraFlags, MajorPlatformType};
use ironrdp_pdu::rdp::client_info::CompressionType;
use ironrdp_pdu::rdp::headers::{
    BasicSecurityHeader, BasicSecurityHeaderFlags, CompressionFlags, ServerDeactivateAll, ShareControlHeader,
    ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, MultitransportResponsePdu, RequestedProtocol};
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode, ServerSetErrorInfoPdu};
use ironrdp_pdu::rdp::server_redirection::{ServerRedirectionFlags, ServerRedirectionPdu};
use ironrdp_pdu::x224::X224;
use ironrdp_session::x224::{Processor, ProcessorOutput};
use ironrdp_svc::StaticChannelSet;
use rstest::rstest;

use ironrdp_testsuite_core::capsets::SERVER_DEMAND_ACTIVE;

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;
const MESSAGE_CHANNEL_ID: u16 = 1004;
const SHARE_ID: u32 = 0x0001_0000;

#[expect(
    deprecated,
    reason = "a `Config` literal must name every field, including the deprecated one"
)]
fn test_config() -> ironrdp_connector::Config {
    ironrdp_connector::Config {
        desktop_size: DesktopSize {
            width: 1024,
            height: 768,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: false,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: "test".into(),
            password: "test".into(),
        },
        domain: None,
        client_build: 0,
        client_name: "test".into(),
        keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        connection_type: gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        license_cache: None,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: gcc::RdpVersion::V5_PLUS,
        performance_flags: Default::default(),
        timezone_info: Default::default(),
        dynamic_time_zone: None,
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::SUPPORTED,
    }
}

/// Encode a ShareControlPdu as a server-to-client SendDataIndication frame.
fn encode_server_share_control(pdu: ShareControlPdu) -> Vec<u8> {
    encode_server_share_control_from(pdu, USER_CHANNEL_ID)
}

/// A Share Data PDU carrying `share_data_pdu`, uncompressed.
fn share_data(share_data_pdu: ShareDataPdu) -> ShareControlPdu {
    ShareControlPdu::Data(ShareDataHeader {
        share_data_pdu,
        stream_priority: StreamPriority::Medium,
        compression_flags: CompressionFlags::empty(),
        compression_type: CompressionType::K8,
    })
}

/// Encode a ShareControlPdu as a server-to-client SendDataIndication frame with the given pduSource.
fn encode_server_share_control_from(pdu: ShareControlPdu, pdu_source: u16) -> Vec<u8> {
    let share_control_header = ShareControlHeader {
        share_control_pdu: pdu,
        pdu_source,
        share_id: SHARE_ID,
    };

    let user_data = encode_vec(&share_control_header).unwrap();

    let indication = McsMessage::SendDataIndication(SendDataIndication {
        initiator_id: USER_CHANNEL_ID,
        channel_id: IO_CHANNEL_ID,
        user_data: Cow::Owned(user_data),
    });

    encode_vec(&X224(indication)).unwrap()
}

fn demand_active_static_channel_chunk_size(chunk_size: Option<u32>) -> usize {
    let mut demand_active = SERVER_DEMAND_ACTIVE.clone();
    let virtual_channel = demand_active
        .pdu
        .capability_sets
        .iter_mut()
        .find_map(|capability_set| match capability_set {
            CapabilitySet::VirtualChannel(virtual_channel) => Some(virtual_channel),
            _ => None,
        })
        .expect("server demand active should include a virtual channel capability");
    virtual_channel.chunk_size = chunk_size;

    let mut sequence = ConnectionActivationSequence::new(test_config(), IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();
    let frame = encode_server_share_control(ShareControlPdu::ServerDemandActive(demand_active));
    sequence
        .step(&frame, None, &mut output)
        .expect("demand active should be accepted");

    match sequence.connection_activation_state() {
        ConnectionActivationState::ConnectionFinalization {
            static_channel_chunk_size,
            ..
        } => static_channel_chunk_size,
        state => panic!("expected ConnectionFinalization, got {state:?}"),
    }
}

fn step_demand_active_with_desktop_size(width: u16, height: u16) -> ironrdp_connector::ConnectorResult<Written> {
    let mut demand_active = SERVER_DEMAND_ACTIVE.clone();
    let bitmap = demand_active
        .pdu
        .capability_sets
        .iter_mut()
        .find_map(|capability_set| match capability_set {
            CapabilitySet::Bitmap(bitmap) => Some(bitmap),
            _ => None,
        })
        .expect("server demand active should include a bitmap capability");
    bitmap.desktop_width = width;
    bitmap.desktop_height = height;

    let mut sequence = ConnectionActivationSequence::new(test_config(), IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();
    let frame = encode_server_share_control(ShareControlPdu::ServerDemandActive(demand_active));
    sequence.step(&frame, None, &mut output)
}

// oracle: regression #2082 - every non-zero size up to the 32766 virtual desktop limit is still accepted.
#[rstest]
#[case::smallest(1, 1)]
#[case::common(1920, 1080)]
#[case::largest(32766, 32766)]
fn demand_active_accepts_server_desktop_size_within_range(#[case] width: u16, #[case] height: u16) {
    step_demand_active_with_desktop_size(width, height).expect("desktop size within range should be accepted");
}

// oracle: regression #2082 - a server-announced desktop size drove an unbounded client framebuffer allocation.
#[rstest]
#[case::zero_width(0, 768)]
#[case::zero_height(1024, 0)]
#[case::width_above_max(32767, 768)]
#[case::height_above_max(1024, 32767)]
#[case::both_at_u16_max(u16::MAX, u16::MAX)]
fn demand_active_rejects_server_desktop_size_out_of_range(#[case] width: u16, #[case] height: u16) {
    let err =
        step_demand_active_with_desktop_size(width, height).expect_err("desktop size out of range should be rejected");

    let message = err.to_string();
    assert!(
        message.contains(&format!("desktop size {width}x{height} is outside the supported range")),
        "unexpected error: {message}"
    );
}

#[test]
fn demand_active_uses_valid_server_static_channel_chunk_size() {
    for chunk_size in [
        u32::try_from(ironrdp_svc::CHANNEL_CHUNK_LENGTH).expect("chunk size should fit in u32"),
        u32::try_from(ironrdp_svc::MAX_CHANNEL_CHUNK_LENGTH).expect("chunk size should fit in u32"),
    ] {
        assert_eq!(
            demand_active_static_channel_chunk_size(Some(chunk_size)),
            usize::try_from(chunk_size).expect("chunk size should fit in usize"),
        );
    }
}

#[test]
fn demand_active_falls_back_to_default_static_channel_chunk_size() {
    for chunk_size in [
        None,
        Some(u32::try_from(ironrdp_svc::CHANNEL_CHUNK_LENGTH).expect("chunk size should fit in u32") - 1),
        Some(u32::try_from(ironrdp_svc::MAX_CHANNEL_CHUNK_LENGTH).expect("chunk size should fit in u32") + 1),
    ] {
        assert_eq!(
            demand_active_static_channel_chunk_size(chunk_size),
            ironrdp_svc::CHANNEL_CHUNK_LENGTH,
        );
    }
}

#[test]
fn deactivate_all_during_capabilities_exchange_stays_in_same_state() {
    let config = test_config();
    let mut seq = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);

    let frame = encode_server_share_control(ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll));
    let mut output = WriteBuf::new();

    let written = seq.step(&frame, None, &mut output).unwrap();

    assert_eq!(written, Written::Nothing);
    assert!(
        matches!(
            seq.connection_activation_state(),
            ConnectionActivationState::CapabilitiesExchange
        ),
        "state should remain CapabilitiesExchange after DeactivateAll"
    );
}

#[test]
fn client_connector_stays_in_capabilities_exchange_on_deactivate_all() {
    let config = test_config();
    let mut connector = ClientConnector::new(config.clone(), "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::CapabilitiesExchange {
        connection_activation: ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID),
    };

    let frame = encode_server_share_control(ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll));
    let mut output = WriteBuf::new();

    let written = connector.step(&frame, None, &mut output).unwrap();

    assert_eq!(written, Written::Nothing);
    assert!(
        matches!(connector.state, ClientConnectorState::CapabilitiesExchange { .. }),
        "outer connector state should remain CapabilitiesExchange after DeactivateAll"
    );
}

// oracle: spec MS-RDPBCGR §1.3.1.3 (instead of reactivating, a server can end the session with a Set Error Info PDU)
#[test]
fn set_error_info_during_capabilities_exchange_surfaces_the_disconnect_reason() {
    // Instead of reactivating after a Deactivate-All, a server may end the session
    // (MS-RDPBCGR §1.3.1.3) by sending a Set Error Info PDU carrying the disconnect
    // reason. The sequence must surface that reason rather than a generic
    // "unexpected Share Control PDU" error.
    let config = test_config();
    let mut seq = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);

    let error_info = share_data(ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::RpcInitiatedDisconnect),
    )));
    let frame = encode_server_share_control(error_info);
    let mut output = WriteBuf::new();

    let err = seq
        .step(&frame, None, &mut output)
        .expect_err("a Set Error Info PDU during capabilities exchange must end the sequence with an error");

    let message = err.to_string();
    assert!(
        message.contains("error info"),
        "the error should surface the server's disconnect reason, got: {message}"
    );
    assert!(
        !message.contains("unexpected Share Control PDU"),
        "the disconnect reason must not be masked by the generic unexpected-PDU error, got: {message}"
    );
}

/// A Server Status Info PDU frame, whose pduSource the server sets to zero ([MS-RDPBCGR] 2.2.5.2).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/21cda270-0923-4302-898a-1b89f4c4904d
fn status_info_frame(data: Vec<u8>) -> Vec<u8> {
    encode_server_share_control_from(share_data(ShareDataPdu::StatusInfoPdu(data)), 0)
}

// oracle: spec MS-RDPBCGR §2.2.5.2 (Server Status Info PDU, sent to clients that set RNS_UD_CS_SUPPORT_STATUSINFO_PDU)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/connection.c (rdp_client_connect_demand_active
// handles a data PDU received before the Demand Active PDU and keeps waiting for it)
#[rstest]
#[case::vm_starting(0x0503u32.to_le_bytes().to_vec())]
#[case::unknown_code(0xDEAD_BEEFu32.to_le_bytes().to_vec())]
// oracle: mutant guard against ending the connection over a malformed Status Info PDU, which only informs the client;
// skipping it is this client's choice, as no source decides how to treat one
#[case::truncated(vec![0x03, 0x05])]
fn status_info_during_capabilities_exchange_is_skipped(#[case] data: Vec<u8>) {
    let config = test_config();
    let mut seq = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();

    let written = seq.step(&status_info_frame(data), None, &mut output).unwrap();
    assert_eq!(written, Written::Nothing);
    assert!(matches!(
        seq.connection_activation_state(),
        ConnectionActivationState::CapabilitiesExchange
    ));

    let demand_active_frame =
        encode_server_share_control(ShareControlPdu::ServerDemandActive(SERVER_DEMAND_ACTIVE.clone()));
    let written = seq.step(&demand_active_frame, None, &mut output).unwrap();
    assert!(
        written != Written::Nothing,
        "the client answers the Demand Active PDU that follows"
    );
    assert!(matches!(
        seq.connection_activation_state(),
        ConnectionActivationState::ConnectionFinalization { .. }
    ));
}

// oracle: spec MS-RDPBCGR §2.2.5.2 (Server Status Info PDU)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/rdp.c (rdp_recv_data_pdu accepts the PDU while the
// client waits for the Font Map PDU)
#[test]
fn status_info_during_connection_finalization_is_skipped() {
    let mut finalization = ConnectionFinalizationSequence::new(IO_CHANNEL_ID, USER_CHANNEL_ID, SHARE_ID);
    finalization.state = ConnectionFinalizationState::WaitForResponse;
    let mut output = WriteBuf::new();

    let frame = status_info_frame(0x0403u32.to_le_bytes().to_vec());
    let written = finalization.step(&frame, None, &mut output).unwrap();

    assert_eq!(written, Written::Nothing);
    assert!(matches!(
        finalization.state,
        ConnectionFinalizationState::WaitForResponse
    ));
}

// oracle: spec MS-RDPBCGR §2.2.5.1.1 (ERRINFO_NONE reports no error)
#[test]
fn none_error_info_during_capabilities_exchange_is_skipped() {
    // An ERRINFO_NONE Set Error Info PDU is informational, not a disconnect. It must
    // be skipped (staying in Capabilities Exchange to await Demand Active), not treated
    // as a session-ending error.
    let config = test_config();
    let mut seq = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);

    let frame = none_error_info_frame();
    let mut output = WriteBuf::new();

    let written = seq.step(&frame, None, &mut output).unwrap();

    assert_eq!(written, Written::Nothing);
    assert!(
        matches!(
            seq.connection_activation_state(),
            ConnectionActivationState::CapabilitiesExchange
        ),
        "state should remain CapabilitiesExchange after a benign ERRINFO_NONE PDU"
    );
}

/// The capability sets of the Confirm Active PDU the client answers the Demand Active PDU with.
fn confirm_active_capabilities(drawing_orders: bool) -> Vec<CapabilitySet> {
    confirm_active_capabilities_with_codecs(drawing_orders, Vec::new())
}

/// The capability sets of the Confirm Active PDU of a client configured with the bitmap codecs `codecs`.
fn confirm_active_capabilities_with_codecs(drawing_orders: bool, codecs: Vec<Codec>) -> Vec<CapabilitySet> {
    use ironrdp_connector::BitmapConfig;
    use ironrdp_pdu::mcs::SendDataRequest;
    use ironrdp_pdu::rdp::capability_sets::BitmapCodecs;

    let codecs = BitmapCodecs(codecs);
    let mut config = test_config();
    config.bitmap = Some(BitmapConfig {
        color_depth: 16,
        lossy_compression: false,
        codecs,
        drawing_orders,
    });
    let mut sequence = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();
    let frame = encode_server_share_control(ShareControlPdu::ServerDemandActive(SERVER_DEMAND_ACTIVE.clone()));
    sequence.step(&frame, None, &mut output).unwrap();

    let request = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap().0;
    let header = decode::<ShareControlHeader>(&request.user_data).unwrap();
    let ShareControlPdu::ClientConfirmActive(confirm) = header.share_control_pdu else {
        panic!("expected a Confirm Active PDU");
    };
    confirm.pdu.capability_sets
}

// oracle: spec MS-RDPBCGR §2.2.7.1.1 (AUTORECONNECT_SUPPORTED advertises support for auto-reconnection)
#[test]
fn confirm_active_advertises_auto_reconnect_support() {
    let general = confirm_active_capabilities(false)
        .into_iter()
        .find_map(|capability_set| match capability_set {
            CapabilitySet::General(general) => Some(general),
            _ => None,
        })
        .expect("the Client Confirm Active PDU carries a General Capability Set");

    assert!(general.extra_flags.contains(GeneralExtraFlags::AUTORECONNECT_SUPPORTED));
}

// oracle: spec MS-RDPBCGR §2.2.7.1.3 (orderSupport), §2.2.7.1.4.2 (Revision 2 Bitmap Cache), §2.2.7.1.8 (glyph
// support level) and §2.2.7.1.9 (Offscreen Bitmap Cache); mutant guard against advertising orders the session does
// not render
#[test]
fn confirm_active_advertises_drawing_orders_only_when_enabled() {
    use ironrdp_pdu::rdp::capability_sets::{CacheFlags, GlyphSupportLevel, OrderSupportIndex, SupportLevel};

    let disabled = confirm_active_capabilities(false);
    let enabled = confirm_active_capabilities(true);

    let find_order = |sets: &[CapabilitySet]| {
        sets.iter()
            .find_map(|set| match set {
                CapabilitySet::Order(order) => Some(order.clone()),
                _ => None,
            })
            .unwrap()
    };
    // oracle: spec MS-RDPBCGR §2.2.7.1.3 (orderSupport flags the primary orders the client supports), with the rule
    // stated where the connector builds the list: it advertises exactly the orders the session renders.
    // tests/session/drawing_orders.rs shows the session drawing SaveBitmap, PolygonSC, PolygonCB, EllipseSC and
    // EllipseCB.
    let indices = [
        (OrderSupportIndex::DstBlt, "DstBlt", true),
        (OrderSupportIndex::PatBlt, "PatBlt", true),
        (OrderSupportIndex::ScrBlt, "ScrBlt", true),
        (OrderSupportIndex::MemBlt, "MemBlt", true),
        (OrderSupportIndex::Mem3Blt, "Mem3Blt", true),
        (OrderSupportIndex::DrawnInEGrid, "DrawnInEGrid", false),
        (OrderSupportIndex::LineTo, "LineTo", true),
        (OrderSupportIndex::MultiDrawnInEGrid, "MultiDrawnInEGrid", false),
        (OrderSupportIndex::SaveBitmap, "SaveBitmap", true),
        (OrderSupportIndex::MultiDstBlt, "MultiDstBlt", true),
        (OrderSupportIndex::MultiPatBlt, "MultiPatBlt", true),
        (OrderSupportIndex::MultiScrBlt, "MultiScrBlt", true),
        (OrderSupportIndex::MultiOpaqueRect, "MultiOpaqueRect", true),
        (OrderSupportIndex::Fast, "Fast", true),
        (OrderSupportIndex::PolygonSC, "PolygonSC", true),
        (OrderSupportIndex::PolygonCB, "PolygonCB", true),
        (OrderSupportIndex::Polyline, "Polyline", true),
        (OrderSupportIndex::FastGlyph, "FastGlyph", true),
        (OrderSupportIndex::EllipseSC, "EllipseSC", true),
        (OrderSupportIndex::EllipseCB, "EllipseCB", true),
        (OrderSupportIndex::Index, "Index", true),
    ];
    let mut disabled_order = find_order(&disabled);
    let mut order = find_order(&enabled);
    for (index, name, rendered) in indices {
        assert!(!disabled_order.get_support_flag(index), "{name}");
        assert_eq!(order.get_support_flag(index), rendered, "{name}");
    }
    // oracle: spec MS-RDPBCGR §2.2.7.1.3 (desktopSaveSize is assumed to be 480 * 480 whatever the client sends) and
    // MS-RDPEGDI §3.2.1.2 (the Save Bitmap is 480 by 480 pixels)
    assert_eq!(order_field(&order, DESKTOP_SAVE_SIZE), (480 * 480u32).to_le_bytes());

    // The session draws 8x8 color brushes only.
    let brush_level = |sets: &[CapabilitySet]| {
        sets.iter()
            .find_map(|set| match set {
                CapabilitySet::Brush(brush) => Some(brush.support_level),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(brush_level(&disabled), SupportLevel::Default);
    assert_eq!(brush_level(&enabled), SupportLevel::Color8x8);

    assert!(disabled.iter().any(|set| matches!(set, CapabilitySet::BitmapCache(_))));
    assert!(
        !disabled
            .iter()
            .any(|set| matches!(set, CapabilitySet::BitmapCacheRev2(_)))
    );
    // The session draws waiting list bitmaps, so the client may allow them.
    assert!(enabled.iter().any(|set| matches!(
        set,
        CapabilitySet::BitmapCacheRev2(rev2)
            if rev2.num_cell_caches == 3 && rev2.cache_flags.contains(CacheFlags::ALLOW_CACHE_WAITING_LIST_FLAG)
    )));
    assert!(!enabled.iter().any(|set| matches!(set, CapabilitySet::BitmapCache(_))));
    assert!(enabled.iter().any(|set| matches!(
        set,
        CapabilitySet::GlyphCache(glyphs) if glyphs.glyph_support_level == GlyphSupportLevel::Full
    )));
    assert!(enabled.iter().any(|set| matches!(
        set,
        CapabilitySet::OffscreenBitmapCache(offscreen) if offscreen.is_supported
    )));
}

/// The drawing order color depth the activation sequence reports for a client that requests 16 bpp, when the server
/// Bitmap Capability Set has `preferredBitsPerPixel` set to `server_color_depth`.
fn drawing_orders_color_depth(drawing_orders: bool, server_color_depth: u16) -> Option<u32> {
    use ironrdp_connector::BitmapConfig;
    use ironrdp_pdu::rdp::capability_sets::BitmapCodecs;

    let mut config = test_config();
    config.bitmap = Some(BitmapConfig {
        color_depth: 16,
        lossy_compression: false,
        codecs: BitmapCodecs(Vec::new()),
        drawing_orders,
    });
    let mut demand_active = SERVER_DEMAND_ACTIVE.clone();
    for set in &mut demand_active.pdu.capability_sets {
        if let CapabilitySet::Bitmap(bitmap) = set {
            bitmap.pref_bits_per_pix = server_color_depth;
        }
    }
    let mut sequence = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();
    let frame = encode_server_share_control(ShareControlPdu::ServerDemandActive(demand_active));
    sequence.step(&frame, None, &mut output).unwrap();

    match sequence.connection_activation_state() {
        ConnectionActivationState::ConnectionFinalization {
            drawing_orders_color_depth,
            ..
        } => drawing_orders_color_depth,
        other => panic!("expected ConnectionFinalization, got: {other:?}"),
    }
}

// oracle: spec MS-RDPBCGR §2.2.7.1.2 (the server MUST set preferredBitsPerPixel to the color depth of the session)
#[test]
fn drawing_orders_follow_the_server_color_depth() {
    assert_eq!(drawing_orders_color_depth(true, 24), Some(24));
    assert_eq!(drawing_orders_color_depth(true, 8), Some(8));
}

// oracle: mutant guard against rendering orders at a color depth the renderer cannot decode; the client then keeps
// the color depth it requested (16 here)
#[test]
fn drawing_orders_fall_back_to_the_requested_color_depth() {
    assert_eq!(drawing_orders_color_depth(true, 4), Some(16));
}

// oracle: mutant guard against rendering orders the client did not advertise
#[test]
fn drawing_orders_have_no_color_depth_unless_enabled() {
    assert_eq!(drawing_orders_color_depth(false, 24), None);
}

#[test]
fn demand_active_after_deactivate_all_transitions_to_connection_finalization() {
    let config = test_config();
    let mut seq = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();

    // First: feed DeactivateAll
    let deactivate_frame = encode_server_share_control(ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll));
    let written = seq.step(&deactivate_frame, None, &mut output).unwrap();
    assert_eq!(written, Written::Nothing);

    // Then: feed ServerDemandActive
    let demand_active_frame =
        encode_server_share_control(ShareControlPdu::ServerDemandActive(SERVER_DEMAND_ACTIVE.clone()));
    let written = seq.step(&demand_active_frame, None, &mut output).unwrap();

    assert!(written != Written::Nothing, "should have written ClientConfirmActive");
    assert!(
        matches!(
            seq.connection_activation_state(),
            ConnectionActivationState::ConnectionFinalization { .. }
        ),
        "state should transition to ConnectionFinalization after DemandActive"
    );
}

#[test]
fn demand_active_captures_server_input_flags() {
    use ironrdp_pdu::rdp::capability_sets::InputFlags;

    let config = test_config();
    let mut seq = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();

    let frame = encode_server_share_control(ShareControlPdu::ServerDemandActive(SERVER_DEMAND_ACTIVE.clone()));
    seq.step(&frame, None, &mut output).unwrap();

    match seq.connection_activation_state() {
        ConnectionActivationState::ConnectionFinalization { input_flags, .. } => {
            assert_eq!(
                input_flags,
                InputFlags::SCANCODES | InputFlags::MOUSEX | InputFlags::UNICODE | InputFlags::FASTPATH_INPUT_2,
                "input_flags should mirror the Input capability in the Server Demand Active"
            );
        }
        other => panic!("expected ConnectionFinalization, got: {other:?}"),
    }
}

#[test]
fn demand_active_without_input_capability_yields_empty_input_flags() {
    use ironrdp_pdu::rdp::capability_sets::{CapabilitySet, InputFlags};

    let config = test_config();
    let mut seq = ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID);
    let mut output = WriteBuf::new();

    let mut demand_active = SERVER_DEMAND_ACTIVE.clone();
    demand_active
        .pdu
        .capability_sets
        .retain(|c| !matches!(c, CapabilitySet::Input(_)));

    let frame = encode_server_share_control(ShareControlPdu::ServerDemandActive(demand_active));
    seq.step(&frame, None, &mut output).unwrap();

    match seq.connection_activation_state() {
        ConnectionActivationState::ConnectionFinalization { input_flags, .. } => {
            assert_eq!(input_flags, InputFlags::empty());
        }
        other => panic!("expected ConnectionFinalization, got: {other:?}"),
    }
}

fn multitransport_request(request_id: u32, requested_protocol: RequestedProtocol) -> MultitransportRequestPdu {
    MultitransportRequestPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::TRANSPORT_REQ,
        },
        request_id,
        requested_protocol,
        security_cookie: [0u8; 16],
    }
}

/// A connector parked in `MultitransportPending` with one request outstanding.
///
/// `soft_sync` mirrors what the connector would have derived from both peers'
/// GCC `MultiTransportChannelData` flags, and decides whether the response paths
/// are allowed to put an Initiate Multitransport Response on the message channel.
fn multitransport_pending_connector(soft_sync: bool, request: MultitransportRequestPdu) -> ClientConnector {
    let mut connector = ClientConnector::new(test_config(), "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::MultitransportPending {
        io_channel_id: IO_CHANNEL_ID,
        user_channel_id: USER_CHANNEL_ID,
        message_channel_id: Some(MESSAGE_CHANNEL_ID),
        request,
        requests_seen: 1,
        soft_sync,
    };
    connector
}

/// Encode an Initiate Multitransport Request as a server-to-client
/// SendDataIndication on the given channel.
fn encode_server_multitransport_request(request: &MultitransportRequestPdu, channel_id: u16) -> Vec<u8> {
    let indication = McsMessage::SendDataIndication(SendDataIndication {
        initiator_id: USER_CHANNEL_ID,
        channel_id,
        user_data: Cow::Owned(encode_vec(request).unwrap()),
    });

    encode_vec(&X224(indication)).unwrap()
}

/// A connector parked in `MultitransportBootstrapping`, as it would be straight
/// out of licensing.
fn multitransport_bootstrapping_connector() -> ClientConnector {
    let mut connector = ClientConnector::new(test_config(), "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::MultitransportBootstrapping {
        io_channel_id: IO_CHANNEL_ID,
        user_channel_id: USER_CHANNEL_ID,
        message_channel_id: Some(MESSAGE_CHANNEL_ID),
        requests_seen: 0,
    };
    connector
}

#[test]
fn multitransport_request_is_surfaced_without_waiting_for_another_pdu() {
    // The one that matters: MS-RDPBCGR 3.2.5.15.1 requires the client to act on
    // a request as soon as it decodes it. A server may send a single request and
    // then wait for the client to bring UDP up before sending Demand Active, so
    // a connector that holds the request until some later PDU arrives deadlocks
    // against a server that is itself waiting.
    let mut connector = multitransport_bootstrapping_connector();
    let frame = encode_server_multitransport_request(
        &multitransport_request(1, RequestedProtocol::UdpFecR),
        MESSAGE_CHANNEL_ID,
    );
    let mut output = WriteBuf::new();

    connector.step(&frame, None, &mut output).unwrap();

    assert!(
        connector.should_perform_multitransport(),
        "the request must be surfaced on arrival, not held pending a following PDU"
    );
    assert_eq!(connector.multitransport_request().unwrap().request_id, 1);
}

#[test]
fn active_processor_surfaces_multitransport_request_on_message_channel() {
    let request = multitransport_request(42, RequestedProtocol::UdpFecR);
    let frame = encode_server_multitransport_request(&request, MESSAGE_CHANNEL_ID);
    let mut processor = Processor::new(
        StaticChannelSet::new(),
        USER_CHANNEL_ID,
        IO_CHANNEL_ID,
        Some(MESSAGE_CHANNEL_ID),
        SHARE_ID,
    );

    let outputs = processor
        .process(&frame, &mut None, None)
        .expect("active processor should surface multitransport request");

    assert!(matches!(
        outputs.as_slice(),
        [ProcessorOutput::MultitransportRequest(decoded)] if decoded == &request
    ));
}

#[test]
fn responding_returns_to_bootstrapping_for_the_next_request() {
    // Two requests are permitted, and the second only arrives after the first
    // has been answered, so the connector has to go back to reading rather than
    // straight on to capabilities exchange.
    let mut connector = multitransport_bootstrapping_connector();
    let mut output = WriteBuf::new();

    for request_id in 1..=2 {
        let frame = encode_server_multitransport_request(
            &multitransport_request(request_id, RequestedProtocol::UdpFecR),
            MESSAGE_CHANNEL_ID,
        );
        connector.step(&frame, None, &mut output).unwrap();
        assert!(connector.should_perform_multitransport());
        assert_eq!(connector.multitransport_request().unwrap().request_id, request_id);

        connector
            .complete_multitransport(MultitransportResult::Success, &mut output)
            .unwrap();
    }

    assert!(
        matches!(
            connector.state,
            ClientConnectorState::MultitransportBootstrapping { requests_seen: 2, .. }
        ),
        "after the second response the connector must still be reading, with the cap tracked"
    );
}

#[test]
fn third_multitransport_request_is_rejected() {
    // MS-RDPBCGR 2.2.15.1 caps the set at two, one per transport protocol.
    let mut connector = multitransport_bootstrapping_connector();
    let mut output = WriteBuf::new();

    for request_id in 1..=2 {
        let frame = encode_server_multitransport_request(
            &multitransport_request(request_id, RequestedProtocol::UdpFecR),
            MESSAGE_CHANNEL_ID,
        );
        connector.step(&frame, None, &mut output).unwrap();
        connector
            .complete_multitransport(MultitransportResult::Success, &mut output)
            .unwrap();
    }

    let frame = encode_server_multitransport_request(
        &multitransport_request(3, RequestedProtocol::UdpFecR),
        MESSAGE_CHANNEL_ID,
    );
    assert!(connector.step(&frame, None, &mut output).is_err());
}

#[test]
fn demand_active_on_the_io_channel_ends_bootstrapping() {
    // The I/O channel is no longer speculatively decoded as multitransport; a
    // PDU arriving there is the Demand Active and ends the phase.
    let mut connector = multitransport_bootstrapping_connector();
    let frame = encode_server_share_control(ShareControlPdu::ServerDemandActive(SERVER_DEMAND_ACTIVE.clone()));
    let mut output = WriteBuf::new();

    connector.step(&frame, None, &mut output).unwrap();

    assert!(
        matches!(connector.state, ClientConnectorState::ConnectionFinalization { .. }),
        "a Demand Active must take the connector out of bootstrapping"
    );
    assert!(!connector.should_perform_multitransport());
}

/// An ERRINFO_NONE Set Error Info PDU, which clears an error rather than reporting one ([MS-RDPBCGR] 2.2.5.1.1).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a21a1bd9-2303-49c1-90ec-3932435c248c
fn none_error_info_frame() -> Vec<u8> {
    encode_server_share_control(share_data(ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::None),
    ))))
}

// oracle: spec MS-RDPBCGR §1.3.1.1 (multitransport requests precede the Demand Active PDU)
#[rstest]
// oracle: spec MS-RDPBCGR §2.2.5.2 (a Server Status Info PDU can come before the session is active)
#[case::status_info(status_info_frame(0x0503u32.to_le_bytes().to_vec()))]
// oracle: mutant guard against leaving bootstrapping over the PDUs the capabilities exchange already skips before the
// Demand Active PDU; no source says a server sends them this early
#[case::deactivate_all(encode_server_share_control(ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll)))]
#[case::none_error_info(none_error_info_frame())]
fn pdu_skipped_during_bootstrapping_keeps_multitransport_requests_answered(#[case] skipped: Vec<u8>) {
    let mut connector = multitransport_bootstrapping_connector();
    let mut output = WriteBuf::new();

    let request = |request_id| {
        encode_server_multitransport_request(
            &multitransport_request(request_id, RequestedProtocol::UdpFecR),
            MESSAGE_CHANNEL_ID,
        )
    };

    connector.step(&request(1), None, &mut output).unwrap();
    connector
        .complete_multitransport(MultitransportResult::Success, &mut output)
        .unwrap();

    let written = connector.step(&skipped, None, &mut output).unwrap();
    assert_eq!(written, Written::Nothing);
    assert!(
        matches!(
            connector.state,
            ClientConnectorState::MultitransportBootstrapping { requests_seen: 1, .. }
        ),
        "a skipped PDU must leave the connector bootstrapping, with the requests seen so far kept"
    );

    connector.step(&request(2), None, &mut output).unwrap();
    assert!(
        connector.should_perform_multitransport(),
        "a multitransport request after the skipped PDU must still be surfaced"
    );
    assert_eq!(connector.multitransport_request().unwrap().request_id, 2);
    connector
        .complete_multitransport(MultitransportResult::Success, &mut output)
        .unwrap();

    let demand_active = encode_server_share_control(ShareControlPdu::ServerDemandActive(SERVER_DEMAND_ACTIVE.clone()));
    connector.step(&demand_active, None, &mut output).unwrap();
    assert!(matches!(
        connector.state,
        ClientConnectorState::ConnectionFinalization { .. }
    ));
}

#[test]
fn should_perform_multitransport_reflects_pending_state() {
    let connector = multitransport_pending_connector(true, multitransport_request(1, RequestedProtocol::UdpFecR));
    assert!(connector.should_perform_multitransport());
    assert_eq!(connector.multitransport_request().unwrap().request_id, 1);
    assert_eq!(connector.multitransport_soft_sync_negotiated(), Some(true));

    let connector = multitransport_pending_connector(false, multitransport_request(2, RequestedProtocol::UdpFecR));
    assert_eq!(connector.multitransport_soft_sync_negotiated(), Some(false));
}

#[test]
fn complete_multitransport_responds_on_the_message_channel() {
    // MS-RDPBCGR 2.2.15.2 and 3.2.5.15.2 put the Initiate Multitransport
    // Response on the negotiated MCS message channel. Sending it on the I/O
    // channel means a Soft-Sync server never sees it, and since both channels
    // are valid MCS targets nothing downstream would notice.
    let mut connector = multitransport_pending_connector(true, multitransport_request(1, RequestedProtocol::UdpFecR));
    let mut output = WriteBuf::new();

    connector
        .complete_multitransport(MultitransportResult::Success, &mut output)
        .unwrap();

    let X224(McsMessage::SendDataRequest(request)) = decode(output.filled()).unwrap() else {
        panic!("the multitransport response must be written");
    };

    assert_eq!(
        request.channel_id, MESSAGE_CHANNEL_ID,
        "the response must target the MCS message channel, not the I/O channel"
    );

    let response: MultitransportResponsePdu = decode(&request.user_data).unwrap();
    assert_eq!(response.hr_response, MultitransportResponsePdu::S_OK);
}

#[test]
fn complete_multitransport_carries_failure_results() {
    let mut connector = multitransport_pending_connector(true, multitransport_request(7, RequestedProtocol::UdpFecR));
    let mut output = WriteBuf::new();

    connector
        .complete_multitransport(MultitransportResult::Failure(0x8000_0001), &mut output)
        .unwrap();

    let X224(McsMessage::SendDataRequest(request)) = decode(output.filled()).unwrap() else {
        panic!("the multitransport response must be written");
    };
    let response: MultitransportResponsePdu = decode(&request.user_data).unwrap();

    assert_eq!(response.request_id, 7);
    assert_eq!(response.hr_response, 0x8000_0001);
}

#[test]
fn complete_multitransport_omits_success_without_soft_sync() {
    // MS-RDPBCGR 2.2.15.2: `S_OK` "MUST only be sent to a server that advertises
    // the SOFTSYNC_TCP_TO_UDP flag". Success is therefore the one outcome that
    // has to stay off the wire here; the failure case below still reports.
    let mut connector = multitransport_pending_connector(false, multitransport_request(1, RequestedProtocol::UdpFecR));
    let mut output = WriteBuf::new();

    connector
        .complete_multitransport(MultitransportResult::Success, &mut output)
        .unwrap();

    assert!(
        output.filled().is_empty(),
        "S_OK may not be emitted when Soft-Sync was not negotiated"
    );
    assert!(matches!(
        connector.state,
        ClientConnectorState::MultitransportBootstrapping { .. }
    ));
}

#[test]
fn skip_multitransport_declines_with_e_abort_under_soft_sync() {
    // MS-RDPBCGR 3.2.5.15.1 requires a response to every request once Soft-Sync
    // is mutually negotiated, whatever the outcome. Both the async and blocking
    // drivers skip automatically, so a silent skip leaves a compliant server
    // The blocking driver and the async compatibility entry point skip
    // automatically, so a silent skip leaves a compliant server waiting on a
    // response it is entitled to.
    let mut connector = multitransport_pending_connector(true, multitransport_request(1, RequestedProtocol::UdpFecR));
    let mut output = WriteBuf::new();

    connector.skip_multitransport(&mut output).unwrap();

    let X224(McsMessage::SendDataRequest(request)) = decode(output.filled()).unwrap() else {
        panic!("a declined multitransport must still put a response on the wire");
    };
    assert_eq!(request.channel_id, MESSAGE_CHANNEL_ID);

    let response: MultitransportResponsePdu = decode(&request.user_data).unwrap();
    assert_eq!(
        response.hr_response,
        MultitransportResponsePdu::E_ABORT,
        "declining must report E_ABORT, not success"
    );
    assert_eq!(response.request_id, 1);
}

#[test]
fn skip_multitransport_reports_e_abort_without_soft_sync() {
    // MS-RDPBCGR 3.2.5.15.1 asks for the response whenever the client could not
    // initiate the sideband channel, with no Soft-Sync condition attached, and
    // only `S_OK` is restricted by 2.2.15.2. Declining is a failure, so it is
    // reported either way.
    let mut connector = multitransport_pending_connector(false, multitransport_request(1, RequestedProtocol::UdpFecR));
    let mut output = WriteBuf::new();

    connector.skip_multitransport(&mut output).unwrap();

    let X224(McsMessage::SendDataRequest(request)) = decode(output.filled()).unwrap() else {
        panic!("declining must put a failure response on the wire");
    };
    assert_eq!(request.channel_id, MESSAGE_CHANNEL_ID);

    let response: MultitransportResponsePdu = decode(&request.user_data).unwrap();
    assert_eq!(response.request_id, 1);
    assert_eq!(
        response.hr_response,
        MultitransportResponsePdu::E_ABORT,
        "the specified failure report must not be dropped just because Soft-Sync is absent"
    );
}

#[test]
fn failing_to_respond_leaves_the_connector_able_to_act() {
    // A Soft-Sync session with no message channel is contradictory and the
    // response cannot be sent. The error must not also destroy the state: a
    // connector left `Consumed` gives the caller nothing to inspect, no way to
    // retry, and no way to decline.
    let mut connector = ClientConnector::new(test_config(), "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::MultitransportPending {
        io_channel_id: IO_CHANNEL_ID,
        user_channel_id: USER_CHANNEL_ID,
        message_channel_id: None,
        request: multitransport_request(1, RequestedProtocol::UdpFecR),
        requests_seen: 1,
        soft_sync: true,
    };
    let mut output = WriteBuf::new();

    assert!(
        connector
            .complete_multitransport(MultitransportResult::Success, &mut output)
            .is_err()
    );

    assert!(
        connector.should_perform_multitransport(),
        "the connector must still be in MultitransportPending after a failed response"
    );
    assert_eq!(
        connector.multitransport_request().unwrap().request_id,
        1,
        "the request must survive so the caller can see what failed"
    );

    // And the failure is reported the same way a second time rather than
    // degenerating into an outside-state error.
    assert!(connector.skip_multitransport(&mut output).is_err());
    assert!(connector.should_perform_multitransport());
}

#[test]
fn complete_multitransport_outside_pending_state_errors() {
    let mut connector = ClientConnector::new(test_config(), "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::CapabilitiesExchange {
        connection_activation: ConnectionActivationSequence::new(test_config(), IO_CHANNEL_ID, USER_CHANNEL_ID),
    };
    let mut output = WriteBuf::new();

    assert!(
        connector
            .complete_multitransport(MultitransportResult::Success, &mut output)
            .is_err()
    );

    // The error must not cost the caller the state it was in. Reporting
    // "you called this from the wrong state" while destroying that state
    // leaves nothing to recover to.
    assert!(
        matches!(connector.state, ClientConnectorState::CapabilitiesExchange { .. }),
        "the connector must still be in CapabilitiesExchange after the outside-state error"
    );
}

#[test]
fn demand_active_user_data_does_not_decode_as_multitransport_request() {
    // The connector distinguishes a multitransport request from a Demand Active
    // by try-decoding the SendDataIndication user_data as MultitransportRequestPdu.
    // A Demand Active must fail cleanly (the decoder validates SEC_TRANSPORT_REQ),
    // otherwise the bootstrapping state would swallow the Demand Active.
    let share_control_header = ShareControlHeader {
        share_control_pdu: ShareControlPdu::ServerDemandActive(SERVER_DEMAND_ACTIVE.clone()),
        pdu_source: USER_CHANNEL_ID,
        share_id: SHARE_ID,
    };
    let user_data = encode_vec(&share_control_header).unwrap();

    assert!(
        decode::<MultitransportRequestPdu>(&user_data).is_err(),
        "a Demand Active must not be mistaken for a multitransport request"
    );
}

fn server_redirection() -> ServerRedirectionPdu {
    ServerRedirectionPdu {
        session_id: 4,
        target_fqdn: Some("target.example.com".into()),
        load_balance_info: Some(b"Cookie: msts=3640205228.15629.0000\r\n".to_vec()),
        ..ServerRedirectionPdu::default()
    }
}

/// A server may redirect the client instead of activating it ([MS-RDPBCGR] 3.2.5.13.1): the connector ends in
/// `Redirected` rather than failing on an unexpected PDU.
// oracle: spec MS-RDPBCGR §3.2.5.13.1
#[test]
fn server_redirection_during_capabilities_exchange_ends_the_connection_sequence() {
    let config = test_config();
    let mut connector = ClientConnector::new(config.clone(), "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::CapabilitiesExchange {
        connection_activation: ConnectionActivationSequence::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID),
    };

    let frame = encode_server_share_control(ShareControlPdu::ServerRedirect(Box::new(server_redirection())));
    let written = connector.step(&frame, None, &mut WriteBuf::new()).unwrap();

    assert_eq!(written, Written::Nothing);
    let Some(ConnectionOutcome::Redirected(redirection)) = connector.state.take_outcome() else {
        panic!("expected a redirection outcome");
    };
    assert_eq!(redirection.session_id, 4);
    assert_eq!(redirection.target_fqdn, Some("target.example.com".into()));
}

/// `LB_NOREDIRECT` marks the PDU as informational only ([MS-RDPBCGR] 2.2.13.1).
// oracle: spec MS-RDPBCGR §2.2.13.1
#[test]
fn informational_server_redirection_does_not_interrupt_activation() {
    let mut sequence = ConnectionActivationSequence::new(test_config(), IO_CHANNEL_ID, USER_CHANNEL_ID);
    let informational = ServerRedirectionPdu {
        flags: ServerRedirectionFlags::NO_REDIRECT,
        ..server_redirection()
    };

    let frame = encode_server_share_control(ShareControlPdu::ServerRedirect(Box::new(informational)));
    sequence.step(&frame, None, &mut WriteBuf::new()).unwrap();

    assert!(matches!(
        sequence.connection_activation_state(),
        ConnectionActivationState::CapabilitiesExchange
    ));
}

// oracle: spec MS-RDPBCGR §3.2.5.13.1
#[test]
fn active_processor_surfaces_server_redirection() {
    let frame = encode_server_share_control(ShareControlPdu::ServerRedirect(Box::new(server_redirection())));
    let mut processor = Processor::new(
        StaticChannelSet::new(),
        USER_CHANNEL_ID,
        IO_CHANNEL_ID,
        Some(MESSAGE_CHANNEL_ID),
        SHARE_ID,
    );

    let outputs = processor.process(&frame, &mut None, None).unwrap();

    assert!(matches!(
        outputs.as_slice(),
        [ProcessorOutput::ServerRedirection(redirection)] if redirection.session_id == 4
    ));
}

/// An informational Enhanced Security Server Redirection PDU uses Share Control framing, so a PDU concatenated after it
/// in the same Send Data Indication is still processed.
// oracle: spec MS-RDPBCGR §2.2.13.3.1
#[test]
fn active_processor_processes_the_pdu_after_an_informational_server_redirection() {
    let mut user_data = encode_vec(&ShareControlHeader {
        share_control_pdu: ShareControlPdu::ServerRedirect(Box::new(ServerRedirectionPdu {
            flags: ServerRedirectionFlags::NO_REDIRECT,
            ..server_redirection()
        })),
        pdu_source: USER_CHANNEL_ID,
        share_id: SHARE_ID,
    })
    .unwrap();
    user_data.extend(
        encode_vec(&ShareControlHeader {
            share_control_pdu: ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
            pdu_source: USER_CHANNEL_ID,
            share_id: SHARE_ID,
        })
        .unwrap(),
    );
    let frame = encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
        initiator_id: USER_CHANNEL_ID,
        channel_id: IO_CHANNEL_ID,
        user_data: Cow::Owned(user_data),
    })))
    .unwrap();
    let mut processor = Processor::new(
        StaticChannelSet::new(),
        USER_CHANNEL_ID,
        IO_CHANNEL_ID,
        Some(MESSAGE_CHANNEL_ID),
        SHARE_ID,
    );

    let outputs = processor.process(&frame, &mut None, None).unwrap();

    assert!(matches!(outputs.as_slice(), [ProcessorOutput::DeactivateAll]));
}

/// Where `orderSupportExFlags` lies in the body of an Order Capability Set ([MS-RDPBCGR] 2.2.7.1.3).
const ORDER_SUPPORT_EX_FLAGS: core::ops::Range<usize> = 66..68;
/// Where `desktopSaveSize` lies in the body of an Order Capability Set ([MS-RDPBCGR] 2.2.7.1.3).
const DESKTOP_SAVE_SIZE: core::ops::Range<usize> = 72..76;

/// The bytes of a field of an encoded Order Capability Set body.
fn order_field(order: &ironrdp_pdu::rdp::capability_sets::Order, range: core::ops::Range<usize>) -> Vec<u8> {
    encode_vec(order).unwrap()[range].to_vec()
}

/// Whether the Order Capability Set of the Confirm Active PDU sets ORDERFLAGS_EX_CACHE_BITMAP_REV3_SUPPORT (0x0002).
fn advertises_cache_bitmap_rev3(drawing_orders: bool, codecs: Vec<Codec>) -> bool {
    let flags = confirm_active_capabilities_with_codecs(drawing_orders, codecs)
        .iter()
        .find_map(|set| match set {
            CapabilitySet::Order(order) => Some(order_field(order, ORDER_SUPPORT_EX_FLAGS)),
            _ => None,
        })
        .unwrap();
    u16::from_le_bytes([flags[0], flags[1]]) & 0x0002 != 0
}

// oracle: spec MS-RDPEGDI §3.2.5.1.2.1.7 (ORDERFLAGS_EX_CACHE_BITMAP_REV3_SUPPORT advertises Cache Bitmap Revision 3)
// and MS-RDPBCGR §2.2.9.2.1.1 (codecID 0 needs no codec); the session decodes uncompressed and NSCodec bitmaps
#[test]
fn cache_bitmap_rev3_is_advertised_with_the_codecs_the_session_decodes() {
    assert!(advertises_cache_bitmap_rev3(true, Vec::new()));
    assert!(advertises_cache_bitmap_rev3(true, vec![nscodec()]));
}

fn nscodec() -> Codec {
    use ironrdp_pdu::rdp::capability_sets::{CodecProperty, NsCodec};

    Codec {
        id: 1,
        property: CodecProperty::NsCodec(NsCodec {
            is_dynamic_fidelity_allowed: true,
            is_subsampling_allowed: true,
            color_loss_level: 3,
        }),
    }
}

// oracle: spec MS-RDPEGDI §2.2.2.2.1.2.8 (Cache Bitmap Revision 3 carries bitmaps encoded with the codecs of the Bitmap
// Codecs Capability Set); mutant guard against advertising it while RemoteFX, which the session cannot decode into the
// bitmap cache, is a codec the server may use
#[test]
fn cache_bitmap_rev3_is_not_advertised_with_remotefx() {
    use ironrdp_pdu::rdp::capability_sets::{
        CaptureFlags, CodecProperty, EntropyBits, RemoteFxContainer, RfxCaps, RfxCapset, RfxClientCapsContainer,
        RfxICap, RfxICapFlags,
    };

    let remotefx = Codec {
        id: 3,
        property: CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(RfxClientCapsContainer {
            capture_flags: CaptureFlags::empty(),
            caps_data: RfxCaps(RfxCapset(vec![RfxICap {
                flags: RfxICapFlags::empty(),
                entropy_bits: EntropyBits::Rlgr3,
            }])),
        })),
    };
    assert!(!advertises_cache_bitmap_rev3(true, vec![nscodec(), remotefx]));
}

// oracle: spec MS-RDPBCGR §2.2.7.2.10.1.1 (the client assigns each codec its codecID, and Cache Bitmap Revision 3
// carries that ID); mutant guard against advertising Revision 3 for NSCodec under an ID the session does not decode
#[test]
fn cache_bitmap_rev3_is_not_advertised_with_nscodec_under_another_id() {
    let mut codec = nscodec();
    codec.id = 2;
    assert!(!advertises_cache_bitmap_rev3(true, vec![codec]));
}

// oracle: mutant guard against advertising Cache Bitmap Revision 3 when drawing orders are disabled
#[test]
fn cache_bitmap_rev3_is_not_advertised_without_drawing_orders() {
    assert!(!advertises_cache_bitmap_rev3(false, Vec::new()));
}
