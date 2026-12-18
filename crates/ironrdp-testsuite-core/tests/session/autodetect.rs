use std::borrow::Cow;

use ironrdp_core::encode_vec;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_dvc::pdu::{CapabilitiesRequestPdu, CapsVersion, DrdynvcServerPdu};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::gcc::{EncryptionLevel, EncryptionMethod};
use ironrdp_pdu::mcs::{McsMessage, SendDataIndication};
use ironrdp_pdu::rdp::autodetect::{AutoDetectReqPdu, AutoDetectRequest, AutoDetectResponse, AutoDetectRspPdu};
use ironrdp_pdu::rdp::headers::{
    BasicSecurityHeader, BasicSecurityHeaderFlags, ServerDeactivateAll, ShareControlHeader, ShareControlPdu,
};
use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, RequestedProtocol};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_pdu::x224::X224;
use ironrdp_rdpsec::SharedSecurity;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::x224::Processor;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_svc::StaticChannelSet;

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;
const MESSAGE_CHANNEL_ID: u16 = 1004;
const SHARE_ID: u32 = 0x0001_0000;

fn make_processor() -> Processor {
    Processor::new(
        StaticChannelSet::new(),
        USER_CHANNEL_ID,
        IO_CHANNEL_ID,
        Some(MESSAGE_CHANNEL_ID),
        SHARE_ID,
    )
}

fn process_frame(processor: &mut Processor, frame: &[u8]) -> Vec<ironrdp_session::x224::ProcessorOutput> {
    let mut bulk_decompressor = None;
    processor
        .process(frame, &mut bulk_decompressor, None)
        .expect("process frame")
}

/// Encode an Auto-Detect Request as a server-to-client SendDataIndication on the
/// MCS message channel ([MS-RDPBCGR] 2.2.14.3): the auto-detect data is framed by
/// a Basic Security Header (SEC_AUTODETECT_REQ), not a Share Data header.
fn encode_server_autodetect(request: AutoDetectRequest) -> Vec<u8> {
    let pdu = AutoDetectReqPdu::new(request);
    let user_data = encode_vec(&pdu).unwrap();
    encode_server_data(MESSAGE_CHANNEL_ID, user_data)
}

fn encode_server_data(channel_id: u16, user_data: Vec<u8>) -> Vec<u8> {
    let indication = McsMessage::SendDataIndication(SendDataIndication {
        initiator_id: USER_CHANNEL_ID,
        channel_id,
        user_data: Cow::Owned(user_data),
    });

    encode_vec(&X224(indication)).unwrap()
}

#[test]
fn rtt_request_produces_response_frame() {
    let mut processor = make_processor();
    let request = AutoDetectRequest::rtt_continuous(42);
    let frame = encode_server_autodetect(request);

    let outputs = process_frame(&mut processor, &frame);

    assert_eq!(outputs.len(), 1);
    match &outputs[0] {
        ironrdp_session::x224::ProcessorOutput::ResponseFrame(data) => {
            assert!(!data.is_empty(), "response frame must not be empty");
        }
        other => panic!("expected ResponseFrame, got {other:?}"),
    }
}

#[test]
fn rtt_response_preserves_sequence_number() {
    let mut processor = make_processor();
    let sequence_number = 0x1234;
    let request = AutoDetectRequest::rtt_connect_time(sequence_number);
    let frame = encode_server_autodetect(request);

    let outputs = process_frame(&mut processor, &frame);

    assert_eq!(outputs.len(), 1);
    let ironrdp_session::x224::ProcessorOutput::ResponseFrame(response_data) = &outputs[0] else {
        panic!("expected ResponseFrame");
    };

    // The response is a Client Auto-Detect Response PDU on the message channel:
    // X224 > MCS SendDataRequest > BasicSecurityHeader(SEC_AUTODETECT_RSP) > data.
    let mcs_msg = ironrdp_core::decode::<X224<McsMessage<'_>>>(response_data).unwrap();
    let McsMessage::SendDataRequest(send_data) = mcs_msg.0 else {
        panic!("expected SendDataRequest in response frame");
    };
    assert_eq!(
        send_data.channel_id, MESSAGE_CHANNEL_ID,
        "response must be sent on the message channel"
    );

    let response = ironrdp_core::decode::<AutoDetectRspPdu>(&send_data.user_data).unwrap();
    match response.response {
        AutoDetectResponse::RttResponse {
            sequence_number: rsp_seq,
        } => {
            assert_eq!(rsp_seq, sequence_number, "sequence number must be echoed");
        }
        other => panic!("expected RttResponse, got {other:?}"),
    }
}

#[test]
fn network_characteristics_result_surfaces_as_autodetect() {
    let mut processor = make_processor();
    let request = AutoDetectRequest::netchar_result(7, 10, 50000, 20);
    let frame = encode_server_autodetect(request.clone());

    let outputs = process_frame(&mut processor, &frame);

    assert_eq!(outputs.len(), 1);
    match &outputs[0] {
        ironrdp_session::x224::ProcessorOutput::AutoDetect(req) => {
            assert_eq!(req, &request, "surfaced request must match the original");
        }
        other => panic!("expected AutoDetect output, got {other:?}"),
    }
}

#[test]
fn bandwidth_measure_start_does_not_crash() {
    let mut processor = make_processor();
    let request = AutoDetectRequest::bw_start_connect_time(100);
    let frame = encode_server_autodetect(request);

    let outputs = process_frame(&mut processor, &frame);
    assert!(outputs.is_empty(), "BW start should produce no output");
}

#[test]
fn bandwidth_measure_stop_does_not_crash() {
    let mut processor = make_processor();
    let request = AutoDetectRequest::bw_stop_continuous(200);
    let frame = encode_server_autodetect(request);

    let outputs = process_frame(&mut processor, &frame);
    assert_eq!(bandwidth_result(&outputs), (200, 0x000b, 1, 0));
}

#[test]
fn bandwidth_measure_payload_does_not_crash() {
    let mut processor = make_processor();
    let request = AutoDetectRequest::bw_payload(300, vec![0xAA; 64]);
    let frame = encode_server_autodetect(request);

    let outputs = process_frame(&mut processor, &frame);
    assert!(outputs.is_empty(), "BW payload should produce no output");
}

fn timed_request(
    processor: &mut Processor,
    request: AutoDetectRequest,
    millis: u64,
) -> Vec<ironrdp_session::x224::ProcessorOutput> {
    processor
        .process(
            &encode_server_autodetect(request),
            &mut None,
            Some(ironrdp_core::MonotonicInstant::from_millis(millis)),
        )
        .expect("process timed auto-detect request")
}

fn bandwidth_result(outputs: &[ironrdp_session::x224::ProcessorOutput]) -> (u16, u16, u32, u32) {
    let [ironrdp_session::x224::ProcessorOutput::ResponseFrame(frame)] = outputs else {
        panic!("expected exactly one bandwidth response");
    };
    bandwidth_result_frame(frame)
}

fn bandwidth_result_frame(frame: &[u8]) -> (u16, u16, u32, u32) {
    let X224(McsMessage::SendDataRequest(message)) = ironrdp_core::decode::<X224<McsMessage<'_>>>(frame).unwrap()
    else {
        panic!("expected main-channel response");
    };
    assert_eq!(message.channel_id, MESSAGE_CHANNEL_ID);
    let response = ironrdp_core::decode::<AutoDetectRspPdu>(&message.user_data).unwrap();
    let AutoDetectResponse::BandwidthMeasureResults {
        sequence_number,
        response_type,
        time_delta_ms,
        byte_count,
    } = response.response
    else {
        panic!("expected bandwidth results");
    };
    (sequence_number, response_type, time_delta_ms, byte_count)
}

#[test]
fn continuous_measurement_excludes_message_channel_security_headers() {
    let mut processor = make_processor();
    assert!(timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), 10).is_empty());
    timed_request(&mut processor, AutoDetectRequest::rtt_continuous(2), 20);
    let result = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(3), 35);
    // RTT and Stop have six-byte auto-detect headers. Neither four-byte
    // security header, nor TPKT/X224/MCS framing, belongs to the count.
    assert_eq!(bandwidth_result(&result), (3, 0x000b, 25, 12));
}

#[test]
fn continuous_measurement_counts_io_framing_once_for_concatenated_pdus() {
    let mut processor = make_processor();
    let pdu = encode_vec(&ShareControlHeader {
        share_control_pdu: ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
        pdu_source: USER_CHANNEL_ID,
        share_id: SHARE_ID,
    })
    .unwrap();
    let frame = encode_server_data(IO_CHANNEL_ID, [pdu.as_slice(), pdu.as_slice()].concat());

    timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), 10);
    assert_eq!(process_frame(&mut processor, &frame).len(), 2);
    let result = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(2), 35);
    // There is no RDP Security Header: include TPKT, X224, MCS and both PDUs.
    assert_eq!(
        bandwidth_result(&result),
        (2, 0x000b, 25, u32::try_from(frame.len()).unwrap() + 6)
    );
}

#[test]
fn continuous_measurement_counts_svc_framing() {
    let mut channels = StaticChannelSet::new();
    channels.insert(DrdynvcClient::new());
    channels.attach_channel_id(core::any::TypeId::of::<DrdynvcClient>(), 1005);
    let mut processor = Processor::new(
        channels,
        USER_CHANNEL_ID,
        IO_CHANNEL_ID,
        Some(MESSAGE_CHANNEL_ID),
        SHARE_ID,
    );
    let capabilities = encode_vec(&DrdynvcServerPdu::Capabilities(CapabilitiesRequestPdu::new(
        CapsVersion::V1,
        None,
    )))
    .unwrap();
    let mut chunk = encode_vec(&ChannelPduHeader {
        length: u32::try_from(capabilities.len()).unwrap(),
        flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
    })
    .unwrap();
    chunk.extend_from_slice(&capabilities);
    let frame = encode_server_data(1005, chunk);

    timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), 10);
    process_frame(&mut processor, &frame);
    let result = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(2), 35);
    assert_eq!(
        bandwidth_result(&result),
        (2, 0x000b, 25, u32::try_from(frame.len()).unwrap() + 6)
    );
}

#[test]
fn continuous_measurement_excludes_io_multitransport_security_header() {
    let mut processor = make_processor();
    let data = encode_vec(&MultitransportRequestPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::TRANSPORT_REQ,
        },
        request_id: 42,
        requested_protocol: RequestedProtocol::UdpFecR,
        security_cookie: [0xab; 16],
    })
    .unwrap();
    let counted = u32::try_from(data.len() - BasicSecurityHeader::FIXED_PART_SIZE).unwrap();
    let frame = encode_server_data(IO_CHANNEL_ID, data);

    timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), 10);
    assert!(process_frame(&mut processor, &frame).is_empty());
    let result = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(2), 35);
    assert_eq!(bandwidth_result(&result), (2, 0x000b, 25, counted + 6));
}

#[test]
fn connect_time_measurements_are_not_answered_in_session() {
    let mut processor = make_processor();
    assert!(timed_request(&mut processor, AutoDetectRequest::bw_start_connect_time(1), 100).is_empty());
    assert!(timed_request(&mut processor, AutoDetectRequest::bw_payload(2, vec![0xaa; 64]), 110).is_empty());
    let stop = AutoDetectRequest::bw_stop_connect_time(3, vec![0xbb; 16]);
    assert!(timed_request(&mut processor, stop, 140).is_empty());
}

#[test]
fn repeated_start_resets_count_and_timer_and_stop_ends_window() {
    let mut processor = make_processor();
    timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), 100);
    timed_request(&mut processor, AutoDetectRequest::rtt_continuous(2), 110);
    timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(3), 200);
    let result = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(4), 210);
    assert_eq!(bandwidth_result(&result), (4, 0x000b, 10, 6));
    let repeated = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(5), 220);
    assert_eq!(bandwidth_result(&repeated), (5, 0x000b, 1, 0));
}

#[test]
fn connect_time_requests_do_not_disturb_the_continuous_window() {
    let mut processor = make_processor();
    timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), 100);
    assert!(timed_request(&mut processor, AutoDetectRequest::bw_start_connect_time(2), 105).is_empty());
    let connect_time_stop = AutoDetectRequest::bw_stop_connect_time(3, vec![0xbb; 16]);
    assert!(timed_request(&mut processor, connect_time_stop, 110).is_empty());
    let result = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(4), 130);
    // The ignored requests still arrived inside the window, so their bytes after the Security
    // Header count: a six-byte Start, a 24-byte Stop and the matching six-byte Stop.
    assert_eq!(bandwidth_result(&result), (4, 0x000b, 30, 6 + 24 + 6));
}

#[test]
fn measurement_timing_saturates_and_never_reports_zero_divisor() {
    for (start, stop, expected) in [(100, 100, 1), (100, 90, 1), (0, u64::MAX, u32::MAX)] {
        let mut processor = make_processor();
        timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), start);
        let result = timed_request(&mut processor, AutoDetectRequest::bw_stop_continuous(2), stop);
        assert_eq!(bandwidth_result(&result), (2, 0x000b, expected, 6));
    }
}

#[test]
fn lossy_requests_on_main_channel_are_not_answered() {
    use ironrdp_pdu::rdp::autodetect::{BW_START_LOSSY_UDP, BW_STOP_LOSSY_UDP};
    let mut processor = make_processor();
    assert!(
        timed_request(
            &mut processor,
            AutoDetectRequest::BandwidthMeasureStart {
                sequence_number: 1,
                request_type: BW_START_LOSSY_UDP,
            },
            10
        )
        .is_empty()
    );
    assert!(
        timed_request(
            &mut processor,
            AutoDetectRequest::BandwidthMeasureStop {
                sequence_number: 1,
                request_type: BW_STOP_LOSSY_UDP,
                payload: None,
            },
            20
        )
        .is_empty()
    );
}

#[test]
fn untimed_driver_does_not_report_accumulated_bytes_as_a_real_measurement() {
    let mut processor = make_processor();
    timed_request(&mut processor, AutoDetectRequest::bw_start_continuous(1), 10);
    timed_request(&mut processor, AutoDetectRequest::rtt_continuous(2), 20);
    let outputs = process_frame(
        &mut processor,
        &encode_server_autodetect(AutoDetectRequest::bw_stop_continuous(3)),
    );
    assert_eq!(bandwidth_result(&outputs), (3, 0x000b, 1, 0));
}

#[test]
fn continuous_stop_without_a_timed_start_reports_zero_bytes() {
    for send_untimed_start in [false, true] {
        for stop_time in [None, Some(ironrdp_core::MonotonicInstant::from_millis(20))] {
            let mut processor = make_processor();
            if send_untimed_start {
                process_frame(
                    &mut processor,
                    &encode_server_autodetect(AutoDetectRequest::bw_start_continuous(1)),
                );
            }
            let frame = encode_server_autodetect(AutoDetectRequest::bw_stop_continuous(2));
            let outputs = processor.process(&frame, &mut None, stop_time).unwrap();
            assert_eq!(bandwidth_result(&outputs), (2, 0x000b, 1, 0));
        }
    }
}

fn make_active_stage(static_channels: StaticChannelSet) -> ActiveStage {
    ActiveStageBuilder {
        static_channels,
        user_channel_id: USER_CHANNEL_ID,
        io_channel_id: IO_CHANNEL_ID,
        message_channel_id: Some(MESSAGE_CHANNEL_ID),
        share_id: SHARE_ID,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build()
}

/// A fast-path frame carrying one Synchronize update with `data_len` bytes of data.
fn fast_path_frame(data_len: usize) -> Vec<u8> {
    let data = vec![0; data_len];
    let update = encode_vec(&FastPathUpdatePdu {
        fragmentation: Fragmentation::Single,
        update_code: UpdateCode::Synchronize,
        compression_flags: None,
        compression_type: None,
        data: &data,
    })
    .unwrap();
    let mut frame = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), update.len())).unwrap();
    frame.extend_from_slice(&update);
    frame
}

fn process_stage_frame(
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    action: Action,
    frame: &[u8],
    millis: u64,
) -> Vec<ActiveStageOutput> {
    stage
        .process(
            image,
            action,
            frame,
            Some(ironrdp_core::MonotonicInstant::from_millis(millis)),
        )
        .expect("process timed frame")
}

#[test]
fn continuous_measurement_counts_fast_path_data_only_inside_the_window() {
    let mut stage = make_active_stage(StaticChannelSet::new());
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);
    let frame = fast_path_frame(100);

    process_stage_frame(&mut stage, &mut image, Action::FastPath, &frame, 5);
    let start = encode_server_autodetect(AutoDetectRequest::bw_start_continuous(1));
    process_stage_frame(&mut stage, &mut image, Action::X224, &start, 10);
    process_stage_frame(&mut stage, &mut image, Action::FastPath, &frame, 20);
    let stop = encode_server_autodetect(AutoDetectRequest::bw_stop_continuous(2));
    let outputs = process_stage_frame(&mut stage, &mut image, Action::X224, &stop, 40);
    process_stage_frame(&mut stage, &mut image, Action::FastPath, &frame, 50);

    let [ActiveStageOutput::ResponseFrame(response)] = outputs.as_slice() else {
        panic!("expected exactly one bandwidth response, got {outputs:?}");
    };
    // The whole fast-path frame counts because it has no RDP Security Header.
    // The Stop adds only its six-byte auto-detect header, after its Security Header.
    assert_eq!(
        bandwidth_result_frame(response),
        (2, 0x000b, 30, u32::try_from(frame.len()).unwrap() + 6)
    );
}

// oracle: spec MS-RDPBCGR §3.2.5.14 and §5.3.8
// oracle: reference Python hashlib and RC4, consecutive Synchronize and Deactivate All packets.
#[test]
fn continuous_measurement_counts_only_bytes_after_rc4_headers() {
    let security = SharedSecurity::new(
        &[0x11; 32],
        &[0x22; 32],
        EncryptionMethod::BIT_128,
        EncryptionLevel::High,
    )
    .unwrap();
    let mut stage = make_active_stage(StaticChannelSet::new().with_rdp_security(Some(security)));
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);
    let start = encode_server_autodetect(AutoDetectRequest::bw_start_continuous(1));
    let sync = [
        0x80, 13, 0x47, 0x97, 0x3a, 0x18, 0x36, 0x02, 0xec, 0x18, 0x95, 0x4f, 0xb4,
    ];
    let deactivate = encode_server_data(
        IO_CHANNEL_ID,
        vec![
            8, 0, 0, 0, 0x69, 0x42, 0x4d, 0x27, 0xab, 0x07, 0x9d, 0xf7, 0xbf, 0xad, 0xe7, 0x73, 0x45, 0x52, 0xe1, 0x2a,
            0x89, 0xfe, 0xbb, 0x31, 0x19,
        ],
    );
    let stop = encode_server_autodetect(AutoDetectRequest::bw_stop_continuous(2));
    process_stage_frame(&mut stage, &mut image, Action::X224, &start, 10);
    process_stage_frame(&mut stage, &mut image, Action::FastPath, &sync, 20);
    process_stage_frame(&mut stage, &mut image, Action::X224, &deactivate, 30);
    let outputs = process_stage_frame(&mut stage, &mut image, Action::X224, &stop, 40);

    let [ActiveStageOutput::ResponseFrame(response)] = outputs.as_slice() else {
        panic!("expected one protected bandwidth response");
    };
    let X224(McsMessage::SendDataRequest(message)) = ironrdp_core::decode::<X224<McsMessage<'_>>>(response).unwrap()
    else {
        panic!("expected a message-channel response");
    };
    // Sequence 2 reports 30 ms and 22 bytes: 3 for Synchronize, 13 for Deactivate All and 6 for Stop.
    assert_eq!(
        message.user_data.as_ref(),
        &[
            8, 0x20, 0, 0, 0, 0x6f, 0x2d, 0x69, 0xbb, 0x9c, 0x43, 0x2e, 0x29, 0xc4, 0xf8, 0x11, 0x7d, 2, 0xa7, 0x9c,
            0x3d, 0xf1, 0x31, 0xf8, 0x20, 0x78,
        ]
    );
}
