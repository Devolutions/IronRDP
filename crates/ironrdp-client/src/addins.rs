//! Resolves the client add-in names that `mstsc /plugin:NAME` and `msrdc /plugin:NAME` accept.
//!
//! An add-in is registered as a subkey of `Software\Microsoft\Terminal Server Client\Default\OptionalAddIns`
//! whose `Name` value is the path of its DLL, for example the `WSLDVC_PACKAGE` key that WSL installs
//! for WSLg's start-menu plugin.

use std::path::PathBuf;

use anyhow::Context as _;
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{HSTRING, w};

const OPTIONAL_ADDINS_KEY: &str = r"Software\Microsoft\Terminal Server Client\Default\OptionalAddIns";

/// The DLL path registered for the add-in `name`, looked up for the current user first and then
/// for the machine.
pub fn resolve_optional_addin(name: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        !name.is_empty() && !name.contains('\\'),
        "invalid add-in name '{name}': expected the name of an OptionalAddIns registry key"
    );
    let subkey = HSTRING::from(format!(r"{OPTIONAL_ADDINS_KEY}\{name}"));
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .find_map(|root| read_name_value(root, &subkey))
        .map(PathBuf::from)
        .with_context(|| format!("no add-in named '{name}' is registered under HKCU or HKLM\\{OPTIONAL_ADDINS_KEY}"))
}

/// The `Name` string value of `subkey`, with environment variables expanded, if it exists.
fn read_name_value(root: HKEY, subkey: &HSTRING) -> Option<String> {
    // RRF_RT_REG_SZ also accepts REG_EXPAND_SZ data and returns it expanded.
    let flags = RRF_RT_REG_SZ;
    let mut size = 0u32;
    // SAFETY: `subkey` and the value name are null-terminated; with no buffer the call only
    // writes the required size in bytes to `size`.
    let status = unsafe { RegGetValueW(root, subkey, w!("Name"), flags, None, None, Some(&mut size)) };
    if status.is_err() || size == 0 {
        return None;
    }

    let mut buffer = vec![0u16; usize::try_from(size).ok()?.div_ceil(2)];
    // SAFETY: `buffer` holds `size` bytes, as `size` tells the call.
    let status = unsafe {
        RegGetValueW(
            root,
            subkey,
            w!("Name"),
            flags,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }

    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    let path = String::from_utf16(&buffer[..length]).ok()?;
    (!path.is_empty()).then_some(path)
}
