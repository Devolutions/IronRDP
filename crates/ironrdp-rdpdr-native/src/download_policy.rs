//! The limits both download sinks enforce, kept in one place so that the POSIX and Windows policies cannot drift
//! apart.

use ironrdp_rdpdr::pdu::efs::{DesiredAccess, NtStatus};

/// The largest write one [2.2.1.4.4] Device Write Request may carry, which bounds each write allocation.
///
/// [2.2.1.4.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/2e25f0aa-a4ce-4ff3-ad62-ab6098280a3a
pub(crate) const MAX_WRITE_LENGTH: usize = 1_024 * 1_024;

/// The largest end offset of a downloaded file.
pub(crate) const MAX_FILE_LENGTH: u64 = 1_024 * 1_024 * 1_024;

/// The largest inbound RDPDR message: a Device Write Request carrying [`MAX_WRITE_LENGTH`] bytes.
pub(crate) const MAX_DOWNLOAD_MESSAGE_SIZE: usize = 4 /* SharedHeader */
    + 20 /* DeviceIoRequest */
    + 4 /* Length */
    + 8 /* Offset */
    + 20 /* Padding */
    + MAX_WRITE_LENGTH;

/// The access a download create may ask for: writing the new file and its attributes, and deleting it.
pub(crate) fn allowed_access() -> DesiredAccess {
    DesiredAccess::GENERIC_WRITE
        | DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
        | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
        | DesiredAccess::FILE_WRITE_ATTRIBUTES
        | DesiredAccess::FILE_WRITE_EA
        | DesiredAccess::FILE_READ_ATTRIBUTES
        | DesiredAccess::READ_CONTROL
        | DesiredAccess::DELETE
        | DesiredAccess::SYNCHRONIZE
}

/// Checks a write's length and end offset against [`MAX_WRITE_LENGTH`] and [`MAX_FILE_LENGTH`].
pub(crate) fn check_write(length: usize, offset: u64) -> Result<(), NtStatus> {
    let end = u64::try_from(length).ok().and_then(|length| offset.checked_add(length));
    if MAX_WRITE_LENGTH < length || end.is_none_or(|end| MAX_FILE_LENGTH < end) {
        Err(NtStatus::INVALID_PARAMETER)
    } else {
        Ok(())
    }
}
