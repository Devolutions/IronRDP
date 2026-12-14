//! The state stock `mstsc` keeps under `HKCU\Software\Microsoft\Terminal Server Client`, shared so both clients list the same computers.
//!
//! `Default\MRU0` to `MRU9` list the recent computers as typed, newest first.
//! `Servers\<host>\UsernameHint` holds the account that last signed in to a host; the hosted control writes it once a sign-in completes.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::Security::Credentials::CredIsMarshaledCredentialW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows_core::{HSTRING, PCWSTR};

/// How many computers stock `mstsc` lists.
pub(crate) const RECENT_LIMIT: usize = 10;

const STOCK_KEY: &str = "Software\\Microsoft\\Terminal Server Client";

/// The Terminal Server Client key of the current user, or a private copy of it in tests.
pub(crate) struct Registry {
    root: String,
}

impl Registry {
    pub(crate) fn current_user() -> Self {
        Self {
            root: STOCK_KEY.to_owned(),
        }
    }

    /// The computers connected to before, newest first, as stock `mstsc` lists them.
    pub(crate) fn recent(&self) -> io::Result<Vec<String>> {
        let key = format!("{}\\Default", self.root);
        let mut recent = Vec::new();
        for slot in 0..RECENT_LIMIT {
            if let Some(entry) = read_text(HKEY_CURRENT_USER, &key, &format!("MRU{slot}"))? {
                let entry = entry.trim();
                if !entry.is_empty() {
                    recent.push(entry.to_owned());
                }
            }
        }
        Ok(recent)
    }

    /// Puts `address` first, dropping an earlier spelling of it and the oldest entry beyond the limit, and returns the new list.
    ///
    /// Every slot is written, the unused ones empty, as stock `mstsc` does.
    pub(crate) fn remember(&self, address: &str) -> io::Result<Vec<String>> {
        let mut recent = self.recent()?;
        // Stock `mstsc` compares entries without regard to case.
        recent.retain(|entry| !entry.eq_ignore_ascii_case(address));
        recent.insert(0, address.to_owned());
        recent.truncate(RECENT_LIMIT);
        let key = Key::create(&format!("{}\\Default", self.root))?;
        for slot in 0..RECENT_LIMIT {
            key.set_text(&format!("MRU{slot}"), recent.get(slot).map_or("", String::as_str))?;
        }
        Ok(recent)
    }

    /// The account that last signed in to `host`, unless it is a marshaled smart card or certificate credential.
    pub(crate) fn username_hint(&self, host: &str) -> io::Result<Option<String>> {
        // A registry key name cannot hold a backslash.
        if host.is_empty() || host.contains('\\') {
            return Ok(None);
        }
        let hint = read_text(
            HKEY_CURRENT_USER,
            &format!("{}\\Servers\\{host}", self.root),
            "UsernameHint",
        )?;
        Ok(hint.filter(|hint| {
            let wide = HSTRING::from(hint.as_str());
            // SAFETY: the string is NUL-terminated and outlives the call.
            !hint.trim().is_empty() && !unsafe { CredIsMarshaledCredentialW(PCWSTR(wide.as_ptr())) }.as_bool()
        }))
    }
}

/// An open registry key, closed when dropped.
struct Key(HKEY);

impl Key {
    fn create(path: &str) -> io::Result<Self> {
        let path = HSTRING::from(path);
        let mut handle = HKEY::default();
        // SAFETY: the path is NUL-terminated and `handle` receives the opened key.
        check(unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                None,
                &mut handle,
                None,
            )
        })?;
        Ok(Self(handle))
    }

    fn set_text(&self, name: &str, value: &str) -> io::Result<()> {
        let name = HSTRING::from(name);
        let data = value
            .encode_utf16()
            .chain(core::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>();
        // SAFETY: the key is open, the name is NUL-terminated, and `data` is a NUL-terminated UTF-16 string.
        check(unsafe { RegSetValueExW(self.0, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&data)) })
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by `create` and is not used afterwards.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// Reads a string value, or `None` when the key or the value does not exist.
fn read_text(hive: HKEY, path: &str, name: &str) -> io::Result<Option<String>> {
    let path = HSTRING::from(path);
    let name = HSTRING::from(name);
    let mut buffer = vec![0u16; 64];
    loop {
        let mut size = u32::try_from(size_of_val(buffer.as_slice())).unwrap_or(u32::MAX);
        // SAFETY: both names are NUL-terminated, and `buffer` holds `size` bytes.
        let status = unsafe {
            RegGetValueW(
                hive,
                PCWSTR(path.as_ptr()),
                PCWSTR(name.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status == ERROR_MORE_DATA {
            // `size` now holds the bytes the value needs, in UTF-16 units rounded up.
            buffer = vec![0u16; usize::try_from(size).unwrap_or(usize::MAX).div_ceil(2)];
            continue;
        }
        check(status)?;
        let text = buffer.split(|unit| *unit == 0).next().unwrap_or_default();
        return Ok(Some(String::from_utf16_lossy(text)));
    }
}

fn check(status: WIN32_ERROR) -> io::Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(
            i32::try_from(status.0).unwrap_or(i32::MAX),
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::sync::atomic::{AtomicU64, Ordering};

    use windows::Win32::System::Registry::{RegDeleteKeyW, RegDeleteTreeW};
    use windows_core::w;

    use super::*;

    /// A private Terminal Server Client key under `HKCU\Software\IronRDP-test`, deleted when dropped, so tests never touch the user's own state.
    pub(crate) struct Scratch {
        pub(crate) registry: Registry,
        owner: String,
    }

    impl Scratch {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let owner = format!(
                "Software\\IronRDP-test\\mstsc-{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            Self {
                registry: Registry {
                    root: format!("{owner}\\Terminal Server Client"),
                },
                owner,
            }
        }

        pub(crate) fn root(&self) -> &str {
            &self.registry.root
        }

        pub(crate) fn set(&self, subkey: &str, name: &str, value: &str) {
            Key::create(&format!("{}\\{subkey}", self.root()))
                .and_then(|key| key.set_text(name, value))
                .expect("scratch value is written");
        }

        pub(crate) fn get(&self, subkey: &str, name: &str) -> Option<String> {
            read_text(HKEY_CURRENT_USER, &format!("{}\\{subkey}", self.root()), name).expect("scratch value is read")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let owner = HSTRING::from(self.owner.as_str());
            // SAFETY: the key name is NUL-terminated and names the tree this scratch key created.
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(owner.as_ptr())) };
            // The shared parent goes with the last test that uses it, because a key that still has subkeys is not deleted.
            // SAFETY: the key name is a NUL-terminated literal.
            let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, w!("Software\\IronRDP-test")) };
        }
    }

    #[test]
    fn a_connection_moves_its_computer_first_without_duplicates_and_keeps_ten() {
        // oracle: mstsc.exe CTscSettings::UpdateRegMRU as disassembled: a case-insensitive match moves to MRU0, otherwise the entry is inserted there and MRU9 drops.
        let scratch = Scratch::new();
        let recent = &scratch.registry;
        assert!(recent.recent().expect("an absent list reads as empty").is_empty());

        for index in 0..11 {
            recent.remember(&format!("host{index}.example")).expect("remembered");
        }
        let expected = (1..11)
            .rev()
            .map(|index| format!("host{index}.example"))
            .collect::<Vec<_>>();
        assert_eq!(recent.recent().expect("read"), expected);

        let moved = recent.remember("HOST4.example:3390").expect("remembered");
        assert_eq!(moved[0], "HOST4.example:3390");
        assert_eq!(moved.len(), RECENT_LIMIT);
        // A different port is a different entry, as stock `mstsc` keeps the address as typed.
        assert!(moved.contains(&"host4.example".to_owned()));

        let again = recent.remember("host4.EXAMPLE:3390").expect("remembered");
        assert_eq!(again[0], "host4.EXAMPLE:3390");
        assert_eq!(
            again
                .iter()
                .filter(|entry| entry.eq_ignore_ascii_case("host4.example:3390"))
                .count(),
            1
        );
        assert_eq!(again[1..], moved[1..]);
    }

    #[test]
    fn the_list_skips_empty_slots_and_writes_every_slot() {
        let scratch = Scratch::new();
        scratch.set("Default", "MRU0", "first.example");
        scratch.set("Default", "MRU1", "");
        scratch.set("Default", "MRU3", "fourth.example");
        assert_eq!(
            scratch.registry.recent().expect("read"),
            ["first.example", "fourth.example"]
        );

        scratch.registry.remember("new.example").expect("remembered");
        let slots = (0..RECENT_LIMIT)
            .map(|slot| scratch.get("Default", &format!("MRU{slot}")))
            .collect::<Vec<_>>();
        let mut expected = vec![
            Some("new.example".to_owned()),
            Some("first.example".to_owned()),
            Some("fourth.example".to_owned()),
        ];
        expected.resize(RECENT_LIMIT, Some(String::new()));
        assert_eq!(slots, expected);
    }

    /// A certificate credential marshaled as Windows stores smart card sign-ins, which is not an account name.
    fn marshaled_certificate() -> String {
        use windows::Win32::Security::Credentials::{
            CERT_CREDENTIAL_INFO, CertCredential, CredFree, CredMarshalCredentialW,
        };
        let info = CERT_CREDENTIAL_INFO {
            cbSize: u32::try_from(size_of::<CERT_CREDENTIAL_INFO>()).expect("small structure"),
            rgbHashOfCert: [0x42; 20],
        };
        let mut marshaled = windows_core::PWSTR::null();
        // SAFETY: `info` is a valid certificate credential and `marshaled` receives a string freed below.
        unsafe { CredMarshalCredentialW(CertCredential, (&raw const info).cast(), &mut marshaled) }
            .expect("the credential marshals");
        // SAFETY: the call above returned a NUL-terminated string.
        let text = unsafe { marshaled.to_string() }.expect("the marshaled credential is UTF-16");
        // SAFETY: the string came from `CredMarshalCredentialW` and is not used afterwards.
        unsafe { CredFree(marshaled.as_ptr().cast()) };
        text
    }

    #[test]
    fn the_username_hint_is_read_per_host_and_marshaled_names_are_ignored() {
        let scratch = Scratch::new();
        scratch.set("Servers\\rdp.example", "UsernameHint", "CONTOSO\\alice");
        scratch.set("Servers\\card.example", "UsernameHint", &marshaled_certificate());

        assert_eq!(
            scratch.registry.username_hint("rdp.example").expect("read").as_deref(),
            Some("CONTOSO\\alice")
        );
        assert_eq!(
            scratch.registry.username_hint("RDP.EXAMPLE").expect("read").as_deref(),
            Some("CONTOSO\\alice")
        );
        assert_eq!(scratch.registry.username_hint("card.example").expect("read"), None);
        assert_eq!(scratch.registry.username_hint("other.example").expect("read"), None);
        assert_eq!(scratch.registry.username_hint("").expect("read"), None);
    }
}
