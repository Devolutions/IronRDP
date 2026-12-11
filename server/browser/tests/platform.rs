use ironrdp_browser::platform::Platform;

#[test]
fn alt_system_key_flag_is_confined_to_windows() {
    // oracle: reference chromiumembedded/cef@8ea0c73b5dbed1389c8dafb911a98c41246bb8cb:include/internal/cef_types.h.
    // oracle: spec Microsoft WM_SYSKEYDOWN §Parameters.
    assert!(!Platform::Linux.is_alt_system_key(true));
    assert!(!Platform::MacOs.is_alt_system_key(true));
    assert!(Platform::Windows.is_alt_system_key(true));
    assert!(!Platform::Windows.is_alt_system_key(false));
}
