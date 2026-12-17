use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::rdp::capability_sets::Input;

// oracle: property round-trip
#[test]
fn ime_file_name_preserves_unpaired_surrogates() {
    let mut wire = [0; 84];
    wire[20..26].copy_from_slice(b"A\0\0\xd8B\0");
    let decoded: Input = decode(&wire).unwrap();
    // oracle: reference String::from_utf16 rejects a lone high surrogate.
    assert!(decoded.keyboard_ime_filename.to_native().is_err());
    assert_eq!(encode_vec(&decoded).unwrap(), wire);
}
