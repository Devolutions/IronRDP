use std::path::PathBuf;

use ironrdp_client::addins::resolve_optional_addin;
use rstest::rstest;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE, RegDeleteKeyW, RegSetKeyValueW,
};
use windows::core::{HSTRING, w};

const OPTIONAL_ADDINS_KEY: &str = r"Software\Microsoft\Terminal Server Client\Default\OptionalAddIns";

/// An add-in registered for the current user for the length of a test; the key is deleted on drop,
/// also when the test fails.
struct TemporaryAddIn {
    subkey: HSTRING,
}

impl TemporaryAddIn {
    fn register(name: &str, kind: REG_VALUE_TYPE, dll: &str) -> Self {
        let addin = Self {
            subkey: HSTRING::from(format!(r"{OPTIONAL_ADDINS_KEY}\{name}")),
        };
        let data: Vec<u16> = dll.encode_utf16().chain([0]).collect();
        let size = u32::try_from(data.len() * 2).expect("small value");
        // SAFETY: the key and value names are null-terminated, and `data` is a null-terminated
        // UTF-16 string of `size` bytes.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &addin.subkey,
                w!("Name"),
                kind.0,
                Some(data.as_ptr().cast()),
                size,
            )
        };
        status.ok().expect("register the test add-in");
        addin
    }
}

impl Drop for TemporaryAddIn {
    fn drop(&mut self) {
        // SAFETY: the key name is null-terminated.
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &self.subkey) };
    }
}

// oracle: mutant a resolve_optional_addin whose registry read always finds nothing
// oracle: mutant a resolve_optional_addin that returns REG_EXPAND_SZ paths unexpanded
#[rstest]
#[case::string("String", REG_SZ, r"C:\IronRdpTest\addin.dll", None)]
#[case::expandable_string("ExpandString", REG_EXPAND_SZ, r"%SystemRoot%\addin.dll", Some("SystemRoot"))]
fn a_registered_name_resolves_to_its_dll(
    #[case] suffix: &str,
    #[case] kind: REG_VALUE_TYPE,
    #[case] registered: &str,
    #[case] expanded_variable: Option<&str>,
) {
    let name = format!("IronRdpTestAddIn{}{suffix}", std::process::id());
    let _addin = TemporaryAddIn::register(&name, kind, registered);

    let expected = match expanded_variable {
        Some(variable) => {
            let value = std::env::var(variable).expect("the variable is set");
            registered.replace(&format!("%{variable}%"), &value)
        }
        None => registered.to_owned(),
    };
    assert_eq!(
        resolve_optional_addin(&name).expect("resolves"),
        PathBuf::from(expected)
    );
}

// oracle: mutant a resolve_optional_addin that appends the name to the OptionalAddIns key unchecked
#[test]
fn a_name_with_a_backslash_is_rejected() {
    // The name selects one subkey; a backslash would reach a different key.
    let error = resolve_optional_addin(r"..\AddIns\Evil").expect_err("must be rejected");
    assert!(error.to_string().contains("invalid add-in name"), "{error}");
}

// oracle: mutant a resolve_optional_addin whose error drops the name it could not find
#[test]
fn an_unregistered_name_is_reported() {
    let error = resolve_optional_addin("IronRdpTestAddInThatDoesNotExist").expect_err("must fail");
    assert!(
        error.to_string().contains("IronRdpTestAddInThatDoesNotExist"),
        "{error}"
    );
}
