use ironrdp_core::encode_vec;
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::{EncryptionLevel, EncryptionMethod};
use ironrdp_pdu::mcs::{DisconnectProviderUltimatum, DisconnectReason};
use ironrdp_pdu::x224::X224;
use ironrdp_rdpsec::{SecurityError, SharedSecurity};
use rc4::{KeyInit as _, Rc4, StreamCipher as _};
use rstest::rstest;

fn security(method: EncryptionMethod) -> SharedSecurity {
    SharedSecurity::new(&[0x11; 32], &[0x22; 32], method, EncryptionLevel::ClientCompatible).unwrap()
}

// oracle: spec MS-RDPBCGR §5.3.6.1
// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
// oracle: mutant allowing reuse of a clone after authentication failed.
#[test]
fn incorrect_mac_invalidates_every_handle() {
    let receiver = security(EncryptionMethod::BIT_128);
    let other = receiver.clone();
    let mut frame = hex::decode("800d47973a183602ec18954fb4").unwrap();
    frame[2] ^= 1;
    assert_eq!(
        receiver.decrypt_frame(Action::FastPath, &frame, None, None),
        Err(SecurityError::InvalidMac)
    );
    frame[2] ^= 1;
    assert_eq!(
        other.decrypt_frame(Action::FastPath, &frame, None, None),
        Err(SecurityError::InvalidState)
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.4.3 and §5.3.6
#[rstest]
// oracle: mutant accepting FIPS as an RC4 method.
#[case::fips(EncryptionMethod::FIPS, EncryptionLevel::Fips)]
#[case::weak_key_at_high_level(EncryptionMethod::BIT_40, EncryptionLevel::High)]
#[case::unencrypted_level(EncryptionMethod::BIT_128, EncryptionLevel::None)]
#[case::multiple_methods(EncryptionMethod::BIT_40 | EncryptionMethod::BIT_56, EncryptionLevel::ClientCompatible)]
fn rejects_unsupported_server_selections(#[case] method: EncryptionMethod, #[case] level: EncryptionLevel) {
    let result = SharedSecurity::new(&[1; 32], &[2; 32], method, level);
    assert_eq!(result.unwrap_err(), SecurityError::UnsupportedMethod);
}

// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
#[rstest]
#[case::rc4_40(
    EncryptionMethod::BIT_40,
    "7966996ed0fa7cdcc2931e1f6af814fedebb8d3a6f5843cd9c320a65b5fdf33796b66f8289d0930a04437054885a0dac2b96bb",
    "8a6d00c5c5c3440c09395fcf6a56"
)]
#[case::rc4_56(
    EncryptionMethod::BIT_56,
    "c9ea0b22a9b2459d5e7848160231d5da8420e6404d4f639678f874ccb719e852d53d14c59f8d08efcc4a897ccec7d48c63e388",
    "17a259ad95b855575c1995d3c003"
)]
#[case::rc4_128(
    EncryptionMethod::BIT_128,
    "fd0f1dc6ebd35d7973ad9f310777d0ff56d1458a4f0f669d115f7c2ac2f4b36706f6fd94586a3b0dafb0f1866d663432f10ebf",
    "588df2abacc2a46ab84d7a0405ab"
)]
fn consecutive_client_packets_match_reference(
    #[case] method: EncryptionMethod,
    #[case] first: &str,
    #[case] second: &str,
) {
    let client = security(method);
    let a = client
        .encrypt_with_header(b"\x40\0\0\0The quick brown fox jumps over the lazy dog")
        .unwrap();
    let b = client.encrypt_with_header(b"\x80\0\0\0second").unwrap();
    assert_eq!(&a[4..], hex::decode(first).unwrap());
    assert_eq!(&b[4..], hex::decode(second).unwrap());
}

// oracle: spec MS-RDPBCGR §5.3.7.1
// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
#[rstest]
#[case::rc4_40(EncryptionMethod::BIT_40, 0xc1, 0xa7)]
#[case::rc4_56(EncryptionMethod::BIT_56, 0xb3, 0x02)]
#[case::rc4_128(EncryptionMethod::BIT_128, 0x3c, 0x91)]
fn client_changes_keys_after_4096_sends(#[case] method: EncryptionMethod, #[case] last: u8, #[case] next: u8) {
    let client = security(method);
    let send = || client.encrypt_frame(&[4, 3, 0x60], 1003, None).unwrap()[10];
    for _ in 0..4095 {
        send();
    }
    assert_eq!(send(), last);
    assert_eq!(send(), next);
}

// oracle: spec MS-RDPBCGR §5.3.6.1.1 and §5.3.7.1
// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
#[rstest]
#[case::rc4_40(
    EncryptionMethod::BIT_40,
    "d1269ed7a1eaaae7",
    "c68e820761874bb9",
    "c00dac5ed4da4e18a96a05576b",
    "c00d8f2184c9b0c1df44cb3817"
)]
#[case::rc4_56(
    EncryptionMethod::BIT_56,
    "d177d2d7a1eaaae7",
    "a8588cefec17bc71",
    "c00d59e240f36ed553d1894ab3",
    "c00dcbe0fb82a251135050ce79"
)]
#[case::rc4_128(
    EncryptionMethod::BIT_128,
    "5f77d2d7a1eaaae7751dd13206e55d75",
    "47973a183602ec18",
    "c00deeb88aedca94119ef40052",
    "c00d1cb8898e0f80a647251c84"
)]
fn server_key_changes_without_resetting_the_salted_count(
    #[case] method: EncryptionMethod,
    #[case] server_key: &str,
    #[case] mac: &str,
    #[case] first: &str,
    #[case] second: &str,
) {
    let client = security(method);
    let receive = |frame: &[u8]| {
        let (plain, _) = client.decrypt_frame(Action::FastPath, frame, None, None).unwrap();
        assert_eq!(plain.as_ref(), &[0, 5, 3, 0, 0]);
    };
    // Generate only the repeated prefix with RustCrypto instead of storing 4,096 encrypted updates.
    let mut server = Rc4::new_from_slice(&hex::decode(server_key).unwrap()).unwrap();
    let mut frame = [0x80, 13, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0];
    hex::decode_to_slice(mac, &mut frame[2..10]).unwrap();
    for _ in 0..4096 {
        let mut packet = frame;
        server.apply_keystream(&mut packet[10..]);
        receive(&packet);
    }
    receive(&hex::decode(first).unwrap());
    receive(&hex::decode(second).unwrap());
}

// oracle: spec MS-RDPBCGR §2.2.2.3
#[test]
fn disconnect_ultimatum_is_unchanged_by_decryption() {
    let frame = encode_vec(&X224(DisconnectProviderUltimatum {
        reason: DisconnectReason::UserRequested,
    }))
    .unwrap();
    let (plain, byte_count) = security(EncryptionMethod::BIT_128)
        .decrypt_frame(Action::X224, &frame, None, None)
        .unwrap();
    assert_eq!(plain.as_ref(), frame);
    assert_eq!(byte_count, frame.len());
}
