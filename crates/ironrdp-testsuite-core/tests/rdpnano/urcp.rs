use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::fec::{FecSymbolHeader, FecSymbolId, SYMBOL_SIZE};
use ironrdp_rdpnano::rate_controller::{RateControlError, RateController, RateControllerConfig};
use ironrdp_rdpnano::signaling::{
    ICE_MESSAGE_SESSION_DESCRIPTION, IceInfoPdu, RendezvousOpen, SideTransportConfigPdu, SidebandSource, SidebandType,
};
use ironrdp_rdpnano::urcp::{
    AckVectorEntry, AckVectorPayload, DelayAckInfoPayload, FecAck, FecAckInfo, FecGap, UrcpAck, UrcpPacket,
    unwrap_sequence_number,
};
use proptest::prelude::*;
use rstest::rstest;

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP header
#[test]
fn urcp_header_orders_every_field_like_the_client() {
    let bytes = [
        0x55, 0xD5, // flags: ACK, DATA, AOA, OVERHEADSIZE, DELAYACKINFO, FEC-ACK; log window 13
        0x34, 0x12, // ACK: sequence number
        0x03, 0x02, 0x01, // receivedTs
        0x07, // sendAckTimeGap
        0x21, // one delayed ACK, scale 2
        0x09, // delta
        0x2A, // overhead size
        0x10, // FEC-ACK: ack of ack only
        0x05, 0x00, // acked FEC ACK index
        0x04, 0x14, 0x00, // delay ACK info: 4 acks, 20 ms
        0x00, 0x10, // ack of acks
        0x01, 0x10, // data sequence number
        0xAA, 0xBB, // payload
    ];
    let packet = UrcpPacket {
        log_window_size: 13,
        ack: Some(UrcpAck {
            sequence_number: 0x1234,
            received_ts: 0x01_0203,
            send_ack_time_gap_ms: 7,
            delay_time_scale: 2,
            delay_deltas: vec![9],
        }),
        overhead_size: Some(42),
        fec_ack: Some(FecAck {
            truncated: false,
            ack: None,
            acked_ack_index: Some(5),
        }),
        delay_ack_info: Some(DelayAckInfoPayload {
            max_delayed_acks: 4,
            delayed_ack_timeout_ms: 20,
        }),
        ack_of_acks: Some(0x1000),
        data_sequence_number: Some(0x1001),
        ack_vector: None,
        payload: vec![0xAA, 0xBB],
    };

    assert_eq!(decode::<UrcpPacket>(&bytes).unwrap(), packet);
    assert_eq!(encode_vec(&packet).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP header (acknowledgement vector)
#[test]
fn urcp_ack_vector_packet_round_trips() {
    let bytes = [
        0x08, 0xC0, // flags: ACKVEC; log window 12
        0x0A, 0x00, // base
        0x82, // two coded bytes, timestamp present
        0x01, 0x02, 0x03, // timestamp
        0x04, // gap
        0x05, // bitmap: base and base+2
        0xC9, // run: 9 received
    ];
    let packet = UrcpPacket {
        ack_vector: Some(AckVectorPayload {
            base_seq_num: 10,
            timestamp: Some(0x03_0201),
            send_ack_time_gap_ms: Some(4),
            entries: vec![
                AckVectorEntry::StateMap { bitmap: 0x05 },
                AckVectorEntry::RunLength {
                    received: true,
                    length: 9,
                },
            ],
        }),
        ..UrcpPacket::new(12)
    };

    assert_eq!(decode::<UrcpPacket>(&bytes).unwrap(), packet);
    assert_eq!(encode_vec(&packet).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP header
#[rstest]
#[case::ack_and_ack_vector(&[0x09, 0xC0])]
#[case::unknown_flag(&[0x02, 0xC0])]
#[case::payload_without_data(&[0x00, 0xC0, 0xFF])]
#[case::gaps_without_fec_ack(&[0x00, 0xC4, 0x01])]
fn urcp_rejects_malformed_headers(#[case] bytes: &[u8]) {
    assert!(decode::<UrcpPacket>(bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP header (FEC acknowledgement)
#[test]
fn fec_ack_with_gaps_round_trips() {
    let bytes = [
        0xB2, // truncated, FEC ack, ack of ack, two gaps
        0x02, 0x00, // ack index
        0x40, 0x00, // frame ID
        0x64, // received percent
        0x50, // source ESI percent
        0x01, 0x7F, // gap: offset 1, missing 63, round 1
        0x03, 0x82, // gap: offset 3, missing 2, round 2
        0x01, 0x00, // acked FEC ACK index
    ];
    let fec_ack = FecAck {
        truncated: true,
        ack: Some(FecAckInfo {
            ack_index: 2,
            frame_id: 0x40,
            received_percent: 100,
            source_esi_percent: 80,
            gaps: vec![
                FecGap {
                    frame_offset: 1,
                    missing: 63,
                    round: 1,
                },
                FecGap {
                    frame_offset: 3,
                    missing: 2,
                    round: 2,
                },
            ],
        }),
        acked_ack_index: Some(1),
    };

    assert_eq!(decode::<FecAck>(&bytes).unwrap(), fec_ack);
    assert_eq!(encode_vec(&fec_ack).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FEC symbol header
#[rstest]
#[case::source(FecSymbolId::Source { esi: 5 }, [0x05, 0x00], 5)]
#[case::repair(FecSymbolId::Repair { round: 1, index: 3 }, [0x03, 0x88], 7)]
fn fec_symbol_header_round_trips(#[case] symbol: FecSymbolId, #[case] wire: [u8; 2], #[case] esi: u32) {
    let header = FecSymbolHeader {
        last_symbol_size: 100,
        frame_id: 9,
        source_symbol_count: 4,
        symbol,
    };
    let mut bytes = vec![0x64, 0x00, 0x09, 0x00, 0x04, 0x00, wire[0], wire[1]];
    assert_eq!(encode_vec(&header).unwrap(), bytes);
    bytes.resize(8 + SYMBOL_SIZE, 0);

    let decoded = decode::<FecSymbolHeader>(&bytes).unwrap();
    assert_eq!(decoded, header);
    assert_eq!(decoded.symbol.esi(decoded.source_symbol_count), esi);
    assert_eq!(decoded.frame_size(), 3 * SYMBOL_SIZE + 100);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FEC symbol header
#[rstest]
#[case::short_symbol(&[0x64, 0x00, 0x09, 0x00, 0x04, 0x00, 0x05, 0x00, 0x00])]
#[case::zero_last_symbol(&[0x00; 8 + SYMBOL_SIZE])]
fn fec_symbol_header_rejects_invalid_symbols(#[case] bytes: &[u8]) {
    assert!(decode::<FecSymbolHeader>(bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP reliability
#[rstest]
#[case::same_window(0x0005, 0x0003, 0x0005)]
#[case::forward_wrap(0x0002, 0x1_FFF0, 0x2_0002)]
#[case::backward_wrap(0xFFF0, 0x2_0002, 0x1_FFF0)]
fn sequence_numbers_unwrap_to_the_nearest_value(#[case] low: u16, #[case] reference: u64, #[case] expected: u64) {
    assert_eq!(unwrap_sequence_number(low, reference), expected);
}

fn data_sequence(packet: &[u8]) -> Option<u16> {
    decode::<UrcpPacket>(packet).unwrap().data_sequence_number
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // oracle: property round-trip (every payload arrives once, in a lossless exchange)
    #[test]
    fn rate_controllers_deliver_every_payload_once(
        payloads in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..1000), 1..16),
    ) {
        let mut client = RateController::new(RateControllerConfig::client());
        let mut server = RateController::new(RateControllerConfig::server());

        for payload in &payloads {
            client.send(payload.clone(), true);
        }
        let mut delivered = Vec::new();
        for now in 0..50 {
            while let Some(packet) = client.poll_transmit(now) {
                if let Some(payload) = server.handle_packet(now, &packet).unwrap() {
                    delivered.push(payload);
                }
            }
            while let Some(packet) = server.poll_transmit(now) {
                prop_assert!(client.handle_packet(now, &packet).unwrap().is_none());
            }
        }
        prop_assert_eq!(delivered, payloads);
    }
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP reliability (first sequence number 2; an in-order ACK once more than maxDelayedAcks + 1 packets wait)
#[test]
fn rate_controllers_deliver_and_acknowledge() {
    let mut client = RateController::new(RateControllerConfig::client());
    let mut server = RateController::new(RateControllerConfig::server());

    for index in 0..5u8 {
        client.send(vec![index], true);
    }
    let mut delivered = Vec::new();
    while let Some(packet) = client.poll_transmit(0) {
        if let Some(payload) = server.handle_packet(1, &packet).unwrap() {
            delivered.push(payload);
        }
    }
    assert_eq!(delivered, (0..5u8).map(|index| vec![index]).collect::<Vec<_>>());
    assert_eq!(client.in_flight(), 5);

    // The out-of-window data makes the server answer at once.
    let ack = server.poll_transmit(1).expect("an acknowledgement");
    let decoded = decode::<UrcpPacket>(&ack).unwrap();
    assert_eq!(decoded.ack.unwrap().sequence_number, 6);
    assert!(client.handle_packet(2, &ack).unwrap().is_none());
    assert!(client.is_idle());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP reliability
#[test]
fn a_lost_packet_is_resent_under_a_new_sequence_number_and_skipped_with_an_ack_of_acks() {
    let mut client = RateController::new(RateControllerConfig::client());
    let mut server = RateController::new(RateControllerConfig::server());

    client.send(b"lost".to_vec(), true);
    let lost = client.poll_transmit(0).unwrap();
    assert_eq!(data_sequence(&lost), Some(2));

    // No acknowledgement: the 500 ms first timeout expires.
    assert_eq!(client.poll_timeout(), Some(500));
    client.handle_timeout(500).unwrap();
    let resent = client.poll_transmit(500).unwrap();
    let decoded = decode::<UrcpPacket>(&resent).unwrap();
    assert_eq!(decoded.data_sequence_number, Some(3));
    assert_eq!(decoded.ack_of_acks, Some(3));
    assert_eq!(decoded.payload, b"lost");

    assert_eq!(server.handle_packet(501, &resent).unwrap(), Some(b"lost".to_vec()));
    let ack = decode::<UrcpPacket>(&server.poll_transmit(530).unwrap()).unwrap();
    assert_eq!(ack.ack.unwrap().sequence_number, 3);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP reliability
#[test]
fn an_ack_vector_reporting_a_gap_triggers_retransmission_after_the_nack_delay() {
    let mut client = RateController::new(RateControllerConfig::client());
    let mut server = RateController::new(RateControllerConfig::server());

    for index in 0..10u8 {
        client.send(vec![index], true);
    }
    let packets: Vec<_> = core::iter::from_fn(|| client.poll_transmit(0)).collect();
    assert_eq!(packets.len(), 10);
    for packet in &packets[1..] {
        server.handle_packet(1, packet).unwrap();
    }
    let vector = server.poll_transmit(1).unwrap();
    assert!(decode::<UrcpPacket>(&vector).unwrap().ack_vector.is_some());

    client.handle_packet(2, &vector).unwrap();
    assert_eq!(client.in_flight(), 1, "everything but the first packet is acknowledged");
    assert!(
        client.poll_transmit(2).is_none(),
        "the loss is confirmed only after 5 ms"
    );

    client.handle_packet(8, &vector).unwrap();
    let resent = decode::<UrcpPacket>(&client.poll_transmit(8).unwrap()).unwrap();
    assert_eq!(resent.payload, vec![0]);
    assert_eq!(resent.data_sequence_number, Some(12));

    assert_eq!(
        server.handle_packet(9, &encode_vec(&resent).unwrap()).unwrap(),
        Some(vec![0])
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP reliability
#[test]
fn the_retry_limit_fails_the_controller() {
    let config = RateControllerConfig {
        max_retransmissions: 2,
        ..RateControllerConfig::client()
    };
    let mut client = RateController::new(config);
    client.send(vec![1], true);

    let mut now = 0;
    client.poll_transmit(now).unwrap();
    for _ in 0..2 {
        now = client.poll_timeout().unwrap();
        client.handle_timeout(now).unwrap();
        client.poll_transmit(now).unwrap();
    }
    now = client.poll_timeout().unwrap();
    assert!(matches!(
        client.handle_timeout(now),
        Err(RateControlError::RetryLimitExceeded)
    ));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §URCP reliability
#[test]
fn the_receive_window_stops_reliable_packets_two_short_of_full() {
    let config = RateControllerConfig {
        log_window_size: 3,
        ..RateControllerConfig::client()
    };
    let mut client = RateController::new(config);
    for index in 0..10u8 {
        client.send(vec![index], true);
    }
    let sent = core::iter::from_fn(|| client.poll_transmit(0)).count();
    // A window of 8 leaves 6 sequence numbers; the span counts the next one.
    assert_eq!(sent, 5);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Side transport signaling
#[test]
fn ice_info_pdu_round_trips() {
    let bytes = [
        0x15, 0x00, 0x00, 0x00, // type 21, reserved
        0x00, 0x01, 0x00, 0x00, // sideband type: ICE session description, epoch 1
        0x01, 0x00, // version
        0x02, 0x00, // length
        b'{', b'}',
    ];
    let pdu = IceInfoPdu {
        sideband_type: SidebandType::new(SidebandSource::Ice, ICE_MESSAGE_SESSION_DESCRIPTION, 1),
        data: b"{}".to_vec(),
    };

    assert_eq!(decode::<IceInfoPdu>(&bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
    assert_eq!(pdu.sideband_type.epoch(), 1);
    assert_eq!(pdu.sideband_type.source(), SidebandSource::Ice);
}

// oracle: mutant an empty sideband message decoded from a 13-byte PDU, which encodes to 12 bytes that do not decode
#[test]
fn ice_info_pdu_without_a_message_is_refused() {
    let bytes = [
        0x15, 0x00, 0x00, 0x00, // type 21, reserved
        0x00, 0x01, 0x00, 0x00, // sideband type
        0x01, 0x00, // version
        0x00, 0x00, // length
        0x00, // trailing byte
    ];
    let pdu = IceInfoPdu {
        sideband_type: SidebandType::new(SidebandSource::Ice, ICE_MESSAGE_SESSION_DESCRIPTION, 1),
        data: Vec::new(),
    };

    assert!(decode::<IceInfoPdu>(&bytes).is_err());
    assert!(encode_vec(&pdu).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Side transport signaling
#[rstest]
#[case::smiles(0x0000_00F3, SidebandSource::Smiles, 3)]
#[case::other(0x0000_0251, SidebandSource::Other(5), 1)]
fn sideband_types_split_into_source_and_message(
    #[case] value: u32,
    #[case] source: SidebandSource,
    #[case] message: u8,
) {
    let sideband_type = SidebandType(value);
    assert_eq!(sideband_type.source(), source);
    assert_eq!(sideband_type.message(), message);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Side transport signaling
#[rstest]
#[case::too_short(&[0x15, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00])]
#[case::version_2(&[0x15, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0x00, 0x41])]
#[case::truncated_json(&[0x15, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x05, 0x00, 0x41])]
fn ice_info_pdu_rejects_what_the_client_rejects(#[case] bytes: &[u8]) {
    assert!(decode::<IceInfoPdu>(bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Side transport signaling
#[test]
fn side_transport_config_pdu_round_trips() {
    let bytes = [
        0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // type 22, unrecovered bytes
        0x01, 0x00, 0x01, 0x00, // version, count
        0x10, 0x27, 0x64, 0x00, // entry
    ];
    let pdu = SideTransportConfigPdu {
        at2: [0; 6],
        entries: vec![0x0064_2710],
    };

    assert_eq!(decode::<SideTransportConfigPdu>(&bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rendezvous link
#[rstest]
#[case::client(RendezvousOpen::ClientRequest, [0xFA, 0x67, 0xA8, 0x34, 0x01, 0x00])]
#[case::server(RendezvousOpen::ServerResponse, [0xFA, 0x67, 0xA8, 0x34, 0x02, 0x00])]
fn rendezvous_handshake_round_trips(#[case] step: RendezvousOpen, #[case] bytes: [u8; 6]) {
    assert_eq!(encode_vec(&step).unwrap(), bytes);
    assert_eq!(decode::<RendezvousOpen>(&bytes).unwrap(), step);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rendezvous link
#[test]
fn rendezvous_handshake_rejects_a_wrong_magic_word() {
    assert!(decode::<RendezvousOpen>(&[0xFB, 0x67, 0xA8, 0x34, 0x01, 0x00]).is_err());
}
