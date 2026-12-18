use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpev::pdu::{
    CapabilityType, CheckFormatSupportResponse, ClientEventId, ClientEventNotification, ExchangeCapabilitiesResponse,
    FailureResponse, GeometryInfo, Guid, NormalizedRect, PlatformCookie, PlaybackAck, QueryInterfaceResponse,
    RimExchangeCapabilityResponse, S_OK, SampleExtensions, ServerDataMessage, ServerPdu, SetTopologyResponse,
    ShutdownPresentationResponse, TsAmMediaType, TsMmDataSample, TsRect, TsmmCapability, WindowFlags,
};
use proptest::prelude::*;
use rstest::rstest;

use super::{bytes, guid};

/// The WMA audio format of the specification's Check Format Support Request and Add Stream examples.
fn wma_media_type() -> TsAmMediaType {
    TsAmMediaType {
        major_type: guid("61756473 00001000 800000aa 00389b71"),
        sub_type: guid("62010000 00001000 800000aa 00389b71"),
        fixed_size_samples: 0,
        temporal_compression: 1,
        sample_size: 0,
        format_type: guid("819f5805 56c3ce11 bf0100aa 0055595a"),
        format: bytes("62010200 00770100 c05d0000 00101800 12001800 03000000 00000000 00000000 e0000000"),
    }
}

const WMA_MEDIA_TYPE: &str = "
    61756473 00001000 800000aa 00389b71
    62010000 00001000 800000aa 00389b71
    00000000 01000000 00000000
    819f5805 56c3ce11 bf0100aa 0055595a
    24000000
    62010200 00770100 c05d0000 00101800 12001800 03000000 00000000 00000000 e0000000";

fn server_data(message: ServerDataMessage) -> ServerPdu {
    ServerPdu::ServerData { message_id: 0, message }
}

// oracle: spec MS-RDPEV §4.1 and §4.3 hex dumps
#[rstest]
#[case::rim_exchange_capability_request(
    "02000000 00000000 00010000 01000000",
    ServerPdu::RimExchangeCapabilityRequest { message_id: 0, capability_value: 1 },
)]
#[case::set_channel_params(
    "00000040 00000000 01010000 4a2afd28 c7efa044 bbcaf317 89969fd2 00000000",
    server_data(ServerDataMessage::SetChannelParams {
        presentation_id: guid("4a2afd28 c7efa044 bbcaf317 89969fd2"),
        stream_id: 0,
    }),
)]
// The dump carries a version of 1 where the annotation says 2; the bytes are what the test checks.
#[case::exchange_capabilities_request(
    "00000040 00000000 00010000 02000000 01000000 04000000 01000000 02000000 04000000 01000000",
    server_data(ServerDataMessage::ExchangeCapabilitiesRequest {
        capabilities: vec![
            TsmmCapability::new_u32(CapabilityType::VERSION, 1),
            TsmmCapability::new_u32(CapabilityType::PLATFORM, 1),
        ],
    }),
)]
#[case::new_presentation(
    "00000040 00000000 05010000 9f0486e0 26d9ae45 8c0f3e05 6af3f7d4 02000000",
    server_data(ServerDataMessage::NewPresentation {
        presentation_id: guid("9f0486e0 26d9ae45 8c0f3e05 6af3f7d4"),
        platform_cookie: PlatformCookie::DSHOW,
    }),
)]
#[case::check_format_support_request(
    &format!("00000040 00000000 08010000 01000000 01000000 64000000 {WMA_MEDIA_TYPE}"),
    server_data(ServerDataMessage::CheckFormatSupportRequest {
        platform_cookie: PlatformCookie::MF,
        no_rollover_flags: 1,
        media_type: wma_media_type(),
    }),
)]
#[case::add_stream(
    &format!("00000040 00000000 02010000 d9f0eb82 cde8cd43 8409c4bc acd1ab47 02000000 64000000 {WMA_MEDIA_TYPE}"),
    server_data(ServerDataMessage::AddStream {
        presentation_id: guid("d9f0eb82 cde8cd43 8409c4bc acd1ab47"),
        stream_id: 2,
        media_type: wma_media_type(),
    }),
)]
#[case::set_topology_request(
    "00000040 00000000 07010000 fc7d2ed8 3463d649 90a7347d f08a5665",
    server_data(ServerDataMessage::SetTopologyRequest {
        presentation_id: guid("fc7d2ed8 3463d649 90a7347d f08a5665"),
    }),
)]
#[case::remove_stream(
    "00000040 00000000 15010000 99acf131 0c839743 9228dcff 1a451dd1 01000000",
    server_data(ServerDataMessage::RemoveStream {
        presentation_id: guid("99acf131 0c839743 9228dcff 1a451dd1"),
        stream_id: 1,
    }),
)]
#[case::shutdown_presentation_request(
    "00000040 00000000 06010000 9ef9484e 467b8e4a b77ae40f b59ecc63",
    server_data(ServerDataMessage::ShutdownPresentationRequest {
        presentation_id: guid("9ef9484e 467b8e4a b77ae40f b59ecc63"),
    }),
)]
// The dump stops before IsSeek, which the annotation lists as 0 and section 2.2.5.3.1 requires.
#[case::on_playback_started(
    "00000040 00000000 09010000 2df9a3f1 9bc34a46 83332ca9 6a566359 20835de2 21000000 00000000",
    server_data(ServerDataMessage::OnPlaybackStarted {
        presentation_id: guid("2df9a3f1 9bc34a46 83332ca9 6a566359"),
        playback_start_offset: 0x21_e25d_8320,
        is_seek: 0,
    }),
)]
#[case::on_playback_paused(
    "00000040 00000000 0a010000 2df9a3f1 9bc34a46 83332ca9 6a566359",
    server_data(ServerDataMessage::OnPlaybackPaused {
        presentation_id: guid("2df9a3f1 9bc34a46 83332ca9 6a566359"),
    }),
)]
#[case::on_playback_restarted(
    "00000040 00000000 0c010000 cb646dbc 6aa0af4a a806e7bd 754f9f0b",
    server_data(ServerDataMessage::OnPlaybackRestarted {
        presentation_id: guid("cb646dbc 6aa0af4a a806e7bd 754f9f0b"),
    }),
)]
#[case::on_playback_stopped(
    "00000040 00000000 0b010000 4a70bcde b98c9441 a4148a9a fbccea2f",
    server_data(ServerDataMessage::OnPlaybackStopped {
        presentation_id: guid("4a70bcde b98c9441 a4148a9a fbccea2f"),
    }),
)]
#[case::set_allocator(
    "00000040 00000000 12010000 7940848b 0eb70f45 87933d7f fa31d053 01000000 64000000 05000100 01000000 00000000",
    server_data(ServerDataMessage::SetAllocator {
        presentation_id: guid("7940848b 0eb70f45 87933d7f fa31d053"),
        stream_id: 1,
        buffers: 0x64,
        buffer_size: 0x1_0005,
        align: 1,
        prefix: 0,
    }),
)]
#[case::notify_preroll(
    "00000040 00000000 13010000 9ef9484e 467b8e4a b77ae40f b59ecc63 01000000",
    server_data(ServerDataMessage::NotifyPreroll {
        presentation_id: guid("9ef9484e 467b8e4a b77ae40f b59ecc63"),
        stream_id: 1,
    }),
)]
#[case::on_flush(
    "00000040 00000000 0e010000 99acf131 0c839743 9228dcff 1a451dd1 01000000",
    server_data(ServerDataMessage::OnFlush {
        presentation_id: guid("99acf131 0c839743 9228dcff 1a451dd1"),
        stream_id: 1,
    }),
)]
#[case::on_end_of_stream(
    "00000040 00000000 11010000 99acf131 0c839743 9228dcff 1a451dd1 01000000",
    server_data(ServerDataMessage::OnEndOfStream {
        presentation_id: guid("99acf131 0c839743 9228dcff 1a451dd1"),
        stream_id: 1,
    }),
)]
// The dump carries a MessageId of 1 where the annotation says 0; the bytes are what the test checks.
#[case::set_video_window(
    "00000040 01000000 04010000 9ef9484e 467b8e4a b77ae40f b59ecc63 00010200 00000000 ae030100 00000000",
    ServerPdu::ServerData {
        message_id: 1,
        message: ServerDataMessage::SetVideoWindow {
            presentation_id: guid("9ef9484e 467b8e4a b77ae40f b59ecc63"),
            video_window_id: 0x2_0100,
            hwnd_parent: 0x1_03ae,
        },
    },
)]
#[case::update_geometry_info(
    "00000040 00000000 14010000 9f0486e0 26d9ae45 8c0f3e05 6af3f7d4 2c000000
     fe000300 00000000 00100000 40010000 f0000000 5f010000 20010000 00000000 00000000 5f010000 20010000
     20000000 00000000 00000000 84000000 40010000 84000000 00000000 f0000000 a7000000",
    server_data(ServerDataMessage::UpdateGeometryInfo {
        presentation_id: guid("9f0486e0 26d9ae45 8c0f3e05 6af3f7d4"),
        geometry: GeometryInfo {
            video_window_id: 0x3_00fe,
            video_window_state: WindowFlags::VISRGN,
            width: 0x140,
            height: 0xf0,
            left: 0x15f,
            top: 0x120,
            reserved: 0,
            client_left: 0x15f,
            client_top: 0x120,
            padding: None,
        },
        visible_rects: vec![
            TsRect { top: 0, left: 0, bottom: 0x84, right: 0x140 },
            TsRect { top: 0x84, left: 0, bottom: 0xf0, right: 0xa7 },
        ],
    }),
)]
#[case::on_stream_volume(
    "00000040 00000000 0f010000 8ba56bfd 29c01e4a b078cd93 9e703498 34080000 00000000",
    server_data(ServerDataMessage::OnStreamVolume {
        presentation_id: guid("8ba56bfd 29c01e4a b078cd93 9e703498"),
        new_volume: 0x834,
        muted: 0,
    }),
)]
#[case::on_channel_volume(
    "00000040 00000000 10010000 8ba56bfd 29c01e4a b078cd93 9e703498 10270000 01000000",
    server_data(ServerDataMessage::OnChannelVolume {
        presentation_id: guid("8ba56bfd 29c01e4a b078cd93 9e703498"),
        channel_volume: 0x2710,
        changed_channel: 1,
    }),
)]
fn server_pdu_matches_specification_example(#[case] dump: &str, #[case] expected: ServerPdu) {
    let wire = bytes(dump);

    assert_eq!(decode::<ServerPdu>(&wire).expect("decode"), expected);
    assert_eq!(encode_vec(&expected).expect("encode"), wire);
}

// oracle: spec MS-RDPEV §2.2.5.4.3 and §2.2.8, with the field values of the §4.1.4 On Sample example and a shortened pData
#[test]
fn on_sample_layout() {
    let wire = bytes(
        "00000040 00000000 03010000 7940848b 0eb70f45 87933d7f fa31d053 01000000 28000000
         37000000 00000000 38000000 00000000 15160500 00000000 00000000 03000000 04000000 000001b3",
    );
    let expected = server_data(ServerDataMessage::OnSample {
        presentation_id: guid("7940848b 0eb70f45 87933d7f fa31d053"),
        stream_id: 1,
        sample: TsMmDataSample {
            start_time: 0x37,
            end_time: 0x38,
            throttle_duration: 0x5_1615,
            sample_flags: 0,
            sample_extensions: SampleExtensions(SampleExtensions::CLEANPOINT.0 | SampleExtensions::DISCONTINUITY.0),
            data: vec![0x00, 0x00, 0x01, 0xb3],
        },
    });

    assert_eq!(decode::<ServerPdu>(&wire).expect("decode"), expected);
    assert_eq!(encode_vec(&expected).expect("encode"), wire);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpev/PROTOCOL.md §Playback rate, which reads NewRate right after PresentationId
#[test]
fn playback_rate_follows_the_presentation_id() {
    let wire = bytes("00000040 00000000 0d010000 9ef9484e 467b8e4a b77ae40f b59ecc63 0000a040");
    let expected = server_data(ServerDataMessage::OnPlaybackRateChanged {
        presentation_id: guid("9ef9484e 467b8e4a b77ae40f b59ecc63"),
        new_rate: 5.0,
    });

    assert_eq!(decode::<ServerPdu>(&wire).expect("decode"), expected);
    assert_eq!(encode_vec(&expected).expect("encode"), wire);
}

// oracle: spec MS-RDPEV §2.2.5.2.10
#[test]
fn source_video_rect_layout() {
    let wire =
        bytes("00000040 05000000 16010000 9ef9484e 467b8e4a b77ae40f b59ecc63 0000003f 0000803e 0000803f 0000003f");
    let expected = ServerPdu::ServerData {
        message_id: 5,
        message: ServerDataMessage::SetSourceVideoRect {
            presentation_id: guid("9ef9484e 467b8e4a b77ae40f b59ecc63"),
            rect: NormalizedRect {
                left: 0.5,
                top: 0.25,
                right: 1.0,
                bottom: 0.5,
            },
        },
    };

    assert_eq!(decode::<ServerPdu>(&wire).expect("decode"), expected);
    assert_eq!(encode_vec(&expected).expect("encode"), wire);
}

// oracle: spec MS-RDPEV §2.2.11, whose Padding field is optional
#[test]
fn geometry_with_padding_is_decoded() {
    let wire = bytes(
        "00000040 00000000 14010000 9f0486e0 26d9ae45 8c0f3e05 6af3f7d4 30000000
         fe000300 00000000 00100000 40010000 f0000000 5f010000 20010000 00000000 00000000 5f010000 20010000 00000000
         00000000",
    );

    let ServerPdu::ServerData {
        message:
            ServerDataMessage::UpdateGeometryInfo {
                geometry,
                visible_rects,
                ..
            },
        ..
    } = decode::<ServerPdu>(&wire).expect("decode")
    else {
        panic!("expected Update Geometry Information");
    };
    assert_eq!(geometry.padding, Some(0));
    assert!(visible_rects.is_empty());
}

// oracle: spec MS-RDPEV §2.2.11 (44 or 48 bytes) and §2.2.5.5.2 (cbVisibleRect counts 16-byte TS_RECT structures)
#[rstest]
#[case::geometry_size(
    "28000000 fe000300 00000000 00100000 40010000 f0000000 5f010000 20010000 00000000 00000000 5f010000 00000000"
)]
#[case::visible_rect_size(
    "2c000000 fe000300 00000000 00100000 40010000 f0000000 5f010000 20010000 00000000 00000000 5f010000 20010000
     08000000 00000000 00000000"
)]
fn malformed_geometry_is_rejected(#[case] body: &str) {
    let wire = bytes(&format!(
        "00000040 00000000 14010000 9f0486e0 26d9ae45 8c0f3e05 6af3f7d4 {body}"
    ));

    assert!(decode::<ServerPdu>(&wire).is_err());
}

// oracle: spec MS-RDPEV §2.2.2, which uses the QI_REQ and IFACE_RELEASE of MS-RDPEXPS §2.2.2.1.1 and §2.2.2.2
#[rstest]
#[case::query_interface(
    "00000040 07000000 02000000 4a2afd28 c7efa044 bbcaf317 89969fd2",
    ServerPdu::QueryInterfaceRequest {
        interface_id: 0,
        message_id: 7,
        new_interface_guid: guid("4a2afd28 c7efa044 bbcaf317 89969fd2"),
    },
)]
#[case::release("01000040 08000000 01000000", ServerPdu::InterfaceRelease { interface_id: 1, message_id: 8 })]
fn interface_manipulation_requests(#[case] dump: &str, #[case] expected: ServerPdu) {
    let wire = bytes(dump);

    assert_eq!(decode::<ServerPdu>(&wire).expect("decode"), expected);
    assert_eq!(encode_vec(&expected).expect("encode"), wire);
}

// oracle: spec MS-RDPEV §3.1.5.1, whose shared header rules are MS-RDPEXPS §3.1.5.1: unknown function IDs are answered, not fatal
#[rstest]
#[case::unknown_server_data_function("00000040 03000000 17010000 deadbeef", 0, 0x117)]
#[case::other_interface("05000040 03000000 00010000", 5, 0x100)]
fn unknown_functions_decode_as_unsupported(#[case] dump: &str, #[case] interface_id: u32, #[case] function_id: u32) {
    assert_eq!(
        decode::<ServerPdu>(&bytes(dump)).expect("decode"),
        ServerPdu::Unsupported {
            interface_id,
            message_id: 3,
            function_id,
        }
    );
}

// oracle: spec MS-RDPEV §2.2.1, where STREAM_ID_NONE serves only the capabilities exchange and STREAM_ID_STUB marks responses
#[rstest]
#[case::none_mask_on_server_data("00000000 00000000 00010000 01000000")]
#[case::stub_mask("00000080 00000000 01010000 4a2afd28 c7efa044 bbcaf317 89969fd2 00000000")]
#[case::both_mask_bits("000000c0 00000000 01010000 4a2afd28 c7efa044 bbcaf317 89969fd2 00000000")]
#[case::truncated_header("00000040 00000000 0101")]
#[case::truncated_body("00000040 00000000 01010000 4a2afd28 c7efa044 bbcaf317 89969fd2")]
#[case::sample_longer_than_message("00000040 00000000 03010000 7940848b 0eb70f45 87933d7f fa31d053 01000000 ff000000")]
fn invalid_requests_are_rejected(#[case] dump: &str) {
    assert!(decode::<ServerPdu>(&bytes(dump)).is_err());
}

// oracle: spec MS-RDPEV §4.1.1, §4.1.2, §4.2 and §4.3 hex dumps
#[rstest]
// The dump carries a version of 1 where the annotation says 2; the bytes are what the test checks.
#[case::exchange_capabilities_response(
    round_trip(ExchangeCapabilitiesResponse {
        message_id: 0,
        capabilities: vec![
            TsmmCapability::new_u32(CapabilityType::VERSION, 1),
            TsmmCapability::new_u32(CapabilityType::PLATFORM, 3),
        ],
        result: S_OK,
    }),
    "00000080 00000000 02000000 01000000 04000000 01000000 02000000 04000000 03000000 00000000"
)]
#[case::check_format_support_response(
    round_trip(CheckFormatSupportResponse {
        message_id: 0,
        format_supported: 1,
        platform_cookie: PlatformCookie::MF,
        result: S_OK,
    }),
    "00000080 00000000 01000000 01000000 00000000"
)]
#[case::set_topology_response(
    round_trip(SetTopologyResponse { message_id: 0, topology_ready: 1, result: S_OK }),
    "00000080 00000000 01000000 00000000"
)]
#[case::shutdown_presentation_response(
    round_trip(ShutdownPresentationResponse { message_id: 0, result: S_OK }),
    "00000080 00000000 00000000"
)]
#[case::playback_ack(
    round_trip(PlaybackAck { message_id: 0, stream_id: 1, data_duration: 0x5_1615, cb_data: 0x7e2 }),
    "01000040 00000000 00010000 01000000 15160500 00000000 e2070000 00000000"
)]
#[case::client_event_notification(
    round_trip(ClientEventNotification {
        message_id: 0,
        stream_id: 0,
        event_id: ClientEventId::START_COMPLETED,
        data: Vec::new(),
    }),
    "01000040 00000000 01010000 00000000 c9000000 00000000"
)]
#[case::rim_exchange_capability_response(
    round_trip(RimExchangeCapabilityResponse { message_id: 0, capability_value: 1, result: S_OK }),
    "02000000 00000000 01000000 00000000"
)]
fn client_messages_match_specification_examples(#[case] check: RoundTrip, #[case] dump: &str) {
    check(dump);
}

// oracle: spec MS-RDPEV §2.2.2 and §3.1.5.1, which use MS-RDPEXPS §2.2.2.1.2 QI_RSP and §3.1.5.1: failure responses omit everything after the header
#[rstest]
#[case::query_interface_failure(
    round_trip(QueryInterfaceResponse { interface_id: 0, message_id: 7, new_interface_id: None }),
    "00000080 07000000"
)]
#[case::query_interface_success(
    round_trip(QueryInterfaceResponse { interface_id: 0, message_id: 7, new_interface_id: Some(4) }),
    "00000080 07000000 04000000"
)]
#[case::unknown_function_failure(
    round_trip(FailureResponse { interface_id: 5, message_id: 3 }),
    "05000080 03000000"
)]
fn interface_manipulation_responses(#[case] check: RoundTrip, #[case] dump: &str) {
    check(dump);
}

/// Checks that a message encodes to a dump and decodes back from it.
type RoundTrip = Box<dyn FnOnce(&str)>;

fn round_trip<T>(message: T) -> RoundTrip
where
    T: ironrdp_core::Encode + for<'de> ironrdp_core::Decode<'de> + PartialEq + core::fmt::Debug + 'static,
{
    Box::new(move |dump| assert_round_trip(&message, dump))
}

fn assert_round_trip<T>(message: &T, dump: &str)
where
    T: ironrdp_core::Encode + for<'de> ironrdp_core::Decode<'de> + PartialEq + core::fmt::Debug,
{
    let wire = bytes(dump);
    assert_eq!(encode_vec(message).expect("encode"), wire);
    assert_eq!(&decode::<T>(&wire).expect("decode"), message);
}

fn arb_guid() -> impl Strategy<Value = Guid> {
    any::<[u8; 16]>().prop_map(Guid)
}

fn arb_media_type() -> impl Strategy<Value = TsAmMediaType> {
    (
        arb_guid(),
        arb_guid(),
        any::<u32>(),
        any::<u32>(),
        any::<u32>(),
        arb_guid(),
        prop::collection::vec(any::<u8>(), 0..64),
    )
        .prop_map(
            |(major_type, sub_type, fixed_size_samples, temporal_compression, sample_size, format_type, format)| {
                TsAmMediaType {
                    major_type,
                    sub_type,
                    fixed_size_samples,
                    temporal_compression,
                    sample_size,
                    format_type,
                    format,
                }
            },
        )
}

fn arb_sample() -> impl Strategy<Value = TsMmDataSample> {
    (
        any::<i64>(),
        any::<i64>(),
        any::<u64>(),
        any::<u32>(),
        any::<u32>(),
        prop::collection::vec(any::<u8>(), 0..64),
    )
        .prop_map(
            |(start_time, end_time, throttle_duration, sample_flags, extensions, data)| TsMmDataSample {
                start_time,
                end_time,
                throttle_duration,
                sample_flags,
                sample_extensions: SampleExtensions(extensions),
                data,
            },
        )
}

fn arb_geometry() -> impl Strategy<Value = GeometryInfo> {
    (
        any::<u64>(),
        any::<u32>(),
        any::<[u32; 4]>(),
        any::<u64>(),
        any::<[u32; 2]>(),
        any::<Option<u32>>(),
    )
        .prop_map(
            |(video_window_id, state, [width, height, left, top], reserved, [client_left, client_top], padding)| {
                GeometryInfo {
                    video_window_id,
                    video_window_state: WindowFlags(state),
                    width,
                    height,
                    left,
                    top,
                    reserved,
                    client_left,
                    client_top,
                    padding,
                }
            },
        )
}

fn arb_rate() -> impl Strategy<Value = f32> {
    -1.0e6f32..1.0e6f32
}

fn arb_stream_message() -> impl Strategy<Value = ServerDataMessage> {
    prop_oneof![
        (arb_guid(), any::<u32>()).prop_map(|(presentation_id, stream_id)| ServerDataMessage::SetChannelParams {
            presentation_id,
            stream_id
        }),
        (arb_guid(), any::<u32>(), arb_media_type()).prop_map(|(presentation_id, stream_id, media_type)| {
            ServerDataMessage::AddStream {
                presentation_id,
                stream_id,
                media_type,
            }
        }),
        (arb_guid(), any::<u32>()).prop_map(|(presentation_id, stream_id)| ServerDataMessage::RemoveStream {
            presentation_id,
            stream_id
        }),
        (arb_guid(), any::<[u32; 5]>()).prop_map(
            |(presentation_id, [stream_id, buffers, buffer_size, align, prefix])| {
                ServerDataMessage::SetAllocator {
                    presentation_id,
                    stream_id,
                    buffers,
                    buffer_size,
                    align,
                    prefix,
                }
            }
        ),
        (arb_guid(), any::<u32>()).prop_map(|(presentation_id, stream_id)| ServerDataMessage::NotifyPreroll {
            presentation_id,
            stream_id
        }),
        (arb_guid(), any::<u32>(), arb_sample()).prop_map(|(presentation_id, stream_id, sample)| {
            ServerDataMessage::OnSample {
                presentation_id,
                stream_id,
                sample,
            }
        }),
        (arb_guid(), any::<u32>()).prop_map(|(presentation_id, stream_id)| ServerDataMessage::OnFlush {
            presentation_id,
            stream_id
        }),
        (arb_guid(), any::<u32>()).prop_map(|(presentation_id, stream_id)| ServerDataMessage::OnEndOfStream {
            presentation_id,
            stream_id
        }),
    ]
}

fn arb_presentation_message() -> impl Strategy<Value = ServerDataMessage> {
    prop_oneof![
        prop::collection::vec(
            (any::<u32>(), prop::collection::vec(any::<u8>(), 0..8)).prop_map(|(capability_type, data)| {
                TsmmCapability {
                    capability_type: CapabilityType(capability_type),
                    data,
                }
            }),
            0..4
        )
        .prop_map(|capabilities| ServerDataMessage::ExchangeCapabilitiesRequest { capabilities }),
        (arb_guid(), any::<u32>()).prop_map(|(presentation_id, cookie)| ServerDataMessage::NewPresentation {
            presentation_id,
            platform_cookie: PlatformCookie(cookie)
        }),
        (any::<u32>(), any::<u32>(), arb_media_type()).prop_map(|(cookie, no_rollover_flags, media_type)| {
            ServerDataMessage::CheckFormatSupportRequest {
                platform_cookie: PlatformCookie(cookie),
                no_rollover_flags,
                media_type,
            }
        }),
        arb_guid().prop_map(|presentation_id| ServerDataMessage::SetTopologyRequest { presentation_id }),
        arb_guid().prop_map(|presentation_id| ServerDataMessage::ShutdownPresentationRequest { presentation_id }),
        (arb_guid(), arb_rate(), arb_rate(), arb_rate(), arb_rate()).prop_map(
            |(presentation_id, left, top, right, bottom)| ServerDataMessage::SetSourceVideoRect {
                presentation_id,
                rect: NormalizedRect {
                    left,
                    top,
                    right,
                    bottom
                },
            }
        ),
        (arb_guid(), any::<u64>(), any::<u32>()).prop_map(|(presentation_id, playback_start_offset, is_seek)| {
            ServerDataMessage::OnPlaybackStarted {
                presentation_id,
                playback_start_offset,
                is_seek,
            }
        }),
        arb_guid().prop_map(|presentation_id| ServerDataMessage::OnPlaybackPaused { presentation_id }),
        arb_guid().prop_map(|presentation_id| ServerDataMessage::OnPlaybackRestarted { presentation_id }),
        arb_guid().prop_map(|presentation_id| ServerDataMessage::OnPlaybackStopped { presentation_id }),
    ]
}

fn arb_window_message() -> impl Strategy<Value = ServerDataMessage> {
    prop_oneof![
        (arb_guid(), arb_rate()).prop_map(|(presentation_id, new_rate)| ServerDataMessage::OnPlaybackRateChanged {
            presentation_id,
            new_rate
        }),
        (arb_guid(), any::<u64>(), any::<u64>()).prop_map(|(presentation_id, video_window_id, hwnd_parent)| {
            ServerDataMessage::SetVideoWindow {
                presentation_id,
                video_window_id,
                hwnd_parent,
            }
        }),
        (
            arb_guid(),
            arb_geometry(),
            prop::collection::vec(any::<[u32; 4]>(), 0..4)
        )
            .prop_map(
                |(presentation_id, geometry, rects)| ServerDataMessage::UpdateGeometryInfo {
                    presentation_id,
                    geometry,
                    visible_rects: rects
                        .into_iter()
                        .map(|[top, left, bottom, right]| TsRect {
                            top,
                            left,
                            bottom,
                            right
                        })
                        .collect(),
                }
            ),
        (arb_guid(), any::<u32>(), any::<u32>()).prop_map(|(presentation_id, new_volume, muted)| {
            ServerDataMessage::OnStreamVolume {
                presentation_id,
                new_volume,
                muted,
            }
        }),
        (arb_guid(), any::<u32>(), any::<u32>()).prop_map(|(presentation_id, channel_volume, changed_channel)| {
            ServerDataMessage::OnChannelVolume {
                presentation_id,
                channel_volume,
                changed_channel,
            }
        }),
    ]
}

fn arb_server_pdu() -> impl Strategy<Value = ServerPdu> {
    prop_oneof![
        (
            any::<u32>(),
            prop_oneof![arb_stream_message(), arb_presentation_message(), arb_window_message()]
        )
            .prop_map(|(message_id, message)| ServerPdu::ServerData { message_id, message }),
        (any::<u32>(), any::<u32>()).prop_map(|(message_id, capability_value)| {
            ServerPdu::RimExchangeCapabilityRequest {
                message_id,
                capability_value,
            }
        }),
        (0..0x4000_0000u32, any::<u32>(), arb_guid()).prop_map(|(interface_id, message_id, new_interface_guid)| {
            ServerPdu::QueryInterfaceRequest {
                interface_id,
                message_id,
                new_interface_guid,
            }
        }),
        (0..0x4000_0000u32, any::<u32>()).prop_map(|(interface_id, message_id)| ServerPdu::InterfaceRelease {
            interface_id,
            message_id
        }),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn server_pdu_round_trips(pdu in arb_server_pdu()) {
        let wire = encode_vec(&pdu).expect("encode");
        prop_assert_eq!(decode::<ServerPdu>(&wire).expect("decode"), pdu);
    }

    // oracle: property round-trip
    #[test]
    fn client_event_round_trips(
        message_id in any::<u32>(),
        stream_id in any::<u32>(),
        event_id in any::<u32>(),
        data in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let notification = ClientEventNotification { message_id, stream_id, event_id: ClientEventId(event_id), data };
        let wire = encode_vec(&notification).expect("encode");
        prop_assert_eq!(decode::<ClientEventNotification>(&wire).expect("decode"), notification);
    }

    // oracle: property round-trip
    #[test]
    fn exchange_capabilities_response_round_trips(
        message_id in any::<u32>(),
        values in prop::collection::vec((any::<u32>(), any::<u32>()), 0..6),
        result in any::<u32>(),
    ) {
        let response = ExchangeCapabilitiesResponse {
            message_id,
            capabilities: values
                .into_iter()
                .map(|(capability_type, value)| TsmmCapability::new_u32(CapabilityType(capability_type), value))
                .collect(),
            result,
        };
        let wire = encode_vec(&response).expect("encode");
        prop_assert_eq!(decode::<ExchangeCapabilitiesResponse>(&wire).expect("decode"), response);
    }
}
