//! Credentials saved for a remote computer in Windows Credential Manager, under the `TERMSRV/<host>` target stock `mstsc` uses.
//!
//! Stock `mstsc` saves a domain credential, whose password only the Windows sign-in packages can read.
//! The IronRDP control signs in inside this process, so this client saves a generic credential under the same target instead, as `cmdkey /generic` does.
//! Stock `mstsc` reads a generic `TERMSRV/<host>` credential before a domain one, so both clients use what either saved.

use core::ptr;

use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE, CRED_TYPE_DOMAIN_PASSWORD, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use windows_core::{HRESULT, HSTRING, PWSTR, Result};

use crate::credentials::Credentials;

/// What Credential Manager holds for a remote computer.
pub(crate) enum Saved {
    Nothing,
    /// A credential whose password this process can read.
    Usable(Credentials),
    /// A credential only Windows can read, such as one stock `mstsc` saved, of which only the account is known.
    Protected(String),
}

impl Saved {
    /// The account the saved credential signs in with.
    pub(crate) fn account(&self) -> Option<String> {
        match self {
            Self::Nothing => None,
            Self::Usable(credentials) => Some(credentials.account()),
            Self::Protected(account) => Some(account.clone()),
        }
    }
}

/// How a connection signs in.
pub(crate) enum SignIn {
    /// With the saved credentials, without asking.
    Saved(Credentials),
    /// After asking, starting from `account`.
    Ask {
        account: String,
        /// Offers the prompt's "Remember me" box, checked or not, or leaves it out.
        offer_saving: Option<bool>,
    },
}

/// What decides how a connection signs in, besides what is saved for the computer.
pub(crate) struct Request<'a> {
    /// Whether public mode keeps saved credentials, user name hints, and saving out of the connection.
    pub(crate) public: bool,
    /// Whether to ask even when usable credentials are saved: `/prompt`, "Always ask for credentials", or saved credentials that failed before.
    pub(crate) must_ask: bool,
    /// Whether "Allow me to save credentials" is checked.
    pub(crate) allow_saving: bool,
    /// The user name the dialog shows.
    pub(crate) user_name: &'a str,
}

/// Decides how a connection signs in, reading the saved credentials and then the user name hint only when they are needed.
///
/// Public mode reads neither and never offers to save.
pub(crate) fn sign_in(
    request: &Request<'_>,
    saved: impl FnOnce() -> Saved,
    hint: impl FnOnce() -> Option<String>,
) -> SignIn {
    if request.public {
        return SignIn::Ask {
            account: request.user_name.to_owned(),
            offer_saving: None,
        };
    }
    let saved = saved();
    let saved_account = saved.account();
    if !request.must_ask
        && let Saved::Usable(credentials) = saved
    {
        return SignIn::Saved(credentials);
    }
    // The saved account comes first when the dialog showed it in place of the typed user name.
    let account = [
        saved_account.clone().filter(|_| !request.must_ask),
        Some(request.user_name.to_owned()).filter(|name| !name.is_empty()),
        saved_account.clone(),
    ]
    .into_iter()
    .flatten()
    .next()
    .or_else(hint)
    .unwrap_or_default();
    // Credentials saved before stay saved when they are typed again.
    let offer_saving = Some(request.allow_saving || saved_account.is_some());
    SignIn::Ask { account, offer_saving }
}

/// The Credential Manager target of `host`, which is the host without its port.
pub(crate) fn target(host: &str) -> String {
    format!("TERMSRV/{host}")
}

/// Reads the credential saved for `host`: a generic one first, then a domain one, in the order stock `mstsc` reads them.
pub(crate) fn read(host: &str) -> Result<Saved> {
    let target = HSTRING::from(target(host));
    for kind in [CRED_TYPE_GENERIC, CRED_TYPE_DOMAIN_PASSWORD] {
        let mut found: *mut CREDENTIALW = ptr::null_mut();
        // SAFETY: the target is NUL-terminated and `found` receives a credential freed below.
        match unsafe { CredReadW(&target, kind, None, &mut found) } {
            Ok(()) => {}
            Err(error) if error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => continue,
            Err(error) => return Err(error),
        }
        // SAFETY: a successful read returned one credential, which stays valid until `CredFree`.
        let credential = unsafe { &*found };
        // SAFETY: the credential came from `CredReadW`.
        let saved = unsafe { from_credential(credential) };
        // SAFETY: the credential came from `CredReadW` and is not used afterwards.
        unsafe { CredFree(found.cast_const().cast()) };
        return Ok(saved);
    }
    return Ok(Saved::Nothing);

    /// Takes the account and, when this process can read it, the password; the password bytes are wiped in place.
    ///
    /// # Safety
    ///
    /// `credential` must come from `CredReadW`, with `CredentialBlob` valid for `CredentialBlobSize` bytes.
    unsafe fn from_credential(credential: &CREDENTIALW) -> Saved {
        // SAFETY: a credential's user name is null or a NUL-terminated string.
        let account = unsafe { text(credential.UserName) };
        let length = usize::try_from(credential.CredentialBlobSize).unwrap_or_default();
        if credential.CredentialBlob.is_null() || length == 0 {
            return Saved::Protected(account);
        }
        // SAFETY: the blob holds `length` bytes, which Credential Manager allocated with the credential.
        let blob = unsafe { core::slice::from_raw_parts_mut(credential.CredentialBlob, length) };
        // A blob that is not a UTF-16 password belongs to another program, so it is never sent to the server.
        if !length.is_multiple_of(2) {
            crate::credentials::wipe(blob);
            return Saved::Protected(account);
        }
        let mut units = blob
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect::<Vec<u16>>();
        crate::credentials::wipe(blob);
        let password = String::from_utf16(&units);
        crate::credentials::wipe_wide(&mut units);
        match password {
            Ok(password) => Saved::Usable(Credentials::new(&account, password)),
            Err(_) => Saved::Protected(account),
        }
    }
}

/// Saves `credentials` for `host` as a generic credential that stays on this computer, replacing any credential saved for it before.
///
/// The domain credential stock `mstsc` may have saved is deleted only once the new one is written, so a failure keeps the old one.
pub(crate) fn save(host: &str, credentials: &Credentials) -> Result<()> {
    let mut target = wide(&target(host));
    let mut account = wide(&credentials.account());
    let mut secret = credentials
        .password()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<u8>>();
    let credential = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        CredentialBlobSize: u32::try_from(secret.len()).unwrap_or(u32::MAX),
        CredentialBlob: secret.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(account.as_mut_ptr()),
        ..CREDENTIALW::default()
    };
    // SAFETY: every pointer refers to a live local buffer of the stated size.
    let written = unsafe { CredWriteW(&credential, 0) };
    crate::credentials::wipe(&mut secret);
    written?;
    delete_kind(host, CRED_TYPE_DOMAIN_PASSWORD)
}

/// Deletes every credential saved for `host`, generic and domain.
pub(crate) fn delete(host: &str) -> Result<()> {
    delete_kind(host, CRED_TYPE_GENERIC)?;
    delete_kind(host, CRED_TYPE_DOMAIN_PASSWORD)
}

fn delete_kind(host: &str, kind: CRED_TYPE) -> Result<()> {
    let target = HSTRING::from(target(host));
    // SAFETY: the target is NUL-terminated.
    match unsafe { CredDeleteW(&target, kind, None) } {
        Err(error) if error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => Ok(()),
        other => other,
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(core::iter::once(0)).collect()
}

/// # Safety
///
/// `text` must be null or point to a NUL-terminated UTF-16 string.
unsafe fn text(text: PWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: the caller guarantees a NUL-terminated string.
    String::from_utf16_lossy(unsafe { text.as_wide() })
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// A host under the reserved `.invalid` domain, unique to one test run, whose credentials are deleted when dropped.
    struct SyntheticHost(String);

    impl SyntheticHost {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            Self(format!(
                "ironrdp-test-{}-{}.invalid",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
        }

        /// Writes a credential the way stock `mstsc` or `cmdkey` does, with a synthetic secret.
        fn write(&self, kind: CRED_TYPE, account: &str) {
            let mut target = wide(&target(&self.0));
            let mut account = wide(account);
            let mut secret = "synthetic secret"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>();
            let credential = CREDENTIALW {
                Type: kind,
                TargetName: PWSTR(target.as_mut_ptr()),
                CredentialBlobSize: u32::try_from(secret.len()).expect("small secret"),
                CredentialBlob: secret.as_mut_ptr(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                UserName: PWSTR(account.as_mut_ptr()),
                ..CREDENTIALW::default()
            };
            // SAFETY: every pointer refers to a live local buffer of the stated size.
            unsafe { CredWriteW(&credential, 0) }.expect("the synthetic credential is written");
        }

        fn exists(&self, kind: CRED_TYPE) -> bool {
            let target = HSTRING::from(target(&self.0));
            let mut found: *mut CREDENTIALW = ptr::null_mut();
            // SAFETY: the target is NUL-terminated and `found` receives a credential freed below.
            let read = unsafe { CredReadW(&target, kind, None, &mut found) };
            if read.is_ok() {
                // SAFETY: the credential came from `CredReadW` and is not used afterwards.
                unsafe { CredFree(found.cast_const().cast()) };
            }
            read.is_ok()
        }
    }

    impl Drop for SyntheticHost {
        fn drop(&mut self) {
            drop(delete(&self.0));
        }
    }

    fn request(user_name: &str) -> Request<'_> {
        Request {
            public: false,
            must_ask: false,
            allow_saving: false,
            user_name,
        }
    }

    fn usable() -> Saved {
        Saved::Usable(Credentials::new("CONTOSO\\saved-user", "synthetic password".to_owned()))
    }

    fn asked(plan: SignIn) -> (String, Option<bool>) {
        match plan {
            SignIn::Ask { account, offer_saving } => (account, offer_saving),
            SignIn::Saved(_) => panic!("the connection must ask for credentials"),
        }
    }

    #[test]
    fn public_mode_reads_no_saved_credentials_or_hint_and_offers_no_saving() {
        // oracle: the public mode article: saved credentials and user name hints are neither used nor stored.
        let public = Request {
            public: true,
            allow_saving: true,
            ..request("typed-user")
        };
        let plan = sign_in(
            &public,
            || panic!("public mode must not read saved credentials"),
            || panic!("public mode must not read the user name hint"),
        );
        assert_eq!(asked(plan), ("typed-user".to_owned(), None));
    }

    #[test]
    fn usable_saved_credentials_sign_in_unless_the_user_must_be_asked() {
        // oracle: stock mstsc as probed: saved credentials are used, and "Always ask for credentials" brings the prompt back with the typed user name.
        let SignIn::Saved(credentials) = sign_in(&request("typed-user"), usable, || None) else {
            panic!("saved credentials must be used without asking");
        };
        assert_eq!(credentials.account(), "CONTOSO\\saved-user");

        let asking = Request {
            must_ask: true,
            ..request("typed-user")
        };
        assert_eq!(
            asked(sign_in(&asking, usable, || None)),
            ("typed-user".to_owned(), Some(true))
        );
        let unnamed = Request {
            must_ask: true,
            ..request("")
        };
        assert_eq!(
            asked(sign_in(&unnamed, usable, || None)),
            ("CONTOSO\\saved-user".to_owned(), Some(true))
        );
    }

    #[test]
    fn credentials_only_windows_can_read_are_asked_for_under_their_account() {
        // oracle: stock mstsc as probed: the dialog shows the saved account in place of the typed user name.
        let protected = || Saved::Protected("CONTOSO\\stock-user".to_owned());
        assert_eq!(
            asked(sign_in(&request("typed-user"), protected, || None)),
            ("CONTOSO\\stock-user".to_owned(), Some(true))
        );
    }

    #[test]
    fn the_username_hint_names_the_account_only_when_nothing_else_does() {
        let hinted = || Some("CONTOSO\\hinted-user".to_owned());
        assert_eq!(
            asked(sign_in(&request(""), || Saved::Nothing, hinted)),
            ("CONTOSO\\hinted-user".to_owned(), Some(false))
        );
        let allowed = Request {
            allow_saving: true,
            ..request("typed-user")
        };
        assert_eq!(
            asked(sign_in(
                &allowed,
                || Saved::Nothing,
                || panic!("a typed user name needs no hint")
            )),
            ("typed-user".to_owned(), Some(true))
        );
    }

    #[test]
    fn a_saved_password_is_read_back_and_replaces_a_domain_credential() {
        let host = SyntheticHost::new();
        // A domain credential, which stock `mstsc` saves and only Windows can read.
        host.write(CRED_TYPE_DOMAIN_PASSWORD, "CONTOSO\\stock-user");
        assert!(matches!(read(&host.0).expect("read"), Saved::Protected(account) if account == "CONTOSO\\stock-user"));

        save(
            &host.0,
            &Credentials::new("CONTOSO\\alice", "synthetic password".to_owned()),
        )
        .expect("saved");

        let Saved::Usable(credentials) = read(&host.0).expect("read") else {
            panic!("a credential this client saved must be usable");
        };
        assert_eq!(credentials.account(), "CONTOSO\\alice");
        assert_eq!(credentials.password(), "synthetic password");
        assert!(!host.exists(CRED_TYPE_DOMAIN_PASSWORD));
    }

    #[test]
    fn a_generic_credential_is_read_before_a_domain_one() {
        // oracle: mstscax.dll CTSCredManAssistant::SavedCredsExist as disassembled, which tries the generic target first.
        let host = SyntheticHost::new();
        host.write(CRED_TYPE_DOMAIN_PASSWORD, "CONTOSO\\domain-user");
        host.write(CRED_TYPE_GENERIC, "CONTOSO\\generic-user");

        assert_eq!(
            read(&host.0).expect("read").account().as_deref(),
            Some("CONTOSO\\generic-user")
        );
    }

    #[test]
    fn delete_removes_both_kinds_and_tolerates_nothing_saved() {
        let host = SyntheticHost::new();
        delete(&host.0).expect("nothing to delete");
        host.write(CRED_TYPE_DOMAIN_PASSWORD, "CONTOSO\\domain-user");
        host.write(CRED_TYPE_GENERIC, "CONTOSO\\generic-user");

        delete(&host.0).expect("deleted");

        assert!(!host.exists(CRED_TYPE_GENERIC));
        assert!(!host.exists(CRED_TYPE_DOMAIN_PASSWORD));
        assert!(matches!(read(&host.0).expect("read"), Saved::Nothing));
    }

    #[test]
    fn credentials_are_saved_under_the_stock_target_and_stay_on_this_computer() {
        // oracle: mstscax.dll CTSCredManAssistant::SaveCreds as disassembled: target "TERMSRV/<server>", persistence CRED_PERSIST_LOCAL_MACHINE.
        let host = SyntheticHost::new();
        save(
            &host.0,
            &Credentials::new("alice@contoso.test", "synthetic password".to_owned()),
        )
        .expect("saved");

        let target = HSTRING::from(format!("TERMSRV/{}", host.0));
        let mut found: *mut CREDENTIALW = ptr::null_mut();
        // SAFETY: the target is NUL-terminated and `found` receives a credential freed below.
        unsafe { CredReadW(&target, CRED_TYPE_GENERIC, None, &mut found) }.expect("the generic credential exists");
        // SAFETY: a successful read returned one credential, which stays valid until `CredFree`.
        let credential = unsafe { &*found };
        let persist = credential.Persist;
        // SAFETY: a credential's user name is null or a NUL-terminated string.
        let account = unsafe { text(credential.UserName) };
        // SAFETY: the credential came from `CredReadW` and is not used afterwards.
        unsafe { CredFree(found.cast_const().cast()) };
        assert_eq!(persist, CRED_PERSIST_LOCAL_MACHINE);
        assert_eq!(account, "alice@contoso.test");
    }
}
