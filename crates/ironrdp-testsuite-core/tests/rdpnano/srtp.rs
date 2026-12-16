use ironrdp_rdpnano::srtp::{
    KeystreamMode, SrtpContext, SrtpError, SrtpMasterKeys, counter_mode_iv, derive_session_key, gcm_iv,
};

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

// oracle: property round-trip (a protected packet unprotects to the original)
#[test]
fn counter_mode_round_trip_hides_the_payload_and_authenticates() {
    let master = rfc3711_master();
    let mut sender = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();
    let mut receiver = SrtpContext::new(&master, KeystreamMode::CounterMode, 10).unwrap();
    let packet = rtp_packet(7, b"remote desktop");

    let protected = sender.protect(&packet).unwrap();

    assert_eq!(protected.len(), packet.len() + 10);
    assert_eq!(protected[..12], packet[..12]);
    assert_ne!(protected[12..packet.len()], packet[12..]);
    assert_eq!(receiver.unprotect(&protected).unwrap(), packet);
    assert_eq!(receiver.unprotect(&protected), Err(SrtpError::Replayed));

    let mut tampered = sender.protect(&rtp_packet(8, b"remote desktop")).unwrap();
    tampered[14] ^= 1;
    assert_eq!(receiver.unprotect(&tampered), Err(SrtpError::AuthenticationFailed));
}

// oracle: property round-trip (a protected packet unprotects to the original)
#[test]
fn gcm_round_trip_and_tag_check() {
    let master = SrtpMasterKeys {
        key: [0x42; 16],
        salt: vec![0x24; 12],
    };
    let mut sender = SrtpContext::new(&master, KeystreamMode::GaloisCounterMode, 0).unwrap();
    let mut receiver = SrtpContext::new(&master, KeystreamMode::GaloisCounterMode, 0).unwrap();
    let packet = rtp_packet(1, b"nano");

    let protected = sender.protect(&packet).unwrap();

    assert_eq!(protected.len(), packet.len() + 16);
    assert_eq!(receiver.unprotect(&protected).unwrap(), packet);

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
