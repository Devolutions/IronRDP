//! Credentials typed by the user: where they are collected and how the secret is kept.
//!
//! The control prompts for nothing when a connection starts without a password, so the shell asks first and hands the answer over in memory.

use core::ffi::c_void;
use core::ptr;

use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::Graphics::Gdi::HBITMAP;
use windows::Win32::Security::Credentials::{
    CRED_PACK_FLAGS, CREDUI_INFOW, CREDUIWIN_CHECKBOX, CREDUIWIN_GENERIC, CredPackAuthenticationBufferW,
    CredUIPromptForWindowsCredentialsW, CredUnPackAuthenticationBufferW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::{BOOL, Error, HRESULT, HSTRING, PCWSTR, PWSTR, Result};

const MAX_USER_NAME: usize = 514;
const MAX_DOMAIN: usize = 256;
const MAX_PASSWORD: usize = 257;

/// An account and its password, which is wiped from memory when dropped.
pub(crate) struct Credentials {
    pub(crate) user_name: String,
    pub(crate) domain: String,
    password: String,
}

impl Credentials {
    /// Builds credentials from an account as typed (`DOMAIN\user`, a user principal name, or a bare name).
    pub(crate) fn new(account: &str, password: String) -> Self {
        let (domain, user_name) = split_account(account);
        Self {
            user_name: user_name.to_owned(),
            domain: domain.to_owned(),
            password,
        }
    }

    pub(crate) fn password(&self) -> &str {
        &self.password
    }

    /// The account as typed: `DOMAIN\user`, or the user name alone when it has no domain.
    pub(crate) fn account(&self) -> String {
        if self.domain.is_empty() {
            self.user_name.clone()
        } else {
            format!("{}\\{}", self.domain, self.user_name)
        }
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        // SAFETY: zero bytes are valid UTF-8, so the string stays well formed.
        wipe(unsafe { self.password.as_bytes_mut() });
    }
}

/// Splits `DOMAIN\user` into the domain and the user name; a user principal name or a bare name has no domain.
pub(crate) fn split_account(account: &str) -> (&str, &str) {
    account.split_once('\\').unwrap_or(("", account))
}

/// What the user answered in the sign-in prompt.
pub(crate) struct Answer {
    pub(crate) credentials: Credentials,
    /// Whether the user checked "Remember me", which the prompt offers only when asked to.
    pub(crate) remember: bool,
}

/// Asks for an account and a password, offering `account` as the starting point.
///
/// `remember` offers the prompt's "Remember me" box, checked or not, and `None` leaves it out.
/// Returns `None` when the user cancels.
pub(crate) fn prompt(owner: HWND, server: &str, account: &str, remember: Option<bool>) -> Result<Option<Answer>> {
    let caption = HSTRING::from("Remote Desktop Connection");
    let message = HSTRING::from(format!("These credentials are used to connect to {server}."));
    let info = CREDUI_INFOW {
        cbSize: u32::try_from(size_of::<CREDUI_INFOW>()).map_err(|_| Error::from(HRESULT(-2_147_024_809)))?,
        hwndParent: owner,
        pszMessageText: PCWSTR(message.as_ptr()),
        pszCaptionText: PCWSTR(caption.as_ptr()),
        hbmBanner: HBITMAP::default(),
    };

    // A prefilled account is a convenience, so a failure to pack it only means the prompt starts empty.
    let mut initial = if account.is_empty() { None } else { pack(account, "") };
    let (initial_pointer, initial_size) = initial.as_ref().map_or((None, 0), |buffer| {
        (
            Some(buffer.as_ptr().cast::<c_void>()),
            u32::try_from(buffer.len()).unwrap_or_default(),
        )
    });

    let mut package = 0u32;
    let mut output: *mut c_void = ptr::null_mut();
    let mut output_size = 0u32;
    let mut save = BOOL::from(remember.unwrap_or(false));
    let flags = if remember.is_some() {
        CREDUIWIN_GENERIC | CREDUIWIN_CHECKBOX
    } else {
        CREDUIWIN_GENERIC
    };
    // SAFETY: every pointer refers to a live local, and the output receives one buffer that is freed below.
    let status = unsafe {
        CredUIPromptForWindowsCredentialsW(
            Some(&info),
            0,
            &mut package,
            initial_pointer,
            initial_size,
            &mut output,
            &mut output_size,
            remember.is_some().then_some(&raw mut save),
            flags,
        )
    };
    if let Some(buffer) = initial.as_mut() {
        wipe(buffer);
    }
    if status == ERROR_CANCELLED.0 {
        return Ok(None);
    }
    if status != 0 {
        return Err(Error::from_hresult(HRESULT::from_win32(status)));
    }

    let credentials = unpack(output, output_size);
    release(output, output_size);
    credentials.map(|credentials| {
        Some(Answer {
            credentials,
            remember: remember.is_some() && save.as_bool(),
        })
    })
}

/// Packs an account and a password into the buffer format the prompt exchanges.
///
/// The prompt takes an account with an empty password as its starting point.
fn pack(account: &str, password: &str) -> Option<Vec<u8>> {
    let account = HSTRING::from(account);
    let password = HSTRING::from(password);
    let mut size = 0u32;
    // SAFETY: a null buffer asks only for the required size, which `size` receives.
    let sized = unsafe {
        CredPackAuthenticationBufferW(
            CRED_PACK_FLAGS(0),
            PCWSTR(account.as_ptr()),
            PCWSTR(password.as_ptr()),
            None,
            &mut size,
        )
    };
    // The sizing call is expected to fail with "buffer too small", so only the size matters.
    drop(sized);
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; usize::try_from(size).ok()?];
    // SAFETY: `buffer` holds `size` bytes, which is the size the previous call asked for.
    unsafe {
        CredPackAuthenticationBufferW(
            CRED_PACK_FLAGS(0),
            PCWSTR(account.as_ptr()),
            PCWSTR(password.as_ptr()),
            Some(buffer.as_mut_ptr()),
            &mut size,
        )
    }
    .ok()?;
    Some(buffer)
}

fn unpack(buffer: *const c_void, size: u32) -> Result<Credentials> {
    let mut user = vec![0u16; MAX_USER_NAME];
    let mut domain = vec![0u16; MAX_DOMAIN];
    let mut password = vec![0u16; MAX_PASSWORD];
    let mut user_length = u32::try_from(user.len()).unwrap_or_default();
    let mut domain_length = u32::try_from(domain.len()).unwrap_or_default();
    let mut password_length = u32::try_from(password.len()).unwrap_or_default();
    // SAFETY: the buffer came from the prompt, and each output holds the number of characters stated beside it.
    let unpacked = unsafe {
        CredUnPackAuthenticationBufferW(
            CRED_PACK_FLAGS(0),
            buffer,
            size,
            Some(PWSTR(user.as_mut_ptr())),
            &mut user_length,
            Some(PWSTR(domain.as_mut_ptr())),
            Some(&mut domain_length),
            Some(PWSTR(password.as_mut_ptr())),
            &mut password_length,
        )
    };
    let credentials = unpacked.map(|()| {
        let user = text(&user);
        let domain = text(&domain);
        let account = if domain.is_empty() {
            user
        } else {
            format!("{domain}\\{user}")
        };
        Credentials::new(&account, text(&password))
    });
    wipe_wide(&mut user);
    wipe_wide(&mut domain);
    wipe_wide(&mut password);
    credentials
}

/// Zeroes and frees the buffer the prompt allocated.
fn release(buffer: *mut c_void, size: u32) {
    if buffer.is_null() {
        return;
    }
    let length = usize::try_from(size).unwrap_or_default();
    // SAFETY: the prompt returned `size` bytes at `buffer`, which stay valid until freed below.
    wipe(unsafe { core::slice::from_raw_parts_mut(buffer.cast::<u8>(), length) });
    // SAFETY: the prompt allocated the buffer with the COM task allocator and nothing uses it afterwards.
    unsafe { CoTaskMemFree(Some(buffer)) };
}

fn text(wide: &[u16]) -> String {
    String::from_utf16_lossy(wide.split(|unit| *unit == 0).next().unwrap_or_default())
}

pub(crate) fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: the reference is valid for writes; a volatile write keeps the compiler from dropping the wipe.
        unsafe { ptr::write_volatile(byte, 0) };
    }
}

pub(crate) fn wipe_wide(units: &mut [u16]) {
    for unit in units {
        // SAFETY: the reference is valid for writes; a volatile write keeps the compiler from dropping the wipe.
        unsafe { ptr::write_volatile(unit, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_is_split_at_the_domain_separator() {
        assert_eq!(split_account("CONTOSO\\alice"), ("CONTOSO", "alice"));
        assert_eq!(split_account("alice@contoso.test"), ("", "alice@contoso.test"));
        assert_eq!(split_account("alice"), ("", "alice"));
    }

    #[test]
    fn a_packed_answer_is_unpacked_into_the_same_account_and_password() {
        let packed = pack("CONTOSO\\alice", "correct horse").expect("the answer packs");
        let size = u32::try_from(packed.len()).expect("the buffer is small");

        let credentials = unpack(packed.as_ptr().cast::<c_void>(), size).expect("the answer unpacks");

        assert_eq!(
            (credentials.domain.as_str(), credentials.user_name.as_str()),
            ("CONTOSO", "alice")
        );
        assert_eq!(credentials.password(), "correct horse");
    }
}
