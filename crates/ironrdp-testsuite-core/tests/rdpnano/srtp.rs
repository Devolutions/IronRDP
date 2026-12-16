use ironrdp_rdpnano::srtp::{
    KeystreamMode, SrtpContext, SrtpError, SrtpMasterKeys, counter_mode_iv, derive_session_key, gcm_iv,
};

use proptest::prelude::*;

fn hex(text: &str) -> Vec<u8> {
    hex::decode(text).unwrap()
}

fn rfc3711_master() -> SrtpMasterKeys {
    SrtpMasterKeys {
        key: hex("E1F97A0D3E018BE0D64FA32C06DE4139").try_into().unwrap(),
        salt: hex("0EC675AD498AFEEBB6960B3AABE6"),
    }
}

fn rtp_packet(sequence: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, 35];
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&[0x00, 0x00, 0x00, 0x10]); // timestamp
    packet.extend_from_slice(&[0x12, 0x34, 0x00, 0x01]); // SSRC
    packet.extend_from_slice(payload);
    packet
}

// oracle: spec RFC 3711 §B.3
#[test]
fn key_derivation_matches_rfc3711_test_vectors() {
    let master = rfc3711_master();
    let mut cipher_key = [0; 16];
    let mut cipher_salt = [0; 14];
    let mut auth_key = [0; 20];

    derive_session_key(&master, 0, &mut cipher_key);
    derive_session_key(&master, 2, &mut cipher_salt);
    derive_session_key(&master, 1, &mut auth_key);

    assert_eq!(cipher_key.to_vec(), hex("C61E7A93744F39EE10734AFE3FF7A087"));
    assert_eq!(cipher_salt.to_vec(), hex("30CBBC08863D8C85D49DB34A9AE1"));
    assert_eq!(auth_key.to_vec(), hex("CEBE321F6FF7716B6FD4AB49AF256A156D38BAA4"));
}

// oracle: spec RFC 3711 §B.2 (IV of SSRC 0, index 0) and §4.1.1
#[test]
fn counter_mode_iv_places_ssrc_and_index() {
    let salt: [u8; 14] = hex("F0F1F2F3F4F5F6F7F8F9FAFBFCFD").try_into().unwrap();

    assert_eq!(
        counter_mode_iv(&salt, 0, 0).to_vec(),
        hex("F0F1F2F3F4F5F6F7F8F9FAFBFCFD0000")
    );
    assert_eq!(
        counter_mode_iv(&[0; 14], 0x1122_3344, 0x5566_7788_99AA).to_vec(),
        // SSRC at byte 4, packet index at byte 8.
        hex("00000000112233445566778899AA0000")
    );
}

// oracle: spec RFC 7714 §8.1
#[test]
fn gcm_iv_is_salt_xor_ssrc_roc_seq() {
    assert_eq!(
        gcm_iv(&[0; 12], 0x1122_3344, 0x5566_7788_99AA).to_vec(),
        hex("0000112233445566778899AA")
    );
}

// oracle: spec RFC 3711 §B.2
#[test]
fn counter_mode_keystream_matches_rfc3711_test_vectors() {
    // SSRC 0, sequence 0 and rollover counter 0 put the counter at the session salt, as in the test vector.
    let mut packet = vec![0x80, 35, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00];
    packet.extend_from_slice(&[0; 48]);
    let mut sender = SrtpContext::from_session_keys(
        hex("2B7E151628AED2A6ABF7158809CF4F3C").try_into().unwrap(),
        &hex("F0F1F2F3F4F5F6F7F8F9FAFBFCFD"),
        [0; 20],
        KeystreamMode::CounterMode,
        10,
    )
    .unwrap();

    let protected = sender.protect(&packet).unwrap();

    // An all-zero payload encrypts to the keystream itself.
    assert_eq!(
        protected[12..60],
        hex(concat!(
            "E03EAD0935C95E80E166B16DD92B4EB4",
            "D23513162B02D0F72A43A2FE4A5F97AB",
            "41E95B3BB0A2E8DD477901E4FCA894C0",
        ))
    );
}

fn rfc7714_context() -> SrtpContext {
    SrtpContext::from_session_keys(
        hex("000102030405060708090a0b0c0d0e0f").try_into().unwrap(),
        &hex("517569642070726f2071756f"),
        [0; 20],
        KeystreamMode::GaloisCounterMode,
        0,
    )
    .unwrap()
}

const RFC7714_PACKET: &str = concat!(
    "8040f17b8041f8d35501a0b247616c6c",
    "696120657374206f6d6e697320646976",
    "69736120696e20706172746573207472",
    "6573",
);

const RFC7714_PROTECTED: &str = concat!(
    "8040f17b8041f8d35501a0b2f24de3a3",
    "fb34de6cacba861c9d7e4bcabe633bd5",
    "0d294e6f42a5f47a51c7d19b36de3adf",
    "8833899d7f27beb16a9152cf765ee439",
    "0cce",
);

// oracle: spec RFC 7714 §16.1.1
#[test]
fn gcm_protect_matches_rfc7714_test_vectors() {
    let protected = rfc7714_context().protect(&hex(RFC7714_PACKET)).unwrap();

    assert_eq!(protected, hex(RFC7714_PROTECTED));
}

// oracle: spec RFC 7714 §16.1.2
#[test]
fn gcm_unprotect_matches_rfc7714_test_vectors() {
    let packet = rfc7714_context().unprotect(&hex(RFC7714_PROTECTED)).unwrap();

    assert_eq!(packet, hex(RFC7714_PACKET));
}

fn gcm_master() -> SrtpMasterKeys {
    SrtpMasterKeys {
        key: [0x42; 16],
        salt: vec![0x24; 12],
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // oracle: property round-trip (a protected packet unprotects to the original)
    #[test]
    fn counter_mode_round_trip(
        sequence in any::<u16>(),
        payload in prop::collection::vec(any::<u8>(), 0..1200),
    ) {
        let master = rfc3711_master();
        let mut sender = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();
        let mut receiver = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();
        let packet = rtp_packet(sequence, &payload);

        let protected = sender.protect(&packet).unwrap();

        prop_assert_eq!(protected.len(), packet.len() + 10);
        prop_assert_eq!(receiver.unprotect(&protected).unwrap(), packet);
    }

    // oracle: property round-trip (a protected packet unprotects to the original)
    #[test]
    fn gcm_round_trip(
        sequence in any::<u16>(),
        payload in prop::collection::vec(any::<u8>(), 0..1200),
    ) {
        let mut sender = SrtpContext::new(&gcm_master(), KeystreamMode::GaloisCounterMode, 0).unwrap();
        let mut receiver = SrtpContext::new(&gcm_master(), KeystreamMode::GaloisCounterMode, 0).unwrap();
        let packet = rtp_packet(sequence, &payload);

        let protected = sender.protect(&packet).unwrap();

        prop_assert_eq!(protected.len(), packet.len() + 16);
        prop_assert_eq!(receiver.unprotect(&protected).unwrap(), packet);
    }
}

// oracle: spec RFC 3711 §3.3 (authentication check) and §3.3.2 (replay protection)
#[test]
fn counter_mode_rejects_a_replayed_or_tampered_packet() {
    let master = rfc3711_master();
    let mut sender = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();
    let mut receiver = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();

    let protected = sender.protect(&rtp_packet(7, b"remote desktop")).unwrap();
    receiver.unprotect(&protected).unwrap();
    assert_eq!(receiver.unprotect(&protected), Err(SrtpError::Replayed));

    let mut tampered = sender.protect(&rtp_packet(8, b"remote desktop")).unwrap();
    tampered[14] ^= 1;
    assert_eq!(receiver.unprotect(&tampered), Err(SrtpError::AuthenticationFailed));
}

// oracle: spec RFC 7714 §8.2 (the RTP header is additional authenticated data) and §5.3
#[test]
fn gcm_rejects_a_tampered_header() {
    let mut sender = SrtpContext::new(&gcm_master(), KeystreamMode::GaloisCounterMode, 0).unwrap();
    let mut receiver = SrtpContext::new(&gcm_master(), KeystreamMode::GaloisCounterMode, 0).unwrap();

    let mut tampered = sender.protect(&rtp_packet(2, b"nano")).unwrap();
    tampered[1] ^= 0x01; // the RTP header is authenticated as additional data
    assert_eq!(receiver.unprotect(&tampered), Err(SrtpError::AuthenticationFailed));
}

// oracle: spec RFC 3711 §3.3.1
#[test]
fn rollover_counter_follows_the_sequence_wrap() {
    let master = rfc3711_master();
    let mut sender = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();
    let mut receiver = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();

    for sequence in [0xFFFE, 0xFFFF, 0x0000, 0x0001] {
        let packet = rtp_packet(sequence, b"x");
        let protected = sender.protect(&packet).unwrap();
        assert_eq!(receiver.unprotect(&protected).unwrap(), packet);
    }
}

// oracle: mutant a counter-mode context with a zero-length tag, whose unprotect accepts forged packets
#[test]
fn counter_mode_needs_an_authentication_tag() {
    let master = rfc3711_master();
    assert_eq!(
        SrtpContext::new(&master, KeystreamMode::CounterMode, 0).unwrap_err(),
        SrtpError::MissingAuthTag
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP
#[test]
fn salt_size_must_match_the_mode() {
    let master = rfc3711_master();
    assert_eq!(
        SrtpContext::new(&master, KeystreamMode::GaloisCounterMode, 0).unwrap_err(),
        SrtpError::InvalidSaltSize
    );
}
