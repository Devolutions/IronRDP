use ironrdp_str::encoded::{ConversionError, EncodedString, Encoding, SecretString};

// oracle: mutant. Treating page 1252 as UTF-8 or bypassing the supplied mapping loses the euro sign.
// oracle: property round-trip
#[test]
fn ansi_conversion_uses_the_declared_page() {
    let value = EncodedString::from_wire(Encoding::Ansi(1252), vec![0x80]);
    assert_eq!(value.to_native(), Err(ConversionError::InvalidEncoding));
    assert_eq!(value.as_bytes(), &[0x80]);
    let text = value
        .to_native_with(|page, bytes| {
            assert_eq!((page, bytes), (1252, &[0x80][..]));
            Some(String::from("\u{20ac}"))
        })
        .unwrap();
    assert_eq!(text, "\u{20ac}");
    let encoded = EncodedString::from_native_with(Encoding::Ansi(1252), &text, |page, text| {
        assert_eq!((page, text), (1252, "\u{20ac}"));
        Some(vec![0x80])
    })
    .unwrap();
    assert_eq!(encoded, value);
}

// oracle: mutant. Even numeric bytes must be absent from secret diagnostics.
#[test]
fn secret_debug_hides_wire_bytes() {
    let secret = SecretString::from_native(Encoding::Unicode, "hidden").unwrap();
    assert_eq!(format!("{secret:?}"), "SecretString([REDACTED])");
    let password = secret.to_native().unwrap();
    assert!(!format!("{password:?}").contains("hidden"));
}

// oracle: mutant. Reading text cannot consume or rewrite a cookie.
#[test]
fn reading_a_text_shaped_cookie_preserves_the_original() {
    let cookie = SecretString::from_wire(Encoding::Unicode, vec![65, 0]);
    assert_eq!(&**cookie.to_native().unwrap(), "A");
    assert_eq!(cookie.as_bytes(), &[65, 0]);
}

// oracle: spec Unicode Standard §3.9, Tables 3-5 and 3-6
// U+1F600 encodes as surrogate pair D83D DE00 or four UTF-8 bytes.
#[rstest::rstest]
#[case::utf16(Encoding::Unicode, [0x3d, 0xd8, 0, 0xde])]
#[case::utf8(Encoding::Ansi(65001), [0xf0, 0x9f, 0x98, 0x80])]
fn built_in_encodings_bypass_legacy_mappings(#[case] encoding: Encoding, #[case] bytes: [u8; 4]) {
    let text = "\u{1f600}";
    let secret = SecretString::from_native_with(encoding, text, |_, _| unreachable!()).unwrap();
    assert_eq!(secret.as_bytes(), bytes);
    assert_eq!(&**secret.to_native_with(|_, _| unreachable!()).unwrap(), text);
}

// oracle: mutant. Invalid text stays available for opaque forwarding without substitution.
#[rstest::rstest]
#[case::surrogate(Encoding::Unicode, &[0, 0xd8], ConversionError::InvalidEncoding)]
#[case::partial_unit(Encoding::Unicode, &[0], ConversionError::InvalidEncoding)]
#[case::unicode_null(Encoding::Unicode, &[65, 0, 0, 0], ConversionError::EmbeddedNul)]
#[case::invalid_utf8(Encoding::Ansi(65001), &[0xff], ConversionError::InvalidEncoding)]
#[case::utf8_null(Encoding::Ansi(65001), &[0], ConversionError::EmbeddedNul)]
#[case::unspecified(Encoding::Ansi(0), &[65], ConversionError::InvalidEncoding)]
fn failed_conversion_preserves_the_wire_payload(
    #[case] encoding: Encoding,
    #[case] bytes: &[u8],
    #[case] error: ConversionError,
) {
    let secret = SecretString::from_wire(encoding, bytes.to_vec());
    assert_eq!(secret.to_native().unwrap_err(), error);
    assert_eq!(secret.as_bytes(), bytes);
    let value = EncodedString::from_wire(encoding, bytes.to_vec());
    assert_eq!(value.to_native(), Err(error));
    assert_eq!(value.as_bytes(), bytes);
}

// oracle: mutant. A legacy page never silently falls back to UTF-8.
#[test]
fn sending_legacy_text_requires_a_mapping() {
    assert_eq!(
        EncodedString::from_native(Encoding::Ansi(1252), "A"),
        Err(ConversionError::InvalidEncoding)
    );
}

// oracle: mutant. Neither input nor a custom conversion may introduce an embedded terminator.
#[test]
fn mappings_cannot_introduce_a_terminator() {
    let page = Encoding::Ansi(1252);
    let value = SecretString::from_wire(page, vec![65]);
    assert_eq!(
        value.to_native_with(|_, _| Some(String::from("\0"))).unwrap_err(),
        ConversionError::EmbeddedNul
    );
    assert_eq!(
        EncodedString::from_native_with(page, "A", |_, _| Some(vec![0])),
        Err(ConversionError::EmbeddedNul)
    );
    assert_eq!(
        SecretString::from_native(page, "a\0b").unwrap_err(),
        ConversionError::EmbeddedNul
    );
}

// oracle: mutant. Removing explicit wiping leaves the original bytes accessible.
#[test]
fn explicit_wipe_clears_secret_storage() {
    use zeroize::{Zeroize as _, ZeroizeOnDrop};

    let mut secret = SecretString::from_wire(Encoding::Unicode, vec![65, 0]);
    assert_zeroize_on_drop(&secret);
    secret.zeroize();
    assert!(secret.as_bytes().is_empty());
    return;

    fn assert_zeroize_on_drop<T: ZeroizeOnDrop>(_: &T) {}
}

proptest::proptest! {
    // oracle: property round-trip
    #[test]
    fn built_in_encodings_round_trip(text in "[^\\x00]{0,96}") {
        for encoding in [Encoding::Unicode, Encoding::Ansi(65001)] {
            let encoded = EncodedString::from_native(encoding, &text).unwrap();
            proptest::prop_assert_eq!(encoded.to_native().unwrap(), text.as_str());
        }
    }

    // oracle: mutant. Accepting a zero unit would let a terminator through text conversion.
    // oracle: reference Rust strict UTF-16 decoding over little-endian pairs.
    #[test]
    fn opaque_unicode_preserves_arbitrary_bytes(bytes in proptest::collection::vec(proptest::num::u8::ANY, 0..128)) {
        let units = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect::<Vec<_>>();
        let valid = bytes.len() % 2 == 0 && !units.contains(&0) && String::from_utf16(&units).is_ok();
        let secret = SecretString::from_wire(Encoding::Unicode, bytes.clone());
        proptest::prop_assert_eq!(secret.to_native().is_ok(), valid);
        proptest::prop_assert_eq!(secret.as_bytes(), bytes.as_slice());
    }
}
