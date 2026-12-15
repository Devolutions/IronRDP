//! Conversions to and from the ANSI code page, which the TWAIN strings (`TW_STR32`, `TW_STR255`) of the data source
//! manager use.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;

use windows::Win32::Globalization::{
    CP_ACP, CP_UTF8, GetACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar, WC_NO_BEST_FIT_CHARS,
    WideCharToMultiByte,
};
use windows::core::{BOOL, PCSTR};

/// Decodes a TWAIN string from the ANSI code page of this process.
// UNTESTED: the result depends on the system's ANSI code page.
pub(crate) fn decode(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    // SAFETY: `bytes` is a valid slice, and no output buffer is passed, so the call only measures.
    let len = unsafe { MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None) };
    let Ok(len) = usize::try_from(len) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    let mut wide = vec![0u16; len];
    // SAFETY: `wide` holds the `len` UTF-16 code units the previous call reported.
    let written = unsafe { MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide)) };
    let written = usize::try_from(written).unwrap_or(0).min(wide.len());
    String::from_utf16_lossy(&wide[..written])
}

/// Encodes `value` in the ANSI code page of this process, or returns `None` when a character has no exact
/// equivalent there; a best-fit substitute could name another file.
// UNTESTED: the result depends on the system's ANSI code page.
pub(crate) fn encode(value: &OsStr) -> Option<Vec<u8>> {
    // SAFETY: GetACP has no preconditions.
    if unsafe { GetACP() } == CP_UTF8 {
        // WideCharToMultiByte takes neither WC_NO_BEST_FIT_CHARS nor a used-default flag for UTF-8, which has no
        // substitutes anyway.
        return value.to_str().map(|value| value.as_bytes().to_vec());
    }
    let wide: Vec<u16> = value.encode_wide().collect();
    if wide.is_empty() {
        return Some(Vec::new());
    }
    let mut used_default = BOOL(0);
    // SAFETY: `wide` is a valid slice, no output buffer is passed, so the call only measures, and `used_default`
    // outlives the call.
    let len = unsafe {
        WideCharToMultiByte(
            CP_ACP,
            WC_NO_BEST_FIT_CHARS,
            &wide,
            None,
            PCSTR::null(),
            Some(&raw mut used_default),
        )
    };
    let len = usize::try_from(len).ok().filter(|&len| 0 < len)?;
    if used_default.as_bool() {
        return None;
    }
    let mut bytes = vec![0u8; len];
    // SAFETY: `bytes` holds the `len` bytes the previous call reported, and `used_default` outlives the call.
    let written = unsafe {
        WideCharToMultiByte(
            CP_ACP,
            WC_NO_BEST_FIT_CHARS,
            &wide,
            Some(&mut bytes),
            PCSTR::null(),
            Some(&raw mut used_default),
        )
    };
    let written = usize::try_from(written).ok().filter(|&written| 0 < written)?;
    if used_default.as_bool() {
        return None;
    }
    bytes.truncate(written);
    Some(bytes)
}
