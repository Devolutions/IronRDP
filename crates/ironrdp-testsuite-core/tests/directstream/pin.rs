use ironrdp_directstream::pin::{CertificatePin, Fingerprint, PinError, encode_certificate};
use proptest::prelude::*;

use super::SERVER_CERTIFICATE;

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DTLS and pinning
fn pin_accepts_only_the_exact_certificate() {
    let pin = CertificatePin::from_base64(&encode_certificate(SERVER_CERTIFICATE)).expect("pin");
    assert_eq!(pin.der(), SERVER_CERTIFICATE);
    assert_eq!(pin.verify(SERVER_CERTIFICATE), Ok(()));

    let mut altered = SERVER_CERTIFICATE.to_vec();
    altered[3] ^= 1;
    assert_eq!(pin.verify(&altered), Err(PinError::Mismatch));
    assert_eq!(pin.verify(&SERVER_CERTIFICATE[..5]), Err(PinError::Mismatch));
    assert_eq!(pin.verify(&[]), Err(PinError::Mismatch));
}

#[test]
// oracle: mutant empty DER certificate pinned
fn invalid_pins_are_rejected() {
    assert_eq!(CertificatePin::from_der(Vec::new()), Err(PinError::Empty));
    assert_eq!(CertificatePin::from_base64(""), Err(PinError::Empty));
    assert_eq!(CertificatePin::from_base64("AQ"), Err(PinError::InvalidBase64));
    assert_eq!(CertificatePin::from_base64("A Q I D"), Err(PinError::InvalidBase64));
}

#[test]
// oracle: spec RFC 8122 §5, hash function token, then uppercase hex pairs separated by colons
fn fingerprint_sdp_format() {
    // SHA-256 of the empty string.
    let fingerprint = Fingerprint::of_certificate(b"");
    assert_eq!(
        fingerprint.to_sdp_value(),
        "sha-256 E3:B0:C4:42:98:FC:1C:14:9A:FB:F4:C8:99:6F:B9:24:27:AE:41:E4:64:9B:93:4C:A4:95:99:1B:78:52:B8:55"
    );
    assert_eq!(
        Fingerprint::from_sdp_value(
            "SHA-256 e3:b0:c4:42:98:fc:1c:14:9a:fb:f4:c8:99:6f:b9:24:27:ae:41:e4:64:9b:93:4c:a4:95:99:1b:78:52:b8:55"
        ),
        Some(fingerprint)
    );
}

#[test]
// oracle: mutant fingerprint digest pairs not checked for two hex digits
fn malformed_fingerprints_are_rejected() {
    let valid = Fingerprint::from_bytes([0xAB; 32]).to_sdp_value();
    assert!(Fingerprint::from_sdp_value(&valid).is_some());
    assert_eq!(Fingerprint::from_sdp_value(&valid.replace("sha-256", "sha-1")), None);
    assert_eq!(
        Fingerprint::from_sdp_value(valid.strip_suffix(":AB").expect("suffix")),
        None
    );
    assert_eq!(Fingerprint::from_sdp_value(&format!("{valid}:AB")), None);
    assert_eq!(Fingerprint::from_sdp_value(&valid.replacen("AB", "+B", 1)), None);
    assert_eq!(Fingerprint::from_sdp_value(&valid.replacen("AB", "A", 1)), None);
    assert_eq!(Fingerprint::from_sdp_value("sha-256"), None);
}

proptest! {
    #[test]
    // oracle: property round-trip
    fn fingerprint_round_trip(digest in any::<[u8; 32]>()) {
        let fingerprint = Fingerprint::from_bytes(digest);
        prop_assert_eq!(Fingerprint::from_sdp_value(&fingerprint.to_sdp_value()), Some(fingerprint));
    }

    #[test]
    // oracle: property round-trip
    fn pin_round_trip(der in proptest::collection::vec(any::<u8>(), 1..256)) {
        let pin = CertificatePin::from_base64(&encode_certificate(&der)).expect("pin");
        prop_assert_eq!(pin.verify(&der), Ok(()));
        prop_assert_eq!(pin.fingerprint(), Fingerprint::of_certificate(&der));
    }
}
