use ironrdp_str::encoded::{ConversionError, EncodedString, Encoding, SecretString};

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

#[test]
fn secret_debug_hides_wire_bytes() {
    let secret = SecretString::from_native(Encoding::Unicode, "hidden").unwrap();
    assert_eq!(format!("{secret:?}"), "SecretString([REDACTED])");
}

#[test]
fn reading_a_text_shaped_cookie_preserves_the_original() {
    let cookie = SecretString::from_wire(Encoding::Unicode, vec![65, 0]);
    assert_eq!(&**cookie.to_native().unwrap(), "A");
    assert_eq!(cookie.as_bytes(), &[65, 0]);
}

#[test]
fn built_in_encodings_bypass_legacy_mappings() {
    for (encoding, bytes) in [
        (Encoding::Unicode, [0x3d, 0xd8, 0, 0xde]),
        (Encoding::Ansi(65001), [0xf0, 0x9f, 0x98, 0x80]),
    ] {
        let text = "\u{1f600}";
        let secret = SecretString::from_native_with(encoding, text, |_, _| unreachable!()).unwrap();
        assert_eq!(secret.as_bytes(), bytes);
        assert_eq!(&**secret.to_native_with(|_, _| unreachable!()).unwrap(), text);
    }
}

#[test]
fn failed_conversion_preserves_the_wire_payload() {
    use ConversionError::{EmbeddedNul, InvalidEncoding};
    for (encoding, bytes, error) in [
        (Encoding::Unicode, vec![0, 0xd8], InvalidEncoding),
        (Encoding::Unicode, vec![0], InvalidEncoding),
        (Encoding::Unicode, vec![65, 0, 0, 0], EmbeddedNul),
        (Encoding::Ansi(65001), vec![0xff], InvalidEncoding),
        (Encoding::Ansi(65001), vec![0], EmbeddedNul),
        (Encoding::Ansi(0), vec![65], InvalidEncoding),
    ] {
        let secret = SecretString::from_wire(encoding, bytes.clone());
        assert_eq!(secret.to_native().unwrap_err(), error);
        assert_eq!(secret.as_bytes(), bytes);
        let value = EncodedString::from_wire(encoding, bytes.clone());
        assert_eq!(value.to_native(), Err(error));
        assert_eq!(value.as_bytes(), bytes);
    }
}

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
    assert_eq!(
        EncodedString::from_native(page, "A"),
        Err(ConversionError::InvalidEncoding)
    );
}
