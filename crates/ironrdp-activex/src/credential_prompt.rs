//! The Windows sign-in prompt for an account and a password.

use core::ffi::c_void;
use core::{ptr, slice};

use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, WIN32_ERROR};
use windows::Win32::Security::Credentials::{
    CRED_PACK_GENERIC_CREDENTIALS, CREDUI_INFOW, CREDUIWIN_GENERIC, CredPackAuthenticationBufferW,
    CredUIPromptForWindowsCredentialsW, CredUnPackAuthenticationBufferW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::{HSTRING, PCWSTR, PWSTR, Result};

use super::{CREDUI_PASSWORD_BUFFER_LENGTH, CREDUI_USERNAME_BUFFER_LENGTH, credential_prompt_buffer};

// UNTESTED: the dialog is modal and runs in another process, so the tests cover only packing. It must
// open with the given account filled in, return the account as typed, return `None` on Cancel, and add
// nothing to Credential Manager. Check these by hand when changing the flags or the packing.
/// Asks for an account and a password, offering `username` and `password` as the starting point.
///
/// The account comes back as typed, including `DOMAIN\user` and UPN syntax.
/// Nothing is written to the Windows credential store.
/// Returns `None` when the user cancels.
pub(super) fn prompt(
    parent: HWND,
    caption: &str,
    message: &str,
    username: &str,
    password: &str,
) -> Result<Option<(String, String)>> {
    let caption = HSTRING::from(caption);
    let message = HSTRING::from(message);
    let info = CREDUI_INFOW {
        cbSize: size_of::<CREDUI_INFOW>() as u32,
        hwndParent: parent,
        pszMessageText: PCWSTR(message.as_ptr()),
        pszCaptionText: PCWSTR(caption.as_ptr()),
        hbmBanner: Default::default(),
    };
    // The starting point is a convenience, so a failure to pack it only means the prompt starts empty.
    let mut initial = if username.is_empty() && password.is_empty() {
        Vec::new()
    } else {
        pack(username, password).unwrap_or_default()
    };
    let mut auth_package = 0u32;
    let mut buffer = ptr::null_mut::<c_void>();
    let mut buffer_size = 0u32;
    // SAFETY: `info`, `initial` and the out pointers are valid locals.
    let result = unsafe {
        CredUIPromptForWindowsCredentialsW(
            Some(&info),
            0,
            &mut auth_package,
            (!initial.is_empty()).then_some(initial.as_ptr().cast()),
            initial.len() as u32,
            &mut buffer,
            &mut buffer_size,
            None,
            CREDUIWIN_GENERIC,
        )
    };
    wipe(&mut initial);
    if result == ERROR_CANCELLED.0 {
        return Ok(None);
    }
    WIN32_ERROR(result).ok()?;

    let credentials = unpack(buffer, buffer_size);
    // SAFETY: CredUI allocated `buffer_size` initialized bytes at `buffer` with CoTaskMemAlloc.
    unsafe {
        wipe(slice::from_raw_parts_mut(buffer.cast::<u8>(), buffer_size as usize));
        CoTaskMemFree(Some(buffer));
    }
    credentials.map(Some)
}

/// Zeroes memory that held a secret. Volatile writes keep the compiler from dropping the wipe.
fn wipe<T: Default>(units: &mut [T]) {
    for unit in units {
        // SAFETY: the reference is valid for writes, and callers pass only integers, which need no drop.
        unsafe { ptr::write_volatile(unit, T::default()) };
    }
}

fn pack(username: &str, password: &str) -> Result<Vec<u8>> {
    let mut username = credential_prompt_buffer(username, CREDUI_USERNAME_BUFFER_LENGTH);
    let mut password = credential_prompt_buffer(password, CREDUI_PASSWORD_BUFFER_LENGTH);
    let pack = |buffer: Option<*mut u8>, size: &mut u32| {
        // SAFETY: both strings are null-terminated, and `buffer` is null or holds `size` bytes.
        unsafe {
            CredPackAuthenticationBufferW(
                CRED_PACK_GENERIC_CREDENTIALS,
                PCWSTR(username.as_ptr()),
                PCWSTR(password.as_ptr()),
                buffer,
                size,
            )
        }
    };
    let mut size = 0u32;
    // Without a buffer the call fails and reports the size it needs.
    let _ = pack(None, &mut size);
    let mut buffer = vec![0u8; size as usize];
    let packed = pack(Some(buffer.as_mut_ptr()), &mut size);
    wipe(&mut username);
    wipe(&mut password);
    packed.map(|()| buffer)
}

fn unpack(buffer: *const c_void, size: u32) -> Result<(String, String)> {
    let mut username = credential_prompt_buffer("", CREDUI_USERNAME_BUFFER_LENGTH);
    let mut password = credential_prompt_buffer("", CREDUI_PASSWORD_BUFFER_LENGTH);
    let mut username_len = username.len() as u32;
    let mut password_len = password.len() as u32;
    // SAFETY: `buffer` holds `size` bytes; each output buffer holds its length.
    let unpacked = unsafe {
        CredUnPackAuthenticationBufferW(
            CRED_PACK_GENERIC_CREDENTIALS,
            buffer,
            size,
            Some(PWSTR(username.as_mut_ptr())),
            &mut username_len,
            None,
            None,
            Some(PWSTR(password.as_mut_ptr())),
            &mut password_len,
        )
    };
    let text = |buffer: &[u16]| {
        String::from_utf16_lossy(&buffer[..buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len())])
    };
    let credentials = unpacked.map(|()| (text(&username), text(&password)));
    wipe(&mut username);
    wipe(&mut password);
    credentials
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(username: &str, password: &str) -> (String, String) {
        let packed = pack(username, password).expect("pack");
        unpack(packed.as_ptr().cast(), packed.len() as u32).expect("unpack")
    }

    // oracle: the README: the account form is preserved, including `DOMAIN\user` and UPN syntax.
    #[test]
    fn packed_credentials_keep_the_account_as_typed() {
        for username in ["CONTOSO\\alice", "alice@contoso.test", "alice", ".\\alice"] {
            assert_eq!(
                round_trip(username, "correct horse"),
                (username.to_owned(), "correct horse".to_owned())
            );
        }
    }

    // oracle: CREDUI_MAX_USERNAME_LENGTH (513) and CREDUI_MAX_PASSWORD_LENGTH (256) in wincred.h.
    #[test]
    fn longest_accepted_credentials_are_not_truncated() {
        let username = format!("{}@{}", "u".repeat(256), "d".repeat(256));
        let password = "p".repeat(256);
        assert_eq!(round_trip(&username, &password), (username, password));
    }
}
