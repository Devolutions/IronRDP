//! Fast-path input encoding and Standard RDP Security framing.

use std::borrow::Cow;

use ironrdp_core::{Decode as _, Encode as _, ReadCursor, decode, decode_cursor, encode_vec};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::{ChannelName, ChannelOptions, EncryptionLevel, EncryptionMethod};
use ironrdp_pdu::input::MousePdu;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, FastPathInputHeader, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::mcs::{SendDataIndication, SendDataRequest};
use ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu;
use ironrdp_pdu::rdp::server_redirection::StandardSecurityServerRedirection;
use ironrdp_pdu::x224::X224;
use ironrdp_rdpsec::{SecurityError, SharedSecurity};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput, encode_fastpath_input};
use ironrdp_svc::{StaticChannelSet, SvcClientProcessor, SvcMessage, SvcProcessor, SvcProcessorMessages};

fn mouse_move(x: u16, y: u16) -> FastPathInputEvent {
    FastPathInputEvent::MouseEvent(MousePdu {
        flags: PointerFlags::MOVE,
        number_of_wheel_rotation_units: 0,
        x_position: x,
        y_position: y,
    })
}

/// A mouse move becomes one TS_FP_INPUT_PDU holding one TS_FP_POINTER_EVENT
/// ([MS-RDPBCGR] 2.2.8.1.2 and 2.2.8.1.2.2.3).
#[test]
fn mouse_move_encodes_to_the_spec_bytes() {
    let frames = encode_fastpath_input(&[mouse_move(10, 20)]).expect("encode one mouse move");

    assert_eq!(
        frames,
        [vec![
            0x04, // fpInputHeader: action FASTPATH_INPUT_ACTION_FASTPATH, numEvents 1
            0x09, // length1: 9 bytes
            0x20, // eventHeader: FASTPATH_INPUT_EVENT_MOUSE
            0x00, 0x08, // pointerFlags: PTRFLAGS_MOVE
            0x0a, 0x00, // xPos: 10
            0x14, 0x00, // yPos: 20
        ]]
    );
}

#[test]
fn no_events_encode_to_no_frames() {
    assert!(encode_fastpath_input(&[]).expect("encode nothing").is_empty());
}

/// numEvents is one byte at most, so a batch over `FastPathInput::MAX_EVENTS` spans several PDUs in order.
#[test]
fn a_large_batch_splits_at_the_event_limit() {
    let events = (0..=u16::from(u8::MAX))
        .map(|code| FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), code))
        .collect::<Vec<_>>();

    let frames = encode_fastpath_input(&events).expect("encode 256 events");
    let decoded = frames
        .iter()
        .map(|frame| FastPathInput::decode(&mut ReadCursor::new(frame)).expect("decode one PDU"))
        .collect::<Vec<_>>();

    assert_eq!(
        decoded.iter().map(|pdu| pdu.input_events().len()).collect::<Vec<_>>(),
        [FastPathInput::MAX_EVENTS, 1]
    );
    assert_eq!(
        decoded.iter().flat_map(FastPathInput::input_events).collect::<Vec<_>>(),
        events.iter().collect::<Vec<_>>()
    );
}

fn stage(rdp_security: Option<SharedSecurity>) -> ActiveStage {
    ActiveStageBuilder {
        static_channels: StaticChannelSet::new().with_rdp_security(rdp_security),
        user_channel_id: 1001,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: false,
    }
    .build()
}

fn security() -> SharedSecurity {
    SharedSecurity::new(
        &[0x11; 32],
        &[0x22; 32],
        EncryptionMethod::BIT_128,
        EncryptionLevel::High,
    )
    .unwrap()
}

fn redirect_frame(flags: u8) -> Vec<u8> {
    encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1003,
        user_data: Cow::Borrowed(&[
            0, flags, 0, 0, 0x68, 0xf5, 0xba, 0x34, 0x08, 0xe1, 0xf6, 0x0a, 0x96, 0x4b, 0xb8, 0xb2, 0x87, 0xf1, 0x73,
            0xaf, 0xd1, 0xe1, 0x2a, 0x88,
        ]),
    }))
    .unwrap()
}

// oracle: spec MS-RDPBCGR §4.18 and §5.3.6.1.1
// oracle: reference Python hashlib and independent RC4 with consecutive server packet counts 0 and 1.
#[test]
fn redirection_without_sec_encrypt_and_fast_path_share_the_receive_stream() {
    let frame = redirect_frame(0x0c); // SEC_REDIRECTION_PKT | SEC_SECURE_CHECKSUM
    let security = security();
    let (plain, _) = security.decrypt_frame(Action::X224, &frame, None, None).unwrap();
    let X224(data) = decode::<X224<SendDataIndication<'_>>>(&plain).unwrap();
    assert_eq!(&data.user_data[..4], &[0, 4, 0, 0]);
    let redirect = decode::<StandardSecurityServerRedirection>(&data.user_data).unwrap();
    assert_eq!(redirect.redirection.session_id, 42);

    let update = [
        0xc0, 13, 0x7e, 0x31, 0x90, 0x73, 0xf4, 0x32, 0x38, 0x2d, 0xfd, 0xba, 0x31,
    ];
    let (plain, _) = security.decrypt_frame(Action::FastPath, &update, None, None).unwrap();
    assert_eq!(plain.as_ref(), &[0, 5, 3, 0, 0]);
}

// oracle: spec MS-RDPBCGR §5.3.6.1 and §5.3.6.1.1
#[test]
fn changing_only_the_checksum_flag_invalidates_the_shared_stream() {
    let frame = redirect_frame(0x04); // SEC_REDIRECTION_PKT without SEC_SECURE_CHECKSUM
    let security = security();
    let other = security.clone();
    assert_eq!(
        security.decrypt_frame(Action::X224, &frame, None, None),
        Err(SecurityError::InvalidMac)
    );
    assert_eq!(
        other.encrypt_frame(&[4, 3, 0], 1003, None),
        Err(SecurityError::InvalidState)
    );
}

// oracle: spec MS-RDPBCGR §2.2.8.1.2
#[test]
fn extended_input_count_can_push_the_frame_past_the_short_length_limit() {
    let mut events = vec![mouse_move(10, 20); 17];
    events.extend([FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 65); 2]);
    let frames = encode_fastpath_input(&events).unwrap();
    // 125 event bytes, one count, one header byte and two length bytes.
    assert_eq!(&frames[0][..4], &[0, 0x80, 129, 19]);
    let protected = security().encrypt_frame(&frames[0], 1003, None).unwrap();
    assert_eq!(&protected[..3], &[0x80, 0x80, 137]);
}

// oracle: spec MS-RDPBCGR §2.2.8.1.2
#[test]
fn input_header_size_matches_wire_fields_through_the_specified_length_range() {
    for num_events in [15, 16] {
        let event_count_length = usize::from(num_events == 16);
        let max_data_length = 16_383 - 1 /* fpInputHeader */ - 2 /* long length */ - event_count_length;

        for data_length in 0..=max_data_length {
            let header = FastPathInputHeader {
                flags: ironrdp_pdu::fast_path::EncryptionFlags::empty(),
                data_length,
                num_events,
            };
            let total_length = 1 + event_count_length + 1 + data_length;
            let length_field_length = if total_length <= 127 { 1 } else { 2 };
            let expected_header_length = 1 + event_count_length + length_field_length;
            let encoded = encode_vec(&header).unwrap();

            assert_eq!(
                header.size(),
                expected_header_length,
                "num_events={num_events}, data_length={data_length}"
            );
            assert_eq!(
                encoded.len(),
                expected_header_length,
                "num_events={num_events}, data_length={data_length}"
            );

            let advertised_length = if encoded[1] & 0x80 == 0 {
                usize::from(encoded[1])
            } else {
                (usize::from(encoded[1] & 0x7f) << 8) | usize::from(encoded[2])
            };
            assert_eq!(
                advertised_length,
                encoded.len() + data_length,
                "num_events={num_events}, data_length={data_length}"
            );
        }
    }
}

// oracle: spec MS-RDPBCGR §2.2.8.1.2 and §5.3.6.1
// oracle: reference Python hashlib and independent RC4, signing the count only when extended.
#[rstest::rstest]
#[case::inline(15, [0xbc, 115, 0xb4, 0x9b, 0xda, 0xde, 0x76, 0x9f, 0xbf, 0x4d, 0x07])]
#[case::extended(16, [0x80, 123, 0xd3, 0xe4, 0x35, 0x15, 0xd7, 0x2e, 0xaa, 0x83, 0x37])]
fn encrypted_fast_path_input_places_the_extended_count_after_the_signature(
    #[case] count: usize,
    #[case] prefix: [u8; 11],
) {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 32, 32);
    let outputs = stage(Some(security()))
        .process_fastpath_input(&mut image, &vec![mouse_move(10, 20); count])
        .unwrap();
    let [ActiveStageOutput::ResponseFrame(frame)] = outputs.as_slice() else {
        panic!("expected one fast-path input frame");
    };
    assert_eq!(frame.len(), usize::from(prefix[1]));
    assert_eq!(&frame[..prefix.len()], &prefix);
}

// oracle: spec MS-RDPBCGR §5.3.8
#[test]
fn standard_security_protects_redraw_and_shutdown() {
    let stage = stage(Some(security()));
    let mut frames = stage.request_full_redraw(800, 600, true, false).unwrap();
    frames.extend(stage.request_full_redraw(800, 600, false, true).unwrap());
    let shutdown = stage.graceful_shutdown().unwrap();
    let [ActiveStageOutput::ResponseFrame(frame)] = shutdown.as_slice() else {
        panic!("expected the shutdown request");
    };
    assert_eq!(frames.len(), 3);
    for frame in frames.iter().chain([frame]) {
        let X224(request) = decode::<X224<SendDataRequest<'_>>>(frame).unwrap();
        assert_eq!(&request.user_data[..4], &[0x08, 0, 0, 0]);
    }
}

#[derive(Debug)]
struct TestSvcChannel;

ironrdp_svc::impl_as_any!(TestSvcChannel);

impl SvcProcessor for TestSvcChannel {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_utf8("testsvc").expect("valid static channel name")
    }

    fn channel_options(&self) -> ChannelOptions {
        ChannelOptions::empty()
    }

    fn process(&mut self, _payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }
}

impl SvcClientProcessor for TestSvcChannel {}

// oracle: spec MS-RDPBCGR §2.2.15.2 and §5.3.8
#[test]
fn standard_security_protects_multitransport_and_svc_encoders() {
    let mut channels = StaticChannelSet::new();
    channels.insert(TestSvcChannel);
    channels.attach_channel_id(core::any::TypeId::of::<TestSvcChannel>(), 1004);
    let stage = ActiveStageBuilder {
        static_channels: channels.with_rdp_security(Some(security())),
        user_channel_id: 1001,
        io_channel_id: 1003,
        message_channel_id: Some(1005),
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();

    let mt = stage
        .encode_multitransport_response(&MultitransportResponsePdu::success(42))
        .expect("encrypt multitransport response");
    let X224(mt_req) = decode::<X224<SendDataRequest<'_>>>(&mt).expect("decode multitransport request");
    assert_eq!(mt_req.channel_id, 1005);
    // SEC_TRANSPORT_RSP (0x0004) | SEC_ENCRYPT (0x0008) = 0x000c.
    assert_eq!(&mt_req.user_data[..4], &[0x0c, 0, 0, 0]);

    let svc_typed = stage
        .process_svc_processor_messages(SvcProcessorMessages::<TestSvcChannel>::new(vec![SvcMessage::from(
            vec![1, 2, 3, 4],
        )]))
        .expect("encrypt typed SVC message");
    let X224(typed_req) = decode::<X224<SendDataRequest<'_>>>(&svc_typed).expect("decode typed SVC request");
    assert_eq!(typed_req.channel_id, 1004);
    assert_eq!(&typed_req.user_data[..4], &[0x08, 0, 0, 0]);

    let name = ChannelName::from_utf8("testsvc").expect("valid static channel name");
    let svc_named = stage
        .process_svc_messages_by_name(&name, vec![SvcMessage::from(vec![5, 6, 7, 8])])
        .expect("encrypt named SVC message");
    let X224(named_req) = decode::<X224<SendDataRequest<'_>>>(&svc_named).expect("decode named SVC request");
    assert_eq!(named_req.channel_id, 1004);
    assert_eq!(&named_req.user_data[..4], &[0x08, 0, 0, 0]);
}

// oracle: mutant accepting double protection, advancing on rejection or reusing a partially consumed batch.
#[test]
fn protecting_an_io_frame_twice_does_not_consume_another_packet() {
    let stream = security();
    let sender = stage(Some(stream.clone()));
    let protected = sender.encode_suppress_output(None).unwrap();
    assert_eq!(
        stream.encrypt_frame(&protected, 1003, None),
        Err(SecurityError::InvalidFrame)
    );
    let next = sender.encode_suppress_output(None).unwrap();
    let reference = stage(Some(security()));
    reference.encode_suppress_output(None).unwrap();
    assert_eq!(next, reference.encode_suppress_output(None).unwrap());

    // A rejected second request must not leave a usable stream advanced past the discarded first request.
    let mut batch = stage(None).encode_suppress_output(None).unwrap();
    batch.extend(protected);
    assert_eq!(
        stream.encrypt_frame(&batch, 1003, None),
        Err(SecurityError::InvalidFrame)
    );
    assert!(sender.encode_suppress_output(None).is_err());
}

// oracle: spec MS-RDPBCGR §2.2.2.3 and §4.2.3
#[test]
fn disconnect_ultimatum_has_no_security_envelope() {
    let ultimatum = [0x03, 0, 0, 9, 0x02, 0xf0, 0x80, 0x21, 0x80];
    assert_eq!(security().encrypt_frame(&ultimatum, 1003, None).unwrap(), ultimatum);
}

// oracle: spec MS-RDPBCGR §2.2.14.4 and §5.3.8
#[test]
fn each_channel_chunk_gets_one_header_and_the_message_channel_keeps_its_type() {
    let mut batch = Vec::new();
    // An eight-byte SVC message length starts with the same bytes as SEC_ENCRYPT.
    for (channel_id, payload) in [
        (1004, &[8, 0, 0, 0, 1, 0, 0, 0][..]),
        (1004, &[2; 8]),
        (1005, &[0, 0x20, 0, 0, 3, 4]),
    ] {
        batch.extend(
            encode_vec(&X224(SendDataRequest {
                initiator_id: 1002,
                channel_id,
                user_data: Cow::Borrowed(payload),
            }))
            .unwrap(),
        );
    }
    let protected = security().encrypt_frame(&batch, 1003, Some(1005)).unwrap();
    let mut src = ReadCursor::new(&protected);
    for (channel, flags, length) in [(1004, 0, 20), (1004, 0, 20), (1005, 0x20, 14)] {
        let X224(request) = decode_cursor::<X224<SendDataRequest<'_>>>(&mut src).unwrap();
        assert_eq!(request.channel_id, channel);
        assert_eq!(&request.user_data[..4], &[8, flags, 0, 0]);
        assert_eq!(request.user_data.len(), length);
    }
    assert!(src.is_empty());
}

/// `ActiveStage::process_fastpath_input` sends exactly these frames, so a client that moves
/// input off the stage changes nothing on the wire.
#[test]
fn active_stage_sends_the_same_frames() {
    let mut stage = stage(None);
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 8, 8);
    let events = [mouse_move(1, 1), mouse_move(5, 5)];

    let stage_frames = stage
        .process_fastpath_input(&mut image, &events)
        .expect("process through the stage")
        .into_iter()
        .map(|output| match output {
            ActiveStageOutput::ResponseFrame(frame) => frame,
            other => panic!("unexpected output {other:?}"),
        })
        .collect::<Vec<_>>();

    assert_eq!(
        stage_frames,
        encode_fastpath_input(&events).expect("encode without the stage")
    );
}
