use core::time::Duration;
use std::time::Instant;

use ironrdp_directstream::sdp::{DataProtocol, DataProtocols};
use ironrdp_directstream::srtp::{
    DtlsSide, SrtcpReceiver, SrtcpSender, SrtpError, SrtpProfile, SrtpReceiver, SrtpSender,
};
use ironrdp_directstream::xdata::{
    DataDepacketizer, DataPacketHeader, DataPacketizer, Depacketized, GenericNack, MAX_CHUNK, MAX_CHUNKS,
    ReceiverConfig, RtpDataReceiver, RtpDataSender, SenderConfig, XDataError, is_data_rtp, is_rtcp,
};

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).expect("ASCII"), 16).expect("hex"))
        .collect()
}

const DATA_SSRC: u32 = 0x1111_1111;
const RTX_SSRC: u32 = 0x2222_2222;
const RECEIVER_SSRC: u32 = 0x3333_3333;

fn sender(initial_sequence: u16) -> RtpDataSender {
    RtpDataSender::new(SenderConfig {
        ssrc: DATA_SSRC,
        rtx_ssrc: RTX_SSRC,
        data_id: 0,
        initial_sequence,
        initial_rtx_sequence: 500,
        history: 64,
    })
    .expect("sender")
}

fn receiver() -> RtpDataReceiver {
    let mut config = ReceiverConfig::new(RECEIVER_SSRC);
    config.give_up_after = Duration::from_secs(1);
    RtpDataReceiver::new(config)
}

fn message(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| seed.wrapping_add(u8::try_from(index % 251).expect("small")))
        .collect()
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn data_packet_header_layout() {
    let header = DataPacketHeader {
        first: true,
        data_id: 5,
        sequence: 0x0102,
        chunk_count: 3,
        extensions: Vec::new(),
    };
    let mut out = Vec::new();
    header.encode(&mut out).expect("encode");
    assert_eq!(out, [0x85, 0x01, 0x02, 0x02, 0x01, 0x00]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn data_packet_header_skips_extension_words() {
    let packet = hex("05 0007 00 09 02 0000000a 0000000b ee");
    let (header, offset) = DataPacketHeader::decode(&packet).expect("decode");
    assert!(!header.first);
    assert_eq!(header.data_id, 5);
    assert_eq!(header.sequence, 7);
    assert_eq!(header.chunk_count, 1);
    assert_eq!(header.extensions, [10, 11]);
    assert_eq!(&packet[offset..], [0xEE]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn data_packet_without_payload_is_rejected() {
    assert_eq!(
        DataPacketHeader::decode(&[0x80, 0, 0, 0, 1, 0]),
        Err(XDataError::Truncated)
    );
    // Byte 4 puts the payload past the end.
    assert_eq!(
        DataPacketHeader::decode(&[0x80, 0, 0, 0, 5, 1, 0, 0, 0, 0]),
        Err(XDataError::Truncated)
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn packetizer_cuts_messages_into_1200_byte_packets() {
    let mut packetizer = DataPacketizer::new(1).expect("packetizer");
    let first = message(2 * 1194 + 1, 0);
    let packets = packetizer.packetize(&first).expect("packetize");
    assert_eq!(packets.iter().map(Vec::len).collect::<Vec<_>>(), [1200, 1200, 7]);
    assert_eq!(packets[0][..6], [0x81, 0x00, 0x00, 0x02, 0x01, 0x00]);
    assert_eq!(packets[1][..6], [0x01, 0x00, 0x01, 0x02, 0x01, 0x00]);
    assert_eq!(packets[2][..6], [0x01, 0x00, 0x02, 0x02, 0x01, 0x00]);
    assert_eq!(packets[2][6], first[2 * 1194]);

    // The sequence number runs on across messages.
    let next = packetizer.packetize(b"x").expect("packetize");
    assert_eq!(next, [[0x81, 0x00, 0x03, 0x00, 0x01, 0x00, b'x']]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn packetizer_refuses_empty_and_oversized_messages() {
    let mut packetizer = DataPacketizer::new(0).expect("packetizer");
    assert_eq!(packetizer.packetize(&[]), Err(XDataError::EmptyMessage));
    let largest = vec![0; MAX_CHUNKS * MAX_CHUNK];
    assert_eq!(packetizer.packetize(&largest).expect("largest").len(), 256);
    let too_large = vec![0; MAX_CHUNKS * MAX_CHUNK + 1];
    assert_eq!(
        packetizer.packetize(&too_large),
        Err(XDataError::MessageTooLarge(too_large.len()))
    );
    assert_eq!(DataPacketizer::new(64).err(), Some(XDataError::InvalidDataId(64)));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn depacketizer_drops_a_message_with_a_gap_until_the_next_first_chunk() {
    let mut packetizer = DataPacketizer::new(0).expect("packetizer");
    let whole = message(3 * MAX_CHUNK, 1);
    let packets = packetizer.packetize(&whole).expect("packetize");
    let broken = packetizer.packetize(&message(3 * MAX_CHUNK, 2)).expect("packetize");
    let single = packetizer.packetize(b"after").expect("packetize");

    let mut depacketizer = DataDepacketizer::new();
    assert_eq!(depacketizer.push(&packets[0]), Ok(Depacketized::Pending));
    assert_eq!(depacketizer.push(&packets[1]), Ok(Depacketized::Pending));
    assert_eq!(depacketizer.push(&packets[2]), Ok(Depacketized::Message(whole)));

    assert_eq!(depacketizer.push(&broken[0]), Ok(Depacketized::Pending));
    assert_eq!(depacketizer.push(&broken[2]), Ok(Depacketized::Lost));
    assert_eq!(depacketizer.push(&broken[1]), Ok(Depacketized::Discarded));
    assert_eq!(
        depacketizer.push(&single[0]),
        Ok(Depacketized::Message(b"after".to_vec()))
    );
}

// oracle: spec RFC 4585 §6.2.1
#[test]
fn generic_nack_layout() {
    let nack = GenericNack {
        sender_ssrc: RECEIVER_SSRC,
        media_ssrc: DATA_SSRC,
        lost: vec![100, 101, 116, 117, 200],
    };
    let (packet, written) = nack.encode();
    assert_eq!(written, 5);
    assert_eq!(
        packet,
        hex("81 cd 0005 33333333 11111111  0064 8001  0075 0000  00c8 0000")
    );
    let decoded = GenericNack::decode(&packet).expect("decode").expect("NACK");
    assert_eq!(decoded, nack);
}

// oracle: spec RFC 4585 §6.1
#[test]
fn other_rtcp_packets_are_not_nacks() {
    // A receiver report with no report blocks.
    assert_eq!(GenericNack::decode(&hex("80 c9 0001 33333333")), Ok(None));
    assert_eq!(
        GenericNack::decode(&hex("81 cd 0005 33333333")),
        Err(XDataError::InvalidNack)
    );
}

// oracle: spec RFC 5761 §4
#[test]
fn rtcp_and_data_rtp_are_told_apart_by_the_second_byte() {
    assert!(is_rtcp(&hex("81 cd 0002")));
    assert!(is_rtcp(&hex("80 c8 0006")));
    assert!(!is_rtcp(&hex("80 7f 0001")));
    assert!(is_data_rtp(&hex("80 7f 0001")));
    assert!(is_data_rtp(&hex("80 fe 0001")));
    assert!(!is_data_rtp(&hex("80 7a 0001")));
}

// oracle: spec RFC 4588 §4; reference Windows App 2.0.1747.0 as recorded in
// crates/ironrdp-directstream/PROTOCOL.md §RTP data mode for the CSRC
#[test]
fn nacked_packets_are_retransmitted_with_their_original_sequence_number() {
    let mut sender = sender(0x1234);
    let packets = sender.send(b"hello", 0x0A0B_0C0D).expect("send");
    assert_eq!(
        packets,
        [hex(
            "81 7f 1234 0a0b0c0d 11111111 11111111  80 0000 00 01 00 68656c6c6f"
        )]
    );

    let (nack, _) = GenericNack {
        sender_ssrc: RECEIVER_SSRC,
        media_ssrc: DATA_SSRC,
        lost: vec![0x1234],
    }
    .encode();
    let retransmissions = sender.handle_rtcp(&nack).expect("NACK");
    assert_eq!(
        retransmissions,
        [hex(
            "81 7e 01f4 0a0b0c0d 22222222 11111111  1234  80 0000 00 01 00 68656c6c6f"
        )]
    );

    // A NACK for another source is not answered.
    let (other, _) = GenericNack {
        sender_ssrc: RECEIVER_SSRC,
        media_ssrc: RTX_SSRC,
        lost: vec![0x1234],
    }
    .encode();
    assert_eq!(sender.handle_rtcp(&other), Ok(Vec::new()));
}

// oracle: spec RFC 4585 §6.2.1; spec RFC 4588 §4
#[test]
fn receiver_asks_for_a_lost_packet_and_resumes_on_its_retransmission() {
    let mut sender = sender(65534);
    let mut receiver = receiver();
    let now = Instant::now();
    let first = message(3 * MAX_CHUNK, 3);
    let second = b"second".to_vec();
    let mut packets = sender.send(&first, 0).expect("send");
    packets.extend(sender.send(&second, 9000).expect("send"));
    assert_eq!(packets.len(), 4);

    // The packet with sequence number 0, after the wrap, is lost.
    let mut delivered = Vec::new();
    for (index, packet) in packets.iter().enumerate() {
        if index != 2 {
            delivered.extend(receiver.receive(packet, now).expect("receive"));
        }
    }
    assert!(delivered.is_empty());
    assert_eq!(receiver.poll_timeout(), Some(now));

    let nack = receiver.handle_timeout(now).expect("timeout").expect("NACK");
    let decoded = GenericNack::decode(&nack).expect("decode").expect("NACK");
    assert_eq!((decoded.sender_ssrc, decoded.media_ssrc), (RECEIVER_SSRC, DATA_SSRC));
    assert_eq!(decoded.lost, [0]);
    // The next request for the same packet waits for the NACK interval.
    assert_eq!(receiver.handle_timeout(now), Ok(None));

    let retransmissions = sender.handle_rtcp(&nack).expect("NACK");
    assert_eq!(retransmissions.len(), 1);
    let messages = receiver.receive(&retransmissions[0], now).expect("receive");
    assert_eq!(messages, [first, second]);
    assert_eq!(receiver.poll_timeout(), None);
    // A late duplicate changes nothing.
    assert_eq!(receiver.receive(&packets[2], now), Ok(Vec::new()));
}

// oracle: mutant receiver that never gives up on a lost packet
#[test]
fn receiver_gives_up_on_a_packet_missing_too_long() {
    let mut sender = sender(10);
    let mut receiver = receiver();
    let now = Instant::now();
    let packets: Vec<Vec<u8>> = (0..3u8)
        .flat_map(|seed| sender.send(&[seed], 0).expect("send"))
        .collect();
    receiver.receive(&packets[0], now).expect("receive");
    receiver.receive(&packets[2], now).expect("receive");
    assert!(receiver.handle_timeout(now).expect("timeout").is_some());
    assert_eq!(
        receiver.handle_timeout(now + Duration::from_secs(1)),
        Err(XDataError::Unrecoverable(11))
    );
}

// oracle: mutant receiver that starts from whatever packet arrives first
#[test]
fn receiver_asks_for_packets_sent_before_the_first_it_sees() {
    let mut sender = sender(300);
    let mut receiver = receiver();
    let now = Instant::now();
    let first = sender.send(b"one", 0).expect("send");
    let second = sender.send(b"two", 0).expect("send");

    assert_eq!(receiver.receive(&second[0], now), Ok(Vec::new()));
    let nack = receiver.handle_timeout(now).expect("timeout").expect("NACK");
    assert_eq!(GenericNack::decode(&nack).expect("decode").expect("NACK").lost, [300]);
    let retransmission = sender.handle_rtcp(&nack).expect("NACK");
    assert_eq!(
        receiver.receive(&retransmission[0], now),
        Ok(vec![b"one".to_vec(), b"two".to_vec()])
    );
    drop(first);
}

// oracle: spec RFC 4588 §4, where a retransmission keeps the original CSRC list, and reference Windows App 2.0.1747.0 as
// recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode, whose data packets carry the sender's SSRC as
// their CSRC
#[test]
fn receiver_without_the_peer_ssrc_asks_for_packets_before_a_first_retransmission() {
    let mut sender = sender(300);
    let mut receiver = receiver();
    let now = Instant::now();
    let first = sender.send(b"one", 0).expect("send");
    let second = sender.send(b"two", 0).expect("send");
    let (nack, _) = GenericNack {
        sender_ssrc: RECEIVER_SSRC,
        media_ssrc: DATA_SSRC,
        lost: vec![301],
    }
    .encode();
    let tail = sender.handle_rtcp(&nack).expect("NACK");

    assert_eq!(receiver.receive(&tail[0], now), Ok(Vec::new()));
    let nack = receiver.handle_timeout(now).expect("timeout").expect("NACK");
    let decoded = GenericNack::decode(&nack).expect("decode").expect("NACK");
    assert_eq!((decoded.media_ssrc, decoded.lost), (DATA_SSRC, vec![300]));
    assert_eq!(
        receiver.receive(&first[0], now),
        Ok(vec![b"one".to_vec(), b"two".to_vec()])
    );
    drop(second);
}

// oracle: mutant receiver whose timeout handler leaves its timers due while the peer's data SSRC is unknown
#[test]
fn receiver_without_any_peer_ssrc_still_gives_up_on_missing_packets() {
    let mut receiver = receiver();
    let now = Instant::now();
    // A retransmission without a CSRC, of a first chunk with data packet sequence number 3, so three packets came
    // before it.
    let retransmission = hex("80 7e 0001 00000000 22222222  0005  80 0003 00 01 00 61");

    assert_eq!(receiver.receive(&retransmission, now), Ok(Vec::new()));
    assert_eq!(receiver.poll_timeout(), Some(now));
    assert_eq!(receiver.handle_timeout(now), Ok(None));
    assert!(
        receiver.poll_timeout().is_some_and(|next| now < next),
        "the handled timer is not due any more"
    );
    assert_eq!(
        receiver.handle_timeout(now + Duration::from_secs(1)),
        Err(XDataError::Unrecoverable(2))
    );
}

// oracle: mutant sender without a tail probe
#[test]
fn tail_probe_reveals_lost_last_packets() {
    let mut sender = sender(0);
    let mut receiver = receiver();
    let now = Instant::now();
    let packets: Vec<Vec<u8>> = [b"a", b"b", b"c"]
        .iter()
        .flat_map(|message| sender.send(*message, 0).expect("send"))
        .collect();
    assert_eq!(receiver.receive(&packets[0], now), Ok(vec![b"a".to_vec()]));
    assert_eq!(receiver.poll_timeout(), None);

    let probe = sender.probe_tail().expect("probe");
    assert_eq!(receiver.receive(&probe, now), Ok(Vec::new()));
    let nack = receiver.handle_timeout(now).expect("timeout").expect("NACK");
    assert_eq!(GenericNack::decode(&nack).expect("decode").expect("NACK").lost, [1]);
    let retransmission = sender.handle_rtcp(&nack).expect("NACK");
    assert_eq!(
        receiver.receive(&retransmission[0], now),
        Ok(vec![b"b".to_vec(), b"c".to_vec()])
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn data_protocol_selection_follows_the_media_stack() {
    assert_eq!(
        DataProtocols::BOTH.select(DataProtocols::BOTH, DataProtocol::Sctp),
        Some(DataProtocol::Sctp)
    );
    assert_eq!(
        DataProtocols::BOTH.select(DataProtocols::BOTH, DataProtocol::Rtp),
        Some(DataProtocol::Rtp)
    );
    assert_eq!(
        DataProtocols::BOTH.select(DataProtocols::RTP, DataProtocol::Sctp),
        Some(DataProtocol::Rtp)
    );
    assert_eq!(
        DataProtocols::SCTP.select(DataProtocols::BOTH, DataProtocol::Rtp),
        Some(DataProtocol::Sctp)
    );
    assert_eq!(DataProtocols::SCTP.select(DataProtocols::RTP, DataProtocol::Sctp), None);
}

/// RFC 7714 section 17.2, "AEAD_AES_256_GCM Decryption" of an SRTCP packet.
// oracle: spec RFC 7714 §17.2
#[test]
fn srtcp_aes_256_gcm_matches_rfc_7714_vector() {
    let key: [u8; 32] = core::array::from_fn(|index| u8::try_from(index).expect("small"));
    let salt: [u8; 12] = hex("517569642070726f2071756f").try_into().expect("salt");
    let protected = hex(
        "81c8000d 4d617273 d50ae4d1 f5ce5d30 4ba297e4 7d470c28 2c3ece5d bffe0a50 a2eaa5c1 110555be \
         8415f658 c61de047 6f1b6fad 1d1eb30c 4446839f 57ff6f6c b26ac3be 800005d4",
    );
    let plain = hex(
        "81c8000d 4d617273 4e545031 4e545032 52545020 0000042a 0000e930 4c756e61 deadbeef deadbeef \
         deadbeef deadbeef deadbeef",
    );
    let mut receiver = SrtcpReceiver::with_aes_256_gcm_session_keys(&key, salt);
    assert_eq!(receiver.unprotect(&protected), Ok(plain));
    assert_eq!(receiver.unprotect(&protected), Err(SrtpError::Replay));

    let mut tampered = protected.clone();
    tampered[20] ^= 1;
    let mut receiver = SrtcpReceiver::with_aes_256_gcm_session_keys(&key, salt);
    assert_eq!(receiver.unprotect(&tampered), Err(SrtpError::Authentication));
}

fn keying_material(profile: SrtpProfile) -> Vec<u8> {
    (0..profile.keying_material_len())
        .map(|index| u8::try_from(index).expect("small"))
        .collect()
}

// oracle: spec RFC 3711 §3.4 for the trailer layout; property round-trip
#[test]
fn srtcp_protects_and_unprotects_with_both_profiles() {
    let rtcp = hex("81cd0003 33333333 11111111 00648001");
    for (profile, tag_len) in [(SrtpProfile::Aes128CmHmacSha1_80, 10), (SrtpProfile::AeadAes256Gcm, 16)] {
        let material = keying_material(profile);
        let mut sender = SrtcpSender::with_profile(profile, &material, DtlsSide::Client).expect("sender");
        let mut receiver = SrtcpReceiver::with_profile(profile, &material, DtlsSide::Server).expect("receiver");
        for index in 0..2u8 {
            let protected = sender.protect(&rtcp).expect("protect");
            assert_eq!(protected.len(), rtcp.len() + 4 + tag_len);
            assert_eq!(protected[..8], rtcp[..8], "header stays in the clear");
            assert_ne!(protected[8..rtcp.len()], rtcp[8..], "body is encrypted");
            let e_index = match profile {
                // RFC 3711: E and index precede the authentication tag.
                SrtpProfile::Aes128CmHmacSha1_80 => &protected[rtcp.len()..rtcp.len() + 4],
                // RFC 7714 section 9.1: E and index follow the tag.
                SrtpProfile::AeadAes256Gcm => &protected[protected.len() - 4..],
            };
            assert_eq!(e_index, [0x80, 0, 0, index]);
            assert_eq!(receiver.unprotect(&protected), Ok(rtcp.clone()));
        }
        // Keys of the other direction do not open the packet.
        let mut srtp_keyed = SrtcpReceiver::with_profile(profile, &material, DtlsSide::Client).expect("receiver");
        let protected = sender.protect(&rtcp).expect("protect");
        assert_eq!(srtp_keyed.unprotect(&protected), Err(SrtpError::Authentication));
    }
}

// oracle: mutant SRTP sender sharing one rollover counter across sources
#[test]
fn srtp_sender_keeps_a_rollover_counter_per_source() {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let material = keying_material(profile);
    let mut sender = SrtpSender::with_profile(profile, &material, DtlsSide::Client).expect("sender");
    let mut receiver = SrtpReceiver::with_profile(profile, &material, DtlsSide::Server).expect("receiver");
    let packet = |sequence: u16, ssrc: u32| {
        let mut packet = vec![0x80, 127];
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&[0; 4]);
        packet.extend_from_slice(&ssrc.to_be_bytes());
        packet.extend_from_slice(b"payload");
        packet
    };
    for (sequence, ssrc) in [(40_000, DATA_SSRC), (5, RTX_SSRC), (40_001, DATA_SSRC), (6, RTX_SSRC)] {
        let plain = packet(sequence, ssrc);
        let protected = sender.protect(&plain).expect("protect");
        assert_eq!(receiver.unprotect(&protected), Ok(plain));
    }
}
