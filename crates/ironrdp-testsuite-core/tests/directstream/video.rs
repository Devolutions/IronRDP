use ironrdp_directstream::rtp::{H264Depacketizer, RtpPacket};
use ironrdp_directstream::srtp::{
    DtlsSide, KEYING_MATERIAL_LEN, SrtpError, SrtpProfile, SrtpReceiver, SrtpSender, derive_session_keys,
};

fn hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).expect("ASCII"), 16).expect("hex"))
        .collect()
}

/// RFC 3711 appendix B.3, "Key Derivation Test Vectors".
// oracle: spec RFC 3711 §B.3
#[test]
fn session_keys_match_rfc_3711_vectors() {
    let master_key: [u8; 16] = hex("E1F97A0D3E018BE0D64FA32C06DE4139").try_into().expect("key");
    let master_salt: [u8; 14] = hex("0EC675AD498AFEEBB6960B3AABE6").try_into().expect("salt");
    let (cipher_key, auth_key, salt) = derive_session_keys(&master_key, &master_salt);
    assert_eq!(cipher_key.to_vec(), hex("C61E7A93744F39EE10734AFE3FF7A087"));
    assert_eq!(salt.to_vec(), hex("30CBBC08863D8C85D49DB34A9AE1"));
    assert_eq!(auth_key.to_vec(), hex("CEBE321F6FF7716B6FD4AB49AF256A156D38BAA4"));
}

/// RFC 7714 section 16.2, "AEAD_AES_256_GCM Encryption" (the SRTP vector).
// oracle: spec RFC 7714 §16.2
#[test]
fn aes_256_gcm_matches_rfc_7714_vector() {
    let key: [u8; 32] = core::array::from_fn(|index| u8::try_from(index).expect("small"));
    let salt: [u8; 12] = hex("517569642070726f2071756f").try_into().expect("salt");
    let mut plain = hex("8040f17b8041f8d35501a0b2");
    plain.extend_from_slice(b"Gallia est omnis divisa in partes tres");
    let expected = hex(concat!(
        "8040f17b8041f8d35501a0b232b1de78a822fe12ef9f78fa332e33aab1801238",
        "9a58e2f3b50b2a0276ffae0f1ba63799b87b7aa3db36dfffd6b0f9bb7878d7a76c13",
    ));

    let mut sender = SrtpSender::with_aes_256_gcm_session_keys(&key, salt);
    assert_eq!(sender.protect(&plain).expect("protect"), expected);

    let mut receiver = SrtpReceiver::with_aes_256_gcm_session_keys(&key, salt);
    assert_eq!(receiver.unprotect(&expected).expect("unprotect"), plain);
    assert_eq!(receiver.unprotect(&expected), Err(SrtpError::Replay));

    let mut tampered = expected.clone();
    tampered[20] ^= 1;
    let mut receiver = SrtpReceiver::with_aes_256_gcm_session_keys(&key, salt);
    assert_eq!(receiver.unprotect(&tampered), Err(SrtpError::Authentication));
}

// oracle: spec RFC 5764 §4.2
#[test]
fn aes_256_gcm_keying_material_round_trips_between_the_two_sides() {
    let profile = SrtpProfile::from_id(0x0008).expect("profile");
    assert_eq!(profile.keying_material_len(), 88);
    let material: Vec<u8> = (0..88).map(|index| u8::try_from(index).expect("small")).collect();
    let mut sender = SrtpSender::with_profile(profile, &material, DtlsSide::Server).expect("sender");
    let mut receiver = SrtpReceiver::with_profile(profile, &material, DtlsSide::Client).expect("receiver");
    let plain = rtp(7, 3000, true, b"\x65slice");
    let protected = sender.protect(&plain).expect("protect");
    assert_eq!(protected.len(), plain.len() + 16);
    assert_eq!(receiver.unprotect(&protected).expect("unprotect"), plain);

    let mut wrong = SrtpReceiver::with_profile(profile, &material, DtlsSide::Server).expect("receiver");
    let protected = sender.protect(&rtp(8, 3000, true, b"\x65x")).expect("protect");
    assert_eq!(wrong.unprotect(&protected), Err(SrtpError::Authentication));
    assert_eq!(
        SrtpReceiver::with_profile(profile, &material[..60], DtlsSide::Client).err(),
        Some(SrtpError::KeyingMaterialLength)
    );
}

fn rtp(seq: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, (u8::from(marker) << 7) | 122];
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&0x1234_5678u32.to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

fn material() -> Vec<u8> {
    (0..KEYING_MATERIAL_LEN)
        .map(|index| u8::try_from(index).expect("small"))
        .collect()
}

// oracle: spec RFC 3711 §3.3
#[test]
fn srtp_round_trips_and_rejects_tampering_and_replays() {
    let mut sender = SrtpSender::from_keying_material(&material(), DtlsSide::Server).expect("sender");
    let mut receiver = SrtpReceiver::from_keying_material(&material(), DtlsSide::Client).expect("receiver");

    let plain = rtp(65535, 90_000, true, b"\x65payload");
    let protected = sender.protect(&plain).expect("protect");
    assert_ne!(&protected[12..plain.len()], &plain[12..]);
    assert_eq!(receiver.unprotect(&protected).expect("unprotect"), plain);
    assert_eq!(receiver.unprotect(&protected), Err(SrtpError::Replay));

    // The next packet wraps the sequence number; the rollover counter follows.
    let wrapped = rtp(0, 93_000, true, b"\x41after wrap");
    let protected = sender.protect(&wrapped).expect("protect");
    assert_eq!(receiver.unprotect(&protected).expect("unprotect"), wrapped);

    let mut tampered = sender.protect(&rtp(1, 96_000, true, b"\x41x")).expect("protect");
    tampered[13] ^= 1;
    assert_eq!(receiver.unprotect(&tampered), Err(SrtpError::Authentication));

    // A receiver keyed for the wrong direction fails authentication.
    let mut wrong = SrtpReceiver::from_keying_material(&material(), DtlsSide::Server).expect("receiver");
    let protected = sender.protect(&rtp(2, 99_000, true, b"\x41y")).expect("protect");
    assert_eq!(wrong.unprotect(&protected), Err(SrtpError::Authentication));
    assert_eq!(
        SrtpReceiver::from_keying_material(&[0; 10], DtlsSide::Client).err(),
        Some(SrtpError::KeyingMaterialLength)
    );
}

// oracle: spec RFC 3550 §5.1
#[test]
fn srtp_sender_refuses_what_is_not_rtp_version_2() {
    let mut sender = SrtpSender::from_keying_material(&material(), DtlsSide::Server).expect("sender");
    let mut packet = rtp(1, 3000, true, b"\x41x");
    packet[0] = 0x40;
    assert_eq!(sender.protect(&packet), Err(SrtpError::NotRtp));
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
