use ironrdp_str::encoded::{EncodedString, Encoding, SecretString};

#[test]
fn ansi_conversion_uses_the_declared_page() {
    let value = EncodedString::from_wire(Encoding::Ansi(1252), vec![0x80]);
    assert!(value.to_native().is_err());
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
fn opaque_secrets_require_explicit_text_access() {
    let secret = SecretString::from_wire(Encoding::Unicode, vec![0, 0xd8]);
    assert!(secret.to_native().is_err());
    assert_eq!(secret.as_bytes(), &[0, 0xd8]);
    let cookie = SecretString::from_wire(Encoding::Unicode, vec![65, 0, 0, 0]);
    assert!(cookie.to_native().is_err());
    assert_eq!(cookie.as_bytes(), &[65, 0, 0, 0]);
    let password = SecretString::from_native(Encoding::Unicode, "hidden").unwrap();
    assert_eq!(&**password.to_native().unwrap(), "hidden");
    assert!(!format!("{password:?}").contains("hidden"));
}
