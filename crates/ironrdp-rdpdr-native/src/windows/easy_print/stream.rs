//! Memory streams that carry print tickets to and from the print ticket provider.

use core::ffi::c_void;

use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY, HGLOBAL};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
use windows::core::{Error, Result};

/// Largest document read back from a stream: print capabilities of complex drivers stay well below this.
const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;

/// Creates an empty memory stream.
pub(super) fn empty() -> Result<IStream> {
    // SAFETY: A null HGLOBAL makes the stream allocate and own its memory.
    unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }
}

/// Creates a memory stream holding `bytes`, positioned at its start.
pub(super) fn from_bytes(bytes: &[u8]) -> Result<IStream> {
    let stream = empty()?;
    let mut rest = bytes;
    while !rest.is_empty() {
        let chunk = u32::try_from(rest.len()).unwrap_or(u32::MAX);
        let mut written = 0u32;
        // SAFETY: `rest` is readable for `chunk` bytes and `written` is writable.
        unsafe { stream.Write(rest.as_ptr().cast::<c_void>(), chunk, Some(&mut written)) }.ok()?;
        if written == 0 {
            return Err(Error::from_hresult(E_FAIL));
        }
        rest = &rest[usize::try_from(written).unwrap_or(rest.len()).min(rest.len())..];
    }
    // SAFETY: Seeking a valid stream.
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None) }?;
    Ok(stream)
}

/// Reads the whole content of `stream`.
pub(super) fn to_bytes(stream: &IStream) -> Result<Vec<u8>> {
    let mut stat = STATSTG::default();
    // SAFETY: `stat` is writable; STATFLAG_NONAME allocates no name to free.
    unsafe { stream.Stat(&mut stat, STATFLAG_NONAME) }?;
    if MAX_DOCUMENT_BYTES < stat.cbSize {
        return Err(Error::from_hresult(E_OUTOFMEMORY));
    }
    let size = usize::try_from(stat.cbSize).map_err(|_| Error::from_hresult(E_OUTOFMEMORY))?;
    let mut bytes = vec![0u8; size];
    // SAFETY: Seeking a valid stream.
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None) }?;
    let mut filled = 0usize;
    while filled < size {
        let chunk = u32::try_from(size - filled).unwrap_or(u32::MAX);
        let mut read = 0u32;
        // SAFETY: `bytes[filled..]` is writable for `chunk` bytes and `read` is writable.
        unsafe { stream.Read(bytes[filled..].as_mut_ptr().cast::<c_void>(), chunk, Some(&mut read)) }.ok()?;
        if read == 0 {
            break;
        }
        filled += usize::try_from(read).unwrap_or(size);
    }
    bytes.truncate(filled);
    Ok(bytes)
}
