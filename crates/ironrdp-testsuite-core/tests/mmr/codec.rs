use ironrdp_core::{decode, encode_vec};
use ironrdp_mmr::msg::{
    Capabilities, Control, ControlPayload, ControlType, ExtendedPipelineStatistics, LayerGroupParameters, MessageType,
    MmrMessage, SinkInitParams, SinkTracingParams,
};
use ironrdp_mmr::remoting::{
    AudioCodec, BufferingState, DecoderBuffer, MediaFrame, Rect, RendererInitialize, RpcMessage, RpcProc, RpcValue,
    Size, TimeUpdate, VideoCodec, VideoDecoderConfig,
};
use ironrdp_mmr::webrtc::{WebRtcControl, WebRtcMethod, WebRtcObjectType, WebRtcPayload};
use proptest::prelude::*;

const SINK_INIT: [u8; 14] = [
    0x10, 0x02, // type: MSRDC_RPC
    0x22, 0x0A, // control, 10 bytes
    0x08, 0x00, //   type: SINK_INIT
    0x18, 0x01, //   value: host version 1
    0x4A, 0x04, //   sink_init, 4 bytes
    0x08, 0x02, //     occlusion_version: 2
    0x20, 0x01, //     stream_is_demuxer_handle: true
];

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §MsRdcMmrControl
#[test]
fn sink_init_decodes() {
    let message: MmrMessage = decode(&SINK_INIT).unwrap();

    assert_eq!(
        message,
        MmrMessage {
            message_type: Some(MessageType::MSRDC_RPC),
            control: Some(Control {
                control_type: Some(ControlType::SINK_INIT),
                payload: Some(ControlPayload::Value(1)),
                sink_init: Some(SinkInitParams {
                    occlusion_version: Some(2),
                    stream_is_demuxer_handle: Some(true),
                    ..SinkInitParams::default()
                }),
                ..Control::default()
            }),
            ..MmrMessage::default()
        }
    );
    assert_eq!(encode_vec(&message).unwrap(), SINK_INIT);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §MsRdcCapabilities
#[test]
fn capabilities_codecs_are_repeated_groups() {
    let capabilities = Capabilities {
        audio_codecs: vec![AudioCodec::AAC, AudioCodec::OPUS],
        video_codecs: vec![VideoCodec::H264],
        field_20: Some(true),
        ..Capabilities::default()
    };

    let bytes = encode_vec(&capabilities).unwrap();

    assert_eq!(
        bytes,
        [
            0x0B, 0x10, 0x01, 0x0C, // group 1 { codec (2): AAC }
            0x0B, 0x10, 0x0C, 0x0C, // group 1 { codec (2): Opus }
            0x1B, 0x20, 0x01, 0x1C, // group 3 { codec (4): H.264 }
            0xA0, 0x01, 0x01, // field 20: true
        ]
    );
    assert_eq!(decode::<Capabilities>(&bytes).unwrap(), capabilities);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §MsRdcCapabilities
#[test]
fn group_with_mismatched_end_tag_is_rejected() {
    decode::<Capabilities>(&[0x0B, 0x10, 0x01, 0x1C]).unwrap_err();
    decode::<Capabilities>(&[0x0B, 0x10, 0x01]).unwrap_err();
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Overlay
#[test]
fn configure_layer_group_decodes() {
    let bytes = [
        0x08, 0x04, // type: CONFIGURE_LAYER_GROUP
        0x2A, 0x0C, // layer_group, 12 bytes
        0x0A, 0x0A, //   rect, 10 bytes
        0x08, 0x0A, //     x: 10
        0x10, 0x14, //     y: 20
        0x18, 0x80, 0x05, //     width: 640
        0x20, 0xE0, 0x03, //     height: 480
        0x30, 0x03, // target: mapping id 3
    ];

    let control: Control = decode(&bytes).unwrap();

    assert_eq!(control.control_type, Some(ControlType::CONFIGURE_LAYER_GROUP));
    assert_eq!(control.target, Some(3));
    assert_eq!(
        control.payload,
        Some(ControlPayload::LayerGroup(LayerGroupParameters {
            rect: Some(Rect {
                x: Some(10),
                y: Some(20),
                width: Some(640),
                height: Some(480),
            }),
            ..LayerGroupParameters::default()
        }))
    );
    assert_eq!(encode_vec(&control).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Media remoting
#[test]
fn negative_int32_is_sign_extended() {
    let rpc = RpcMessage::new(
        5,
        RpcProc::R_INITIALIZE,
        Some(RpcValue::RendererInitialize(RendererInitialize {
            audio_demuxer_handle: Some(-1),
            ..RendererInitialize::default()
        })),
    );

    let bytes = encode_vec(&rpc).unwrap();

    assert_eq!(
        bytes,
        [
            0x08, 0x05, // handle: 5
            0x10, 0xE8, 0x07, // proc: RPC_R_INITIALIZE (1000)
            0xA2, 0x06, 0x0B, // renderer_initialize_rpc (100), 11 bytes
            0x10, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, // audio_demuxer_handle: -1
        ]
    );
    assert_eq!(decode::<RpcMessage>(&bytes).unwrap(), rpc);
}

// oracle: reference Open Screen remoting.proto via crates/ironrdp-mmr/PROTOCOL.md §Media remoting
#[test]
fn last_oneof_member_on_the_wire_wins() {
    let bytes = [
        0x18, 0x07, // integer_value: 7
        0x30, 0x01, // boolean_value: true
    ];

    let rpc: RpcMessage = decode(&bytes).unwrap();

    assert_eq!(rpc.value, Some(RpcValue::Boolean(true)));
}

// oracle: reference protobuf wire format: unknown fields of every wire type are skipped
#[test]
fn unknown_fields_are_skipped() {
    let bytes = [
        0x08, 0x05, // handle: 5
        0xC0, 0x3E, 0x01, // field 1000, varint
        0xC1, 0x3E, 0, 0, 0, 0, 0, 0, 0, 0, // field 1000, 64-bit
        0xC2, 0x3E, 0x01, 0x00, // field 1000, 1 byte
        0xC3, 0x3E, 0x08, 0x01, 0xC4, 0x3E, // field 1000, group
        0xC5, 0x3E, 0, 0, 0, 0, // field 1000, 32-bit
        0x10, 0x01, // proc: RPC_ACQUIRE_RENDERER
    ];

    let rpc: RpcMessage = decode(&bytes).unwrap();

    assert_eq!(rpc, RpcMessage::new(5, RpcProc::ACQUIRE_RENDERER, None));
}

// oracle: reference protobuf wire format: field number 0 and wire types 6 and 7 are invalid
#[test]
fn malformed_tags_are_rejected() {
    decode::<RpcMessage>(&[0x00, 0x01]).unwrap_err();
    decode::<RpcMessage>(&[0x0E]).unwrap_err();
    decode::<RpcMessage>(&[0x0A, 0x05, 0x00]).unwrap_err();
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Media frames
#[test]
fn media_frame_sizes_are_big_endian() {
    let bytes = [
        0x00, // payload_version
        0x00, 0x05, // DecoderBuffer size
        0x08, 0xE8, 0x07, //   timestamp_usec: 1000
        0x18, 0x01, //   is_key_frame: true
        0x00, 0x00, 0x00, 0x03, // frame data size
        0xAA, 0xBB, 0xCC, // frame data
    ];

    let frame: MediaFrame = decode(&bytes).unwrap();

    assert_eq!(
        frame,
        MediaFrame::new(
            DecoderBuffer {
                timestamp_usec: Some(1000),
                is_key_frame: Some(true),
                ..DecoderBuffer::default()
            },
            vec![0xAA, 0xBB, 0xCC],
        )
    );
    assert_eq!(encode_vec(&frame).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Media frames
#[test]
fn media_frame_shorter_than_seven_bytes_is_rejected() {
    decode::<MediaFrame>(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]).unwrap_err();
    decode::<MediaFrame>(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]).unwrap();
    // The data size runs past the end.
    decode::<MediaFrame>(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01]).unwrap_err();
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §WebRTC redirection
#[test]
fn webrtc_envelope_keeps_the_payload_with_its_field_number() {
    let bytes = [
        0x08, 0x01, // object_type: AUDIO_ELEMENT
        0x10, 0x2A, // field 2: 42
        0x28, 0x04, // media element method (5): SET_ATTRIBUTE
        0x5A, 0x0A, // AttributeNameValuePair (11), 10 bytes
        0x0A, 0x08, b'a', b'u', b't', b'o', b'p', b'l', b'a', b'y',
    ];

    let control: WebRtcControl = decode(&bytes).unwrap();

    assert_eq!(
        control,
        WebRtcControl {
            object_type: Some(WebRtcObjectType::AUDIO_ELEMENT),
            field_2: Some(42),
            method: Some(WebRtcMethod::MediaElement(4)),
            payload: Some(WebRtcPayload::Bytes {
                field: 11,
                value: bytes[8..].to_vec(),
            }),
            ..WebRtcControl::default()
        }
    );
    assert_eq!(encode_vec(&control).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §WebRTC redirection
#[test]
fn webrtc_scalar_payloads_are_typed() {
    let control: WebRtcControl = decode(&[
        0x81, 0x02, 0, 0, 0, 0, 0, 0, 0xF0, 0x3F, // field 32: 1.0
    ])
    .unwrap();
    assert_eq!(control.payload, Some(WebRtcPayload::Double { field: 32, value: 1.0 }));

    let control: WebRtcControl = decode(&[0xF0, 0x02, 0x07]).unwrap();
    assert_eq!(control.payload, Some(WebRtcPayload::Uint32 { field: 46, value: 7 }));
}

fn opt<T: core::fmt::Debug + Clone + 'static>(s: impl Strategy<Value = T> + 'static) -> BoxedStrategy<Option<T>> {
    proptest::option::of(s).boxed()
}

fn finite_f64() -> impl Strategy<Value = f64> {
    -1.0e9f64..1.0e9
}

fn size() -> impl Strategy<Value = Size> {
    (opt(any::<i32>()), opt(any::<i32>())).prop_map(|(width, height)| Size { width, height })
}

fn rect() -> impl Strategy<Value = Rect> {
    (
        opt(any::<i32>()),
        opt(any::<i32>()),
        opt(any::<i32>()),
        opt(any::<i32>()),
    )
        .prop_map(|(x, y, width, height)| Rect { x, y, width, height })
}

fn text() -> BoxedStrategy<Option<String>> {
    opt("[ -~]{0,8}")
}

fn bytes() -> BoxedStrategy<Option<Vec<u8>>> {
    opt(proptest::collection::vec(any::<u8>(), 0..8))
}

fn capabilities() -> impl Strategy<Value = Capabilities> {
    (
        (
            proptest::collection::vec(any::<i32>().prop_map(AudioCodec), 0..3),
            proptest::collection::vec(any::<i32>().prop_map(VideoCodec), 0..3),
            opt(any::<bool>()),
            text(),
            text(),
            opt(any::<u32>()),
            opt(any::<u32>()),
            opt(any::<u32>()),
            opt(any::<bool>()),
        ),
        (
            text(),
            text(),
            text(),
            text(),
            opt(any::<u32>()),
            opt(any::<u32>()),
            text(),
            opt(any::<bool>()),
            opt(any::<bool>()),
        ),
    )
        .prop_map(
            |(
                (
                    audio_codecs,
                    video_codecs,
                    field_5,
                    client_version,
                    activity_id,
                    occlusion_version,
                    field_9,
                    field_10,
                    webrtc_all_sites,
                ),
                (
                    os_name,
                    os_version,
                    app_name,
                    app_version,
                    screen_width,
                    screen_height,
                    webrtc_version,
                    double_hop,
                    field_20,
                ),
            )| Capabilities {
                audio_codecs,
                video_codecs,
                field_5,
                client_version,
                activity_id,
                occlusion_version,
                field_9,
                field_10,
                webrtc_all_sites,
                os_name,
                os_version,
                app_name,
                app_version,
                screen_width,
                screen_height,
                webrtc_version,
                double_hop,
                field_20,
            },
        )
}

fn decoder_buffer() -> impl Strategy<Value = DecoderBuffer> {
    (
        opt(any::<i64>()),
        opt(any::<i64>()),
        opt(any::<bool>()),
        bytes(),
        opt(any::<i64>()),
        opt(any::<i64>()),
        opt(any::<i64>()),
        bytes(),
        opt(any::<bool>()),
    )
        .prop_map(
            |(
                timestamp_usec,
                duration_usec,
                is_key_frame,
                decrypt_config,
                front_discard_usec,
                back_discard_usec,
                splice_timestamp_usec,
                side_data,
                is_eos,
            )| DecoderBuffer {
                timestamp_usec,
                duration_usec,
                is_key_frame,
                decrypt_config,
                front_discard_usec,
                back_discard_usec,
                splice_timestamp_usec,
                side_data,
                is_eos,
            },
        )
}

fn video_config() -> impl Strategy<Value = VideoDecoderConfig> {
    (
        opt(any::<i32>().prop_map(VideoCodec)),
        opt(any::<i32>()),
        opt(size()),
        opt(proptest::collection::vec(any::<u8>(), 0..8)),
    )
        .prop_map(|(codec, profile, natural_size, extra_data)| VideoDecoderConfig {
            codec,
            profile,
            natural_size,
            extra_data,
            ..VideoDecoderConfig::default()
        })
}

fn rpc_value() -> impl Strategy<Value = RpcValue> {
    prop_oneof![
        any::<i32>().prop_map(RpcValue::Integer),
        any::<i64>().prop_map(RpcValue::Integer64),
        finite_f64().prop_map(RpcValue::Double),
        any::<bool>().prop_map(RpcValue::Boolean),
        proptest::collection::vec(any::<u8>(), 0..8).prop_map(RpcValue::String),
        (
            opt(any::<i32>()),
            opt(any::<i32>()),
            opt(any::<i32>()),
            opt(any::<i32>())
        )
            .prop_map(|(a, b, c, d)| {
                RpcValue::RendererInitialize(RendererInitialize {
                    client_handle: a,
                    audio_demuxer_handle: b,
                    video_demuxer_handle: c,
                    callback_handle: d,
                })
            }),
        (opt(any::<i64>()), opt(any::<i64>())).prop_map(|(time_usec, max_time_usec)| RpcValue::TimeUpdate(
            TimeUpdate {
                time_usec,
                max_time_usec
            }
        )),
        size().prop_map(RpcValue::NaturalSize),
        opt(any::<i32>().prop_map(BufferingState)).prop_map(RpcValue::BufferingStateChange),
        opt(video_config()).prop_map(RpcValue::VideoConfigChange),
        proptest::collection::vec(any::<u8>(), 0..8).prop_map(|message| RpcValue::Other { field: 202, message }),
    ]
}

fn rpc() -> impl Strategy<Value = RpcMessage> {
    (opt(any::<i32>()), opt(any::<i32>().prop_map(RpcProc)), opt(rpc_value()))
        .prop_map(|(handle, proc, value)| RpcMessage { handle, proc, value })
}

fn control_payload() -> impl Strategy<Value = ControlPayload> {
    prop_oneof![
        any::<i64>().prop_map(ControlPayload::Value),
        capabilities().prop_map(ControlPayload::Capabilities),
        (opt(rect()), opt(any::<i32>()), opt(any::<bool>())).prop_map(|(rect, field_2, field_3)| {
            ControlPayload::LayerGroup(LayerGroupParameters { rect, field_2, field_3 })
        }),
        (opt(any::<u32>()), opt(-1.0e6f32..1.0e6), opt(finite_f64())).prop_map(|(a, b, c)| {
            ControlPayload::ExtendedStatistics(ExtendedPipelineStatistics {
                frames_rendered: a,
                frames_per_second: b,
                total_frame_delay: c,
                ..ExtendedPipelineStatistics::default()
            })
        }),
        (opt("[ -~]{0,16}"), opt(any::<bool>()))
            .prop_map(|(log, last)| ControlPayload::Tracing(SinkTracingParams { log, last })),
        proptest::collection::vec(any::<u8>(), 0..8).prop_map(ControlPayload::DiagnosticInfo),
    ]
}

fn control() -> impl Strategy<Value = Control> {
    (
        opt(any::<i32>().prop_map(ControlType)),
        opt(any::<i32>()),
        opt(control_payload()),
        opt(any::<i64>()),
        opt((opt(any::<u32>()), opt(any::<bool>()))),
    )
        .prop_map(|(control_type, status, payload, target, sink_init)| Control {
            control_type,
            status,
            payload,
            target,
            sink_init: sink_init.map(|(occlusion_version, stream_is_demuxer_handle)| SinkInitParams {
                occlusion_version,
                stream_is_demuxer_handle,
                ..SinkInitParams::default()
            }),
        })
}

fn webrtc() -> impl Strategy<Value = WebRtcControl> {
    const METHOD_FIELDS: [u32; 6] = [4, 5, 6, 27, 30, 44];
    const DOUBLE_FIELDS: [u32; 2] = [32, 50];
    const UINT32_FIELDS: [u32; 3] = [39, 46, 52];
    let method = prop_oneof![
        any::<i32>().prop_map(WebRtcMethod::MediaDevices),
        any::<i32>().prop_map(WebRtcMethod::MediaElement),
        any::<i32>().prop_map(WebRtcMethod::PeerConnection),
        any::<i32>().prop_map(WebRtcMethod::MediaStreamTrack),
        any::<i32>().prop_map(WebRtcMethod::DataChannel),
        any::<i32>().prop_map(WebRtcMethod::AudioNode),
    ];
    // Every payload field from 7 to 55 that is not field 26, a method or a scalar holds a message or a string.
    let bytes_fields: Vec<u32> = (7..=55)
        .filter(|field| {
            *field != 26
                && !METHOD_FIELDS.contains(field)
                && !DOUBLE_FIELDS.contains(field)
                && !UINT32_FIELDS.contains(field)
        })
        .collect();
    let payload = prop_oneof![
        (
            prop::sample::select(bytes_fields),
            proptest::collection::vec(any::<u8>(), 0..8)
        )
            .prop_map(|(field, value)| WebRtcPayload::Bytes { field, value }),
        (prop::sample::select(DOUBLE_FIELDS.to_vec()), finite_f64())
            .prop_map(|(field, value)| WebRtcPayload::Double { field, value }),
        (prop::sample::select(UINT32_FIELDS.to_vec()), any::<u32>())
            .prop_map(|(field, value)| WebRtcPayload::Uint32 { field, value }),
    ];
    (
        opt(any::<i32>().prop_map(WebRtcObjectType)),
        opt(any::<i64>()),
        opt(any::<i32>()),
        opt(method),
        opt(payload),
        opt(proptest::collection::vec(any::<u8>(), 0..8)),
    )
        .prop_map(
            |(object_type, field_2, status, method, payload, field_26)| WebRtcControl {
                object_type,
                field_2,
                status,
                method,
                payload,
                field_26,
            },
        )
}

fn message() -> impl Strategy<Value = MmrMessage> {
    (
        opt(any::<u32>()),
        opt(any::<i32>().prop_map(MessageType)),
        opt(rpc()),
        opt(control()),
        opt(any::<u32>()),
        opt(proptest::collection::vec(any::<u8>(), 0..16)),
        opt(webrtc()),
    )
        .prop_map(|(id, message_type, rpc, control, stream, data, webrtc)| MmrMessage {
            id,
            message_type,
            rpc,
            control,
            stream,
            data,
            webrtc,
        })
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn message_round_trips(message in message()) {
        let bytes = encode_vec(&message).unwrap();
        prop_assert_eq!(decode::<MmrMessage>(&bytes).unwrap(), message);
    }

    // oracle: property round-trip
    #[test]
    fn media_frame_round_trips(
        buffer in decoder_buffer(),
        data in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let frame = MediaFrame::new(buffer, data);
        let bytes = encode_vec(&frame).unwrap();
        prop_assert_eq!(decode::<MediaFrame>(&bytes).unwrap(), frame);
    }
}

// oracle: mutant a field of the wrong wire type reported without an offset, or at an offset counted from the start of its nested message
#[test]
fn a_field_of_the_wrong_wire_type_is_reported_where_it_starts() {
    let message = [
        0x10, 0x02, // type: MSRDC_RPC
        0x22, 0x05, // control, 5 bytes
        0x0D, 0x00, 0x00, 0x00, 0x00, //   type, as a fixed32 instead of a varint
    ];

    let error = decode::<MmrMessage>(&message).expect_err("the control type is not a varint");

    assert!(
        matches!(
            error.kind(),
            ironrdp_core::DecodeErrorKind::InvalidField { offset: Some(4), .. }
        ),
        "{error:?}"
    );
}
