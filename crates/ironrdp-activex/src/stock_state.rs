//! Per-server state shared with mstscax.dll under `HKCU\Software\Microsoft\Terminal Server Client`.
//!
//! Each remote computer has a `Servers\<host>` key, named by the host without its port.
//! It holds `UsernameHint`, the account that last signed in, and `CertHash`, the SHA-256 of a leaf certificate the user chose to trust.
//! Public mode reads and writes neither, as in mstscax.dll.

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_BINARY, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_BINARY,
    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows_core::{Error, HRESULT, HSTRING, PCWSTR, Result};

/// The key mstsc.exe and mstscax.dll keep their per-user state under.
pub(crate) const TERMINAL_SERVER_CLIENT_KEY: &str = "Software\\Microsoft\\Terminal Server Client";

const CERT_HASH: &str = "CertHash";
const USERNAME_HINT: &str = "UsernameHint";

/// The host of `endpoint`, which is `host:port` or `[address]:port`, without its port or brackets.
pub(crate) fn endpoint_host(endpoint: &str) -> &str {
    let endpoint = endpoint.trim();
    if let Some(rest) = endpoint.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(address, _)| address);
    }
    match endpoint.rsplit_once(':') {
        Some((host, port))
            if !host.contains(':') && !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            host
        }
        _ => endpoint,
    }
}

/// Whether a remembered certificate may stand in for validation that failed for `reason`.
///
/// mstscax.dll honours a stored `CertHash` when validation reports an untrusted issuer or a name mismatch.
/// An expired, revoked or malformed certificate is shown to the user again.
pub(crate) fn exception_covers(reason: &str) -> bool {
    let Some(detail) = reason.strip_prefix("invalid peer certificate: ") else {
        return false;
    };
    matches!(detail, "UnknownIssuer" | "NotValidForName") || detail.starts_with("certificate not valid for name ")
}

/// Whether `fingerprint` is the certificate the user chose to trust for `host`.
pub(crate) fn cert_hash_matches(root: &str, host: &str, fingerprint: &[u8; 32]) -> bool {
    let Some(key) = server_key(root, host) else {
        return false;
    };
    let mut stored = [0u8; 32];
    match read_binary(&key, CERT_HASH, &mut stored) {
        Ok(Some(size)) => size == stored.len() && stored == *fingerprint,
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(%error, "Unable to read the trusted certificate of a remote computer");
            false
        }
    }
}

/// Records that the user trusts the certificate with `fingerprint` for `host`.
pub(crate) fn persist_cert_hash(root: &str, host: &str, fingerprint: &[u8; 32]) -> Result<()> {
    let key = server_key(root, host).ok_or_else(invalid_host)?;
    write_value(&key, CERT_HASH, REG_BINARY, fingerprint)
}

/// The account a sign-in used, as `DOMAIN\user` or the user name alone, or `None` without a user name.
pub(crate) fn hint_account(domain: &str, user_name: &str) -> Option<String> {
    let user_name = user_name.trim();
    let domain = domain.trim();
    if user_name.is_empty() {
        None
    } else if domain.is_empty() || user_name.contains(['\\', '@']) {
        Some(user_name.to_owned())
    } else {
        Some(format!("{domain}\\{user_name}"))
    }
}

/// Records `account` as the one that last signed in to `host`, which mstsc.exe offers the next time.
pub(crate) fn persist_username_hint(root: &str, host: &str, account: &str) -> Result<()> {
    let key = server_key(root, host).ok_or_else(invalid_host)?;
    let data = account
        .encode_utf16()
        .chain(core::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<u8>>();
    write_value(&key, USERNAME_HINT, REG_SZ, &data)
}

/// The `Servers\<host>` key under `root`, or `None` for a host that cannot name a registry key.
fn server_key(root: &str, host: &str) -> Option<String> {
    // A backslash changes the registry path and Win32 truncates names at NUL.
    let valid = !host.is_empty() && host.encode_utf16().count() <= 255 && !host.contains(['\\', '\0']);
    valid.then(|| format!("{root}\\Servers\\{host}"))
}

fn invalid_host() -> Error {
    Error::new(
        HRESULT::from_win32(87),
        "the remote computer name cannot name a registry key",
    )
}

/// Reads a binary value into `buffer`, returning its size, or `None` when the key or the value does not exist.
fn read_binary(key: &str, name: &str, buffer: &mut [u8]) -> Result<Option<usize>> {
    let key = HSTRING::from(key);
    let name = HSTRING::from(name);
    let mut size = u32::try_from(buffer.len()).map_err(|_| Error::from_hresult(HRESULT::from_win32(87)))?;
    // SAFETY: both names are NUL-terminated, and `buffer` holds `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_BINARY,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(status)?;
    Ok(Some(usize::try_from(size).unwrap_or(usize::MAX)))
}

fn write_value(key: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> Result<()> {
    let key = HSTRING::from(key);
    let name = HSTRING::from(name);
    let mut handle = HKEY::default();
    // SAFETY: the key name is NUL-terminated and `handle` receives the opened key.
    check(unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut handle,
            None,
        )
    })?;
    // SAFETY: `handle` was opened above, the name is NUL-terminated, and `data` is valid for the call.
    let written = unsafe { RegSetValueExW(handle, PCWSTR(name.as_ptr()), None, kind, Some(data)) };
    // SAFETY: `handle` was opened above and is not used afterwards.
    let _ = unsafe { RegCloseKey(handle) };
    check(written)
}

fn check(status: WIN32_ERROR) -> Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(Error::from_hresult(HRESULT::from_win32(status.0)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::sync::atomic::{AtomicU64, Ordering};

    use windows::Win32::System::Registry::{RRF_RT_REG_SZ, RegDeleteTreeW};

    use super::*;

    /// A unique test-only Terminal Server Client key under `HKCU\Software`, deleted when dropped.
    pub(crate) struct ScratchRoot {
        pub(crate) path: &'static str,
        owner: String,
    }

    impl ScratchRoot {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let owner = format!(
                "Software\\IronRDP-test-activex-{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = Box::leak(format!("{owner}\\Terminal Server Client").into_boxed_str());
            Self { path, owner }
        }
    }

    impl Drop for ScratchRoot {
        fn drop(&mut self) {
            let owner = HSTRING::from(self.owner.as_str());
            // SAFETY: the key name is NUL-terminated and names the tree this root created.
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(owner.as_ptr())) };
        }
    }

    pub(crate) fn read_text(root: &str, host: &str, name: &str) -> Option<String> {
        let key = HSTRING::from(format!("{root}\\Servers\\{host}"));
        let name = HSTRING::from(name);
        let mut buffer = [0u16; 256];
        let mut size = u32::try_from(size_of_val(&buffer)).expect("small buffer");
        // SAFETY: both names are NUL-terminated, and `buffer` holds `size` bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        (status == ERROR_SUCCESS)
            .then(|| String::from_utf16_lossy(buffer.split(|unit| *unit == 0).next().unwrap_or_default()))
    }

    #[test]
    fn endpoint_host_drops_the_port_and_the_brackets() {
        // oracle: reference mstscax.dll uses the computer name alone as the server key.
        for (endpoint, host) in [
            ("server.example:3389", "server.example"),
            ("SERVER:3390", "SERVER"),
            ("[fe80::1]:3389", "fe80::1"),
            ("192.0.2.4:3389", "192.0.2.4"),
            ("server.example", "server.example"),
            ("fe80::1", "fe80::1"),
            ("server.example:", "server.example:"),
        ] {
            assert_eq!(endpoint_host(endpoint), host, "{endpoint}");
        }
    }

    #[test]
    fn a_remembered_certificate_covers_only_an_untrusted_issuer_or_a_name_mismatch() {
        // oracle: reference mstscax.dll remembers issuer and name errors only; rustls 0.23.46 supplies their text.
        for reason in [
            "invalid peer certificate: UnknownIssuer",
            "invalid peer certificate: NotValidForName",
            "invalid peer certificate: certificate not valid for name \"rdp.example\"; certificate is only valid for DnsName(\"other.example\")",
        ] {
            assert!(exception_covers(reason), "{reason}");
        }
        for reason in [
            "invalid peer certificate: certificate expired: verification time 2 (UNIX), but certificate is not valid after 1 (1 seconds ago)",
            "invalid peer certificate: certificate not valid until 2 (UNIX), but current time is 1 (1 seconds ago)",
            "invalid peer certificate: Revoked",
            "invalid peer certificate: BadSignature",
            "invalid peer certificate: UnknownIssuerSomething",
            "UnknownIssuer",
            "",
        ] {
            assert!(!exception_covers(reason), "{reason}");
        }
    }

    #[test]
    fn a_trusted_certificate_matches_only_its_host_and_fingerprint() {
        // oracle: reference mstscax.dll stores the binary certificate fingerprint in the host's CertHash.
        let root = ScratchRoot::new();
        let trusted = [0x5a; 32];
        let other = [0xa5; 32];

        assert!(!cert_hash_matches(root.path, "rdp.example", &trusted));
        persist_cert_hash(root.path, "rdp.example", &trusted).expect("the fingerprint is stored");

        let mut stored = [0; 32];
        let key = format!("{}\\Servers\\rdp.example", root.path);
        assert_eq!(
            read_binary(&key, "CertHash", &mut stored).expect("the fingerprint is readable"),
            Some(trusted.len())
        );
        assert_eq!(stored, trusted);
        assert!(cert_hash_matches(root.path, "rdp.example", &trusted));
        // Registry key names ignore case, as host names do.
        assert!(cert_hash_matches(root.path, "RDP.EXAMPLE", &trusted));
        assert!(!cert_hash_matches(root.path, "rdp.example", &other));
        assert!(!cert_hash_matches(root.path, "other.example", &trusted));
    }

    #[test]
    fn a_host_that_cannot_name_a_key_is_never_trusted_or_written() {
        // oracle: reference Win32 registry paths separate keys with backslashes and terminate at NUL.
        let root = ScratchRoot::new();
        let fingerprint = [1; 32];
        for host in ["", "bad\\host", "bad\0host"] {
            assert!(persist_cert_hash(root.path, host, &fingerprint).is_err(), "{host}");
            assert!(persist_username_hint(root.path, host, "user").is_err(), "{host}");
            assert!(!cert_hash_matches(root.path, host, &fingerprint), "{host}");
        }
    }

    #[test]
    fn the_username_hint_is_a_string_under_the_server_key() {
        // oracle: reference mstscax.dll stores the account as a UsernameHint string.
        let root = ScratchRoot::new();
        persist_username_hint(root.path, "rdp.example", "CONTOSO\\alice").expect("the hint is stored");
        assert_eq!(
            read_text(root.path, "rdp.example", "UsernameHint").as_deref(),
            Some("CONTOSO\\alice")
        );

        persist_username_hint(root.path, "rdp.example", "bob@contoso.test").expect("the hint is replaced");
        assert_eq!(
            read_text(root.path, "rdp.example", "UsernameHint").as_deref(),
            Some("bob@contoso.test")
        );
    }

    #[test]
    fn the_hint_account_joins_the_domain_unless_the_name_already_carries_one() {
        // oracle: reference Windows sign-in accepts DOMAIN\user or user@domain as qualified account names.
        for (domain, user_name, account) in [
            ("CONTOSO", "alice", Some("CONTOSO\\alice")),
            ("", "alice", Some("alice")),
            ("CONTOSO", "alice@contoso.test", Some("alice@contoso.test")),
            ("CONTOSO", "OTHER\\alice", Some("OTHER\\alice")),
            ("CONTOSO", " ", None),
        ] {
            assert_eq!(
                hint_account(domain, user_name).as_deref(),
                account,
                "{domain} {user_name}"
            );
        }
    }
}
