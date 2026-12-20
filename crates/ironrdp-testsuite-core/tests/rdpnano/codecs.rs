use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::DeliveryMode;
use ironrdp_rdpnano::handshake::ConnectionHandshakePdu;
use ironrdp_rdpnano::keepalive::{FLAG_MTU, FLAG_TIMING, KeepAliveMtu, KeepAlivePdu, KeepAliveTiming};
use ironrdp_rdpnano::mux::{ChannelCreate, ChannelOpen, MuxControlPdu};
use ironrdp_rdpnano::prober::ProberPdu;
use ironrdp_rdpnano::rate_init::{RateControlInitPdu, RateControlSyn, RateControlSynAck};
use ironrdp_rdpnano::rtp::{self, PayloadType, RtpExtension, RtpHeader, RtpPacket};
use ironrdp_rdpnano::sequencer::{SequencerHeader, SequencerSender};
use proptest::prelude::*;
use rstest::rstest;

#[test]
fn rtp_fixed_header_carries_connection_and_channel_in_ssrc() {
    let bytes = [
        0x80, // V=2, P=0, X=0, CC=0
        0xA3, // M=1, PT=35
        0x01, 0x02, // sequence number
        0x00, 0x00, 0x03, 0xE8, // timestamp
        0x00, 0x07, 0x00, 0x03, // SSRC
        0xAA, 0xBB, // payload
    ];

    let packet: RtpPacket<'_> = decode(&bytes).unwrap();

    // oracle: spec RFC 3550 §5.1
    assert!(packet.header.marker);
    assert_eq!(packet.header.payload_type, PayloadType(35));
    assert_eq!(packet.header.sequence_number, 0x0102);
    assert_eq!(packet.header.timestamp, 1000);
    assert_eq!(packet.header.ssrc, 0x0007_0003);
    assert_eq!(packet.payload, [0xAA, 0xBB]);
    // oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §RTP framing
    assert_eq!(rtp::connection_id(packet.header.ssrc), 7);
    assert_eq!(rtp::channel_id(packet.header.ssrc), 3);
    assert_eq!(rtp::ssrc(7, 3), packet.header.ssrc);
}

// oracle: spec RFC 3550 §5.1
#[test]
fn rtp_decode_skips_csrcs_and_strips_padding_and_extension() {
    let bytes = [
        0xB1, // V=2, P=1, X=1, CC=1
        0x60, // M=0, PT=96
        0x00, 0x01, // sequence number
        0x00, 0x00, 0x00, 0x00, // timestamp
        0x00, 0x00, 0x00, 0x01, // SSRC
        0x11, 0x22, 0x33, 0x44, // CSRC
        0xBE, 0xDE, // extension profile
        0x00, 0x01, // extension length in words
        0x01, 0x02, 0x03, 0x04, // extension data
        0x00, 0x34, 0x12, // payload
        0x00, 0x02, // padding, the count byte included
    ];

    let packet: RtpPacket<'_> = decode(&bytes).unwrap();

    assert_eq!(
        packet.extension,
        Some(RtpExtension {
            profile: 0xBEDE,
            data: &[0x01, 0x02, 0x03, 0x04],
        })
    );
    assert_eq!(packet.payload, [0x00, 0x34, 0x12]);
    assert_eq!(packet.padding, 2);
}

// oracle: spec RFC 3550 §5.1
#[rstest]
#[case::version_one([0x40, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])]
#[case::padding_beyond_payload([0xA0, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05])]
#[case::zero_padding_count([0xA0, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00])]
fn rtp_decode_rejects_malformed_packets(#[case] bytes: impl AsRef<[u8]>) {
    assert!(decode::<RtpPacket<'_>>(bytes.as_ref()).is_err());
}

// oracle: spec RFC 5761 §4 (RTCP packet types 192 to 223); reference crates/ironrdp-rdpnano/PROTOCOL.md §RTP framing
#[rstest]
#[case::sender_report(&[0x80, 200], true)]
#[case::receiver_report(&[0x81, 201], true)]
#[case::rtp_handshake(&[0x80, 0x60], false)]
#[case::rtp_marker_handshake(&[0x80, 0xE0], false)]
#[case::too_short(&[0x80], false)]
fn rtcp_detection(#[case] datagram: &[u8], #[case] expected: bool) {
    assert_eq!(rtp::is_rtcp(datagram), expected);
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn rtp_round_trip(
        marker in any::<bool>(),
        payload_type in 0u8..0x80,
        sequence_number in any::<u16>(),
        timestamp in any::<u32>(),
        ssrc in any::<u32>(),
        extension in proptest::option::of((any::<u16>(), proptest::collection::vec(any::<u8>(), 0..4).prop_map(|words| {
            words.iter().flat_map(|w| [*w; 4]).collect::<Vec<u8>>()
        }))),
        payload in proptest::collection::vec(any::<u8>(), 0..64),
        padding in any::<u8>(),
    ) {
        let packet = RtpPacket {
            header: RtpHeader { marker, payload_type: PayloadType(payload_type), sequence_number, timestamp, ssrc },
            extension: extension.as_ref().map(|(profile, data)| RtpExtension { profile: *profile, data }),
            payload: &payload,
            padding,
        };
        let encoded = encode_vec(&packet).unwrap();
        prop_assert_eq!(encoded.len(), ironrdp_core::size(&packet));
        prop_assert_eq!(decode::<RtpPacket<'_>>(&encoded).unwrap(), packet);
    }
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Connection handshake
#[rstest]
#[case::request([0x00, 0x34, 0x12], ConnectionHandshakePdu::Request { connection_id: 0x1234 })]
#[case::response([0x01, 0xFF, 0xFF], ConnectionHandshakePdu::Response { connection_id: 0xFFFF })]
fn handshake_layout(#[case] bytes: [u8; 3], #[case] pdu: ConnectionHandshakePdu) {
    assert_eq!(decode::<ConnectionHandshakePdu>(&bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Connection handshake
#[test]
fn handshake_rejects_unknown_type() {
    assert!(decode::<ConnectionHandshakePdu>(&[0x02, 0x01, 0x00]).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Keepalive
#[test]
fn keepalive_with_timing_and_mtu_blocks() {
    let bytes = [
        0x05, 0x00, 0x00, 0x00, // maxRecvSize
        0x09, 0x00, 0x00, 0x00, // flags: timing, mtu
        0x10, 0x27, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // intervalMs
        0xE8, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // disconnectTimeoutMs
        0x01, 0x00, 0x00, 0x00, // mtuFrequency
        0x02, 0x00, 0x00, 0x00, // mtuProbeFrequency
        0x88, 0x13, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mtuTimeoutMs
    ];
    let pdu = KeepAlivePdu {
        max_received_size: 5,
        flags: FLAG_TIMING | FLAG_MTU,
        timing: Some(KeepAliveTiming {
            interval_ms: 10_000,
            disconnect_timeout_ms: 1_000,
        }),
        mtu: Some(KeepAliveMtu {
            mtu_frequency: 1,
            mtu_probe_frequency: 2,
            mtu_timeout_ms: 5_000,
        }),
        padded_size: 40,
    };

    assert_eq!(decode::<KeepAlivePdu>(&bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Keepalive
#[rstest]
#[case::no_block(0, 8)]
#[case::timing(FLAG_TIMING, 24)]
#[case::timing_and_mtu(FLAG_TIMING | FLAG_MTU, 40)]
#[case::mtu_without_timing(FLAG_MTU, 8)]
fn keepalive_minimum_size(#[case] flags: u32, #[case] size: usize) {
    assert_eq!(KeepAlivePdu::minimum_size(flags), size);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Keepalive
#[test]
fn keepalive_padding_reaches_the_probe_size() {
    let pdu = KeepAlivePdu {
        padded_size: 1200,
        ..KeepAlivePdu::new(1)
    };

    let encoded = encode_vec(&pdu).unwrap();

    assert_eq!(encoded.len(), 1200);
    assert_eq!(encoded[..8], [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    assert_eq!(decode::<KeepAlivePdu>(&encoded).unwrap(), pdu);
}

// oracle: mutant keepalive padding that carries leftover bytes instead of zeros (the Windows App client does not zero
// its padding; zeroing it is this crate's choice)
#[test]
fn keepalive_padding_is_zero() {
    let pdu = KeepAlivePdu {
        padded_size: 1200,
        ..KeepAlivePdu::new(1)
    };

    let encoded = encode_vec(&pdu).unwrap();

    assert!(encoded[8..].iter().all(|byte| *byte == 0));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Keepalive
#[test]
fn keepalive_rejects_flags_announcing_a_missing_block() {
    let pdu = KeepAlivePdu {
        flags: FLAG_TIMING,
        ..KeepAlivePdu::new(1)
    };
    assert!(encode_vec(&pdu).is_err());
    assert!(decode::<KeepAlivePdu>(&[0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Connection prober
#[rstest]
#[case::last_syn(&[0x01, 0x00, 0x01, 0x00, 0x00, 0x00], ProberPdu::Syn { last: true, size: 6 })]
#[case::syn(&[0x01, 0x00, 0x00], ProberPdu::Syn { last: false, size: 3 })]
#[case::syn_ack(&[0x02, 0x00, 0xDC, 0x05], ProberPdu::SynAck { mtu: 1500 })]
#[case::other(&[0x03, 0x00, 0xAB], ProberPdu::Other { kind: 3, body: vec![0xAB] })]
fn prober_layout(#[case] bytes: &[u8], #[case] pdu: ProberPdu) {
    assert_eq!(decode::<ProberPdu>(bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Connection prober
#[test]
fn prober_syn_needs_its_flag_byte() {
    assert!(encode_vec(&ProberPdu::Syn { last: false, size: 2 }).is_err());
    assert!(decode::<ProberPdu>(&[0x01, 0x00]).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rate controller initializer
#[test]
fn rate_control_syn_layout() {
    let bytes = [
        0x00, 0x00, // type: SYN
        0x02, 0x00, // protocolVersion
        0x07, // receiverLogWindowSize
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // initialSN
        0x10, 0x00, // urcpType
        0x20, 0x00, // retryIndex
    ];
    let pdu = RateControlInitPdu::Syn(RateControlSyn {
        protocol_version: 2,
        receiver_log_window_size: 7,
        initial_sequence_number: 0x0102_0304_0506_0708,
        urcp_type: 0x10,
        retry_index: 0x20,
    });

    assert_eq!(decode::<RateControlInitPdu>(&bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rate controller initializer
#[test]
fn rate_control_syn_ack_layout() {
    let bytes = [
        0x01, 0x00, // type: SYN-ACK
        0x64, 0x00, 0x00, 0x00, // elapsedMs
        0x05, 0x00, // retryIndex
    ];
    let pdu = RateControlInitPdu::SynAck(RateControlSynAck {
        elapsed_ms: 100,
        retry_index: 5,
    });

    assert_eq!(decode::<RateControlInitPdu>(&bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rate controller initializer
#[test]
fn rate_control_rejects_type_above_two() {
    assert!(decode::<RateControlInitPdu>(&[0x03, 0x00]).is_err());
    assert_eq!(
        decode::<RateControlInitPdu>(&[0x02, 0x00, 0xAA]).unwrap(),
        RateControlInitPdu::Other {
            kind: 2,
            body: vec![0xAA]
        }
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel multiplexer
#[rstest]
#[case::create(
    &[
        0x02, 0x00, 0x00, 0x00, // type: channel create
        0x04, 0x00, // nameLength
        b'T', b'e', b's', b't', // name
        0x01, 0x00, 0x00, 0x00, // intervalMs
        0x02, 0x00, 0x00, 0x00, // dataLength
        0xAA, 0xBB, // data
        0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // counter
    ],
    MuxControlPdu::ChannelCreate(ChannelCreate { name: "Test".to_owned(), value: 1, data: vec![0xAA, 0xBB], counter: 9 }),
)]
#[case::open(
    &[
        0x03, 0x00, 0x00, 0x00, // type: channel open
        0x00, 0x00, 0x00, 0x00, // dataLength
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // counter
    ],
    MuxControlPdu::ChannelOpen(ChannelOpen { data: Vec::new(), counter: Some(2) }),
)]
#[case::open_without_counter(
    &[
        0x03, 0x00, 0x00, 0x00, // type: channel open
        0x01, 0x00, 0x00, 0x00, // dataLength
        0xCC, // data
    ],
    MuxControlPdu::ChannelOpen(ChannelOpen { data: vec![0xCC], counter: None }),
)]
#[case::close(
    &[
        0x04, 0x00, 0x00, 0x00, // type: channel close
        0x00, 0x00, 0x00, 0x00, // reason
    ],
    MuxControlPdu::ChannelClose { reason: 0 },
)]
fn mux_control_layout(#[case] bytes: &[u8], #[case] pdu: MuxControlPdu) {
    assert_eq!(decode::<MuxControlPdu>(bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel multiplexer
#[rstest]
#[case::unknown_low_type(&[0x01, 0x00, 0x00, 0x00])]
#[case::unknown_high_type(&[0x05, 0x00, 0x00, 0x00])]
#[case::name_too_long(&[0x02, 0x00, 0x00, 0x00, 0x01, 0x01])]
fn mux_control_rejects(#[case] bytes: &[u8]) {
    assert!(decode::<MuxControlPdu>(bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel multiplexer
#[test]
fn mux_control_refuses_to_encode_a_long_name() {
    let pdu = MuxControlPdu::ChannelCreate(ChannelCreate {
        name: "x".repeat(257),
        value: 0,
        data: Vec::new(),
        counter: 0,
    });
    assert!(encode_vec(&pdu).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Sequencer header
#[test]
fn sequencer_header_splits_the_48_bit_dependency() {
    let bytes = [
        0x05, // flags: fence with dependency
        0x00, // reserved
        0xBC, 0x9A, // dependency bits 0 to 15
        0x78, 0x56, 0x34, 0x12, // dependency bits 16 to 47
    ];
    let header = SequencerHeader {
        flags: 5,
        dependency: 0x1234_5678_9ABC,
    };

    assert_eq!(decode::<SequencerHeader>(&bytes).unwrap(), header);
    assert_eq!(encode_vec(&header).unwrap(), bytes);
    assert_eq!(header.delivery_mode(), Some(DeliveryMode::GuaranteedFence));
    assert!(header.has_dependency());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Sequencer header
#[test]
fn sequencer_header_rejects_flags_of_seven() {
    assert!(decode::<SequencerHeader>(&[0x07, 0, 0, 0, 0, 0, 0, 0]).is_err());
    assert!(
        encode_vec(&SequencerHeader {
            flags: 7,
            dependency: 0
        })
        .is_err()
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Sequencer header
#[test]
fn sequencer_flags_follow_the_delivery_modes() {
    let mut sender = SequencerSender::new();
    let sent: Vec<(u64, u8, u64)> = [
        DeliveryMode::BestEffort,
        DeliveryMode::Guaranteed,
        DeliveryMode::Guaranteed,
        DeliveryMode::GuaranteedFence,
        DeliveryMode::BestEffort,
        DeliveryMode::Guaranteed,
    ]
    .into_iter()
    .map(|mode| {
        let (sequence, header) = sender.next(mode);
        (sequence, header.flags, header.dependency)
    })
    .collect();

    assert_eq!(
        sent,
        [
            (0, 0, 0), // best effort, no fence yet
            (1, 2, 0), // first guaranteed packet
            (2, 3, 1), // depends on the last guaranteed packet
            (3, 5, 2), // fence, depends on the last guaranteed packet
            (4, 1, 3), // best effort, depends on the fence
            (5, 3, 3), // the fence counts as the last guaranteed packet
        ]
    );
}
