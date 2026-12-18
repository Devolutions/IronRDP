//! Expected bytes come from the test vectors of RFC 3711, RFC 6188 and RFC 7714, and from the validation vectors of
//! libsrtp, the reference SRTP implementation; expected behavior comes from RFC 3711, RFC 5764 and RFC 7714.

use hmac::{Hmac, KeyInit as _, Mac as _};
use ironrdp_srtp::{
    DtlsSide, MAX_STREAMS, SrtcpReceiver, SrtcpSender, SrtpError, SrtpPacketCipher, SrtpProfile, SrtpReceiver,
    SrtpSender, derive_session_key,
};
use proptest::prelude::*;

const PROFILES: [SrtpProfile; 3] = [
    SrtpProfile::Aes128CmHmacSha1_80,
    SrtpProfile::AeadAes128Gcm,
    SrtpProfile::AeadAes256Gcm,
];

fn hex(text: &str) -> Vec<u8> {
    let digits: String = text.chars().filter(char::is_ascii_hexdigit).collect();
    hex::decode(digits).unwrap()
}

/// Keying material of `profile` with distinct bytes, so the two directions get different keys.
fn keying_material(profile: SrtpProfile) -> Vec<u8> {
    (0..profile.keying_material_len())
        .map(|index| u8::try_from(index).unwrap())
        .collect()
}

/// A sender and a receiver keyed for the two ends of one DTLS association.
fn pair(profile: SrtpProfile) -> (SrtpSender, SrtpReceiver) {
    let material = keying_material(profile);
    (
        SrtpSender::with_profile(profile, &material, DtlsSide::Server).unwrap(),
        SrtpReceiver::with_profile(profile, &material, DtlsSide::Client).unwrap(),
    )
}

/// An RTP packet of `ssrc` with sequence number `seq`.
fn rtp(ssrc: u32, seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, 0xFA]; // V=2, marker, payload type 122
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&3000u32.to_be_bytes()); // timestamp
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

// oracle: spec RFC 3711 §B.3
#[test]
fn key_derivation_matches_rfc_3711_vectors() {
    let master_key = hex("E1F97A0D3E018BE0D64FA32C06DE4139");
    let master_salt = hex("0EC675AD498AFEEBB6960B3AABE6");
    let mut cipher_key = [0; 16];
    let mut auth_key = [0; 20];
    let mut salt = [0; 14];

    derive_session_key(&master_key, &master_salt, 0, &mut cipher_key).unwrap();
    derive_session_key(&master_key, &master_salt, 1, &mut auth_key).unwrap();
    derive_session_key(&master_key, &master_salt, 2, &mut salt).unwrap();

    assert_eq!(cipher_key.to_vec(), hex("C61E7A93744F39EE10734AFE3FF7A087"));
    assert_eq!(auth_key.to_vec(), hex("CEBE321F6FF7716B6FD4AB49AF256A156D38BAA4"));
    assert_eq!(salt.to_vec(), hex("30CBBC08863D8C85D49DB34A9AE1"));
}

// oracle: spec RFC 6188 §7.2
#[test]
fn aes_256_key_derivation_matches_rfc_6188_vectors() {
    let master_key = hex("f0f04914b513f2763a1b1fa130f10e29 98f6f6e43e4309d1e622a0e332b9f1b6");
    let master_salt = hex("3b04803de51ee7c96423ab5b78d2");
    let mut cipher_key = [0; 32];
    let mut auth_key = [0; 20];
    let mut salt = [0; 14];

    derive_session_key(&master_key, &master_salt, 0, &mut cipher_key).unwrap();
    derive_session_key(&master_key, &master_salt, 1, &mut auth_key).unwrap();
    derive_session_key(&master_key, &master_salt, 2, &mut salt).unwrap();

    assert_eq!(
        cipher_key.to_vec(),
        hex("5ba1064e30ec51613cad926c5a28ef73 1ec7fb397f70a960653caf06554cd8c4")
    );
    assert_eq!(auth_key.to_vec(), hex("fd9c32d39ed5fbb5a9dc96b30818454d1313dc05"));
    assert_eq!(salt.to_vec(), hex("fa31791685ca444a9e07c6c64e93"));
}

// oracle: spec RFC 3711 §B.2
#[test]
fn aes_cm_keystream_matches_rfc_3711_vectors() {
    // SSRC 0, sequence number 0 and rollover counter 0 put the counter at the session salt, as in the test vector.
    let mut packet = rtp(0, 0, &[0; 48]);
    let mut sender = SrtpSender::with_session_keys(
        SrtpProfile::Aes128CmHmacSha1_80,
        &hex("2B7E151628AED2A6ABF7158809CF4F3C"),
        &hex("F0F1F2F3F4F5F6F7F8F9FAFBFCFD"),
        &[0; 20],
    )
    .unwrap();

    packet = sender.protect(&packet).unwrap();

    // An all-zero payload encrypts to the keystream itself.
    assert_eq!(
        packet[12..60],
        hex("E03EAD0935C95E80E166B16DD92B4EB4 D23513162B02D0F72A43A2FE4A5F97AB 41E95B3BB0A2E8DD477901E4FCA894C0")
    );
}

const LIBSRTP_MASTER_KEY: &str = "e1f97a0d3e018be0d64fa32c06de4139";
const LIBSRTP_MASTER_SALT: &str = "0ec675ad498afeebb6960b3aabe6";
const LIBSRTP_RTP: &str = "800f1234 decafbad cafebabe abababab abababab abababab abababab";
const LIBSRTP_RTCP: &str = "81c8000b cafebabe abababab abababab abababab abababab";

// oracle: reference cisco/libsrtp@ccfef3e99d9e:test/srtp_driver.c §srtp_validate
#[test]
fn aes_128_cm_hmac_sha1_80_matches_libsrtp_vectors() {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let (key, salt) = (hex(LIBSRTP_MASTER_KEY), hex(LIBSRTP_MASTER_SALT));
    let protected_media = hex("800f1234 decafbad cafebabe 4e55dc4c e79978d8 8ca4d215 949d2402 b78d6acc 99ea179b 8dbb");
    let protected_control =
        hex("81c8000b cafebabe 7128035b e487b9bd bef89041 f977a5a8 80000001 993e08cd 54d6c123 0798");

    let mut sender = SrtpSender::with_master_key(profile, &key, &salt).unwrap();
    assert_eq!(sender.protect(&hex(LIBSRTP_RTP)), Ok(protected_media.clone()));
    let mut receiver = SrtpReceiver::with_master_key(profile, &key, &salt).unwrap();
    assert_eq!(receiver.unprotect(&protected_media), Ok(hex(LIBSRTP_RTP)));
    let mut receiver = SrtcpReceiver::with_master_key(profile, &key, &salt).unwrap();
    assert_eq!(receiver.unprotect(&protected_control), Ok(hex(LIBSRTP_RTCP)));
}

// oracle: reference cisco/libsrtp@ccfef3e99d9e:test/srtp_driver.c §srtp_validate_gcm (its 12-byte master salt
// checks the zero padding of the AEAD salt in the key derivation)
#[test]
fn aead_aes_128_gcm_matches_libsrtp_vectors() {
    let profile = SrtpProfile::AeadAes128Gcm;
    let (key, salt) = (hex("000102030405060708090a0b0c0d0e0f"), hex("a0a1a2a3a4a5a6a7a8a9aaab"));
    let protected_media =
        hex("800f1234 decafbad cafebabe c5002ede 04cfdd2e b91159e0 880aa06e d2976826 f796b201 df3131a1 27e8a392");
    let protected_control =
        hex("81c8000b cafebabe c98b8b5d f0392a55 852b6c21 ac8e7025 c52c6fbe a2b3b446 ea31123b a88ce61e 80000001");

    let mut sender = SrtpSender::with_master_key(profile, &key, &salt).unwrap();
    assert_eq!(sender.protect(&hex(LIBSRTP_RTP)), Ok(protected_media.clone()));
    let mut receiver = SrtpReceiver::with_master_key(profile, &key, &salt).unwrap();
    assert_eq!(receiver.unprotect(&protected_media), Ok(hex(LIBSRTP_RTP)));
    let mut receiver = SrtcpReceiver::with_master_key(profile, &key, &salt).unwrap();
    assert_eq!(receiver.unprotect(&protected_control), Ok(hex(LIBSRTP_RTCP)));
}

const RFC_7714_SALT: &str = "517569642070726f2071756f";
const RFC_7714_RTP: &str = "8040f17b 8041f8d3 5501a0b2 47616c6c 69612065 7374206f 6d6e6973 20646976 69736120 696e2070 \
                            61727465 73207472 6573";
const RFC_7714_RTCP: &str = "81c8000d 4d617273 4e545031 4e545032 52545020 0000042a 0000e930 4c756e61 deadbeef \
                             deadbeef deadbeef deadbeef deadbeef";

fn rfc_7714_key(profile: SrtpProfile) -> Vec<u8> {
    (0..profile.master_key_len())
        .map(|index| u8::try_from(index).unwrap())
        .collect()
}

// oracle: spec RFC 7714 §16.1.1 (protect) and §16.1.2 (unprotect)
#[rstest::rstest]
#[case::aead_aes_128_gcm(
    SrtpProfile::AeadAes128Gcm,
    "8040f17b 8041f8d3 5501a0b2 f24de3a3 fb34de6c acba861c 9d7e4bca be633bd5 0d294e6f 42a5f47a 51c7d19b 36de3adf \
     8833899d 7f27beb1 6a9152cf 765ee439 0cce"
)]
// oracle: spec RFC 7714 §16.2.1 (protect) and §16.2.2 (unprotect)
#[case::aead_aes_256_gcm(
    SrtpProfile::AeadAes256Gcm,
    "8040f17b 8041f8d3 5501a0b2 32b1de78 a822fe12 ef9f78fa 332e33aa b1801238 9a58e2f3 b50b2a02 76ffae0f 1ba63799 \
     b87b7aa3 db36dfff d6b0f9bb 7878d7a7 6c13"
)]
fn srtp_aead_matches_rfc_7714_vectors(#[case] profile: SrtpProfile, #[case] protected: &str) {
    let (key, salt) = (rfc_7714_key(profile), hex(RFC_7714_SALT));

    let mut sender = SrtpSender::with_session_keys(profile, &key, &salt, &[]).unwrap();
    assert_eq!(sender.protect(&hex(RFC_7714_RTP)), Ok(hex(protected)));
    let mut receiver = SrtpReceiver::with_session_keys(profile, &key, &salt, &[]).unwrap();
    assert_eq!(receiver.unprotect(&hex(protected)), Ok(hex(RFC_7714_RTP)));
}

// oracle: spec RFC 7714 §17.1
#[rstest::rstest]
#[case::aead_aes_128_gcm(
    SrtpProfile::AeadAes128Gcm,
    "81c8000d 4d617273 63e94885 dcdab67c a727d766 2f6b7e99 7ff5c0f7 6c06f32d c676a5f1 730d6fda 4ce09b46 86303ded \
     0bb9275b c84aa458 96cf4d2f c5abf872 45d9eade 800005d4"
)]
// oracle: spec RFC 7714 §17.2
#[case::aead_aes_256_gcm(
    SrtpProfile::AeadAes256Gcm,
    "81c8000d 4d617273 d50ae4d1 f5ce5d30 4ba297e4 7d470c28 2c3ece5d bffe0a50 a2eaa5c1 110555be 8415f658 c61de047 \
     6f1b6fad 1d1eb30c 4446839f 57ff6f6c b26ac3be 800005d4"
)]
fn srtcp_aead_matches_rfc_7714_vectors(#[case] profile: SrtpProfile, #[case] protected: &str) {
    let (key, salt) = (rfc_7714_key(profile), hex(RFC_7714_SALT));

    let mut receiver = SrtcpReceiver::with_session_keys(profile, &key, &salt, &[]).unwrap();
    assert_eq!(receiver.unprotect(&hex(protected)), Ok(hex(RFC_7714_RTCP)));
    // oracle: spec RFC 3711 §3.4 (SRTCP replay protection)
    assert_eq!(receiver.unprotect(&hex(protected)), Err(SrtpError::Replay));
}

// oracle: spec RFC 5764 §4.1.2 and spec RFC 7714 §14.2 (identifiers); spec RFC 5764 §4.2 (keying material holds
// two master keys and two master salts, of the lengths in RFC 3711 §8.2 and RFC 7714 §12)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(0x0001, SrtpProfile::Aes128CmHmacSha1_80, 2 * (16 + 14))]
#[case::aead_aes_128_gcm(0x0007, SrtpProfile::AeadAes128Gcm, 2 * (16 + 12))]
#[case::aead_aes_256_gcm(0x0008, SrtpProfile::AeadAes256Gcm, 2 * (32 + 12))]
fn profiles_have_their_iana_identifier_and_keying_material_length(
    #[case] id: u16,
    #[case] profile: SrtpProfile,
    #[case] material_len: usize,
) {
    assert_eq!(SrtpProfile::from_id(id), Some(profile));
    assert_eq!(profile.id(), id);
    assert_eq!(profile.keying_material_len(), material_len);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // oracle: property round-trip
    #[test]
    fn srtp_round_trips(
        profile in prop::sample::select(PROFILES.to_vec()),
        ssrc in any::<u32>(),
        seq in any::<u16>(),
        payload in prop::collection::vec(any::<u8>(), 0..1200),
    ) {
        let (mut sender, mut receiver) = pair(profile);
        let packet = rtp(ssrc, seq, &payload);

        let protected = sender.protect(&packet).unwrap();

        prop_assert_eq!(receiver.unprotect(&protected), Ok(packet));
    }

    // oracle: property round-trip
    #[test]
    fn srtcp_round_trips(
        profile in prop::sample::select(PROFILES.to_vec()),
        body in prop::collection::vec(any::<u8>(), 0..1200),
    ) {
        let material = keying_material(profile);
        let mut sender = SrtcpSender::with_profile(profile, &material, DtlsSide::Client).unwrap();
        let mut receiver = SrtcpReceiver::with_profile(profile, &material, DtlsSide::Server).unwrap();
        let mut packet = hex("81c80006 4d617273");
        packet.extend_from_slice(&body);

        let protected = sender.protect(&packet).unwrap();

        prop_assert_eq!(receiver.unprotect(&protected), Ok(packet));
    }
}

// oracle: spec RFC 3711 §3.3 (authentication check, then replay list) and spec RFC 7714 §8.2 (the RTP header is
// additional authenticated data)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm)]
fn srtp_rejects_replayed_and_tampered_packets(#[case] profile: SrtpProfile) {
    let (mut sender, mut receiver) = pair(profile);
    let protected = sender.protect(&rtp(1, 7, b"remote desktop")).unwrap();
    assert!(receiver.unprotect(&protected).is_ok());
    assert_eq!(receiver.unprotect(&protected), Err(SrtpError::Replay));

    let mut tampered_payload = sender.protect(&rtp(1, 8, b"remote desktop")).unwrap();
    tampered_payload[14] ^= 1;
    assert_eq!(receiver.unprotect(&tampered_payload), Err(SrtpError::Authentication));
    let mut tampered_header = sender.protect(&rtp(1, 9, b"remote desktop")).unwrap();
    tampered_header[1] ^= 1;
    assert_eq!(receiver.unprotect(&tampered_header), Err(SrtpError::Authentication));
}

// oracle: spec RFC 5764 §4.2 (each side writes with its own key and reads with the peer's)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm)]
fn keying_material_keys_each_direction(#[case] profile: SrtpProfile) {
    let material = keying_material(profile);
    let mut sender = SrtpSender::with_profile(profile, &material, DtlsSide::Server).unwrap();
    let mut same_side = SrtpReceiver::with_profile(profile, &material, DtlsSide::Server).unwrap();

    let protected = sender.protect(&rtp(1, 1, b"x")).unwrap();

    assert_eq!(same_side.unprotect(&protected), Err(SrtpError::Authentication));
    assert_eq!(
        SrtpReceiver::with_profile(profile, &material[1..], DtlsSide::Client).err(),
        Some(SrtpError::KeyingMaterialLength)
    );
}

// oracle: spec RFC 7714 §12 (the AEAD master salt is 96 bits) and spec RFC 3711 §8.2 (the AES-CM master salt is 112
// bits)
#[test]
fn master_salt_length_must_match_the_profile() {
    let key = [0x42; 16];
    assert_eq!(
        SrtpReceiver::with_master_key(SrtpProfile::AeadAes128Gcm, &key, &[0x24; 14]).err(),
        Some(SrtpError::KeyingMaterialLength)
    );
    assert_eq!(
        SrtpReceiver::with_master_key(SrtpProfile::Aes128CmHmacSha1_80, &key, &[0x24; 12]).err(),
        Some(SrtpError::KeyingMaterialLength)
    );
}

// oracle: spec RFC 3711 §3.3.1
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm)]
fn rollover_counter_follows_the_sequence_number_wrap(#[case] profile: SrtpProfile) {
    let (mut sender, mut receiver) = pair(profile);
    for seq in [0xFFFE, 0xFFFF, 0x0000, 0x0001] {
        let packet = rtp(1, seq, b"x");
        let protected = sender.protect(&packet).unwrap();
        assert_eq!(receiver.unprotect(&protected), Ok(packet), "sequence number {seq}");
    }
}

// oracle: spec RFC 3711 §3.3.1 (the first packet received is the reference, with a rollover counter of 0)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm)]
fn stream_starting_at_sequence_number_zero_round_trips(#[case] profile: SrtpProfile) {
    let (mut sender, mut receiver) = pair(profile);
    let first = rtp(1, 0, b"first");
    let protected_first = sender.protect(&first).unwrap();
    assert_eq!(receiver.unprotect(&protected_first), Ok(first));

    let second = rtp(1, 1, b"second");
    let protected = sender.protect(&second).unwrap();
    assert_eq!(receiver.unprotect(&protected), Ok(second));
    assert_eq!(receiver.unprotect(&protected_first), Err(SrtpError::Replay));
}

// oracle: spec RFC 3711 §3.2.1 (the rollover counter counts the times the sequence number wrapped to zero, so a packet
// sent out of order keeps the counter of its own cycle)
#[test]
fn sender_does_not_count_a_lower_sequence_number_as_a_wrap() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    for seq in [10, 9] {
        let packet = rtp(1, seq, b"x");
        let protected = sender.protect(&packet).unwrap();
        assert_eq!(receiver.unprotect(&protected), Ok(packet), "sequence number {seq}");
    }
}

// oracle: spec RFC 3711 §3.2.1 (a packet keeps the rollover counter of its own cycle, so a retransmission from before the
// wrap is protected as it was the first time) and spec RFC 3711 §3.3.1 (the receiver places it in the previous cycle)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm)]
fn retransmission_from_before_the_wrap_keeps_its_rollover_counter(#[case] profile: SrtpProfile) {
    let (mut sender, mut receiver) = pair(profile);
    let lost = rtp(1, 0xFFFE, b"lost");
    let protected_lost = sender.protect(&lost).unwrap();
    for seq in [0xFFFF, 0x0000] {
        let packet = rtp(1, seq, b"x");
        let protected = sender.protect(&packet).unwrap();
        assert_eq!(receiver.unprotect(&protected), Ok(packet), "sequence number {seq}");
    }

    let retransmitted = sender.protect(&lost).unwrap();
    assert_eq!(retransmitted, protected_lost);
    assert_eq!(receiver.unprotect(&retransmitted), Ok(lost));

    let next = rtp(1, 0x0001, b"next");
    let protected = sender.protect(&next).unwrap();
    assert_eq!(receiver.unprotect(&protected), Ok(next));
}

// oracle: spec RFC 3711 §3.2.3 (each SSRC has its own cryptographic context, rollover counter and replay list)
#[test]
fn sources_have_their_own_replay_list() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    for ssrc in [1, 2] {
        let packet = rtp(ssrc, 10, b"x");
        let protected = sender.protect(&packet).unwrap();
        assert_eq!(receiver.unprotect(&protected), Ok(packet), "source {ssrc}");
    }
}

// oracle: spec RFC 3711 §3.2.3 (each SSRC has its own rollover counter)
#[test]
fn sources_have_their_own_rollover_counter() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    for (ssrc, seq) in [(1, 40_000), (2, 5), (1, 40_001), (2, 6)] {
        let packet = rtp(ssrc, seq, b"payload");
        let protected = sender.protect(&packet).unwrap();
        assert_eq!(
            receiver.unprotect(&protected),
            Ok(packet),
            "source {ssrc}, sequence number {seq}"
        );
    }
}

// oracle: spec RFC 3711 §3.3, which updates the rollover counter, the highest sequence number and the replay list only
// after the packet authenticated
#[test]
fn forged_srtp_packets_leave_the_receiver_state_unchanged() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);

    // Forged packets of more sources than the receiver tracks, one of them the source the peer then sends from, far
    // ahead of its first sequence number.
    for ssrc in 0..u32::try_from(2 * MAX_STREAMS).unwrap() {
        let mut forged = rtp(ssrc, 40_000, b"x");
        forged.extend_from_slice(&[0; 10]);
        assert_eq!(receiver.unprotect(&forged), Err(SrtpError::Authentication));
    }

    let genuine = rtp(1, 5, b"x");
    let protected = sender.protect(&genuine).unwrap();
    assert_eq!(receiver.unprotect(&protected), Ok(genuine));
}

// oracle: mutant SRTP receiver admitting every new source
#[test]
fn srtp_receiver_tracks_a_bounded_number_of_sources() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    let sources = u32::try_from(MAX_STREAMS).unwrap();
    for ssrc in 0..sources {
        let protected = sender.protect(&rtp(ssrc, 10, b"x")).unwrap();
        assert!(receiver.unprotect(&protected).is_ok(), "source {ssrc}");
    }

    let protected = sender.protect(&rtp(sources, 10, b"x")).unwrap();
    assert_eq!(receiver.unprotect(&protected), Err(SrtpError::TooManyStreams));
    let known = rtp(0, 11, b"x");
    let protected = sender.protect(&known).unwrap();
    assert_eq!(
        receiver.unprotect(&protected),
        Ok(known),
        "a known source still unprotects"
    );
}

// oracle: spec RFC 3550 §5.1
#[test]
fn srtp_sender_refuses_what_is_not_rtp_version_2() {
    let (mut sender, _) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    let mut packet = rtp(1, 1, b"x");
    packet[0] = 0x40;
    assert_eq!(sender.protect(&packet), Err(SrtpError::NotRtp));
}

// oracle: spec RFC 3711 §3.4 for the trailer layout; spec RFC 7714 §9.1 for the AEAD trailer layout; property round-trip
#[rstest::rstest]
// RFC 3711: E and index precede the 10-byte authentication tag.
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80, 10, 16)]
// RFC 7714 section 9.1: E and index follow the 16-byte tag.
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm, 16, 32)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm, 16, 32)]
fn srtcp_protects_and_unprotects(#[case] profile: SrtpProfile, #[case] tag_len: usize, #[case] e_index_at: usize) {
    let rtcp = hex("81cd0003 33333333 11111111 00648001");
    let material = keying_material(profile);
    let mut sender = SrtcpSender::with_profile(profile, &material, DtlsSide::Client).unwrap();
    let mut receiver = SrtcpReceiver::with_profile(profile, &material, DtlsSide::Server).unwrap();
    for index in 0..2u8 {
        let protected = sender.protect(&rtcp).unwrap();
        assert_eq!(protected.len(), rtcp.len() + 4 + tag_len);
        assert_eq!(protected[..8], rtcp[..8], "header stays in the clear");
        assert_ne!(protected[8..rtcp.len()], rtcp[8..], "body is encrypted");
        assert_eq!(protected[e_index_at..e_index_at + 4], [0x80, 0, 0, index]);
        assert_eq!(receiver.unprotect(&protected), Ok(rtcp.clone()));
    }
    // Keys of the other direction do not open the packet.
    let mut same_side = SrtcpReceiver::with_profile(profile, &material, DtlsSide::Client).unwrap();
    let protected = sender.protect(&rtcp).unwrap();
    assert_eq!(same_side.unprotect(&protected), Err(SrtpError::Authentication));
}

// oracle: reference cisco/libsrtp@ccfef3e99d9e:test/srtp_driver.c §srtp_validate and §srtp_validate_gcm (the packet
// index of sequence number 0x1234 with a rollover counter of 0, the header's SSRC and the end of the header give the
// libsrtp bytes)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(
    SrtpProfile::Aes128CmHmacSha1_80,
    "e1f97a0d3e018be0d64fa32c06de4139",
    "0ec675ad498afeebb6960b3aabe6",
    "800f1234 decafbad cafebabe 4e55dc4c e79978d8 8ca4d215 949d2402 b78d6acc 99ea179b 8dbb"
)]
#[case::aead_aes_128_gcm(
    SrtpProfile::AeadAes128Gcm,
    "000102030405060708090a0b0c0d0e0f",
    "a0a1a2a3a4a5a6a7a8a9aaab",
    "800f1234 decafbad cafebabe c5002ede 04cfdd2e b91159e0 880aa06e d2976826 f796b201 df3131a1 27e8a392"
)]
fn packet_cipher_with_the_rfc_index_matches_libsrtp_vectors(
    #[case] profile: SrtpProfile,
    #[case] key: &str,
    #[case] salt: &str,
    #[case] protected: &str,
) {
    let cipher = SrtpPacketCipher::with_master_key(profile, &hex(key), &hex(salt)).unwrap();

    assert_eq!(
        cipher.protect(&hex(LIBSRTP_RTP), 12, 0xCAFE_BABE, 0x1234, 0),
        Ok(hex(protected))
    );
    assert_eq!(
        cipher.unprotect(&hex(protected), 12, 0xCAFE_BABE, 0x1234, 0),
        Ok(hex(LIBSRTP_RTP))
    );
}

// oracle: spec RFC 7714 §16.1.1 (the AEAD nonce takes the rollover counter and sequence number of the packet index)
#[test]
fn packet_cipher_with_the_rfc_index_matches_rfc_7714_vectors() {
    let profile = SrtpProfile::AeadAes128Gcm;
    let protected = hex(
        "8040f17b 8041f8d3 5501a0b2 f24de3a3 fb34de6c acba861c 9d7e4bca be633bd5 0d294e6f 42a5f47a 51c7d19b 36de3adf \
         8833899d 7f27beb1 6a9152cf 765ee439 0cce",
    );
    let cipher =
        SrtpPacketCipher::with_session_keys(profile, &rfc_7714_key(profile), &hex(RFC_7714_SALT), &[]).unwrap();

    assert_eq!(cipher.tag_len(), 16);
    assert_eq!(
        cipher.protect(&hex(RFC_7714_RTP), 12, 0x5501_A0B2, 0xF17B, 0),
        Ok(protected.clone())
    );
    assert_eq!(
        cipher.unprotect(&protected, 12, 0x5501_A0B2, 0xF17B, 0),
        Ok(hex(RFC_7714_RTP))
    );
}

// oracle: mutant offset and tag length added without an overflow check
#[rstest::rstest]
#[case::aes_cm(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
fn packet_cipher_refuses_an_offset_past_the_packet(#[case] profile: SrtpProfile) {
    let material = keying_material(profile);
    let cipher = SrtpPacketCipher::with_master_key(
        profile,
        &material[..profile.master_key_len()],
        &material[..profile.master_salt_len()],
    )
    .unwrap();
    let packet = [0; 16];

    assert_eq!(cipher.protect(&packet, usize::MAX, 1, 0, 0), Err(SrtpError::Truncated));
    assert_eq!(
        cipher.unprotect(&packet, usize::MAX, 1, 0, 0),
        Err(SrtpError::Truncated)
    );
    assert_eq!(cipher.unprotect(&packet, 17, 1, 0, 0), Err(SrtpError::Truncated));
}

// oracle: spec RFC 3711 §4.2 (the HMAC-SHA1 tag covers the packet followed by a big-endian rollover counter) and
// §4.1.1 (the keystream depends on the SSRC and packet index only); the HMAC comes from the `hmac` crate
#[test]
fn packet_cipher_authenticates_the_rollover_counter_the_caller_gives() {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let (key, salt) = (hex(LIBSRTP_MASTER_KEY), hex(LIBSRTP_MASTER_SALT));
    let cipher = SrtpPacketCipher::with_master_key(profile, &key, &salt).unwrap();
    let mut auth_key = [0; 20];
    derive_session_key(&key, &salt, 1, &mut auth_key).unwrap();
    let packet = rtp(0x1111_2222, 0x0005, &[0xAB; 20]);
    let index = 0x0003_0005;

    let rfc = cipher.protect(&packet, 12, 0x3333_4444, index, 3).unwrap();
    let other = cipher.protect(&packet, 12, 0x3333_4444, index, 0x0102_0304).unwrap();

    assert_eq!(cipher.tag_len(), 10);
    assert_eq!(other.len(), packet.len() + 10);
    assert_eq!(
        other[..packet.len()],
        rfc[..packet.len()],
        "the counter does not change the keystream"
    );
    let (body, tag) = other.split_at(packet.len());
    let mut mac = <Hmac<sha1::Sha1>>::new_from_slice(&auth_key).unwrap();
    mac.update(body);
    mac.update(&[0x01, 0x02, 0x03, 0x04]);
    assert_eq!(tag, &mac.finalize().into_bytes()[..10]);
    assert_eq!(
        cipher.unprotect(&other, 12, 0x3333_4444, index, 0x0102_0304),
        Ok(packet.clone())
    );
    assert_eq!(
        cipher.unprotect(&other, 12, 0x3333_4444, index, 3),
        Err(SrtpError::Authentication)
    );
    // The IV takes the caller's SSRC, not the header's.
    let mut sender = SrtpSender::with_master_key(profile, &key, &salt).unwrap();
    let header_ssrc = sender.protect(&rtp(0x3333_4444, 0x0005, &[0xAB; 20])).unwrap();
    let caller_ssrc = cipher.protect(&packet, 12, 0x3333_4444, 0x0005, 0).unwrap();
    assert_eq!(caller_ssrc[12..packet.len()], header_ssrc[12..packet.len()]);
}

// oracle: spec RFC 3711 §3.3.1 (the packet index is 48 bits)
#[test]
fn packet_cipher_refuses_an_index_past_48_bits_and_short_packets() {
    let cipher = SrtpPacketCipher::with_master_key(
        SrtpProfile::Aes128CmHmacSha1_80,
        &hex(LIBSRTP_MASTER_KEY),
        &hex(LIBSRTP_MASTER_SALT),
    )
    .unwrap();
    let packet = rtp(1, 1, &[0; 4]);

    assert!(cipher.protect(&packet, 12, 1, (1 << 48) - 1, 0).is_ok());
    assert_eq!(
        cipher.protect(&packet, 12, 1, 1 << 48, 0),
        Err(SrtpError::IndexOutOfRange)
    );
    assert_eq!(
        cipher.unprotect(&packet, 12, 1, 1 << 48, 0),
        Err(SrtpError::IndexOutOfRange)
    );
    assert_eq!(cipher.protect(&packet[..11], 12, 1, 0, 0), Err(SrtpError::Truncated));
    assert_eq!(cipher.unprotect(&packet, 12, 1, 0, 0), Err(SrtpError::Truncated));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // oracle: property round-trip
    #[test]
    fn packet_cipher_round_trips(
        profile in prop::sample::select(PROFILES.to_vec()),
        ssrc in any::<u32>(),
        index in 0..1u64 << 48,
        auth_roc in any::<u32>(),
        encrypt_from in 0..=12usize,
        payload in prop::collection::vec(any::<u8>(), 0..300),
    ) {
        let material = keying_material(profile);
        let key = &material[..profile.master_key_len()];
        let salt = &material[2 * profile.master_key_len()..][..profile.master_salt_len()];
        let cipher = SrtpPacketCipher::with_master_key(profile, key, salt).unwrap();
        let packet = rtp(ssrc, 7, &payload);

        let protected = cipher.protect(&packet, encrypt_from, ssrc, index, auth_roc).unwrap();

        prop_assert_eq!(protected.len(), packet.len() + cipher.tag_len());
        prop_assert_eq!(cipher.unprotect(&protected, encrypt_from, ssrc, index, auth_roc), Ok(packet));
    }
}
