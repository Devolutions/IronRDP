use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::{PduResult, encode_err};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::*;
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::{
    RdpdrBackend, RdpdrBackendFactory, RdpdrBackendFactoryResult, RdpdrBackendProduct, RdpdrDrive, RdpdrPrinter,
};
use ironrdp_svc::SvcMessage;
use nix::dir::{Dir, OwningIter};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, renameat};
use nix::sys::resource::{Resource, getrlimit};
use nix::sys::stat::{FileStat, Mode, SFlag, dev_t, fstat, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, ftruncate, unlinkat};
use tracing::{debug, trace, warn};

use super::locks;
use super::locks::{ByteRangeLocks, file_lock_conflict};
use super::path::{InvalidPath, RelativePath, Root, io_to_errno};
use super::printer::{PrintTarget, PrinterSpooler, unsupported_response, write_response};
use super::wildcard::{contains_wildcards, is_name_in_expression};

#[path = "download.rs"]
mod download;

/// The most files the server may hold open at once, however high the descriptor limit is.
const MAX_OPEN_FILES: usize = 1_024;

/// The largest read the server may request, so a single request cannot make the client allocate gigabytes.
const MAX_READ_LENGTH: usize = 1_024 * 1_024;

#[derive(Debug)]
pub struct NixRdpdrBackend {
    file_id: u32,
    /// The shared directory every server-supplied path resolves beneath.
    file_base: String,
    /// INVARIANT: holds at most `max_open_files` entries.
    open_files: HashMap<u32, OpenFile>,
    /// Bounds the open files, so the server cannot exhaust the descriptors of the client process.
    ///
    /// A quarter of the soft descriptor limit, at most `MAX_OPEN_FILES`.
    /// An open file holds up to three descriptors: the file, and a directory being enumerated with its stream.
    /// A quarter of the limit therefore leaves at least a quarter of the descriptors to the rest of the process.
    max_open_files: usize,
    /// Files to delete when their last open handle closes ([MS-FSA] 2.1.5.5 Server Requests Closing an Open), each with the name it was marked through.
    ///
    /// That name is removed rather than the path of whichever handle closes last, so a file with several hard links loses the link the server marked.
    /// [MS-FSA] marks each link separately, while one name is kept per file here: marking through another link replaces it, and every link of a marked file refuses new opens.
    ///
    /// [MS-FSA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/d142c93a-72bc-4b05-9d96-8e00371c3308
    pending_deletes: HashMap<FileIdentity, RelativePath>,
    locks: ByteRangeLocks,
    /// Print-job handling for the virtual printer, when one is announced.
    printer: Option<Printer>,
    download_root: Option<Arc<DownloadRoot>>,
    /// The devices a download sink creates files for, when a factory listed them; `None` serves every filesystem
    /// device the channel announces.
    download_devices: Option<HashSet<u32>>,
}

impl Default for NixRdpdrBackend {
    fn default() -> Self {
        Self::new(String::new())
    }
}

#[derive(Debug)]
struct OpenFile {
    file: std::fs::File,
    /// The redirected device that owns this handle.
    device_id: u32,
    path: RelativePath,
    identity: FileIdentity,
    /// The directories from the shared directory down to the one holding this file, as the server last reached it.
    ///
    /// A directory holding open files is found by these rather than by path, so another spelling of a name or a local rename does not hide one.
    ancestors: Vec<FileIdentity>,
    /// Whether the handle was granted DELETE access, which renaming and marking for deletion need.
    may_delete: bool,
    /// Whether closing this handle marks the file for deletion, as FILE_DELETE_ON_CLOSE requests.
    delete_on_close: bool,
    /// The enumeration the last initial query-directory request started on this file.
    listing: Option<DirectoryListing>,
    published: bool,
}

#[derive(Debug)]
struct DownloadRoot {
    directory: Root,
    max_open_files: usize,
    files: Mutex<DownloadFiles>,
}

#[derive(Debug, Default)]
struct DownloadFiles {
    /// INVARIANT: counts open files, pending cleanups, and creates in progress without exceeding the root's limit.
    reserved: usize,
    pending_cleanup: Vec<PendingDownload>,
}

#[derive(Debug)]
struct PendingDownload {
    file: std::fs::File,
    path: RelativePath,
    identity: Option<FileIdentity>,
}

impl DownloadRoot {
    fn open(file_base: &str) -> std::io::Result<Self> {
        Ok(Self {
            directory: Root::open(file_base).map_err(std::io::Error::from)?,
            max_open_files: open_file_limit(),
            files: Mutex::new(DownloadFiles::default()),
        })
    }

    fn retry_cleanup(&self) -> nix::Result<()> {
        self.retry_cleanup_locked(&mut self.files.lock().unwrap())
    }

    fn retry_cleanup_locked(&self, files: &mut DownloadFiles) -> nix::Result<()> {
        let before = files.pending_cleanup.len();
        let mut failure = None;
        files.pending_cleanup.retain_mut(|file| {
            let identity = match file.identity {
                Some(identity) => Ok(identity),
                None => fstat(file.file.as_fd()).map(|stat| {
                    let identity = FileIdentity::of(&stat);
                    file.identity = Some(identity);
                    identity
                }),
            };
            let result = identity.and_then(|identity| download::remove_owned(&self.directory, &file.path, identity));
            match result {
                Ok(()) => false,
                Err(_) if fstat(file.file.as_fd()).is_ok_and(|stat| stat.st_nlink == 0) => false,
                Err(error) => {
                    failure.get_or_insert(error);
                    true
                }
            }
        });
        files.reserved = files
            .reserved
            .checked_sub(before - files.pending_cleanup.len())
            .expect("pending cleanups have reserved handles");
        failure.map_or(Ok(()), Err)
    }

    fn reserve_file(&self) -> nix::Result<()> {
        let mut files = self.files.lock().unwrap();
        self.retry_cleanup_locked(&mut files)?;
        if self.max_open_files <= files.reserved {
            return Err(Errno::EMFILE);
        }
        files.reserved += 1;
        Ok(())
    }

    fn release_file(&self) {
        let mut files = self.files.lock().unwrap();
        files.reserved = files.reserved.checked_sub(1).expect("download has a reserved handle");
    }

    fn retain_created_file(&self, file: OwnedFd, path: RelativePath) {
        let mut files = self.files.lock().unwrap();
        files.pending_cleanup.push(PendingDownload {
            file: file.into(),
            path,
            identity: None,
        });
        if let Err(error) = self.retry_cleanup_locked(&mut files) {
            warn!(%error, "Failed to clean up a newly created download");
        }
    }

    fn close_file(&self, file: OpenFile) -> nix::Result<()> {
        let mut files = self.files.lock().unwrap();
        if !file.published
            && let Err(error) = download::remove_owned(&self.directory, &file.path, file.identity)
        {
            warn!(%error, path = ?file.path, "Failed to clean up an incomplete download");
            files.pending_cleanup.push(PendingDownload {
                file: file.file,
                path: file.path,
                identity: Some(file.identity),
            });
            Err(error)
        } else {
            drop(file);
            files.reserved = files.reserved.checked_sub(1).expect("download has a reserved handle");
            Ok(())
        }
    }
}

impl Drop for DownloadRoot {
    fn drop(&mut self) {
        if let Err(error) = self.retry_cleanup() {
            warn!(%error, "Failed to clean up incomplete downloads");
        }
    }
}

/// Identifies a file independently of its name, so a rename does not lose track of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity {
    device: dev_t,
    inode: nix::libc::ino_t,
}

impl FileIdentity {
    pub(crate) fn of(stat: &FileStat) -> Self {
        Self {
            device: stat.st_dev,
            inode: stat.st_ino,
        }
    }
}

#[derive(Debug)]
struct DirectoryListing {
    /// The enumerated directory, which entry names are resolved against.
    directory: OwnedFd,
    /// `.` and `..`, still to be returned first, which every directory but the root lists ([MS-FSA] 2.1.5.6.3 Directory Information Queries).
    /// The pair is listed together, when `.` matches the pattern.
    ///
    /// [MS-FSA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/fa8194e0-53ec-413b-8315-e8fa85396fd8
    dot_entries: &'static [&'static str],
    entries: OwningIter,
    /// The pattern entry names must match, or `None` for every entry.
    pattern: Option<String>,
}

impl DirectoryListing {
    fn open(directory: OwnedFd, is_root: bool, pattern: Option<String>) -> nix::Result<Self> {
        let entries = Dir::from_fd(directory.try_clone().map_err(io_to_errno)?)?.into_iter();
        let lists_dot_entries = !is_root
            && pattern
                .as_deref()
                .is_none_or(|pattern| is_name_in_expression(".", pattern));
        Ok(Self {
            directory,
            dot_entries: if lists_dot_entries { &[".", ".."] } else { &[] },
            entries,
            pattern,
        })
    }

    /// Returns the next entry matching the pattern, or `None` once enumeration ends, skipping entries removed since it started.
    fn next_entry(&mut self) -> nix::Result<Option<DirectoryEntry>> {
        let pattern = self.pattern.as_deref();
        let is_match = |name: &str| pattern.is_none_or(|pattern| is_name_in_expression(name, pattern));
        if let Some((name, rest)) = self.dot_entries.split_first() {
            self.dot_entries = rest;
            let stat = fstatat(self.directory.as_fd(), *name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
            return Ok(Some(DirectoryEntry {
                name: (*name).to_owned(),
                stat,
            }));
        }
        for entry in self.entries.by_ref() {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let lossy_name = name.to_string_lossy();
            if !is_match(&lossy_name) {
                continue;
            }
            // UNTESTED: only an entry removed since enumeration started is skipped, and any other error fails the listing.
            // Skipping an entry that cannot be inspected, as in a directory the process may not search, would make the directory look empty, so a delete could be marked on it.
            // The tests can run as root, which no permission stops, so after changing this, check that only ENOENT is skipped.
            let stat = match fstatat(self.directory.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::ENOENT) => continue,
                Err(error) => return Err(error),
            };
            return Ok(Some(DirectoryEntry {
                name: lossy_name.into_owned(),
                stat,
            }));
        }
        Ok(None)
    }
}

struct DirectoryEntry {
    name: String,
    /// The entry itself, not the target of a symbolic link.
    stat: FileStat,
}

#[derive(Debug)]
struct Printer {
    device_id: u32,
    spooler: PrinterSpooler,
}

fn open_file_limit() -> usize {
    match getrlimit(Resource::RLIMIT_NOFILE) {
        Ok((soft_limit, _)) => usize::try_from(soft_limit / 4)
            .unwrap_or(usize::MAX)
            .min(MAX_OPEN_FILES),
        Err(error) => {
            warn!(%error, "Failed to read the descriptor limit");
            MAX_OPEN_FILES
        }
    }
}

impl NixRdpdrBackend {
    /// Creates a backend that serves drive requests from the `file_base` directory.
    ///
    /// Server-supplied paths are resolved beneath `file_base` and never follow symbolic links, so the server cannot reach files outside it.
    pub fn new(file_base: String) -> Self {
        Self {
            file_id: 0,
            file_base,
            open_files: HashMap::new(),
            max_open_files: open_file_limit(),
            pending_deletes: HashMap::new(),
            locks: ByteRangeLocks::default(),
            printer: None,
            download_root: None,
            download_devices: None,
        }
    }

    /// Opens a download-only directory and pins it for this channel's lifetime.
    ///
    /// Only exclusively created flat files can be written, published without replacement, or removed.
    /// File IDs are valid only for the device that created them.
    /// Closing an unpublished file, resetting the channel, or dropping the backend attempts to remove that file.
    /// Cleanup failures are logged, reported by close, reset, and device removal, and can leave incomplete files.
    /// Publication commits the file and makes its handle immutable to further protocol mutations.
    /// The pre-reassembly message limit applies only when the channel has no other device types.
    /// A [2.2.1.4.1] Device Create Request makes only new files, and a [2.2.1.4.4] Device Write Request writes at
    /// most 1 MiB at a time.
    ///
    /// [2.2.1.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/5f71f6d2-d9ff-40c2-bdb5-a739447d3c3e
    /// [2.2.1.4.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/2e25f0aa-a4ce-4ff3-ad62-ab6098280a3a
    pub fn new_download_sink(file_base: String) -> std::io::Result<Self> {
        let root = Arc::new(DownloadRoot::open(&file_base)?);
        let mut backend = Self::new(file_base);
        backend.download_root = Some(root);
        Ok(backend)
    }

    /// Closes `file_id`, deleting the file when it is marked for deletion and no other handle holds it.
    ///
    /// Returns lock responses and any download cleanup error.
    fn close_file(&mut self, file_id: u32) -> (Vec<SvcMessage>, Option<Errno>) {
        let responses = self.locks.close(file_id);
        let Some(open_file) = self.open_files.remove(&file_id) else {
            return (responses, None);
        };
        if let Some(root) = &self.download_root {
            self.pending_deletes.remove(&open_file.identity);
            return (responses, root.close_file(open_file).err());
        }
        // [MS-FSA] 2.1.5.5 marks a file opened with FILE_DELETE_ON_CLOSE for deletion when that handle closes, but a directory only while it is empty.
        if open_file.delete_on_close {
            match holds_entries(&open_file.file) {
                Ok(false) => {
                    self.pending_deletes.insert(open_file.identity, open_file.path);
                }
                Ok(true) => trace!("Kept a directory opened with delete on close that is not empty"),
                Err(error) => warn!(%error, "Delete on close check error"),
            }
        }
        let still_open = self
            .open_files
            .values()
            .any(|other| other.identity == open_file.identity);
        if !still_open
            && let Some(path) = self.pending_deletes.remove(&open_file.identity)
            && let Err(error) = remove_file(&self.file_base, &path, open_file.identity)
        {
            warn!(%error, "Delete on close error");
        }
        (responses, None)
    }

    /// Returns an ID no open file holds, counting up and wrapping around after the last one.
    ///
    /// At most `max_open_files` files are open, far fewer than there are IDs, so the search ends.
    fn next_file_id(&mut self) -> u32 {
        loop {
            let file_id = self.file_id;
            self.file_id = self.file_id.wrapping_add(1);
            if !self.open_files.contains_key(&file_id) {
                return file_id;
            }
        }
    }

    /// Closes every open file as if the server had closed it, so pending deletes run.
    fn close_all_files(&mut self) {
        let file_ids = self.open_files.keys().copied().collect::<Vec<_>>();
        for file_id in file_ids {
            self.close_file(file_id);
        }
    }

    /// Accepts print jobs for the virtual printer announced as `device_id` and sends them to
    /// `target`.
    #[must_use]
    pub fn with_printer(mut self, device_id: u32, target: PrintTarget) -> Self {
        self.printer = Some(Printer {
            device_id,
            spooler: PrinterSpooler::new(target),
        });
        self
    }
}

impl Drop for NixRdpdrBackend {
    /// The session is over, so the handles the server left open are closed and their pending deletes run.
    fn drop(&mut self) {
        self.close_all_files();
    }
}

impl_as_any!(NixRdpdrBackend);

/// Builds a [`NixRdpdrBackend`] for every RDPDR channel lifetime.
///
/// `drives` are announced as redirected folders; `printer` announces a virtual
/// printer named after the client, whose jobs go to the given target. Drive
/// device IDs must be unique and nonzero, and the printer takes the highest ID
/// no drive uses; [`RdpdrBackendFactory::build_rdpdr_backend`] reports a
/// configuration that breaks this with a [`NixRdpdrBackendFactoryError`].
#[derive(Debug, Clone)]
pub struct NixRdpdrBackendFactory {
    file_base: String,
    drives: Vec<(u32, String)>,
    printer: Option<(String, PrintTarget)>,
    download_root: Option<Arc<DownloadRoot>>,
}

impl NixRdpdrBackendFactory {
    pub fn new(file_base: String) -> Self {
        Self {
            file_base,
            drives: Vec::new(),
            printer: None,
            download_root: None,
        }
    }

    #[must_use]
    pub fn with_drive(mut self, device_id: u32, name: String) -> Self {
        self.drives.push((device_id, name));
        self
    }

    /// Restricts filesystem requests to new downloads, pinning the directory for all channels.
    ///
    /// The backends serve requests as [`NixRdpdrBackend::new_download_sink`] does: a [2.2.1.4.1] Device Create
    /// Request makes only new files, and only for the drives of this factory: a create for any other device fails
    /// with `STATUS_INVALID_PARAMETER`.
    ///
    /// [2.2.1.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/5f71f6d2-d9ff-40c2-bdb5-a739447d3c3e
    pub fn with_download_sink(mut self) -> std::io::Result<Self> {
        self.download_root = Some(Arc::new(DownloadRoot::open(&self.file_base)?));
        Ok(self)
    }

    #[must_use]
    pub fn with_printer(mut self, name: String, target: PrintTarget) -> Self {
        self.printer = Some((name, target));
        self
    }
}

/// The device ID the virtual printer takes unless a drive uses it.
const DEFAULT_PRINTER_DEVICE_ID: u32 = u32::MAX - 1;

impl RdpdrBackendFactory for NixRdpdrBackendFactory {
    fn build_rdpdr_backend(&self) -> RdpdrBackendFactoryResult<RdpdrBackendProduct> {
        let mut device_ids = HashSet::with_capacity(self.drives.len());
        for (device_id, name) in &self.drives {
            if *device_id == 0 {
                return Err(Box::new(NixRdpdrBackendFactoryError::ReservedDeviceId));
            }
            if !is_valid_device_name(name) {
                return Err(Box::new(NixRdpdrBackendFactoryError::InvalidDriveName(*device_id)));
            }
            if !device_ids.insert(*device_id) {
                return Err(Box::new(NixRdpdrBackendFactoryError::DuplicateDeviceId(*device_id)));
            }
        }

        if let Some(root) = &self.download_root {
            root.retry_cleanup()?;
        }
        let mut backend = NixRdpdrBackend::new(self.file_base.clone());
        backend.download_root = self.download_root.clone();
        // Only the factory's own drives write into the pinned directory, whatever else the channel announces.
        backend.download_devices = self.download_root.is_some().then(|| device_ids.clone());
        let mut printer = None;
        if let Some((name, target)) = &self.printer {
            if !is_valid_device_name(name) {
                return Err(Box::new(NixRdpdrBackendFactoryError::InvalidPrinterName));
            }
            let mut device_id = DEFAULT_PRINTER_DEVICE_ID;
            while device_ids.contains(&device_id) {
                device_id = device_id
                    .checked_sub(1)
                    .filter(|device_id| *device_id != 0)
                    .ok_or(NixRdpdrBackendFactoryError::NoPrinterDeviceId)?;
            }
            backend = backend.with_printer(device_id, target.clone());
            printer = Some(RdpdrPrinter::new(
                device_id,
                name.clone(),
                DEFAULT_PRINTER_DRIVER_NAME.to_owned(),
            ));
        }

        let drives = self
            .drives
            .iter()
            .map(|(id, name)| RdpdrDrive::new(*id, name.clone()))
            .collect();
        let mut product = RdpdrBackendProduct::new(Box::new(backend), drives);
        if let Some(printer) = printer {
            product = product.with_printer(printer);
        }
        Ok(product)
    }
}

/// Device names are announced as NUL-terminated strings: an empty name would reach the server
/// empty, and a NUL cannot be part of one.
fn is_valid_device_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('\0')
}

/// Invalid [`NixRdpdrBackendFactory`] configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NixRdpdrBackendFactoryError {
    /// A drive used device ID 0.
    ReservedDeviceId,
    /// More than one drive used the same device ID.
    DuplicateDeviceId(u32),
    /// The drives use every device ID the printer could take.
    NoPrinterDeviceId,
    /// The drive with this device ID has an empty name or one with an embedded NUL.
    InvalidDriveName(u32),
    /// The printer has an empty name or one with an embedded NUL.
    InvalidPrinterName,
}

impl core::fmt::Display for NixRdpdrBackendFactoryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ReservedDeviceId => f.write_str("RDPDR device ID 0 is reserved"),
            Self::DuplicateDeviceId(device_id) => write!(f, "duplicate RDPDR device ID {device_id}"),
            Self::NoPrinterDeviceId => f.write_str("no RDPDR device ID is available for the printer"),
            Self::InvalidDriveName(device_id) => {
                write!(
                    f,
                    "RDPDR drive {device_id} has an empty name or one with an embedded NUL"
                )
            }
            Self::InvalidPrinterName => f.write_str("the RDPDR printer has an empty name or one with an embedded NUL"),
        }
    }
}

impl core::error::Error for NixRdpdrBackendFactoryError {}

impl RdpdrBackend for NixRdpdrBackend {
    fn defers_messages(&self) -> bool {
        false
    }

    fn max_filesystem_message_size(&self) -> Option<usize> {
        self.download_root.as_ref()?;
        Some(crate::download_policy::MAX_DOWNLOAD_MESSAGE_SIZE)
    }

    fn reset(&mut self) -> PduResult<()> {
        if let Some(printer) = self.printer.as_mut() {
            printer.spooler.reset();
        }
        // The server forgets its handles when the channel restarts, so they are closed as if it had closed them, which releases their locks and lock requests.
        self.close_all_files();
        if let Some(root) = &self.download_root {
            root.retry_cleanup()
                .map_err(|error| ironrdp_pdu::pdu_other_err!("retrying incomplete download cleanup", source: error))?;
        }
        Ok(())
    }
    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        if self.download_root.is_none() {
            return Err(ironrdp_pdu::pdu_other_err!(
                "dynamic drive removal is not supported by this RDPDR backend"
            ));
        }
        let files = self
            .open_files
            .iter()
            .filter_map(|(&file_id, file)| (file.device_id == device_id).then_some(file_id))
            .collect::<Vec<_>>();
        let responses = files
            .into_iter()
            .flat_map(|file_id| self.close_file(file_id).0)
            .collect();
        self.download_root
            .as_ref()
            .expect("download mode")
            .retry_cleanup()
            .map_err(|error| ironrdp_pdu::pdu_other_err!("retrying incomplete download cleanup", source: error))?;
        Ok(responses)
    }
    fn handle_server_device_announce_response(&mut self, pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
        if self
            .printer
            .as_ref()
            .is_some_and(|printer| printer.device_id == pdu.device_id)
        {
            if pdu.result_code == NtStatus::SUCCESS {
                tracing::info!("The server accepted the redirected printer");
            } else {
                warn!(?pdu.result_code, "The server rejected the redirected printer");
            }
        }
        Ok(())
    }
    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        match self.printer.as_mut() {
            Some(printer) => printer.spooler.handle(req),
            None => Ok(vec![SvcMessage::from(unsupported_response(req))]),
        }
    }
    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        match self.printer.as_mut() {
            Some(printer) => printer.spooler.reject_write(req),
            None => Ok(vec![SvcMessage::from(write_response(req, 0, NtStatus::NOT_SUPPORTED))]),
        }
    }
    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }
    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        if self.download_root.is_some() {
            return download::handle(self, req);
        }
        debug!("handle_drive_io_request:{:?}", req);
        match req {
            ServerDriveIoRequest::DeviceWriteRequest(req_inner) => write_device(self, req_inner),
            ServerDriveIoRequest::ServerCreateDriveRequest(req_inner) => create_drive(self, req_inner),
            ServerDriveIoRequest::DeviceReadRequest(req_inner) => read_device(self, req_inner),
            ServerDriveIoRequest::DeviceCloseRequest(req_inner) => close_device(self, req_inner),
            ServerDriveIoRequest::DeviceFlushBuffersRequest(req_inner) => Ok(vec![SvcMessage::from(
                RdpdrPdu::DeviceFlushBuffersResponse(DeviceFlushBuffersResponse {
                    device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::NOT_SUPPORTED),
                }),
            )]),
            ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(_) => {
                // TODO
                Ok(Vec::new())
            }
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(req_inner) => query_directory(self, req_inner),
            ServerDriveIoRequest::ServerDriveQueryInformationRequest(req_inner) => query_information(self, req_inner),
            ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(req_inner) => {
                query_volume_information(self, req_inner)
            }
            ServerDriveIoRequest::ServerDriveSetInformationRequest(req_inner) => set_information(self, req_inner),
            ServerDriveIoRequest::DeviceControlRequest(req_inner) => Ok(vec![SvcMessage::from(
                RdpdrPdu::DeviceControlResponse(DeviceControlResponse {
                    device_io_reply: DeviceIoResponse::new(req_inner.header, NtStatus::SUCCESS),
                    output_buffer: None,
                }),
            )]),
            ServerDriveIoRequest::ServerDriveLockControlRequest(req_inner) => lock_control(self, req_inner),
            ServerDriveIoRequest::ServerDriveQuerySecurityRequest(req_inner) => Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQuerySecurityResponse(ClientDriveQuerySecurityResponse {
                    device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::NOT_SUPPORTED),
                    security_descriptor: None,
                }),
            )]),
            ServerDriveIoRequest::ServerDriveSetSecurityRequest(req_inner) => {
                let response = ClientDriveSetSecurityResponse::new(&req_inner, NtStatus::NOT_SUPPORTED)
                    .map_err(|error| encode_err!(error))?;
                Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveSetSecurityResponse(
                    response,
                ))])
            }
        }
    }
}

pub(crate) fn write_device(backend: &mut NixRdpdrBackend, req_inner: DeviceWriteRequest) -> PduResult<Vec<SvcMessage>> {
    let file_id = req_inner.device_io_request.file_id;
    let length = u64::try_from(req_inner.write_data.len()).unwrap_or(u64::MAX);
    // [MS-FSA] 2.1.5.4 refuses a write into a range another handle locked, or that any shared lock covers, after a write of no bytes has already succeeded.
    if length != 0
        && backend.open_files.get(&file_id).is_some_and(|open_file| {
            backend
                .locks
                .conflicts(open_file.identity, file_id, req_inner.offset, length, true, false)
        })
    {
        return Ok(vec![SvcMessage::from(write_response(
            req_inner.device_io_request,
            0,
            file_lock_conflict(),
        ))]);
    }
    return process_dependent_file(
        backend,
        req_inner.device_io_request,
        |request| {
            let res = RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                device_io_reply: DeviceIoResponse::new(request, NtStatus::NO_SUCH_FILE),
                length: 0u32,
            });
            Ok(vec![SvcMessage::from(res)])
        },
        |file, request| match write_inner(file, req_inner.offset, &req_inner.write_data) {
            Ok(length) => {
                if length == req_inner.write_data.len() {
                    Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
                        DeviceWriteResponse {
                            device_io_reply: DeviceIoResponse::new(request, NtStatus::SUCCESS),
                            length: u32::try_from(req_inner.write_data.len()).unwrap(),
                        },
                    ))])
                } else {
                    warn!(
                        "Written content len:{} is not equal to {}",
                        length,
                        req_inner.write_data.len()
                    );
                    let res = RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                        device_io_reply: DeviceIoResponse::new(request, NtStatus::UNSUCCESSFUL),
                        length: 0u32,
                    });
                    Ok(vec![SvcMessage::from(res)])
                }
            }
            Err(error) => {
                warn!(%error, "Write error");
                let res = RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(request, status_from_errno(io_to_errno(error))),
                    length: 0u32,
                });
                Ok(vec![SvcMessage::from(res)])
            }
        },
    );
    fn write_inner(file: &mut std::fs::File, offset: u64, write_data: &[u8]) -> std::io::Result<usize> {
        let sf = SeekFrom::Start(offset);
        file.seek(sf)?;
        let length = file.write(write_data)?;
        file.flush()?;
        Ok(length)
    }
}

pub(crate) fn read_device(backend: &mut NixRdpdrBackend, req_inner: DeviceReadRequest) -> PduResult<Vec<SvcMessage>> {
    let file_id = req_inner.device_io_request.file_id;
    // [MS-FSA] 2.1.5.3 refuses a read from a range another handle locked exclusively, after a read of no bytes has already succeeded.
    if req_inner.length != 0
        && backend.open_files.get(&file_id).is_some_and(|open_file| {
            backend.locks.conflicts(
                open_file.identity,
                file_id,
                req_inner.offset,
                u64::from(req_inner.length),
                false,
                false,
            )
        })
    {
        let res = RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
            device_io_reply: DeviceIoResponse::new(req_inner.device_io_request, file_lock_conflict()),
            read_data: Vec::new(),
        });
        return Ok(vec![SvcMessage::from(res)]);
    }
    return process_dependent_file(
        backend,
        req_inner.device_io_request,
        |request| {
            let res = RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
                device_io_reply: DeviceIoResponse::new(request, NtStatus::NO_SUCH_FILE),
                read_data: Vec::new(),
            });
            Ok(vec![SvcMessage::from(res)])
        },
        |file, request| {
            let length = usize::try_from(req_inner.length).unwrap();
            let (status, read_data) = if MAX_READ_LENGTH < length {
                warn!(length, "Rejected an oversized read");
                (NtStatus::INVALID_PARAMETER, Vec::new())
            } else {
                match read_inner(file, req_inner.offset, length) {
                    Ok(buf) => (NtStatus::SUCCESS, buf),
                    Err(error) => {
                        warn!(?error, "Read error");
                        (status_from_errno(io_to_errno(error)), Vec::new())
                    }
                }
            };
            let res = RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
                device_io_reply: DeviceIoResponse::new(request, status),
                read_data,
            });
            Ok(vec![SvcMessage::from(res)])
        },
    );
    fn read_inner(file: &mut std::fs::File, offset: u64, length: usize) -> std::io::Result<Vec<u8>> {
        let sf = SeekFrom::Start(offset);
        file.seek(sf)?;
        let mut buf = vec![0; length];

        let length = file.read(&mut buf)?;
        buf.resize(length, 0u8);
        Ok(buf)
    }
}

/// Takes or releases byte-range locks on the file `req_inner` names, as MS-FSA [2.1.5.8] Server Requests a Byte-Range Lock and [2.1.5.9] Server Requests an Unlock of a Byte-Range describe.
///
/// [2.1.5.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/369103ec-a8af-452b-8006-aff07b925b61
/// [2.1.5.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/84e68de6-31a6-4cba-afd4-00b1bac6d1a2
pub(crate) fn lock_control(
    backend: &mut NixRdpdrBackend,
    req_inner: ServerDriveLockControlRequest,
) -> PduResult<Vec<SvcMessage>> {
    let file_id = req_inner.device_io_request.file_id;
    let checked = match backend.open_files.get(&file_id) {
        None => {
            warn!("No such file");
            Err(NtStatus::NO_SUCH_FILE)
        }
        // [MS-FSA] 2.1.5.8 and 2.1.5.9 do not permit byte-range locks on a directory.
        Some(open_file) => match fstat(open_file.file.as_fd()) {
            Ok(stat) if is_directory(&stat) => Err(NtStatus::INVALID_PARAMETER),
            Ok(_) => Ok(open_file.identity),
            Err(error) => Err(status_from_errno(error)),
        },
    };
    let identity = match checked {
        Ok(identity) => identity,
        Err(status) => return Ok(vec![locks::response(req_inner.device_io_request, status)]),
    };
    match req_inner.operation {
        LockOperation::Shared | LockOperation::Exclusive => {
            let exclusive = req_inner.operation == LockOperation::Exclusive;
            let status = backend.locks.lock(
                &req_inner.device_io_request,
                identity,
                &req_inner.locks,
                exclusive,
                req_inner.wait,
            );
            // A waiting request is answered when the conflicting lock goes away.
            Ok(status
                .map(|status| locks::response(req_inner.device_io_request, status))
                .into_iter()
                .collect())
        }
        LockOperation::Unlock | LockOperation::UnlockMultiple => {
            let (status, granted) = backend.locks.unlock(file_id, identity, &req_inner.locks);
            let mut messages = vec![locks::response(req_inner.device_io_request, status)];
            messages.extend(granted);
            Ok(messages)
        }
    }
}

pub(crate) fn close_device(backend: &mut NixRdpdrBackend, req_inner: DeviceCloseRequest) -> PduResult<Vec<SvcMessage>> {
    // [MS-FSA] 2.1.5.5 defines no failure status for close; ordinary drive cleanup errors are logged.
    // The download-only policy reports a failure when it cannot remove an incomplete file.
    let (lock_responses, cleanup_error) = backend.close_file(req_inner.device_io_request.file_id);
    let status = cleanup_error.map_or(NtStatus::SUCCESS, status_from_errno);
    let res = RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
        device_io_response: DeviceIoResponse::new(req_inner.device_io_request, status),
    });
    let mut messages = vec![SvcMessage::from(res)];
    messages.extend(lock_responses);
    Ok(messages)
}

pub(crate) fn query_information(
    backend: &mut NixRdpdrBackend,
    req_inner: ServerDriveQueryInformationRequest,
) -> PduResult<Vec<SvcMessage>> {
    match backend.open_files.get(&req_inner.device_io_request.file_id) {
        Some(OpenFile {
            file, path, identity, ..
        }) => match file.metadata() {
            Ok(meta) => {
                let name = path.file_name().unwrap_or_default();
                let file_attribute = get_file_attributes(meta.is_dir(), meta.permissions().readonly(), name);
                if FileInformationClassLevel::FILE_BASIC_INFORMATION == req_inner.file_info_class_lvl {
                    let basic_info = FileBasicInformation {
                        creation_time: transform_to_filetime(meta.ctime()),
                        last_access_time: transform_to_filetime(meta.atime()),
                        last_write_time: transform_to_filetime(meta.mtime()),
                        change_time: transform_to_filetime(meta.ctime()),
                        file_attributes: file_attribute,
                    };
                    let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                        device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::SUCCESS),
                        buffer: Some(FileInformationClass::Basic(basic_info)),
                    });
                    Ok(vec![SvcMessage::from(res)])
                } else if FileInformationClassLevel::FILE_STANDARD_INFORMATION == req_inner.file_info_class_lvl {
                    let dir = if meta.is_dir() { Boolean::True } else { Boolean::False };
                    let is_delete_pending = backend.pending_deletes.contains_key(identity);
                    let standard_info = FileStandardInformation {
                        allocation_size: i64::try_from(meta.size()).unwrap(),
                        end_of_file: i64::try_from(meta.size()).unwrap(),
                        // A directory has one link, whatever Unix counts for `.` and subdirectories, and the link marked for deletion is not counted ([MS-FSA] 2.1.5.12.27 FileStandardInformation).
                        number_of_links: if meta.is_dir() {
                            1
                        } else {
                            u32::try_from(meta.nlink()).unwrap()
                        }
                        .saturating_sub(u32::from(is_delete_pending)),
                        delete_pending: if is_delete_pending {
                            Boolean::True
                        } else {
                            Boolean::False
                        },
                        directory: dir,
                    };
                    let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                        device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::SUCCESS),
                        buffer: Some(FileInformationClass::Standard(standard_info)),
                    });
                    Ok(vec![SvcMessage::from(res)])
                } else if FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION == req_inner.file_info_class_lvl {
                    let info = FileAttributeTagInformation {
                        file_attributes: file_attribute,
                        reparse_tag: 0,
                    };
                    let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                        device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::SUCCESS),
                        buffer: Some(FileInformationClass::AttributeTag(info)),
                    });
                    Ok(vec![SvcMessage::from(res)])
                } else {
                    warn!("unsupported file class");
                    let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                        device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::UNSUCCESSFUL),
                        buffer: None,
                    });
                    Ok(vec![SvcMessage::from(res)])
                }
            }
            Err(error) => {
                warn!(?error, "Get file metadata error");
                let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                    device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::UNSUCCESSFUL),
                    buffer: None,
                });
                Ok(vec![SvcMessage::from(res)])
            }
        },
        None => {
            warn!("no such file");
            let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::NO_SUCH_FILE),
                buffer: None,
            });
            Ok(vec![SvcMessage::from(res)])
        }
    }
}

pub(crate) fn query_volume_information(
    backend: &mut NixRdpdrBackend,
    req_inner: ServerDriveQueryVolumeInformationRequest,
) -> PduResult<Vec<SvcMessage>> {
    match backend.open_files.get(&req_inner.device_io_request.file_id) {
        Some(OpenFile { file, .. }) => {
            if let Ok(statvfs) = nix::sys::statvfs::fstatvfs(file.as_fd()) {
                if FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION == req_inner.fs_info_class_lvl {
                    #[cfg_attr(target_os = "macos", expect(clippy::unnecessary_fallible_conversions))]
                    let info = FileFsFullSizeInformation {
                        total_alloc_units: i64::try_from(statvfs.blocks()).unwrap(),
                        caller_available_alloc_units: i64::try_from(statvfs.blocks_available()).unwrap(),
                        actual_available_alloc_units: i64::try_from(statvfs.blocks_available()).unwrap(),
                        sectors_per_alloc_unit: u32::try_from(statvfs.fragment_size()).unwrap(),
                        bytes_per_sector: 1,
                    };

                    Ok(vec![SvcMessage::from(
                        RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                            ClientDriveQueryVolumeInformationResponse {
                                device_io_reply: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::SUCCESS),
                                buffer: Some(FileSystemInformationClass::FileFsFullSizeInformation(info)),
                            },
                        ),
                    )])
                } else if FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION == req_inner.fs_info_class_lvl
                {
                    Ok(vec![SvcMessage::from(
                        RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                            ClientDriveQueryVolumeInformationResponse {
                                device_io_reply: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::SUCCESS),
                                buffer: Some(FileSystemInformationClass::FileFsAttributeInformation(
                                    FileFsAttributeInformation {
                                        file_system_attributes: FileSystemAttributes::FILE_CASE_SENSITIVE_SEARCH
                                            | FileSystemAttributes::FILE_CASE_PRESERVED_NAMES
                                            | FileSystemAttributes::FILE_UNICODE_ON_DISK,
                                        max_component_name_len: 260,
                                        file_system_name: "FAT32".into(),
                                    },
                                )),
                            },
                        ),
                    )])
                } else if FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION == req_inner.fs_info_class_lvl {
                    Ok(vec![SvcMessage::from(
                        RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                            ClientDriveQueryVolumeInformationResponse {
                                device_io_reply: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::SUCCESS),
                                buffer: Some(FileSystemInformationClass::FileFsVolumeInformation(
                                    FileFsVolumeInformation {
                                        volume_creation_time: transform_to_filetime(file.metadata().unwrap().ctime()),
                                        // The filesystem ID is 32 or 64 bits wide depending on the platform;
                                        // the serial number keeps its low 32 bits.
                                        volume_serial_number: {
                                            let [b0, b1, b2, b3, ..] = statvfs.filesystem_id().to_le_bytes();
                                            u32::from_le_bytes([b0, b1, b2, b3])
                                        },
                                        supports_objects: Boolean::False,
                                        volume_label: "IRON_RDP".into(),
                                    },
                                )),
                            },
                        ),
                    )])
                } else if FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION == req_inner.fs_info_class_lvl {
                    Ok(vec![SvcMessage::from(
                        RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                            ClientDriveQueryVolumeInformationResponse {
                                device_io_reply: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::SUCCESS),
                                #[cfg_attr(target_os = "macos", expect(clippy::unnecessary_fallible_conversions))]
                                buffer: Some(FileSystemInformationClass::FileFsSizeInformation(
                                    FileFsSizeInformation {
                                        total_alloc_units: i64::try_from(statvfs.blocks()).unwrap(),
                                        available_alloc_units: i64::try_from(statvfs.blocks_free()).unwrap(),
                                        sectors_per_alloc_unit: u32::try_from(statvfs.fragment_size()).unwrap(),
                                        bytes_per_sector: 1,
                                    },
                                )),
                            },
                        ),
                    )])
                } else {
                    warn!("unsupported volume class");
                    Ok(vec![SvcMessage::from(
                        RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                            ClientDriveQueryVolumeInformationResponse {
                                device_io_reply: DeviceIoResponse::new(
                                    req_inner.device_io_request,
                                    NtStatus::UNSUCCESSFUL,
                                ),
                                buffer: None,
                            },
                        ),
                    )])
                }
            } else {
                warn!("no such file");
                let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                    device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::NO_SUCH_FILE),
                    buffer: None,
                });
                Ok(vec![SvcMessage::from(res)])
            }
        }
        None => {
            warn!("no such file");
            let res = RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                device_io_response: DeviceIoResponse::new(req_inner.device_io_request, NtStatus::NO_SUCH_FILE),
                buffer: None,
            });
            Ok(vec![SvcMessage::from(res)])
        }
    }
}

pub(crate) fn set_information(
    backend: &mut NixRdpdrBackend,
    req_inner: ServerDriveSetInformationRequest,
) -> PduResult<Vec<SvcMessage>> {
    let file_id = req_inner.device_io_request.file_id;
    // [MS-FSA] 2.1.5.15.12 FileRenameInformation refuses to rename a file marked for deletion or a directory holding open files.
    let rename_denied = matches!(req_inner.set_buffer, FileInformationClass::Rename(_))
        && backend.open_files.get(&file_id).is_some_and(|open_file| {
            backend.pending_deletes.contains_key(&open_file.identity)
                || backend
                    .open_files
                    .values()
                    .any(|other| other.ancestors.contains(&open_file.identity))
        });
    // A rename target that is open cannot be replaced, so the open files are collected before one of them is borrowed mutably.
    let open_identities = if matches!(req_inner.set_buffer, FileInformationClass::Rename(_)) {
        backend
            .open_files
            .values()
            .map(|open_file| open_file.identity)
            .collect()
    } else {
        HashSet::new()
    };
    let mut renamed = None;
    let status = match backend.open_files.get_mut(&file_id) {
        Some(open_file) => match &req_inner.set_buffer {
            // [MS-FSA] 2.1.5.15.3 FileDispositionInformation and 2.1.5.15.12 FileRenameInformation refuse a handle without DELETE access before any other check.
            FileInformationClass::Rename(_) | FileInformationClass::Disposition(_) if !open_file.may_delete => {
                NtStatus::ACCESS_DENIED
            }
            FileInformationClass::Rename(_) if rename_denied => NtStatus::ACCESS_DENIED,
            // The shared directory itself is no name to rename to.
            FileInformationClass::Rename(info) => match RelativePath::parse(&info.file_name)
                .and_then(|to| to.file_name().is_some().then_some(to).ok_or(InvalidPath))
            {
                Ok(to) => match rename(
                    &backend.file_base,
                    open_file,
                    &to,
                    info.replace_if_exists == Boolean::True,
                    &backend.pending_deletes,
                    &open_identities,
                ) {
                    Ok(ancestors) => {
                        renamed = Some((open_file.identity, open_file.path.clone(), to, ancestors));
                        NtStatus::SUCCESS
                    }
                    Err(status) => {
                        trace!(?status, "Rename file failed");
                        status
                    }
                },
                Err(InvalidPath) => {
                    trace!(file_name = ?info.file_name, "Rejected an invalid rename target");
                    NtStatus::OBJECT_NAME_INVALID
                }
            },
            // The allocation size is only a hint, so there is nothing to do.
            FileInformationClass::Allocation(_) => NtStatus::SUCCESS,
            FileInformationClass::Disposition(info) => {
                match set_delete_pending(open_file, &mut backend.pending_deletes, info.delete_pending != 0) {
                    Ok(()) => NtStatus::SUCCESS,
                    Err(status) => {
                        trace!(?status, "Set delete pending failed");
                        status
                    }
                }
            }
            FileInformationClass::EndOfFile(info) => match ftruncate(open_file.file.as_fd(), info.end_of_file) {
                Ok(()) => NtStatus::SUCCESS,
                Err(error) => {
                    warn!(%error, "Failed to set end of file");
                    status_from_errno(error)
                }
            },
            _ => {
                // TODO
                NtStatus::SUCCESS
            }
        },
        None => {
            warn!("No such file");
            NtStatus::NO_SUCH_FILE
        }
    };
    // Every handle opened through the renamed link follows it, so a later delete removes this file and not whatever takes the old name.
    // A handle whose path no longer names the file was opened through that link, possibly spelled differently on a case-insensitive filesystem.
    // A handle opened through another hard link of the file still finds it at its path, and keeps that link.
    if let Some((identity, from, to, ancestors)) = renamed {
        for open_file in backend
            .open_files
            .values_mut()
            .filter(|open_file| open_file.identity == identity)
        {
            if open_file.path == from || !names_file(&backend.file_base, &open_file.path, identity) {
                open_file.path = to.clone();
                open_file.ancestors = ancestors.clone();
            }
        }
    }
    Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveSetInformationResponse(
        ClientDriveSetInformationResponse::new(&req_inner, status).map_err(|e| encode_err!(e))?,
    ))])
}

/// Renames the file `open_file` holds to `to` ([MS-FSA] 2.1.5.15.12 FileRenameInformation), and returns the directories leading to `to`.
///
/// The handle's path is resolved again, so it fails with STATUS_NO_SUCH_FILE once that name refers to another file than the handle's.
/// An existing `to` is a collision unless `replace_if_exists` is set.
/// A directory `to`, or one with open handles, is never replaced, and one marked for deletion fails with STATUS_DELETE_PENDING.
/// A `to` naming the source itself, as a case-only rename on a case-insensitive filesystem does, is not a collision, and a `to` naming another hard link of the source removes the source link.
/// In one directory the two are told apart by the names their entries are stored under, and both links stay where a stored name cannot be told, as for another spelling in a case-insensitive directory on Linux, or one that differs in normalization on macOS.
/// The link that stays takes the spelling of `to` where its stored name can be told and its directory lets it.
/// A source name kept that way still names the file, so a later create of that name opens or overwrites it.
/// The existence check and the rename are separate calls, so a local process creating `to` in between is overwritten.
/// The target directory is opened as a create opens it, so a path through a directory marked for deletion is refused with STATUS_DELETE_PENDING.
///
/// [MS-FSA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/87f86c9b-6c2a-4803-84b7-131a74a434fa
fn rename(
    file_base: &str,
    open_file: &OpenFile,
    to: &RelativePath,
    replace_if_exists: bool,
    pending_deletes: &HashMap<FileIdentity, RelativePath>,
    open_identities: &HashSet<FileIdentity>,
) -> Result<Vec<FileIdentity>, NtStatus> {
    let root = Root::open(file_base).map_err(status_from_errno)?;
    let (from_parent, from_name) = open_file.path.open_parent(&root).map_err(status_from_parent_errno)?;
    let (to_parent, to_name, to_ancestors) = to.open_parent_with_ancestors(&root).map_err(status_from_parent_errno)?;
    let to_ancestors = to_ancestors.iter().map(FileIdentity::of).collect::<Vec<_>>();
    if to_ancestors
        .iter()
        .any(|ancestor| pending_deletes.contains_key(ancestor))
    {
        return Err(NtStatus::DELETE_PENDING);
    }
    let to_parent_identity = FileIdentity::of(&fstat(to_parent.as_fd()).map_err(status_from_errno)?);
    let source = fstatat(from_parent.as_fd(), from_name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(status_from_errno)?;
    if FileIdentity::of(&source) != open_file.identity {
        return Err(NtStatus::NO_SUCH_FILE);
    }
    match fstatat(to_parent.as_fd(), to_name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(target) if FileIdentity::of(&target) == open_file.identity => {
            // `to` is either the source link under another spelling, as a case- or normalization-insensitive filesystem resolves it, or another hard link of the same file.
            // POSIX rename leaves two hard links of one file both in place, while [MS-FSA] removes the source link.
            // A link lives in one directory, so in another directory `to` is another link.
            // In the same one it is another link when the two names resolve to entries stored under different names.
            // Where the stored name of either cannot be told, both may be spellings of one entry, and unlinking the handle's name would remove that entry.
            // The rename goes ahead then, which at most changes the spelling of a link and never removes one.
            let same_directory =
                FileIdentity::of(&fstat(from_parent.as_fd()).map_err(status_from_errno)?) == to_parent_identity;
            if source.st_nlink >= 2 && (!same_directory || from_name != to_name) {
                // Only macOS tells a stored name other than `to` itself, which is all a link in another directory needs it for.
                let to_stored = if same_directory || cfg!(target_os = "macos") {
                    stored_name(to_parent.as_fd(), to_name).map_err(status_from_errno)?
                } else {
                    None
                };
                let is_another_link = !same_directory
                    || {
                        let from_stored = stored_name(from_parent.as_fd(), from_name).map_err(status_from_errno)?;
                        matches!((&from_stored, &to_stored), (Some(from_stored), Some(to_stored)) if from_stored != to_stored)
                    };
                if is_another_link {
                    unlinkat(from_parent.as_fd(), from_name, UnlinkatFlags::NoRemoveDir).map_err(status_from_errno)?;
                    // [MS-FSA] names the link that stays as `to` spells it.
                    // The source link is gone by now, so a spelling that cannot be changed is kept rather than failing the rename, which would leave the handle on a removed name.
                    if let Some(to_stored) = to_stored
                        && to_stored != to_name.as_bytes()
                        && let Err(error) =
                            renameat(to_parent.as_fd(), to_stored.as_slice(), to_parent.as_fd(), to_name)
                    {
                        warn!(%error, "Failed to respell the link a rename kept");
                    }
                    return Ok(to_ancestors);
                }
            }
        }
        Ok(_) if !replace_if_exists => return Err(NtStatus::OBJECT_NAME_COLLISION),
        Ok(target) if is_directory(&target) => return Err(NtStatus::ACCESS_DENIED),
        Ok(target) if pending_deletes.contains_key(&FileIdentity::of(&target)) => {
            return Err(NtStatus::DELETE_PENDING);
        }
        Ok(target) if open_identities.contains(&FileIdentity::of(&target)) => return Err(NtStatus::ACCESS_DENIED),
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(error) => return Err(status_from_errno(error)),
    }
    renameat(from_parent.as_fd(), from_name, to_parent.as_fd(), to_name).map_err(status_from_errno)?;
    Ok(to_ancestors)
}

/// The name under which `directory` stores the entry that `name` resolves to, or `None` where that cannot be told.
///
/// A case- or normalization-insensitive filesystem resolves spellings other than the stored one.
/// A name the directory lists is the stored one, and for any other, macOS reports the name of the entry a lookup found.
fn stored_name(directory: BorrowedFd<'_>, name: &str) -> nix::Result<Option<Vec<u8>>> {
    if contains_entry(directory, name.as_bytes())? {
        return Ok(Some(name.as_bytes().to_vec()));
    }
    // UNTESTED: a reported name counts only when it is `name` up to case and the directory lists it, and `rename` removes no link for a name that is unknown.
    // A report that names another link of the file, or repeats the spelling asked for, would otherwise make two spellings of one entry look like two links, and the rename would remove that entry.
    // On the volumes the tests run on, every report names the entry looked up, so after changing either, check that such a report yields `None` and that `rename` then keeps both links.
    #[cfg(target_os = "macos")]
    if let Some(reported) = looked_up_name(directory, name)?
        && core::str::from_utf8(&reported).is_ok_and(|reported| reported.to_lowercase() == name.to_lowercase())
        && contains_entry(directory, &reported)?
    {
        return Ok(Some(reported));
    }
    Ok(None)
}

/// The name of the entry that `name` resolves to in `directory`, as the filesystem reports it, or `None` where it reports none.
#[cfg(target_os = "macos")]
fn looked_up_name(directory: BorrowedFd<'_>, name: &str) -> nix::Result<Option<Vec<u8>>> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd as _;

    use nix::libc;

    // `getattrlistat` answers ATTR_CMN_NAME with the length of its answer, a reference to the name, and the NUL-terminated name.
    const REFERENCE: usize = 4 /* length */;
    const NAME: usize = REFERENCE + 4 /* attr_dataoffset */ + 4 /* attr_length */;
    // A name holds at most 255 UTF-16 code units, each at most three bytes of UTF-8.
    let mut buffer = [0u8; NAME + 255 * 3 /* name */ + 1 /* NUL */];
    let name = CString::new(name).map_err(|_| Errno::EINVAL)?;
    let mut attributes = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // SAFETY: `directory` is an open descriptor, `name` is NUL-terminated, `attributes` is an initialized attribute list, and the call writes at most `buffer.len()` bytes to `buffer`.
    let result = unsafe {
        libc::getattrlistat(
            directory.as_raw_fd(),
            name.as_ptr(),
            (&raw mut attributes).cast(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            libc::c_ulong::from(libc::FSOPT_NOFOLLOW),
        )
    };
    match Errno::result(result) {
        Ok(_) => {}
        // UNTESTED: a volume that does not answer the query is no error, and the stored name is then unknown.
        // Failing here would refuse every rename onto another spelling of a name of the same file on such a volume, where listing and renaming work.
        // No volume the tests run on refuses the query, so after changing this, check that these two errors yield `None` and every other error is returned.
        Err(Errno::ENOTSUP | Errno::EOPNOTSUPP) => return Ok(None),
        Err(error) => return Err(error),
    }
    // `attr_dataoffset` counts from the reference itself, and `attr_length` includes the NUL.
    let field = |at: usize| buffer.get(at..)?.first_chunk::<4>().copied();
    let stored = (|| {
        let offset = usize::try_from(i32::from_ne_bytes(field(REFERENCE)?)).ok()?;
        let length = usize::try_from(u32::from_ne_bytes(field(REFERENCE + 4 /* attr_dataoffset */)?)).ok()?;
        let start = REFERENCE.checked_add(offset)?;
        buffer.get(start..start.checked_add(length)?.checked_sub(1)?)
    })();
    Ok(stored.map(<[u8]>::to_vec))
}

/// Whether `directory` holds an entry stored under exactly the bytes of `name`, whatever spellings the filesystem treats as equal.
fn contains_entry(directory: BorrowedFd<'_>, name: &[u8]) -> nix::Result<bool> {
    // A fresh descriptor reads the directory from its start without moving the caller's read position.
    let directory = nix::fcntl::openat(
        directory,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    for entry in Dir::from_fd(directory)? {
        if entry?.file_name().to_bytes() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Marks `open_file` for deletion when its last handle closes, or clears the mark.
///
/// A read-only file is not marked, and a directory is marked only when it is empty ([MS-FSA] 2.1.5.15.3 FileDispositionInformation).
///
/// [MS-FSA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/386d9ec5-e0f6-4853-b175-c05be01419e0
fn set_delete_pending(
    open_file: &OpenFile,
    pending_deletes: &mut HashMap<FileIdentity, RelativePath>,
    delete_pending: bool,
) -> Result<(), NtStatus> {
    if !delete_pending {
        pending_deletes.remove(&open_file.identity);
        return Ok(());
    }
    // The shared directory cannot be removed through the share, and a mark on it would refuse every create in it until its handles close.
    if open_file.path.file_name().is_none() {
        return Err(NtStatus::ACCESS_DENIED);
    }
    if is_read_only(&fstat(open_file.file.as_fd()).map_err(status_from_errno)?) {
        return Err(cannot_delete());
    }
    if holds_entries(&open_file.file).map_err(status_from_errno)? {
        return Err(NtStatus::DIRECTORY_NOT_EMPTY);
    }
    pending_deletes.insert(open_file.identity, open_file.path.clone());
    Ok(())
}

/// Whether `file` is a directory with entries, which cannot be marked for deletion.
fn holds_entries(file: &std::fs::File) -> nix::Result<bool> {
    if !is_directory(&fstat(file.as_fd())?) {
        return Ok(false);
    }
    // The open directory itself is read, not whatever its path names now.
    // A duplicate of the handle would share its read position, so a second check would read on from the end of the first.
    let directory = nix::fcntl::openat(
        file.as_fd(),
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let mut listing = DirectoryListing::open(directory, true, None)?;
    Ok(listing.next_entry()?.is_some())
}

fn is_directory(stat: &FileStat) -> bool {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR
}

/// Whether the file is reported with FILE_ATTRIBUTE_READONLY, which a file without any write permission is.
fn is_read_only(stat: &FileStat) -> bool {
    !Mode::from_bits_truncate(stat.st_mode).intersects(Mode::S_IWUSR | Mode::S_IWGRP | Mode::S_IWOTH)
}

/// STATUS_CANNOT_DELETE, which [`NtStatus`] does not name.
fn cannot_delete() -> NtStatus {
    NtStatus::from(0xC000_0121)
}

/// Maps a filesystem error to the status the Windows drive backend reports for the same condition.
fn status_from_errno(error: Errno) -> NtStatus {
    match error {
        Errno::ENOENT => NtStatus::NO_SUCH_FILE,
        Errno::EEXIST => NtStatus::OBJECT_NAME_COLLISION,
        Errno::ENOTDIR => NtStatus::NOT_A_DIRECTORY,
        Errno::EISDIR => NtStatus::FILE_IS_A_DIRECTORY,
        Errno::ENOTEMPTY => NtStatus::DIRECTORY_NOT_EMPTY,
        Errno::ENAMETOOLONG => NtStatus::OBJECT_NAME_INVALID,
        // A refused symbolic link or mount point is reported like a refused reparse point.
        Errno::EACCES | Errno::EPERM | Errno::ELOOP | Errno::EXDEV => NtStatus::ACCESS_DENIED,
        Errno::EROFS => NtStatus::MEDIA_WRITE_PROTECTED,
        Errno::ENOSPC | Errno::EDQUOT => NtStatus::DISK_FULL,
        Errno::EMFILE | Errno::ENFILE => NtStatus::INSUFFICIENT_RESOURCES,
        // A read or write through a handle opened without the access it needs.
        Errno::EBADF => NtStatus::ACCESS_DENIED,
        _ => NtStatus::UNSUCCESSFUL,
    }
}

/// Maps an error opening the directories that lead to a file, where a missing one is a missing path.
fn status_from_parent_errno(error: Errno) -> NtStatus {
    match error {
        Errno::ENOENT | Errno::ENOTDIR => NtStatus::OBJECT_PATH_NOT_FOUND,
        error => status_from_errno(error),
    }
}

/// Whether `path` still names the file `identity`.
fn names_file(file_base: &str, path: &RelativePath, identity: FileIdentity) -> bool {
    Root::open(file_base)
        .and_then(|root| {
            let (parent, name) = path.open_parent(&root)?;
            fstatat(parent.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW)
        })
        .is_ok_and(|stat| FileIdentity::of(&stat) == identity)
}

/// Removes the file or empty directory `path` names, unless that name now refers to another file than `identity`.
fn remove_file(file_base: &str, path: &RelativePath, identity: FileIdentity) -> nix::Result<()> {
    let root = Root::open(file_base)?;
    let (parent, name) = path.open_parent(&root)?;
    let stat = fstatat(parent.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if FileIdentity::of(&stat) != identity {
        return Err(Errno::ESTALE);
    }
    let flags = if is_directory(&stat) {
        UnlinkatFlags::RemoveDir
    } else {
        UnlinkatFlags::NoRemoveDir
    };
    unlinkat(parent.as_fd(), name, flags)
}

// in fact, it is time in secs which is very small
#[expect(clippy::arithmetic_side_effects)]
pub(crate) fn transform_to_filetime(time_in_secs: i64) -> i64 {
    let mut time = time_in_secs * 10000000;
    time += 116444736000000000;
    time
}

pub(crate) fn get_file_attributes(is_dir: bool, readonly: bool, file_name: &str) -> FileAttributes {
    let mut file_attribute = FileAttributes::empty();
    if is_dir {
        file_attribute |= FileAttributes::FILE_ATTRIBUTE_DIRECTORY;
    }
    if file_attribute.is_empty() {
        file_attribute |= FileAttributes::FILE_ATTRIBUTE_ARCHIVE;
    }

    if file_name.len() > 1 && file_name.starts_with('.') && file_name.as_bytes()[1] != b'.' {
        file_attribute |= FileAttributes::FILE_ATTRIBUTE_HIDDEN;
    }
    if readonly {
        file_attribute |= FileAttributes::FILE_ATTRIBUTE_READONLY;
    }
    file_attribute
}

fn make_query_dir_resp(
    entry: Result<DirectoryEntry, NtStatus>,
    device_io_request: DeviceIoRequest,
    file_class: FileInformationClassLevel,
) -> PduResult<Vec<SvcMessage>> {
    match entry {
        Err(status) => Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveQueryDirectoryResponse(
            ClientDriveQueryDirectoryResponse {
                device_io_reply: DeviceIoResponse::new(device_io_request, status),
                buffer: None,
            },
        ))]),
        Ok(DirectoryEntry { name, stat }) => {
            let attributes = get_file_attributes(is_directory(&stat), is_read_only(&stat), &name);
            let creation_time = transform_to_filetime(stat.st_ctime);
            let last_access_time = transform_to_filetime(stat.st_atime);
            let last_write_time = transform_to_filetime(stat.st_mtime);
            let change_time = transform_to_filetime(stat.st_ctime);
            // [MS-RDPEFS] 2.2.3.3.10 Server Drive Query Directory Request (DR_DRIVE_QUERY_DIRECTORY_REQ) allows these four classes.
            let information = match file_class {
                FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => {
                    Some(FileInformationClass::Directory(FileDirectoryInformation::new(
                        creation_time,
                        last_access_time,
                        last_write_time,
                        change_time,
                        stat.st_size,
                        attributes,
                        name,
                    )))
                }
                FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => {
                    Some(FileInformationClass::FullDirectory(FileFullDirectoryInformation::new(
                        creation_time,
                        last_access_time,
                        last_write_time,
                        change_time,
                        stat.st_size,
                        attributes,
                        name,
                    )))
                }
                FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => {
                    Some(FileInformationClass::BothDirectory(FileBothDirectoryInformation::new(
                        creation_time,
                        last_access_time,
                        last_write_time,
                        change_time,
                        stat.st_size,
                        attributes,
                        name,
                    )))
                }
                FileInformationClassLevel::FILE_NAMES_INFORMATION => {
                    Some(FileInformationClass::Names(FileNamesInformation::new(name)))
                }
                _ => {
                    warn!(?file_class, "Unsupported file class for query directory");
                    None
                }
            };
            let status = if information.is_some() {
                NtStatus::SUCCESS
            } else {
                NtStatus::NOT_SUPPORTED
            };
            Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveQueryDirectoryResponse(
                ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(device_io_request, status),
                    buffer: information,
                },
            ))])
        }
    }
}

pub(crate) fn query_directory(
    backend: &mut NixRdpdrBackend,
    req_inner: ServerDriveQueryDirectoryRequest,
) -> PduResult<Vec<SvcMessage>> {
    let entry = match backend.open_files.get_mut(&req_inner.device_io_request.file_id) {
        None => {
            warn!("No file to query directory");
            Err(NtStatus::NO_SUCH_FILE)
        }
        Some(open_file) if req_inner.initial_query == 0 => {
            match open_file
                .listing
                .as_mut()
                .map_or(Ok(None), DirectoryListing::next_entry)
            {
                Ok(entry) => entry.ok_or(NtStatus::NO_MORE_FILES),
                // An error is not the end of the listing, so the server does not take a partial listing for a complete one.
                Err(error) => {
                    warn!(%error, "Query directory error");
                    Err(status_from_errno(error))
                }
            }
        }
        Some(open_file) => {
            // An initial query restarts enumeration, so a failed or single-entry query must not resume an earlier listing.
            open_file.listing = None;
            match RelativePath::parse_query(&req_inner.path) {
                // Only a missing name or an empty listing is no match; any other error is reported, so the server does not take it for an empty directory.
                Ok((directory, pattern)) => match start_query(&backend.file_base, open_file, &directory, pattern) {
                    Ok(entry) => entry.ok_or(NtStatus::NO_SUCH_FILE),
                    Err(error) => {
                        trace!(%error, "Initial query directory failed");
                        Err(status_from_errno(error))
                    }
                },
                Err(InvalidPath) => {
                    trace!(path = ?req_inner.path, "Rejected an invalid query path");
                    Err(NtStatus::OBJECT_NAME_INVALID)
                }
            }
        }
    };
    return make_query_dir_resp(entry, req_inner.device_io_request, req_inner.file_info_class_lvl);

    /// Returns the first match for `pattern` in `directory`, where a pattern with wildcards enumerates the matching entries.
    fn start_query(
        file_base: &str,
        open_file: &mut OpenFile,
        directory: &RelativePath,
        pattern: &str,
    ) -> nix::Result<Option<DirectoryEntry>> {
        let root = Root::open(file_base)?;
        let opened = directory.open_directory(&root)?;
        if contains_wildcards(pattern) {
            let filter = (pattern != "*").then(|| pattern.to_owned());
            let mut listing = DirectoryListing::open(opened, directory.file_name().is_none(), filter)?;
            let entry = listing.next_entry()?;
            open_file.listing = Some(listing);
            return Ok(entry);
        }

        let stat = fstatat(opened.as_fd(), pattern, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        Ok(Some(DirectoryEntry {
            name: pattern.to_owned(),
            stat,
        }))
    }
}

fn make_create_drive_resp(
    device_io_request: DeviceIoRequest,
    create_disposition: CreateDisposition,
    file_id: u32,
) -> PduResult<Vec<SvcMessage>> {
    let io_response = DeviceIoResponse::new(device_io_request, NtStatus::SUCCESS);
    let information = if create_disposition == CreateDisposition::FILE_OPEN_IF {
        Information::FILE_OPENED
    } else if create_disposition == CreateDisposition::FILE_OVERWRITE_IF {
        Information::FILE_OVERWRITTEN
    } else {
        Information::FILE_SUPERSEDED
    };
    let res = RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
        device_io_reply: io_response,
        file_id,
        information,
    });
    Ok(vec![SvcMessage::from(res)])
}
pub(crate) fn create_drive(
    backend: &mut NixRdpdrBackend,
    req_inner: DeviceCreateRequest,
) -> PduResult<Vec<SvcMessage>> {
    let file_id = backend.next_file_id();

    let opened = if backend.max_open_files <= backend.open_files.len() {
        warn!("Rejected a create request beyond the open file limit");
        Err(NtStatus::INSUFFICIENT_RESOURCES)
    } else {
        match RelativePath::parse(&req_inner.path) {
            Ok(path) => open_file(&backend.file_base, &req_inner, &path, &backend.pending_deletes)
                .map(|(file, identity, ancestors)| (file, path, identity, ancestors)),
            Err(InvalidPath) => {
                trace!(path = ?req_inner.path, "Rejected an invalid create path");
                Err(NtStatus::OBJECT_NAME_INVALID)
            }
        }
    };

    match opened {
        Ok((file, path, identity, ancestors)) => {
            trace!(file_id, ?path, "Opened drive file");
            backend.open_files.insert(
                file_id,
                OpenFile {
                    file,
                    device_id: req_inner.device_io_request.device_id,
                    path,
                    identity,
                    ancestors,
                    // GENERIC_ALL and MAXIMUM_ALLOWED include DELETE ([MS-SMB2] 2.2.13.1).
                    // A MAXIMUM_ALLOWED open that fell back to read-only keeps it, as Windows lets a read-only file be renamed: the parent directory's permissions decide a rename, and the read-only check before a delete decides a delete.
                    may_delete: req_inner.desired_access.intersects(
                        DesiredAccess::DELETE | DesiredAccess::GENERIC_ALL | DesiredAccess::MAXIMUM_ALLOWED,
                    ),
                    delete_on_close: req_inner.create_options.contains(CreateOptions::FILE_DELETE_ON_CLOSE),
                    listing: None,
                    published: false,
                },
            );
            make_create_drive_resp(req_inner.device_io_request, req_inner.create_disposition, file_id)
        }
        Err(status) => {
            let io_response = DeviceIoResponse::new(req_inner.device_io_request, status);
            let res = RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                device_io_reply: io_response,
                file_id,
                information: Information::empty(),
            });
            Ok(vec![SvcMessage::from(res)])
        }
    }
}

/// Opens or creates `path` beneath the shared directory as `req` asks, and returns it with its identity and the directories leading to it.
///
/// A file marked for deletion is refused before it is overwritten, so a failed open leaves its contents intact.
fn open_file(
    file_base: &str,
    req: &DeviceCreateRequest,
    path: &RelativePath,
    pending_deletes: &HashMap<FileIdentity, RelativePath>,
) -> Result<(std::fs::File, FileIdentity, Vec<FileIdentity>), NtStatus> {
    let root = Root::open(file_base).map_err(|error| {
        warn!(%error, "Open shared directory error");
        NtStatus::UNSUCCESSFUL
    })?;
    // [MS-SMB2] 2.2.13 SMB2 CREATE Request makes any disposition but the six it lists invalid.
    if !matches!(
        req.create_disposition,
        CreateDisposition::FILE_SUPERSEDE
            | CreateDisposition::FILE_OPEN
            | CreateDisposition::FILE_CREATE
            | CreateDisposition::FILE_OPEN_IF
            | CreateDisposition::FILE_OVERWRITE
            | CreateDisposition::FILE_OVERWRITE_IF
    ) {
        warn!(disposition = ?req.create_disposition, "Rejected an invalid create disposition");
        return Err(NtStatus::INVALID_PARAMETER);
    }
    let is_directory_request = req.create_options.contains(CreateOptions::FILE_DIRECTORY_FILE);
    // It also makes a directory request invalid with FILE_NON_DIRECTORY_FILE or a replacing disposition.
    if is_directory_request
        && (req.create_options.contains(CreateOptions::FILE_NON_DIRECTORY_FILE)
            || !matches!(
                req.create_disposition,
                CreateDisposition::FILE_CREATE | CreateDisposition::FILE_OPEN | CreateDisposition::FILE_OPEN_IF
            ))
    {
        warn!(disposition = ?req.create_disposition, "Rejected an invalid directory create request");
        return Err(NtStatus::INVALID_PARAMETER);
    }
    let delete_on_close = req.create_options.contains(CreateOptions::FILE_DELETE_ON_CLOSE);
    // [MS-SMB2] 2.2.13 requires the DELETE bit itself with FILE_DELETE_ON_CLOSE, which GENERIC_ALL or MAXIMUM_ALLOWED does not replace.
    if delete_on_close && !req.desired_access.contains(DesiredAccess::DELETE) {
        warn!("Rejected FILE_DELETE_ON_CLOSE without DELETE access");
        return Err(NtStatus::INVALID_PARAMETER);
    }
    let (parent, name, ancestors) = path.open_parent_with_ancestors(&root).map_err(|error| {
        trace!(%error, ?path, "Open parent directory failed");
        status_from_parent_errno(error)
    })?;
    let ancestors = ancestors.iter().map(FileIdentity::of).collect::<Vec<_>>();
    // [MS-FSA] 2.1.5.1 Server Requests an Open of a File refuses a path through any directory marked for deletion, so nothing is created in it.
    // A local process can still add entries to such a directory, and its delete then fails when its last handle closes.
    if ancestors.iter().any(|ancestor| pending_deletes.contains_key(ancestor)) {
        return Err(NtStatus::DELETE_PENDING);
    }

    let truncates = matches!(
        req.create_disposition,
        CreateDisposition::FILE_SUPERSEDE | CreateDisposition::FILE_OVERWRITE | CreateDisposition::FILE_OVERWRITE_IF
    );
    // Statuses follow [MS-FSA] 2.1.5.1 Server Requests an Open of a File and 2.1.5.1.2 Open of an Existing File.
    let flags = match fstatat(parent.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) if is_directory(&stat) => {
            if req.create_options.contains(CreateOptions::FILE_NON_DIRECTORY_FILE) {
                trace!("Refused to open a directory as a file");
                return Err(NtStatus::FILE_IS_A_DIRECTORY);
            }
            // An existing directory cannot be created, overwritten or superseded.
            if !matches!(
                req.create_disposition,
                CreateDisposition::FILE_OPEN | CreateDisposition::FILE_OPEN_IF
            ) {
                trace!(disposition = ?req.create_disposition, "Refused to replace an existing directory");
                return Err(if path.file_name().is_none() {
                    NtStatus::ACCESS_DENIED
                } else {
                    NtStatus::OBJECT_NAME_COLLISION
                });
            }
            // The shared directory cannot be removed through the share, as on the Windows backend.
            if delete_on_close && path.file_name().is_none() {
                trace!("Refused to delete the shared directory on close");
                return Err(NtStatus::ACCESS_DENIED);
            }
            OFlag::O_RDONLY | OFlag::O_DIRECTORY
        }
        Ok(_) if is_directory_request => {
            trace!("Refused to open a file as a directory");
            return Err(if req.create_disposition == CreateDisposition::FILE_CREATE {
                NtStatus::OBJECT_NAME_COLLISION
            } else {
                NtStatus::NOT_A_DIRECTORY
            });
        }
        Err(Errno::ENOENT) if is_directory_request => {
            if req.create_disposition == CreateDisposition::FILE_OPEN {
                return Err(NtStatus::NO_SUCH_FILE);
            }
            mkdirat(parent.as_fd(), name, Mode::from_bits_truncate(0o777)).map_err(|error| {
                trace!(%error, ?path, "Create directory failed");
                status_from_errno(error)
            })?;
            OFlag::O_RDONLY | OFlag::O_DIRECTORY
        }
        Err(error) if error != Errno::ENOENT => {
            trace!(%error, ?path, "Look up file failed");
            return Err(status_from_errno(error));
        }
        _ => {
            let disposition = match req.create_disposition {
                CreateDisposition::FILE_OPEN_IF
                | CreateDisposition::FILE_SUPERSEDE
                | CreateDisposition::FILE_OVERWRITE_IF => OFlag::O_CREAT,
                CreateDisposition::FILE_CREATE => OFlag::O_CREAT | OFlag::O_EXCL,
                CreateDisposition::FILE_OPEN | CreateDisposition::FILE_OVERWRITE => OFlag::empty(),
                // Refused before the lookup.
                _ => return Err(NtStatus::INVALID_PARAMETER),
            };
            // The access mode follows the access the server requests, with the bits [MS-SMB2] 2.2.13.1 defines, and a truncating disposition needs write access whatever it requests.
            let all = || DesiredAccess::GENERIC_ALL | DesiredAccess::MAXIMUM_ALLOWED;
            let read = req.desired_access.intersects(
                DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY
                    | DesiredAccess::FILE_EXECUTE
                    | DesiredAccess::GENERIC_READ
                    | DesiredAccess::GENERIC_EXECUTE
                    | all(),
            );
            let write = truncates
                || req.desired_access.intersects(
                    DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
                        | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
                        | DesiredAccess::GENERIC_WRITE
                        | all(),
                );
            let access = match (read, write) {
                (_, false) => OFlag::O_RDONLY,
                (false, true) => OFlag::O_WRONLY,
                (true, true) => OFlag::O_RDWR,
            };
            disposition | access
        }
    };
    let mode = Mode::from_bits_truncate(0o666);
    let opened = match root.open_at(parent.as_fd(), name, flags, mode) {
        // MAXIMUM_ALLOWED asks for whatever access the file allows, so a refused write still leaves read access.
        Err(Errno::EACCES | Errno::EROFS)
            if req.desired_access.contains(DesiredAccess::MAXIMUM_ALLOWED)
                && flags.contains(OFlag::O_RDWR)
                && !truncates =>
        {
            root.open_at(parent.as_fd(), name, flags.difference(OFlag::O_RDWR), mode)
        }
        opened => opened,
    };
    let file = opened.map_err(|error| {
        trace!(%error, ?name, "Open file failed");
        status_from_errno(error)
    })?;
    let stat = fstat(file.as_fd()).map_err(status_from_errno)?;
    let identity = FileIdentity::of(&stat);
    // Windows refuses to open a file marked for deletion, where [MS-FSA] 2.1.5.1 Server Requests an Open of a File states this only for the directories on the path.
    if pending_deletes.contains_key(&identity) {
        return Err(NtStatus::DELETE_PENDING);
    }
    // [MS-FSA] 2.1.5.1.2.1 refuses to delete a read-only file on close.
    if delete_on_close && is_read_only(&stat) {
        return Err(cannot_delete());
    }
    // Truncating only once the open can no longer fail keeps a refused file intact, where O_TRUNC would empty it first.
    // Like O_TRUNC, this leaves anything but a regular file, such as a FIFO, unchanged.
    let is_regular_file = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG;
    if is_regular_file && truncates {
        ftruncate(file.as_fd(), 0).map_err(|error| {
            warn!(%error, ?name, "Truncate file error");
            status_from_errno(error)
        })?;
    }
    Ok((std::fs::File::from(file), identity, ancestors))
}

pub(crate) fn process_dependent_file(
    backend: &mut NixRdpdrBackend,
    request: DeviceIoRequest,
    error_fx: impl Fn(DeviceIoRequest) -> PduResult<Vec<SvcMessage>>,
    fx: impl Fn(&mut std::fs::File, DeviceIoRequest) -> PduResult<Vec<SvcMessage>>,
) -> PduResult<Vec<SvcMessage>> {
    match backend.open_files.get_mut(&request.file_id) {
        None => error_fx(request),
        Some(open_file) => fx(&mut open_file.file, request),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_error(factory: &NixRdpdrBackendFactory) -> NixRdpdrBackendFactoryError {
        let Err(error) = factory.build_rdpdr_backend() else {
            panic!("the factory accepted an invalid configuration");
        };
        *error
            .downcast_ref::<NixRdpdrBackendFactoryError>()
            .expect("a factory configuration error")
    }

    #[test]
    fn the_factory_rejects_reserved_and_duplicate_drive_ids() {
        let factory = NixRdpdrBackendFactory::new("/tmp".to_owned());
        assert_eq!(
            build_error(&factory.clone().with_drive(0, "zero".to_owned())),
            NixRdpdrBackendFactoryError::ReservedDeviceId
        );
        assert_eq!(
            build_error(&factory.with_drive(1, "a".to_owned()).with_drive(1, "b".to_owned())),
            NixRdpdrBackendFactoryError::DuplicateDeviceId(1)
        );
    }

    #[test]
    fn the_factory_rejects_empty_and_nul_names() {
        let factory = NixRdpdrBackendFactory::new("/tmp".to_owned());
        assert_eq!(
            build_error(&factory.clone().with_drive(1, String::new())),
            NixRdpdrBackendFactoryError::InvalidDriveName(1)
        );
        assert_eq!(
            build_error(&factory.clone().with_drive(2, "home\0x".to_owned())),
            NixRdpdrBackendFactoryError::InvalidDriveName(2)
        );
        assert_eq!(
            build_error(&factory.with_printer(String::new(), PrintTarget::DefaultPrinter)),
            NixRdpdrBackendFactoryError::InvalidPrinterName
        );
    }

    fn header(file_id: u32, major_function: MajorFunction) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id: 1,
            file_id,
            completion_id: 0,
            major_function,
            minor_function: MinorFunction::from(0),
        }
    }

    /// Opens the shared directory, returning the status and file ID of the Device Create Response.
    fn open_share(backend: &mut NixRdpdrBackend) -> (NtStatus, u32) {
        let request = DeviceCreateRequest {
            device_io_request: header(0, MajorFunction::Create),
            desired_access: DesiredAccess::empty(),
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            shared_access: SharedAccess::empty(),
            create_disposition: CreateDisposition::FILE_OPEN,
            create_options: CreateOptions::empty(),
            path: r"\".to_owned(),
        };
        let response = create_drive(backend, request).expect("complete create");
        let response = response[0].encode_unframed_pdu().expect("encode create response");
        // RDPDR_HEADER (4 bytes), DeviceId and CompletionId precede IoStatus, and FileId follows it
        // ([MS-RDPEFS] 2.2.1.5.1 Device Create Response (DR_CREATE_RSP)).
        (
            NtStatus::from(u32::from_le_bytes(response[12..16].try_into().expect("status"))),
            u32::from_le_bytes(response[16..20].try_into().expect("file ID")),
        )
    }

    #[test]
    fn the_server_cannot_hold_more_files_open_than_the_cap() {
        let mut backend = NixRdpdrBackend::new(std::env::temp_dir().to_str().expect("UTF-8 path").to_owned());
        backend.max_open_files = 2;

        let (status, first) = open_share(&mut backend);
        assert_eq!(status, NtStatus::SUCCESS);
        assert_eq!(open_share(&mut backend).0, NtStatus::SUCCESS);
        // oracle: mutant cap check removed or off by one
        assert_eq!(open_share(&mut backend).0, NtStatus::INSUFFICIENT_RESOURCES);

        close_device(
            &mut backend,
            DeviceCloseRequest {
                device_io_request: header(first, MajorFunction::Close),
            },
        )
        .expect("complete close");
        assert_eq!(open_share(&mut backend).0, NtStatus::SUCCESS);
    }

    // oracle: reference crates/ironrdp-rdpdr-native/src/windows/file_table.rs
    #[test]
    fn a_new_file_never_takes_the_id_of_an_open_one() {
        let mut backend = NixRdpdrBackend::new(std::env::temp_dir().to_str().expect("UTF-8 path").to_owned());
        let (status, first) = open_share(&mut backend);
        assert_eq!(status, NtStatus::SUCCESS);
        // The counter has come round to an ID that is still open.
        backend.file_id = first;

        let (status, second) = open_share(&mut backend);

        assert_eq!(status, NtStatus::SUCCESS);
        assert_ne!(second, first);
    }

    // oracle: mutant file ID counter overflows instead of wrapping
    #[test]
    fn file_ids_wrap_around_after_the_last_one() {
        let mut backend = NixRdpdrBackend::new(std::env::temp_dir().to_str().expect("UTF-8 path").to_owned());
        backend.file_id = u32::MAX;

        assert_eq!(open_share(&mut backend), (NtStatus::SUCCESS, u32::MAX));
        assert_eq!(open_share(&mut backend), (NtStatus::SUCCESS, 0));
    }

    // oracle: reference crates/ironrdp-rdpdr-native/src/windows/backend.rs
    #[test]
    fn reset_closes_the_files_the_server_forgot() {
        let mut backend = NixRdpdrBackend::new(std::env::temp_dir().to_str().expect("UTF-8 path").to_owned());
        backend.max_open_files = 1;
        assert_eq!(open_share(&mut backend).0, NtStatus::SUCCESS);

        backend.reset().expect("reset");

        assert_eq!(open_share(&mut backend).0, NtStatus::SUCCESS);
    }

    #[test]
    fn the_printer_takes_an_id_no_drive_uses() {
        let product = NixRdpdrBackendFactory::new("/tmp".to_owned())
            .with_drive(DEFAULT_PRINTER_DEVICE_ID, "taken".to_owned())
            .with_printer("printer".to_owned(), PrintTarget::DefaultPrinter)
            .build_rdpdr_backend()
            .expect("valid configuration");
        assert_eq!(
            product.printer().expect("printer").device_id(),
            DEFAULT_PRINTER_DEVICE_ID - 1
        );
    }
}
