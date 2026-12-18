use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::DeliveryMode;
use ironrdp_rdpnano::fin::{FinKind, FinPdu, SECURITY_COOKIE_HASH_SIZE};
use ironrdp_rdpnano::sequencer::{ReorderError, SequencerReceiver, SequencerSender};
use ironrdp_rdpnano::stream_header::{IntegrityError, StreamIntegrityHeader, checksum};
use proptest::prelude::*;

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FIN packets
#[test]
fn fin_packet_is_42_bytes_with_a_little_endian_magic_word() {
    let pdu = FinPdu::new(0x0102_0304_0506_0708, FinKind::FinAck);

    let bytes = encode_vec(&pdu).unwrap();

    let mut expected = vec![
        0x01, // version
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // magicWord
        0x02, // finFlag: FIN-ACK
    ];
    expected.extend_from_slice(&[0; SECURITY_COOKIE_HASH_SIZE]);
    assert_eq!(bytes, expected);
    assert_eq!(decode::<FinPdu>(&bytes).unwrap(), pdu);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FIN packets
#[test]
fn fin_packet_rejects_an_unknown_type_and_a_short_buffer() {
    let mut bytes = encode_vec(&FinPdu::new(1, FinKind::Fin)).unwrap();
    assert!(decode::<FinPdu>(&bytes[..41]).is_err());
    bytes[9] = 4;
    assert!(decode::<FinPdu>(&bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FIN packets
#[test]
fn fin_handshake_answers_each_step() {
    assert_eq!(FinKind::Fin.reply(), Some(FinKind::FinAck));
    assert_eq!(FinKind::FinAck.reply(), Some(FinKind::AckFinAck));
    assert_eq!(FinKind::AckFinAck.reply(), None);
}

// oracle: spec RFC 1071 §3 (the example words 0001 f203 f4f5 f6f7 sum to ddf2, complement 220d)
#[test]
fn integrity_checksum_is_the_internet_checksum() {
    assert_eq!(checksum(&[0x00, 0x01, 0xF2, 0x03, 0xF4, 0xF5, 0xF6, 0xF7]), 0x220D);
    // An odd trailing byte is the high byte of a zero-padded word.
    assert_eq!(checksum(&[0x12]), !0x1200);
    assert_eq!(checksum(&[]), 0xFFFF);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Stream integrity header
#[test]
fn integrity_header_layout_and_extension_skip() {
    let bytes = [
        0x03, 0x00, // codedLength
        0x34, 0x12, // checksum
        0x02, // extensionLength
        0xAA, 0xBB, // extension
    ];

    let header: StreamIntegrityHeader = decode(&bytes).unwrap();

    assert_eq!(header.coded_length, 3);
    assert_eq!(header.checksum, 0x1234);
    assert_eq!(header.extension, [0xAA, 0xBB]);
    assert_eq!(encode_vec(&header).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Stream integrity header
#[test]
fn integrity_check_trims_and_rejects() {
    let packet = [0x00, 0x07, b'a', b'b', b'c'];
    let header = StreamIntegrityHeader::for_packet(&packet).unwrap();
    assert_eq!(header.coded_length, 3);

    let mut longer = packet.to_vec();
    longer.push(0xFF);
    assert_eq!(header.verify(&longer).unwrap(), packet);
    assert_eq!(header.verify(&packet[..4]), Err(IntegrityError::Truncated));

    let mut corrupted = packet;
    corrupted[4] = b'x';
    assert!(matches!(
        header.verify(&corrupted),
        Err(IntegrityError::ChecksumMismatch { .. })
    ));
}

// oracle: mutant a packet delivered before the packet it depends on
#[test]
fn receiver_holds_guaranteed_packets_until_their_dependency_arrives() {
    let mut sender = SequencerSender::new();
    let first = sender.next(DeliveryMode::Guaranteed);
    let second = sender.next(DeliveryMode::Guaranteed);
    let third = sender.next(DeliveryMode::Guaranteed);
    let mut receiver = SequencerReceiver::new(1024, 16);

    assert!(receiver.receive(third.0, &third.1, 'c').unwrap().is_empty());
    assert!(receiver.receive(second.0, &second.1, 'b').unwrap().is_empty());
    assert_eq!(receiver.waiting(), 2);

    let ready = receiver.receive(first.0, &first.1, 'a').unwrap();

    assert_eq!(ready, [(0, 'a'), (1, 'b'), (2, 'c')]);
    assert_eq!(receiver.waiting(), 0);
    assert_eq!(receiver.receive(second.0, &second.1, 'b'), Err(ReorderError::Duplicate));
}

// oracle: mutant a duplicate of a packet that waits for its dependency is held a second time and delivered twice
#[test]
fn receiver_refuses_a_duplicate_of_a_waiting_packet() {
    let mut sender = SequencerSender::new();
    let first = sender.next(DeliveryMode::Guaranteed);
    let second = sender.next(DeliveryMode::Guaranteed);
    let mut receiver = SequencerReceiver::new(1024, 16);

    assert!(receiver.receive(second.0, &second.1, 'b').unwrap().is_empty());
    assert_eq!(receiver.receive(second.0, &second.1, 'b'), Err(ReorderError::Duplicate));
    assert_eq!(receiver.waiting(), 1);

    let ready = receiver.receive(first.0, &first.1, 'a').unwrap();

    assert_eq!(ready, [(0, 'a'), (1, 'b')]);
    assert_eq!(receiver.waiting(), 0);
}

// oracle: mutant a best-effort packet sent without a dependency on the last fence
#[test]
fn best_effort_packets_wait_only_for_the_last_fence() {
    let mut sender = SequencerSender::new();
    let fence = sender.next(DeliveryMode::GuaranteedFence);
    let guaranteed = sender.next(DeliveryMode::Guaranteed);
    let best_effort = sender.next(DeliveryMode::BestEffort);
    let mut receiver = SequencerReceiver::new(1024, 16);

    assert!(receiver.receive(best_effort.0, &best_effort.1, 'e').unwrap().is_empty());
    assert!(receiver.receive(guaranteed.0, &guaranteed.1, 'g').unwrap().is_empty());

    let ready = receiver.receive(fence.0, &fence.1, 'f').unwrap();

    // Both depend on the fence; the guaranteed packet does not hold back the best-effort one.
    assert_eq!(ready.len(), 3);
    assert_eq!(ready[0], (0, 'f'));
}

// oracle: mutant one packet more than the bound held while waiting for its dependency
#[test]
fn receiver_bounds_the_waiting_packets() {
    let mut sender = SequencerSender::new();
    let _lost = sender.next(DeliveryMode::Guaranteed);
    let mut receiver = SequencerReceiver::new(1024, 1);
    let second = sender.next(DeliveryMode::Guaranteed);
    let third = sender.next(DeliveryMode::Guaranteed);

    receiver.receive(second.0, &second.1, ()).unwrap();

    assert_eq!(receiver.receive(third.0, &third.1, ()), Err(ReorderError::Overflow));
}

// oracle: mutant an RTP sequence number extended without crossing the 16-bit wrap
#[test]
fn rtp_sequence_numbers_extend_across_the_16_bit_wrap() {
    let mut sender = SequencerSender::new();
    let mut receiver = SequencerReceiver::new(1024, 16);
    for _ in 0..0xFFFF {
        let (sequence, header) = sender.next(DeliveryMode::BestEffort);
        receiver.receive(sequence, &header, ()).unwrap();
    }

    assert_eq!(receiver.extend_sequence(0xFFFF), 0xFFFF);
    assert_eq!(receiver.extend_sequence(0x0001), 0x1_0001);
    assert_eq!(receiver.extend_sequence(0xFFF0), 0xFFF0);
}

proptest! {
    // oracle: property round-trip (any arrival order of guaranteed packets delivers them in sending order)
    #[test]
    fn guaranteed_packets_are_delivered_in_order(order in Just((0u64..32).collect::<Vec<_>>()).prop_shuffle()) {
        let mut sender = SequencerSender::new();
        let packets: Vec<_> = core::iter::repeat_with(|| sender.next(DeliveryMode::Guaranteed)).take(32).collect();
        let mut receiver = SequencerReceiver::new(1024, 64);
        let mut delivered = Vec::new();

        for index in order {
            let (sequence, header) = packets[usize::try_from(index).unwrap()];
            delivered.extend(receiver.receive(sequence, &header, sequence).unwrap().into_iter().map(|(_, value)| value));
        }

        prop_assert_eq!(delivered, (0u64..32).collect::<Vec<_>>());
    }
}
