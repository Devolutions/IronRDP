use ironrdp_directstream::rtp::{H264Depacketizer, MAX_ACCESS_UNIT, RtpPacket};

fn rtp(seq: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, (u8::from(marker) << 7) | 122];
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&0x1234_5678u32.to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

// oracle: spec RFC 3550 §5.1
#[test]
fn rtp_header_extension_csrc_and_padding_are_skipped() {
    let mut packet = vec![0xB1, 0x7A, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
    packet.extend_from_slice(&[9, 9, 9, 9]); // one CSRC
    packet.extend_from_slice(&[0xBE, 0xDE, 0, 1, 1, 2, 3, 4]); // one-word extension
    packet.extend_from_slice(b"\x41data");
    packet.extend_from_slice(&[0, 0, 3]); // three bytes of padding
    let parsed = RtpPacket::parse(&packet).expect("rtp");
    assert_eq!(parsed.payload, b"\x41data");
    assert_eq!(parsed.header.payload_type, 122);
    assert_eq!(parsed.header.sequence_number, 1);
    assert!(RtpPacket::parse(&[0x40; 12]).is_none());
}

fn push(depacketizer: &mut H264Depacketizer, packet: &[u8]) -> Vec<ironrdp_directstream::rtp::AccessUnit> {
    depacketizer.push(&RtpPacket::parse(packet).expect("rtp"))
}

// oracle: spec RFC 6184 §5
#[test]
fn h264_single_stap_a_and_fu_a_reassemble_into_annex_b() {
    let mut depacketizer = H264Depacketizer::new();
    let sps = [0x67, 1, 2];
    let pps = [0x68, 3];
    let mut stap = vec![0x78];
    for nal in [&sps[..], &pps[..]] {
        stap.extend_from_slice(&u16::try_from(nal.len()).expect("len").to_be_bytes());
        stap.extend_from_slice(nal);
    }
    // An SVC prefix NAL unit, which the depacketizer drops.
    assert!(push(&mut depacketizer, &rtp(10, 3000, false, &[0x6E, 0xAA])).is_empty());
    assert!(push(&mut depacketizer, &rtp(11, 3000, false, &stap)).is_empty());
    // IDR slice split in three FU-A fragments.
    assert!(push(&mut depacketizer, &rtp(12, 3000, false, &[0x7C, 0x85, 0xA0])).is_empty());
    assert!(push(&mut depacketizer, &rtp(13, 3000, false, &[0x7C, 0x05, 0xA1])).is_empty());
    let units = push(&mut depacketizer, &rtp(14, 3000, true, &[0x7C, 0x45, 0xA2]));
    assert_eq!(units.len(), 1);
    assert!(units[0].is_keyframe);
    assert_eq!(units[0].timestamp, 3000);
    assert_eq!(
        units[0].data,
        [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 0xA0, 0xA1, 0xA2
        ]
    );

    // A single NAL unit packet without the marker completes when the timestamp changes.
    assert!(push(&mut depacketizer, &rtp(15, 6000, false, &[0x41, 7])).is_empty());
    let units = push(&mut depacketizer, &rtp(16, 9000, true, &[0x41, 8]));
    assert_eq!(units.len(), 2);
    assert_eq!(units[0].data, [0, 0, 0, 1, 0x41, 7]);
    assert!(!units[0].is_keyframe);
    assert_eq!(units[1].timestamp, 9000);
}

// oracle: spec RFC 6184 §5.8
#[test]
fn h264_loss_drops_the_affected_access_unit_only() {
    let mut depacketizer = H264Depacketizer::new();
    assert!(push(&mut depacketizer, &rtp(1, 3000, false, &[0x7C, 0x85, 1])).is_empty());
    // Packet 2 (the middle fragment) is lost.
    assert!(push(&mut depacketizer, &rtp(3, 3000, true, &[0x7C, 0x45, 3])).is_empty());
    let units = push(&mut depacketizer, &rtp(4, 6000, true, &[0x41, 4]));
    assert_eq!(units.len(), 1);
    assert_eq!(units[0].data, [0, 0, 0, 1, 0x41, 4]);
}

// oracle: mutant H.264 depacketizer buffering an access unit without a byte budget
#[test]
fn h264_access_unit_over_the_budget_is_dropped_up_to_its_end() {
    let slice: Vec<u8> = core::iter::once(0x41)
        .chain(core::iter::repeat_n(0xAB, 60_000))
        .collect();
    let packets_over_budget = u16::try_from(MAX_ACCESS_UNIT / slice.len() + 2).expect("small");

    // Single NAL unit packets of one timestamp that never set the marker bit.
    let mut depacketizer = H264Depacketizer::new();
    for seq in 0..packets_over_budget {
        assert!(push(&mut depacketizer, &rtp(seq, 3000, false, &slice)).is_empty());
        assert!(depacketizer.buffered_len() <= MAX_ACCESS_UNIT, "packet {seq}");
    }
    assert!(push(&mut depacketizer, &rtp(packets_over_budget, 3000, true, &slice)).is_empty());
    let units = push(&mut depacketizer, &rtp(packets_over_budget + 1, 6000, true, &[0x41, 1]));
    assert_eq!(units.len(), 1, "the next access unit is delivered");
    assert_eq!(units[0].data, [0, 0, 0, 1, 0x41, 1]);

    // FU-A fragments of one NAL unit that never set the end bit.
    let mut depacketizer = H264Depacketizer::new();
    let mut start = vec![0x7C, 0x81];
    start.extend_from_slice(&slice[1..]);
    let mut middle = vec![0x7C, 0x01];
    middle.extend_from_slice(&slice[1..]);
    assert!(push(&mut depacketizer, &rtp(0, 3000, false, &start)).is_empty());
    for seq in 1..packets_over_budget {
        assert!(push(&mut depacketizer, &rtp(seq, 3000, false, &middle)).is_empty());
        assert!(depacketizer.buffered_len() <= MAX_ACCESS_UNIT, "packet {seq}");
    }
    let units = push(&mut depacketizer, &rtp(packets_over_budget, 6000, true, &[0x41, 2]));
    assert_eq!(units.len(), 1, "the next access unit is delivered");
    assert_eq!(units[0].data, [0, 0, 0, 1, 0x41, 2]);
}
