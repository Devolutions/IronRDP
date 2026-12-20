//! Per-server state under `HKCU\Software\Microsoft\Terminal Server Client`.
//!
//! Each remote computer has a `Servers\<host>` key, named by the host without its port.
//! The `CertHash` value stores the SHA-256 of a leaf certificate the user chose to trust.
//! Static analysis of mstscax.dll suggests that `CertHash` is shared with the Windows client; live interoperability has not been verified.
//! This control leaves `UsernameHint` unchanged, because `ironrdp-session` reports login completion without the account that signed in.
//! Public mode neither reads nor writes `CertHash`.

use sha2::{Digest as _, Sha256};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_BINARY, REG_OPTION_NON_VOLATILE, REG_VALUE_TYPE, RRF_RT_REG_BINARY,
    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows_core::{Error, HRESULT, HSTRING, PCWSTR, Result};

/// The key mstsc.exe and mstscax.dll keep their per-user state under.
const TERMINAL_SERVER_CLIENT_KEY: &str = "Software\\Microsoft\\Terminal Server Client";

/// The key earlier releases of this control kept their own certificate exceptions under.
const LEGACY_EXCEPTION_KEY: &str = "Software\\Devolutions\\IronRDP\\ActiveX\\TrustedCertificates";

const CERT_HASH: &str = "CertHash";
const LEGACY_FINGERPRINT: &str = "Sha256";

/// The registry keys a control reads and writes its shared per-server state under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StateStore {
    /// The key holding `Servers\<host>`.
    pub(crate) root: &'static str,
    /// The key earlier releases of this control kept certificate exceptions under, which is read but never written, or `None` to ignore them.
    pub(crate) legacy_exceptions: Option<&'static str>,
}

impl StateStore {
    /// The current user's state, as mstscax.dll keeps it, together with the exceptions earlier releases of this control remembered.
    pub(crate) const USER: Self = Self {
        root: TERMINAL_SERVER_CLIENT_KEY,
        legacy_exceptions: Some(LEGACY_EXCEPTION_KEY),
    };

    /// Whether the user chose to trust the certificate with `fingerprint` for the computer `endpoint` names, and that choice covers a validation that failed for `reason`.
    pub(crate) fn trusts(self, endpoint: &str, fingerprint: &[u8; 32], reason: &str) -> bool {
        if !exception_covers(reason) {
            // A rustls upgrade that rewords a covered failure shows up here rather than as a silently missing exception.
            tracing::debug!(reason, "A remembered certificate cannot cover this validation failure");
            return false;
        }
        cert_hash_matches(self.root, endpoint_host(endpoint), fingerprint)
            || self.legacy_exceptions.is_some_and(|legacy| {
                fingerprint_matches(&legacy_exception_key(legacy, endpoint), LEGACY_FINGERPRINT, fingerprint)
            })
    }
}

/// The host of `endpoint`, which is `host:port` or `[address]:port`, without its port or brackets.
///
/// Bracketed IP literals follow [RFC 3986 § 3.2.2, "Host"].
///
/// [RFC 3986 § 3.2.2, "Host"]: https://www.rfc-editor.org/rfc/rfc3986#section-3.2.2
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
/// mstscax.dll honours a stored `CertHash` only when validation reports nothing but an untrusted issuer or a name mismatch.
/// An expired, revoked or malformed certificate is shown to the user again.
///
/// `reason` is the `Display` text of the `rustls::Error` that `ironrdp-tls` reports, which rustls does not keep stable.
/// The tests build that text with this crate's `rustls` dev-dependency, so it must stay the rustls `ironrdp-tls` links.
/// A reworded reason fails closed: the warning is shown again.
fn exception_covers(reason: &str) -> bool {
    let Some(detail) = reason.strip_prefix("invalid peer certificate: ") else {
        return false;
    };
    matches!(detail, "UnknownIssuer" | "NotValidForName") || detail.starts_with("certificate not valid for name ")
}

/// Whether the certificate warning offers to remember the certificate, which public mode and failures an exception cannot cover never do.
pub(crate) fn can_remember(public_mode: bool, reason: &str) -> bool {
    !public_mode && exception_covers(reason)
}

/// Whether `fingerprint` is the certificate the user chose to trust for `host`.
fn cert_hash_matches(root: &str, host: &str, fingerprint: &[u8; 32]) -> bool {
    server_key(root, host).is_some_and(|key| fingerprint_matches(&key, CERT_HASH, fingerprint))
}

/// The key an earlier release of this control kept the exception for `endpoint` under, named by the SHA-256 of the lowercase endpoint.
pub(crate) fn legacy_exception_key(legacy_root: &str, endpoint: &str) -> String {
    let identifier = Sha256::digest(endpoint.trim().to_ascii_lowercase().as_bytes());
    let mut key = String::with_capacity(legacy_root.len() + 1 + identifier.len() * 2);
    key.push_str(legacy_root);
    key.push('\\');
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in identifier {
        key.push(char::from(HEX[usize::from(byte >> 4)]));
        key.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    key
}

fn fingerprint_matches(key: &str, name: &str, fingerprint: &[u8; 32]) -> bool {
    let mut stored = [0u8; 32];
    match read_binary(key, name, &mut stored) {
        Ok(Some(size)) => size == 32 && stored == *fingerprint,
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(%error, "Unable to read the trusted certificate of a remote computer");
            false
        }
    }
}

/// Records that the user trusts the certificate with `fingerprint` for the computer `endpoint` names, on every port.
pub(crate) fn persist_cert_hash(root: &str, endpoint: &str, fingerprint: &[u8; 32]) -> Result<()> {
    let key = server_key(root, endpoint_host(endpoint)).ok_or_else(|| {
        Error::new(
            HRESULT::from_win32(87),
            "the remote computer name cannot name a registry key",
        )
    })?;
    write_value(&key, CERT_HASH, REG_BINARY, fingerprint)
}

/// The `Servers\<host>` key under `root`, or `None` for a host that cannot name a registry key.
fn server_key(root: &str, host: &str) -> Option<String> {
    // A backslash changes the registry path and Win32 truncates names at NUL.
    let valid = !host.is_empty() && host.encode_utf16().count() <= 255 && !host.contains(['\\', '\0']);
    valid.then(|| format!("{root}\\Servers\\{host}"))
}

/// Reads a binary value into `buffer`, returning its size, or `None` when the key or the value does not exist.
fn read_binary(key: &str, name: &str, buffer: &mut [u8; 32]) -> Result<Option<u32>> {
    let key = HSTRING::from(key);
    let name = HSTRING::from(name);
    let mut size = 32;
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
    Ok(Some(size))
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

    use rstest::rstest;
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::{CertificateError, Error as TlsError};
    use windows::Win32::System::Registry::{REG_SZ, RRF_RT_REG_SZ, RegDeleteTreeW};

    use super::*;

    const UNKNOWN_ISSUER: &str = "invalid peer certificate: UnknownIssuer";
    const EXPIRED: &str = "invalid peer certificate: Expired";

    /// A unique test-only Terminal Server Client key and legacy exception key under `HKCU\Software`, deleted when dropped.
    pub(crate) struct ScratchRoot {
        pub(crate) path: &'static str,
        legacy: &'static str,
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
            let legacy = Box::leak(format!("{owner}\\TrustedCertificates").into_boxed_str());
            Self { path, legacy, owner }
        }

        /// The store a control under test uses, with both keys inside this root.
        pub(crate) fn store(&self) -> StateStore {
            StateStore {
                root: self.path,
                legacy_exceptions: Some(self.legacy),
            }
        }

        fn persist_legacy_exception(&self, endpoint: &str, fingerprint: &[u8; 32]) {
            write_value(
                &legacy_exception_key(self.legacy, endpoint),
                LEGACY_FINGERPRINT,
                REG_BINARY,
                fingerprint,
            )
            .expect("the legacy exception is stored");
        }

        /// Stores `value` as the string `name` of the server key for `host`.
        pub(crate) fn persist_text(&self, host: &str, name: &str, value: &str) {
            let data = value
                .encode_utf16()
                .chain(core::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>();
            let key = server_key(self.path, host).expect("a valid host");
            write_value(&key, name, REG_SZ, &data).expect("the value is stored");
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

    #[rstest]
    // oracle: mutant keeps the port in the server key name.
    #[case::name_and_port("server.example:3389", "server.example")]
    #[case::ipv4_and_port("192.0.2.4:3389", "192.0.2.4")]
    // oracle: mutant folds the case, which registry key names already ignore.
    #[case::upper_case_name("SERVER:3390", "SERVER")]
    // oracle: spec RFC 3986 §3.2.2, an IPv6 literal host is enclosed in brackets.
    #[case::bracketed_ipv6("[fe80::1]:3389", "fe80::1")]
    // oracle: mutant strips a trailing component from a name with no port.
    #[case::bare_name("server.example", "server.example")]
    // oracle: mutant takes the last group of an unbracketed IPv6 address for a port.
    #[case::bare_ipv6("fe80::1", "fe80::1")]
    // oracle: mutant drops a colon that no port follows.
    #[case::empty_port("server.example:", "server.example:")]
    fn endpoint_host_drops_the_port_and_the_brackets(#[case] endpoint: &str, #[case] host: &str) {
        assert_eq!(endpoint_host(endpoint), host);
    }

    #[rstest]
    // oracle: reference mstscax.dll 10.0.26100.9711 disassembly, CTscCertErrorDialog::MustDisplayDialog consults CertHash only for CERT_E_CN_NO_MATCH and an untrusted root or partial chain, never for an expired certificate.
    #[case::unknown_issuer(CertificateError::UnknownIssuer, true)]
    #[case::name_mismatch(CertificateError::NotValidForName, true)]
    #[case::name_mismatch_with_context(
        CertificateError::NotValidForNameContext {
            expected: ServerName::try_from("rdp.example").expect("valid name"),
            presented: vec!["DnsName(\"other.example\")".to_owned()],
        },
        true
    )]
    #[case::expired(CertificateError::Expired, false)]
    #[case::expired_with_context(
        CertificateError::ExpiredContext {
            time: UnixTime::since_unix_epoch(core::time::Duration::from_secs(2)),
            not_after: UnixTime::since_unix_epoch(core::time::Duration::from_secs(1)),
        },
        false
    )]
    #[case::not_valid_yet(CertificateError::NotValidYet, false)]
    #[case::revoked(CertificateError::Revoked, false)]
    #[case::bad_signature(CertificateError::BadSignature, false)]
    fn a_remembered_certificate_covers_only_an_untrusted_issuer_or_a_name_mismatch(
        #[case] error: CertificateError,
        #[case] covered: bool,
    ) {
        // The reason is the text rustls reports, so a rustls upgrade that rewords it fails here.
        let reason = TlsError::InvalidCertificate(error).to_string();
        assert_eq!(exception_covers(&reason), covered, "{reason}");
    }

    #[rstest]
    // oracle: mutant matches the variant name as a prefix or without the rustls error prefix.
    #[case::longer_variant("invalid peer certificate: UnknownIssuerSomething")]
    #[case::bare_variant("UnknownIssuer")]
    #[case::empty("")]
    fn a_reason_that_is_not_a_covered_rustls_error_is_not_covered(#[case] reason: &str) {
        assert!(!exception_covers(reason));
    }

    #[rstest]
    // oracle: reference mstscax.dll 10.0.26100.9711 disassembly, CTscServerAuthErrorDialog::MustDisplayDialog ignores CertHash in PublicMode.
    #[case::public_mode(true, UNKNOWN_ISSUER, false)]
    // oracle: reference mstscax.dll 10.0.26100.9711 disassembly, CTscCertErrorDialog::MustDisplayDialog never remembers an expired certificate.
    #[case::uncovered_failure(false, EXPIRED, false)]
    // oracle: reference mstscax.dll 10.0.26100.9711 disassembly, CTscCertErrorDialog::MustDisplayDialog consults CertHash outside PublicMode when the only errors are an untrusted root or a name mismatch.
    #[case::covered_failure(false, UNKNOWN_ISSUER, true)]
    fn the_warning_offers_to_remember_only_a_covered_failure_outside_public_mode(
        #[case] public_mode: bool,
        #[case] reason: &str,
        #[case] offered: bool,
    ) {
        assert_eq!(can_remember(public_mode, reason), offered);
    }

    #[test]
    fn a_trusted_certificate_matches_only_its_host_and_fingerprint() {
        // oracle: reference mstscax.dll 10.0.26100.9711 disassembly, CTscServerAuthErrorDialog::MustDisplayDialog compares the leaf SHA-256 with the binary CertHash under Servers\<server>.
        let root = ScratchRoot::new();
        let trusted = [0x5a; 32];
        let other = [0xa5; 32];

        assert!(!cert_hash_matches(root.path, "rdp.example", &trusted));
        persist_cert_hash(root.path, "rdp.example", &trusted).expect("the fingerprint is stored");

        let mut stored = [0; 32];
        let key = format!("{}\\Servers\\rdp.example", root.path);
        assert_eq!(
            read_binary(&key, "CertHash", &mut stored).expect("the fingerprint is readable"),
            Some(32)
        );
        assert_eq!(stored, trusted);
        assert!(cert_hash_matches(root.path, "rdp.example", &trusted));
        // oracle: spec Microsoft Learn "Structure of the Registry", paragraph 2, key names are not case sensitive.
        assert!(cert_hash_matches(root.path, "RDP.EXAMPLE", &trusted));
        assert!(!cert_hash_matches(root.path, "rdp.example", &other));
        assert!(!cert_hash_matches(root.path, "other.example", &trusted));
    }

    #[test]
    fn a_stored_cert_hash_covers_every_port_of_its_host_for_the_errors_it_covers() {
        // oracle: reference mstscax.dll 10.0.26100.9711 disassembly, CertHash sits under Servers\<server> with no port, and an expired certificate always prompts.
        let root = ScratchRoot::new();
        let store = root.store();
        let fingerprint = [0x5a; 32];
        assert!(!store.trusts("rdp.example:3389", &fingerprint, UNKNOWN_ISSUER));

        persist_cert_hash(root.path, "rdp.example:3389", &fingerprint).expect("the fingerprint is stored");
        let mut stored = [0; 32];
        let key = format!("{}\\Servers\\rdp.example", root.path);
        assert_eq!(read_binary(&key, "CertHash", &mut stored).unwrap(), Some(32));
        assert_eq!(stored, fingerprint);
        assert!(store.trusts("rdp.example:3389", &fingerprint, UNKNOWN_ISSUER));
        assert!(store.trusts("rdp.example:3390", &fingerprint, UNKNOWN_ISSUER));
        assert!(!store.trusts("rdp.example:3389", &fingerprint, EXPIRED));
        assert!(!store.trusts("rdp.example:3389", &[0xa5; 32], UNKNOWN_ISSUER));
    }

    #[test]
    fn an_exception_an_earlier_release_remembered_is_still_honoured_for_the_errors_it_covers() {
        // oracle: mutant drops the legacy lookup or applies it to a failure a remembered certificate cannot cover.
        let root = ScratchRoot::new();
        let store = root.store();
        let fingerprint = [0x5a; 32];
        root.persist_legacy_exception("rdp.example:3389", &fingerprint);

        assert!(store.trusts("RDP.EXAMPLE:3389", &fingerprint, UNKNOWN_ISSUER));
        assert!(!store.trusts("rdp.example:3389", &fingerprint, EXPIRED));
        assert!(!store.trusts("rdp.example:3389", &[0xa5; 32], UNKNOWN_ISSUER));
        // Earlier releases keyed exceptions by endpoint, port included.
        assert!(!store.trusts("rdp.example:3390", &fingerprint, UNKNOWN_ISSUER));
    }

    #[test]
    fn a_store_without_a_legacy_key_never_reads_one() {
        // oracle: mutant consults the legacy exceptions when the store names none.
        let root = ScratchRoot::new();
        let fingerprint = [0x5a; 32];
        root.persist_legacy_exception("rdp.example:3389", &fingerprint);
        let store = StateStore {
            legacy_exceptions: None,
            ..root.store()
        };

        assert!(!store.trusts("rdp.example:3389", &fingerprint, UNKNOWN_ISSUER));
    }

    #[rstest]
    #[case::same_case("server.example.test:3389")]
    #[case::upper_case("SERVER.EXAMPLE.TEST:3389")]
    #[case::surrounding_blanks(" server.example.test:3389 ")]
    fn the_legacy_key_is_the_digest_of_the_trimmed_lowercase_endpoint(#[case] endpoint: &str) {
        // oracle: reference Devolutions/IronRDP@1b70ae72678ef913d451441e009a53c108b88839:crates/ironrdp-activex/src/control.rs `certificate_exception_key` keys an exception by the SHA-256 of the trimmed lowercase endpoint, port included; the digest of "server.example.test:3389" was computed independently with .NET SHA256.
        assert_eq!(
            legacy_exception_key("Legacy", endpoint),
            "Legacy\\4242C11930F7310778CCA240F75920890E8B233FAAC3DD6796A79193BD6DDC19"
        );
    }

    #[test]
    fn a_legacy_key_differs_by_port() {
        // oracle: reference Devolutions/IronRDP@1b70ae72678ef913d451441e009a53c108b88839:crates/ironrdp-activex/src/control.rs `certificate_exception_key` hashes the port with the host.
        assert_ne!(
            legacy_exception_key("Legacy", "server.example.test:3389"),
            legacy_exception_key("Legacy", "server.example.test:3390")
        );
    }

    proptest::proptest! {
        #[test]
        fn a_server_key_never_leaves_the_servers_subtree(host in "\\PC{0,300}|[\\[\\]:\\\\\\x00a-z]{0,8}") {
            // oracle: spec Microsoft Learn "Structure of the Registry", paragraph 2, and "Registry element size limits", table row "Key name".
            if let Some(key) = server_key("Root", &host) {
                let name = key.strip_prefix("Root\\Servers\\").expect("the key is under Servers");
                proptest::prop_assert_eq!(name, host.as_str());
                proptest::prop_assert!(!name.is_empty() && name.encode_utf16().count() <= 255);
                proptest::prop_assert!(!name.contains(['\\', '\0']));
            } else {
                proptest::prop_assert!(host.is_empty() || host.encode_utf16().count() > 255 || host.contains(['\\', '\0']));
            }
        }
    }

    #[rstest]
    // oracle: spec Microsoft Learn "Structure of the Registry", paragraph 2, a key name has one or more characters and cannot include a backslash.
    #[case::empty("")]
    #[case::backslash("bad\\host")]
    // oracle: mutant accepts a NUL, which Win32 key names end at.
    #[case::nul("bad\0host")]
    fn a_host_that_cannot_name_a_key_is_never_trusted_or_written(#[case] host: &str) {
        let root = ScratchRoot::new();
        let fingerprint = [1; 32];
        assert!(persist_cert_hash(root.path, host, &fingerprint).is_err());
        assert!(!cert_hash_matches(root.path, host, &fingerprint));
    }
}
