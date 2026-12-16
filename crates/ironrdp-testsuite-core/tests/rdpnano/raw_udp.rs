use ironrdp_core::encode_vec;
use ironrdp_rdpnano::fin::{FinKind, FinPdu};
use ironrdp_rdpnano::raw_udp::{
    FIN_MAGIC_WORD, RawUdpError, RawUdpPacket, SynAck, check_syn_ack, client_syn, cookie_hash_from_property,
    correlation_id_from_guid, decode_packet, encode_handshake, encode_packet, payload_type_at, payload_type_index,
    server_syn_ack,
};
use rstest::rstest;

const CLIENT_ISN: u32 = 0x1122_3344;
const SERVER_ISN: u32 = 0xAABB_CCDD;

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Raw UDP filter
#[rstest]
#[case::type_35_channel_data(35, 0)]
#[case::type_96_handshake(96, 1)]
#[case::type_97_multiplexer_control(97, 2)]
#[case::type_98(98, 3)]
#[case::type_99(99, 4)]
#[case::type_100_rate_controller_initializer(100, 5)]
#[case::type_101_keepalive(101, 6)]
#[case::type_102_prober(102, 7)]
#[case::type_104_dummy(104, 8)]
#[case::type_106_fin(106, 9)]
fn payload_type_table(#[case] payload_type: u8, #[case] index: u8) {
    assert_eq!(payload_type_index(payload_type), Some(index));
    assert_eq!(payload_type_at(index), Some(payload_type));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Raw UDP filter
#[test]
fn payload_types_outside_the_table_are_rejected() {
    assert_eq!(payload_type_index(103), None);
    assert_eq!(payload_type_at(10), None);
    assert_eq!(
        encode_packet(103, &[0; 8], &mut Vec::new()),
        Err(RawUdpError::UnknownPayloadType { payload_type: 103 })
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Raw UDP filter
#[rstest]
#[case::long_urcp(35, &[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19], &[0x16, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0xE0, 0x17, 0x18, 0x19])]
#[case::exactly_seven(97, &[1, 2, 3, 4, 5, 6, 7], &[7, 1, 2, 3, 4, 5, 6, 0xE4])]
#[case::short_keepalive(101, &[0xAA, 0xBB, 0xCC], &[0x00, 0xAA, 0xBB, 0xCC, 0x00, 0x00, 0x00, 0x6C])]
fn payload_framing(#[case] payload_type: u8, #[case] payload: &[u8], #[case] wire: &[u8]) {
    let mut encoded = Vec::new();
    encode_packet(payload_type, payload, &mut encoded).unwrap();
    assert_eq!(encoded, wire);

    let mut received = wire.to_vec();
    assert_eq!(
        decode_packet(&mut received).unwrap(),
        RawUdpPacket::Payload { payload_type, payload }
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Raw UDP filter and §FIN packets
#[test]
fn fin_packet_carries_the_filter_magic_word() {
    let fin = encode_vec(&FinPdu::new(FIN_MAGIC_WORD, FinKind::Fin)).unwrap();
    let mut expected = vec![0x66, 0x01, 0x21, 0x43, 0x99, 0x44, 0x88, 0xF2, 0x77, 0x55, 0x01];
    expected.extend_from_slice(&[0; 32]);

    let mut encoded = Vec::new();
    encode_packet(106, &fin, &mut encoded).unwrap();
    assert_eq!(encoded, expected);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Raw UDP filter
#[rstest]
#[case::too_short(&[0; 7], RawUdpError::TooShort { len: 7 })]
#[case::unused_index(&[0, 0, 0, 0, 0, 0, 0, 0xF4], RawUdpError::UnknownPayloadTypeIndex { index: 10 })]
fn malformed_packets_are_rejected(#[case] wire: &[u8], #[case] error: RawUdpError) {
    assert_eq!(decode_packet(&mut wire.to_vec()), Err(error));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §UDP handshake
#[test]
fn client_syn_layout() {
    let correlation_id = correlation_id_from_guid(0x0102_0304, 0x0506, 0x0708, [9, 10, 11, 12, 13, 14, 15, 16]);
    let property: [u8; 32] = core::array::from_fn(|i| u8::try_from(i).unwrap());
    let mut syn = encode_handshake(&client_syn(
        CLIENT_ISN,
        correlation_id,
        cookie_hash_from_property(property),
    ))
    .unwrap();

    let mut expected = vec![
        0xFF, 0xFF, 0xFF, 0xFF, // snSourceAck
        0x00, 0x40, // uReceiveWindowSize
        0x18, 0x01, // uFlags: SYNEX, CORRELATION_ID, SYN
        0x11, 0x22, 0x33, 0x44, // snInitialSequenceNumber
        0x04, 0xD0, 0x04, 0xD0, // uUpStreamMtu, uDownStreamMtu
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F,
        0x10, // uCorrelationId
    ];
    expected.extend_from_slice(&[0; 16]); // uReserved
    expected.extend_from_slice(&[0x00, 0x01, 0x01, 0x01]); // uSynExFlags, uUdpVer
    for group in 0..8u8 {
        let base = group * 4;
        expected.extend_from_slice(&[base + 3, base + 2, base + 1, base]);
    }
    expected.resize(1232, 0);

    assert_eq!(syn, expected);
    assert!(matches!(decode_packet(&mut syn), Ok(RawUdpPacket::Handshake(_))));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §UDP handshake
#[test]
fn server_syn_ack_layout_and_check() {
    let syn_ack = encode_handshake(&server_syn_ack(SERVER_ISN, CLIENT_ISN)).unwrap();

    let mut expected = vec![
        0x11, 0x22, 0x33, 0x44, // snSourceAck
        0x00, 0x40, // uReceiveWindowSize
        0x10, 0x05, // uFlags: SYNEX, ACK, SYN
        0xAA, 0xBB, 0xCC, 0xDD, // snInitialSequenceNumber
        0x04, 0xD0, 0x04, 0xD0, // uUpStreamMtu, uDownStreamMtu
        0x00, 0x01, 0x01, 0x01, // uSynExFlags, uUdpVer
    ];
    expected.resize(1232, 0);
    assert_eq!(syn_ack, expected);

    let mut received = syn_ack;
    let RawUdpPacket::Handshake(handshake) = decode_packet(&mut received).unwrap() else {
        panic!("a SYN+ACK is a handshake packet");
    };
    assert_eq!(
        check_syn_ack(handshake, CLIENT_ISN),
        Ok(SynAck {
            initial_sequence_number: SERVER_ISN,
            mtu: 1232,
        })
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §UDP handshake
#[test]
fn syn_ack_for_another_syn_is_dropped() {
    let syn_ack = encode_handshake(&server_syn_ack(SERVER_ISN, CLIENT_ISN + 1)).unwrap();
    assert_eq!(
        check_syn_ack(&syn_ack, CLIENT_ISN),
        Err(RawUdpError::SpuriousSynAck {
            acknowledged: CLIENT_ISN + 1
        })
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §UDP handshake
#[test]
fn syn_ack_with_another_version_is_rejected() {
    let mut syn_ack = encode_handshake(&server_syn_ack(SERVER_ISN, CLIENT_ISN)).unwrap();
    syn_ack[18..20].copy_from_slice(&[0x00, 0x02]);
    assert_eq!(
        check_syn_ack(&syn_ack, CLIENT_ISN),
        Err(RawUdpError::UnsupportedVersion { version: Some(2) })
    );
}
