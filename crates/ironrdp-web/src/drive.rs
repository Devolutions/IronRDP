//! Browser-side drive redirection for RDPDR.
//!
//! A browser cannot open local files, so the backend hands every filesystem
//! IRP that needs them to JavaScript and answers the server once JavaScript
//! replies:
//!
//! * [`WasmDriveBackend`] lives inside the RDPDR SVC processor (`Send`). It
//!   decodes the IRP into a [`DriveRequest`], queues it to the session event
//!   loop and remembers how to encode the completion. IRPs that need no local
//!   state (locks, device control, volume attributes, and a flush of a handle
//!   that changed nothing) are answered at once.
//! * The event loop calls the JavaScript `drive_request_callback` with each
//!   request (see [`DriveRequest::to_js`]). JavaScript answers through
//!   `Session.invokeExtension(driveReply({...}))`; the reply goes back to the
//!   backend through [`WasmDriveBackend::complete`], which returns the
//!   completion PDUs.
//!
//! Requests carry an ID of their own rather than the server's completion ID,
//! so a reply that arrives after the channel was reset is recognized as stale
//! and dropped. Directory listings are fetched whole on the initial query and
//! served from memory afterwards, so enumerating a directory costs one round
//! trip instead of one per entry. The metadata that a `create` reply carries
//! answers information queries until something changes the drive, and closing
//! a handle that changed nothing completes at once: JavaScript gets the close
//! as a notification (ID 0) and must handle requests in order.
//!
//! A browser cannot watch a folder, so a change notification is answered only
//! when the session itself changes the directory through the drive (see
//! [`Watch`]): a folder the session creates shows in Explorer at once, but a
//! file added on the user's machine shows only after a refresh.
//!
//! Times cross to JavaScript as Unix milliseconds, which stay exact in a
//! JavaScript number, unlike Windows FILETIME values.
//!
//! Drives also come and go during the session.
//! The session adds one with [`WasmDriveBackend::add`] before announcing it, and forgets one it removes with [`WasmDriveBackend::forget`].
//! The channel releases a removed or rejected drive with [`WasmDriveBackend::release`].

use std::collections::{BTreeMap, HashMap, VecDeque};

use futures_channel::mpsc;
use ironrdp::rdpdr::pdu::RdpdrPdu;
use ironrdp::rdpdr::pdu::efs::{
    Boolean, Characteristics, ClientDriveLockControlResponse, ClientDriveNotifyChangeDirectoryResponse,
    ClientDriveQueryDirectoryResponse, ClientDriveQueryInformationResponse, ClientDriveQuerySecurityResponse,
    ClientDriveQueryVolumeInformationResponse, ClientDriveSetInformationResponse, ClientDriveSetSecurityResponse,
    DeviceCloseResponse, DeviceControlResponse, DeviceCreateResponse, DeviceFlushBuffersResponse, DeviceIoRequest,
    DeviceIoResponse, DeviceReadResponse, DeviceWriteResponse, FileAttributeTagInformation, FileAttributes,
    FileBasicInformation, FileBothDirectoryInformation, FileDirectoryInformation, FileFsAttributeInformation,
    FileFsDeviceInformation, FileFsFullSizeInformation, FileFsSizeInformation, FileFsVolumeInformation,
    FileFullDirectoryInformation, FileInformationClass, FileInformationClassLevel, FileNamesInformation,
    FileStandardInformation, FileSystemAttributes, FileSystemInformationClass, FileSystemInformationClassLevel,
    Information, NtStatus, ServerDriveIoRequest, ServerDriveNotifyChangeDirectoryRequest,
    ServerDriveSetInformationRequest,
};
use ironrdp_pdu::{PduResult, encode_err};
use ironrdp_svc::SvcMessage;
use tracing::{debug, trace, warn};
use wasm_bindgen::prelude::*;

use crate::session::RdpInputEvent;

/// Most IRPs waiting for JavaScript at once; later ones fail with
/// STATUS_INSUFFICIENT_RESOURCES.
const MAX_PENDING: usize = 4096;
/// Most entries kept for one directory listing.
const MAX_LISTING: usize = 100_000;
/// Largest read answered; the server asks for far less in practice.
const MAX_READ: u32 = 16 * 1024 * 1024;

/// FILETIME of the Unix epoch, in 100 ns units since 1601.
const FILETIME_UNIX_EPOCH: i64 = 116_444_736_000_000_000;
const FILETIME_PER_MS: i64 = 10_000;
/// FILE_DEVICE_DISK ([MS-FSCC] 2.5.10).
const FILE_DEVICE_DISK: u32 = 0x0000_0007;
/// Reported allocation unit: 8 sectors of 512 bytes.
const BYTES_PER_SECTOR: u32 = 512;
const SECTORS_PER_UNIT: u32 = 8;
/// FILE_DELETE_ON_CLOSE create option.
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;
/// FILE_DIRECTORY_FILE create option.
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
/// The create information FILE_SUPERSEDED: the create replaced the file.
const FILE_SUPERSEDED: u8 = 0;
/// The create information FILE_OPENED: the create changed nothing.
const FILE_OPENED: u8 = 1;
/// The create information FILE_CREATED: the create made the file.
const FILE_CREATED: u8 = 2;
/// The create information FILE_OVERWRITTEN: the create emptied the file.
const FILE_OVERWRITTEN: u8 = 3;
/// Most change notifications one handle holds waiting at once; another fails
/// with STATUS_INSUFFICIENT_RESOURCES.
const MAX_WATCHES_PER_HANDLE: usize = 8;
/// [2.3.1] STATUS_NOTIFY_CLEANUP: the watched handle closed.
///
/// [2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-erref/596a1078-e883-4972-9bbc-49e60bebca55
const STATUS_NOTIFY_CLEANUP: u32 = 0x0000_010B;
/// [2.3.1] STATUS_NOTIFY_ENUM_DIR: the directory changed, and the watcher
/// lists it again to learn how.
///
/// [2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-erref/596a1078-e883-4972-9bbc-49e60bebca55
const STATUS_NOTIFY_ENUM_DIR: u32 = 0x0000_010C;
/// [2.2.35] SMB2 CHANGE_NOTIFY Request, CompletionFilter
/// FILE_NOTIFY_CHANGE_FILE_NAME: a file was added, removed or renamed.
///
/// [2.2.35]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-smb2/598f395a-e7a2-4cc8-afb3-ccb30dd2df7c
const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
/// FILE_NOTIFY_CHANGE_DIR_NAME: a directory was added, removed or renamed.
const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
/// FILE_NOTIFY_CHANGE_ATTRIBUTES.
const FILE_NOTIFY_CHANGE_ATTRIBUTES: u32 = 0x0000_0004;
/// FILE_NOTIFY_CHANGE_SIZE.
const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
/// FILE_NOTIFY_CHANGE_LAST_WRITE.
const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
/// FILE_NOTIFY_CHANGE_LAST_ACCESS.
const FILE_NOTIFY_CHANGE_LAST_ACCESS: u32 = 0x0000_0020;
/// FILE_NOTIFY_CHANGE_CREATION.
const FILE_NOTIFY_CHANGE_CREATION: u32 = 0x0000_0040;
/// What a write or a new size changes.
const WRITTEN: u32 = FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
/// What setting a file's times and attributes changes.
const TIMES_AND_ATTRIBUTES: u32 = FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_LAST_ACCESS
    | FILE_NOTIFY_CHANGE_CREATION;

fn ms_to_filetime(ms: f64) -> i64 {
    if !ms.is_finite() || ms <= 0.0 {
        return 0;
    }
    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, reason = "clamped below")]
    let ms = ms.min(1e15) as i64;
    ms.saturating_mul(FILETIME_PER_MS).saturating_add(FILETIME_UNIX_EPOCH)
}

/// Converts a FILETIME from a set-information request. 0 and -1 mean "leave
/// unchanged" ([MS-FSCC] 2.4.7), which is reported as 0.
fn filetime_to_ms(filetime: i64) -> f64 {
    if filetime <= FILETIME_UNIX_EPOCH {
        return 0.0;
    }
    #[expect(
        clippy::as_conversions,
        clippy::cast_precision_loss,
        reason = "milliseconds fit in f64"
    )]
    let ms = ((filetime - FILETIME_UNIX_EPOCH) / FILETIME_PER_MS) as f64;
    ms
}

/// One redirected folder, as announced to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DriveSpec {
    pub(crate) device_id: u32,
    pub(crate) name: String,
}

/// What JavaScript is asked to do with the local filesystem.
#[derive(Debug, PartialEq)]
pub(crate) enum DriveOp {
    /// Opens or creates `path` (`\`-separated, relative to the drive root).
    /// The numbers are the raw MS-SMB2 create fields.
    Create {
        path: String,
        desired_access: u32,
        disposition: u32,
        options: u32,
        attributes: u32,
        share_access: u32,
    },
    Close,
    /// Saves what the handle wrote, which JavaScript may hold until the file closes.
    /// The reply's status answers whether it was saved.
    Flush,
    Read {
        offset: u64,
        length: u32,
    },
    Write {
        offset: u64,
        data: Vec<u8>,
    },
    /// Metadata of the open file.
    Stat,
    /// Every entry of the directory in `path` matching its last component
    /// (`*` and `?` wildcards); `path` is the directory itself for no pattern.
    List {
        path: String,
    },
    /// Size and free space of the drive.
    Volume,
    /// Times in Unix milliseconds (0 = unchanged) and attributes (0 = unchanged).
    SetBasic {
        created: f64,
        accessed: f64,
        written: f64,
        changed: f64,
        attributes: u32,
    },
    SetSize {
        size: i64,
    },
    SetDelete {
        delete: bool,
    },
    Rename {
        to: String,
        replace: bool,
    },
    /// The server answered the drive's announcement.
    Announced {
        accepted: bool,
        result_code: u32,
    },
    /// The channel restarted: every handle is gone and pending replies are dropped.
    Reset,
}

impl DriveOp {
    fn name(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create",
            Self::Close => "close",
            Self::Flush => "flush",
            Self::Read { .. } => "read",
            Self::Write { .. } => "write",
            Self::Stat => "stat",
            Self::List { .. } => "list",
            Self::Volume => "volume",
            Self::SetBasic { .. } => "setBasic",
            Self::SetSize { .. } => "setSize",
            Self::SetDelete { .. } => "setDelete",
            Self::Rename { .. } => "rename",
            Self::Announced { .. } => "announced",
            Self::Reset => "reset",
        }
    }
}

/// A request for JavaScript. `id` is 0 for notifications that take no reply
/// (`announced`, `reset`).
#[derive(Debug, PartialEq)]
pub(crate) struct DriveRequest {
    pub(crate) id: u32,
    pub(crate) device_id: u32,
    pub(crate) file_id: u32,
    pub(crate) op: DriveOp,
}

impl DriveRequest {
    /// Builds `{ id, op, deviceId, fileId, ...fields }`.
    pub(crate) fn to_js(&self) -> JsValue {
        let obj = js_sys::Object::new();
        let set = |key: &str, value: JsValue| {
            let _ = js_sys::Reflect::set(&obj, &JsValue::from_str(key), &value);
        };
        set("id", self.id.into());
        set("op", self.op.name().into());
        set("deviceId", self.device_id.into());
        set("fileId", self.file_id.into());
        match &self.op {
            DriveOp::Create {
                path,
                desired_access,
                disposition,
                options,
                attributes,
                share_access,
            } => {
                set("path", path.into());
                set("desiredAccess", (*desired_access).into());
                set("disposition", (*disposition).into());
                set("options", (*options).into());
                set("attributes", (*attributes).into());
                set("shareAccess", (*share_access).into());
            }
            DriveOp::Read { offset, length } => {
                #[expect(clippy::as_conversions, clippy::cast_precision_loss, reason = "offsets fit in f64")]
                set("offset", (*offset as f64).into());
                set("length", (*length).into());
            }
            DriveOp::Write { offset, data } => {
                #[expect(clippy::as_conversions, clippy::cast_precision_loss, reason = "offsets fit in f64")]
                set("offset", (*offset as f64).into());
                set("data", js_sys::Uint8Array::from(data.as_slice()).into());
            }
            DriveOp::List { path } => set("path", path.into()),
            DriveOp::SetBasic {
                created,
                accessed,
                written,
                changed,
                attributes,
            } => {
                set("created", (*created).into());
                set("accessed", (*accessed).into());
                set("written", (*written).into());
                set("changed", (*changed).into());
                set("attributes", (*attributes).into());
            }
            DriveOp::SetSize { size } => {
                #[expect(clippy::as_conversions, clippy::cast_precision_loss, reason = "sizes fit in f64")]
                set("size", (*size as f64).into());
            }
            DriveOp::SetDelete { delete } => set("delete", (*delete).into()),
            DriveOp::Rename { to, replace } => {
                set("to", to.into());
                set("replace", (*replace).into());
            }
            DriveOp::Announced { accepted, result_code } => {
                set("accepted", (*accepted).into());
                set("resultCode", (*result_code).into());
            }
            DriveOp::Close | DriveOp::Flush | DriveOp::Stat | DriveOp::Volume | DriveOp::Reset => {}
        }
        obj.into()
    }
}

/// File or directory metadata from JavaScript.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DriveStat {
    pub(crate) name: String,
    pub(crate) directory: bool,
    pub(crate) size: i64,
    pub(crate) created: f64,
    pub(crate) accessed: f64,
    pub(crate) written: f64,
    pub(crate) changed: f64,
    /// FILE_ATTRIBUTE_* bits; directory and archive bits are filled in when missing.
    pub(crate) attributes: u32,
    pub(crate) delete_pending: bool,
}

impl DriveStat {
    fn attributes(&self) -> FileAttributes {
        let mut attributes = FileAttributes::from_bits_retain(self.attributes);
        if self.directory {
            attributes |= FileAttributes::FILE_ATTRIBUTE_DIRECTORY;
        } else if attributes.is_empty() {
            attributes = FileAttributes::FILE_ATTRIBUTE_ARCHIVE;
        }
        attributes
    }

    fn size(&self) -> i64 {
        if self.directory { 0 } else { self.size.max(0) }
    }
}

/// JavaScript's answer to a [`DriveRequest`].
#[derive(Debug, Default, PartialEq)]
pub(crate) struct DriveReply {
    pub(crate) id: u32,
    /// NTSTATUS of the operation.
    pub(crate) status: u32,
    /// `create`: the new handle.
    pub(crate) file_id: u32,
    /// `create`: FILE_SUPERSEDED / OPENED / CREATED / OVERWRITTEN (0–3).
    pub(crate) information: u8,
    /// `read`: the bytes read.
    pub(crate) data: Vec<u8>,
    /// `write`: bytes written.
    pub(crate) length: u32,
    /// `stat`: the file.
    pub(crate) stat: Option<DriveStat>,
    /// `list`: the matching entries.
    pub(crate) entries: Vec<DriveStat>,
    /// `volume`: total and free bytes.
    pub(crate) total_bytes: f64,
    pub(crate) free_bytes: f64,
}

impl DriveReply {
    /// Parses `{ id, status, fileId?, information?, data?, length?, stat?, entries?, total?, free? }`.
    pub(crate) fn from_js(value: JsValue) -> anyhow::Result<Self> {
        let obj = value
            .dyn_into::<js_sys::Object>()
            .map_err(|_| anyhow::anyhow!("drive reply must be an object"))?;
        let mut reply = Self {
            id: u32_field(&obj, "id")?.ok_or_else(|| anyhow::anyhow!("drive reply without `id`"))?,
            status: u32_field(&obj, "status")?.unwrap_or(0),
            file_id: u32_field(&obj, "fileId")?.unwrap_or(0),
            information: u8::try_from(u32_field(&obj, "information")?.unwrap_or(0)).unwrap_or(0),
            length: u32_field(&obj, "length")?.unwrap_or(0),
            total_bytes: f64_field(&obj, "total")?.unwrap_or(0.0),
            free_bytes: f64_field(&obj, "free")?.unwrap_or(0.0),
            ..Self::default()
        };
        let data = get(&obj, "data")?;
        if !data.is_undefined() && !data.is_null() {
            reply.data = data
                .dyn_into::<js_sys::Uint8Array>()
                .map_err(|_| anyhow::anyhow!("drive reply `data` must be a Uint8Array"))?
                .to_vec();
        }
        let stat = get(&obj, "stat")?;
        if !stat.is_undefined() && !stat.is_null() {
            reply.stat = Some(parse_stat(stat)?);
        }
        let entries = get(&obj, "entries")?;
        if !entries.is_undefined() && !entries.is_null() {
            let entries = entries
                .dyn_into::<js_sys::Array>()
                .map_err(|_| anyhow::anyhow!("drive reply `entries` must be an array"))?;
            for entry in entries.iter().take(MAX_LISTING) {
                reply.entries.push(parse_stat(entry)?);
            }
        }
        Ok(reply)
    }
}

fn get(obj: &js_sys::Object, key: &str) -> anyhow::Result<JsValue> {
    js_sys::Reflect::get(obj, &JsValue::from_str(key)).map_err(|e| anyhow::anyhow!("get `{key}`: {e:?}"))
}

fn f64_field(obj: &js_sys::Object, key: &str) -> anyhow::Result<Option<f64>> {
    let value = get(obj, key)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let number = value
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| anyhow::anyhow!("`{key}` must be a number"))?;
    Ok(Some(number))
}

fn u32_field(obj: &js_sys::Object, key: &str) -> anyhow::Result<Option<u32>> {
    match f64_field(obj, key)? {
        None => Ok(None),
        Some(n) if (0.0..=f64::from(u32::MAX)).contains(&n) && n.fract() == 0.0 =>
        {
            #[expect(
                clippy::as_conversions,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "range checked"
            )]
            Ok(Some(n as u32))
        }
        Some(n) => anyhow::bail!("`{key}` is not a 32-bit unsigned integer: {n}"),
    }
}

fn parse_stat(value: JsValue) -> anyhow::Result<DriveStat> {
    let obj = value
        .dyn_into::<js_sys::Object>()
        .map_err(|_| anyhow::anyhow!("file metadata must be an object"))?;
    let size = f64_field(&obj, "size")?.unwrap_or(0.0).clamp(0.0, 9.0e15);
    Ok(DriveStat {
        name: get(&obj, "name")?.as_string().unwrap_or_default(),
        directory: get(&obj, "dir")?.as_bool().unwrap_or(false),
        #[expect(clippy::as_conversions, clippy::cast_possible_truncation, reason = "clamped above")]
        size: size as i64,
        created: f64_field(&obj, "created")?.unwrap_or(0.0),
        accessed: f64_field(&obj, "accessed")?.unwrap_or(0.0),
        written: f64_field(&obj, "written")?.unwrap_or(0.0),
        changed: f64_field(&obj, "changed")?.unwrap_or(0.0),
        attributes: u32_field(&obj, "attributes")?.unwrap_or(0),
        delete_pending: get(&obj, "deletePending")?.as_bool().unwrap_or(false),
    })
}

/// How to complete an IRP once JavaScript answers.
#[derive(Debug)]
enum Pending {
    Create {
        io: DeviceIoRequest,
        delete_on_close: bool,
        /// Whether the create asked for a directory.
        directory: bool,
        /// The path, as [`path_names`] gives it; a rename completed before
        /// the create moves it too.
        path: Vec<String>,
    },
    /// A close that changes the drive.
    Close {
        io: DeviceIoRequest,
        /// The handle's path, as [`OpenFile::path`]; a rename completed before
        /// the close moves it too.
        path: Vec<String>,
        /// The change the close reports, as FILE_NOTIFY_CHANGE flags.
        change: u32,
        /// The change notifications that waited on the handle.
        watches: VecDeque<DeviceIoRequest>,
    },
    Flush(DeviceIoRequest),
    Read(DeviceIoRequest),
    Write(DeviceIoRequest),
    Information(DeviceIoRequest, FileInformationClassLevel),
    List(DeviceIoRequest, FileInformationClassLevel),
    Volume(DeviceIoRequest, FileSystemInformationClassLevel),
    Set(ServerDriveSetInformationRequest),
}

/// Sends drive requests to the session event loop.
#[derive(Debug, Clone)]
pub(crate) struct WasmDriveProxy {
    tx: mpsc::UnboundedSender<RdpInputEvent>,
}

impl WasmDriveProxy {
    pub(crate) fn new(tx: mpsc::UnboundedSender<RdpInputEvent>) -> Self {
        Self { tx }
    }

    fn send(&self, request: DriveRequest) -> bool {
        self.tx.unbounded_send(RdpInputEvent::DriveRequest(request)).is_ok()
    }
}

/// Filesystem side of the browser RDPDR backend; see the module docs.
#[derive(Debug)]
pub(crate) struct WasmDriveBackend {
    drives: Vec<DriveSpec>,
    proxy: WasmDriveProxy,
    /// Deferred IRPs by request ID, with their place in the completion order.
    pending: HashMap<u32, (u64, Pending)>,
    next_id: u32,
    /// Completions go out in the order the IRPs arrived; see [`Self::handle`].
    next_seq: u64,
    next_out: u64,
    ready: BTreeMap<u64, Vec<SvcMessage>>,
    /// Rejected device IDs reserved until the indicated completion batch goes out.
    removals: HashMap<u32, u64>,
    /// Last outstanding completion per drive, so a removal waits only for that drive.
    last_reply: HashMap<u32, u64>,
    /// The sequence number of the IRP being handled, and whether it was deferred.
    current_seq: u64,
    deferred: bool,
    /// Remaining entries of each directory being enumerated, by (device, file).
    listings: HashMap<(u32, u32), VecDeque<DriveStat>>,
    /// Open handles, by (device, file).
    files: HashMap<(u32, u32), OpenFile>,
    /// Drives JavaScript withdrew that the channel has not released yet; see [`Self::withdraw`].
    ///
    /// INVARIANT: a drive in `departing` is not in `drives`, so the backend no longer serves it, and its device ID
    /// cannot be added again until the channel releases it.
    departing: Vec<u32>,
}

/// What the backend knows about an open handle.
#[derive(Debug, Default)]
struct OpenFile {
    /// Metadata answering information queries without a round trip. Every
    /// change on the drive drops the metadata of all its handles.
    stat: Option<DriveStat>,
    /// Whether the handle changed anything, emptied its file or deletes on close, so its close and flushes wait for JavaScript.
    /// Other closes and flushes complete at once.
    dirty: bool,
    /// The handle's path, as [`path_names`] gives it.
    path: Vec<String>,
    /// Whether the handle is a directory, as its create asked or answered.
    directory: bool,
    /// Whether closing the handle deletes its file.
    delete_on_close: bool,
    /// The changes made through the handle and not yet reported, as
    /// FILE_NOTIFY_CHANGE flags; its close reports them.
    changes: u32,
    /// The change notifications on the handle, a directory, once the server
    /// asked for one.
    watch: Option<Watch>,
    /// Whether the handle marked its directory for deletion, which fails its
    /// later change notifications; see [`Watch`].
    marked_deleted: bool,
}

/// The change notifications the server waits on for a directory handle
/// ([2.2.3.3.11] Server Drive NotifyChange Directory Request).
///
/// As in [2.1.5.11] Server Requests Change Notifications for a Directory, the
/// first request on a handle sets what every request on it watches. A change
/// the session makes through the drive reaches the handle as in [2.1.4.1]
/// Algorithm for Reporting a Change Notification for a Directory or View
/// Index: when the changed file is the handle's directory, its child, or with
/// WatchTree any file below it, and the filter has one of the change's types.
/// As in [2.1.5.11.1] Waiting for Change Notification to be Reported, a change
/// answers the oldest request waiting on the handle, and one that arrives
/// while none waits answers the next at once. The answer is
/// STATUS_NOTIFY_ENUM_DIR with no list of changes, which Windows sends when
/// the changes do not fit the request's buffer: the watcher lists the
/// directory again. It goes out after the completion of the IRP that made the
/// change.
///
/// As in [2.1.5.15.3] FileDispositionInformation, marking a directory for
/// deletion completes the requests waiting on it with STATUS_DELETE_PENDING,
/// and the handle that marked it fails its later requests the same way.
///
/// [2.2.3.3.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/ed05e73d-e53e-4261-a1e1-365a70ba6512
/// [2.1.5.15.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/386d9ec5-e0f6-4853-b175-c05be01419e0
/// [2.1.5.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/e9e427f6-16b6-49ff-8782-6b564bef7726
/// [2.1.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/7f757efa-ba81-4c0e-a4c7-d11d7beed109
/// [2.1.5.11.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/dd20655d-5ea7-4f49-9ab5-b95c95a78df7
#[derive(Debug, Default)]
struct Watch {
    /// The requests waiting, oldest first.
    waiting: VecDeque<DeviceIoRequest>,
    /// The change types to report (CompletionFilter).
    filter: u32,
    /// Whether changes below the directory count too (WatchTree).
    tree: bool,
    /// Whether the directory changed while nothing waited.
    missed: bool,
}

impl WasmDriveBackend {
    pub(crate) fn new(drives: Vec<DriveSpec>, proxy: WasmDriveProxy) -> Self {
        Self {
            drives,
            proxy,
            pending: HashMap::new(),
            next_id: 1,
            next_seq: 0,
            next_out: 0,
            ready: BTreeMap::new(),
            removals: HashMap::new(),
            last_reply: HashMap::new(),
            current_seq: 0,
            deferred: false,
            listings: HashMap::new(),
            files: HashMap::new(),
            departing: Vec::new(),
        }
    }

    pub(crate) fn drives(&self) -> &[DriveSpec] {
        &self.drives
    }

    pub(crate) fn has_drive(&self, device_id: u32) -> bool {
        self.drives.iter().any(|drive| drive.device_id == device_id)
    }

    /// Serves `spec`, a drive added during the session, from now on.
    /// A withdrawn drive's device ID is free again once the channel releases the drive.
    pub(crate) fn add(&mut self, spec: DriveSpec) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.has_drive(spec.device_id),
            "drive deviceId {} is already redirected",
            spec.device_id
        );
        anyhow::ensure!(
            !self.departing.contains(&spec.device_id) && !self.removals.contains_key(&spec.device_id),
            "drive deviceId {} is still being removed",
            spec.device_id
        );
        self.drives.push(spec);
        Ok(())
    }

    /// Stops serving a drive: its later IRPs are cancelled without reaching JavaScript.
    pub(crate) fn forget(&mut self, device_id: u32) {
        self.drives.retain(|drive| drive.device_id != device_id);
    }

    /// Releases a drive the channel removes or the server rejected.
    /// The drive is no longer served: its pending IRPs and change notifications complete with
    /// STATUS_CANCELLED, each in its place in the completion order (see [`Self::handle`]), and its
    /// later IRPs are cancelled at once.
    /// Its handles and listings are dropped, and JavaScript's late replies to its requests are ignored.
    /// Returns the completions that may go out now.
    ///
    /// JavaScript withdrawals wait for queued replies via [`Self::withdraw`].
    /// Server rejections follow their queued replies via [`Self::queue_removal`].
    pub(crate) fn release(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.forget(device_id);
        self.departing.retain(|departing| *departing != device_id);
        let (cancelled, kept): (HashMap<_, _>, _) =
            core::mem::take(&mut self.pending)
                .into_iter()
                .partition(|(_, (_, pending))| match pending {
                    Pending::Create { io, .. }
                    | Pending::Close { io, .. }
                    | Pending::Flush(io)
                    | Pending::Read(io)
                    | Pending::Write(io)
                    | Pending::Information(io, _)
                    | Pending::List(io, _)
                    | Pending::Volume(io, _) => io.device_id == device_id,
                    Pending::Set(set) => set.device_io_request.device_id == device_id,
                });
        self.pending = kept;
        for (_, (seq, pending)) in cancelled {
            self.ready.insert(seq, fail(pending, NtStatus::CANCELLED)?);
        }
        let watches: Vec<SvcMessage> = self
            .files
            .iter_mut()
            .filter(|((device, _), _)| *device == device_id)
            .filter_map(|(_, file)| file.watch.take())
            .flat_map(|watch| watch.waiting)
            .map(|io| notify_response(io, NtStatus::CANCELLED))
            .collect();
        if !watches.is_empty() {
            let place = self.take_place(device_id);
            self.ready.insert(place, watches);
        }
        self.listings.retain(|(device, _), _| *device != device_id);
        self.files.retain(|(device, _), _| *device != device_id);
        Ok(self.flush())
    }

    /// Stops serving a drive JavaScript removed, as [`Self::release`] does, until the channel
    /// releases it, which [`Self::departing`] says when to ask for.
    /// The removal must follow every completion of the drive: a completion for a device the server
    /// was told is removed ends the channel ([3.1.5.2] Processing Packet Errors).
    /// The drive's cancellations keep their places in the completion order, so they, and the
    /// removal, wait for any earlier IRP still pending.
    ///
    /// [3.1.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/9925f2e4-8d5a-4777-a41a-7ba6ef6e8bff
    pub(crate) fn withdraw(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        let out = self.release(device_id)?;
        self.departing.push(device_id);
        Ok(out)
    }

    /// The withdrawn drives the channel may remove now: every completion queued so far has gone out.
    /// The channel releases each through [`Self::release`], at once or, when the server has not
    /// answered its announcement yet, once it does.
    pub(crate) fn departing(&self) -> Vec<u32> {
        if self.ready.is_empty() {
            self.departing.clone()
        } else {
            Vec::new()
        }
    }

    /// Forgets a withdrawn drive the channel no longer knows, such as one a channel reset dropped
    /// while its removal waited for its announcement's answer.
    pub(crate) fn departed(&mut self, device_id: u32) {
        self.departing.retain(|departing| *departing != device_id);
    }

    fn drive_name(&self, device_id: u32) -> &str {
        self.drives
            .iter()
            .find(|drive| drive.device_id == device_id)
            .map_or("Drive", |drive| drive.name.as_str())
    }

    /// Drops every pending IRP and listing; JavaScript closes every handle.
    pub(crate) fn reset(&mut self) {
        self.pending.clear();
        self.ready.clear();
        self.removals.clear();
        self.last_reply.clear();
        self.next_out = self.next_seq;
        self.listings.clear();
        self.files.clear();
        let _ = self.proxy.send(DriveRequest {
            id: 0,
            device_id: 0,
            file_id: 0,
            op: DriveOp::Reset,
        });
    }

    pub(crate) fn announced(&mut self, device_id: u32, result_code: NtStatus) {
        if result_code == NtStatus::SUCCESS {
            debug!(device_id, "Drive announce accepted by server");
        } else {
            warn!(device_id, ?result_code, "Drive announce rejected by server");
        }
        self.report_announcement(device_id, result_code);
    }

    /// Tells JavaScript that a drive it asked to add was never announced.
    /// The report reads as an announcement the server rejected with STATUS_UNSUCCESSFUL.
    pub(crate) fn not_added(&mut self, device_id: u32) {
        self.report_announcement(device_id, NtStatus::UNSUCCESSFUL);
    }

    fn report_announcement(&mut self, device_id: u32, result_code: NtStatus) {
        let _ = self.proxy.send(DriveRequest {
            id: 0,
            device_id,
            file_id: 0,
            op: DriveOp::Announced {
                accepted: result_code == NtStatus::SUCCESS,
                result_code: u32::from(result_code),
            },
        });
    }

    /// Records that the handle `key` changes the drive: its close must wait,
    /// and the cached metadata of every handle on the drive is stale.
    fn touch(&mut self, key: (u32, u32)) {
        self.forget_stats(key.0);
        self.files.entry(key).or_default().dirty = true;
    }

    fn forget_stats(&mut self, device_id: u32) {
        for (_, file) in self.files.iter_mut().filter(|((device, _), _)| *device == device_id) {
            file.stat = None;
        }
    }

    /// Holds a change notification until the session changes the directory;
    /// see [`Watch`].
    fn watch(&mut self, notify: ServerDriveNotifyChangeDirectoryRequest) -> Vec<SvcMessage> {
        let io = notify.device_io_request;
        // A FileId no create returned fails with STATUS_UNSUCCESSFUL ([3.1.5.2]
        // Processing Packet Errors).
        //
        // [3.1.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/9925f2e4-8d5a-4777-a41a-7ba6ef6e8bff
        let Some(file) = self.files.get_mut(&(io.device_id, io.file_id)) else {
            debug!(
                completion_id = io.completion_id,
                "Change notification on an unknown handle"
            );
            return vec![notify_response(io, NtStatus::UNSUCCESSFUL)];
        };
        if file.marked_deleted {
            return vec![notify_response(io, NtStatus::DELETE_PENDING)];
        }
        let watch = file.watch.get_or_insert_with(|| Watch {
            filter: notify.completion_filter,
            tree: notify.watch_tree != 0,
            ..Watch::default()
        });
        if watch.missed {
            watch.missed = false;
            return vec![notify_response(io, NtStatus::from(STATUS_NOTIFY_ENUM_DIR))];
        }
        if MAX_WATCHES_PER_HANDLE <= watch.waiting.len() {
            warn!(
                completion_id = io.completion_id,
                "Too many change notifications on one handle"
            );
            return vec![notify_response(io, NtStatus::INSUFFICIENT_RESOURCES)];
        }
        watch.waiting.push_back(io);
        Vec::new()
    }

    /// Reports what one IRP changed on the drive `device_id`, each change the
    /// path of a file with the change's FILE_NOTIFY_CHANGE flags, and answers
    /// the change notifications that see it; see [`Watch`].
    fn changed(&mut self, device_id: u32, changes: &[(&[String], u32)]) -> Vec<SvcMessage> {
        let mut out = Vec::new();
        for ((device, _), file) in self.files.iter_mut() {
            if *device != device_id {
                continue;
            }
            let Some(watch) = file.watch.as_mut() else {
                continue;
            };
            let reported = changes
                .iter()
                .any(|&(path, change)| watch.filter & change != 0 && sees(watch.tree, &file.path, path));
            if !reported {
                continue;
            }
            match watch.waiting.pop_front() {
                Some(io) => out.push(notify_response(io, NtStatus::from(STATUS_NOTIFY_ENUM_DIR))),
                None => watch.missed = true,
            }
        }
        return out;

        /// Whether a watch on the directory at `watched` sees a change to the
        /// file at `path`: the directory itself, a file in it, or with
        /// `tree` any file below it.
        fn sees(tree: bool, watched: &[String], path: &[String]) -> bool {
            let Some((_, parent)) = path.split_last() else {
                return false;
            };
            let itself = watched == path;
            let child = watched == parent;
            let below = tree && parent.starts_with(watched);
            itself || child || below
        }
    }

    /// Queues `op` for JavaScript, or fails the IRP when that is impossible.
    fn defer(&mut self, io: &DeviceIoRequest, op: DriveOp, pending: Pending) -> PduResult<Vec<SvcMessage>> {
        // The server sends IRPs for a released drive until its removal or rejection reaches it, and waits for each answer.
        if !self.has_drive(io.device_id) {
            trace!(device_id = io.device_id, "IRP for a drive no longer served");
            return fail(pending, NtStatus::CANCELLED);
        }
        if self.pending.len() >= MAX_PENDING {
            warn!(completion_id = io.completion_id, "Too many pending drive requests");
            return fail(pending, NtStatus::INSUFFICIENT_RESOURCES);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let request = DriveRequest {
            id,
            device_id: io.device_id,
            file_id: io.file_id,
            op,
        };
        if !self.proxy.send(request) {
            warn!("Drive request could not be queued, the event loop is gone");
            return fail(pending, NtStatus::UNSUCCESSFUL);
        }
        self.pending.insert(id, (self.current_seq, pending));
        self.deferred = true;
        Ok(Vec::new())
    }

    /// Handles a filesystem IRP and returns the completions that may go out now.
    ///
    /// Completions are sent in the order the IRPs arrived, even when a later
    /// one is answered first (from the metadata cache, or because JavaScript
    /// answered it sooner). The server reads the channel on one thread: a
    /// completion that overtakes an earlier one can block that thread on a
    /// lock held by the thread waiting for the earlier completion, which then
    /// never gets read, and the whole session stops until a timeout. A change
    /// notification that waits for a change holds nothing up: its answer goes
    /// out with the completion of the IRP that made the change.
    pub(crate) fn handle(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        let device_id = match &req {
            ServerDriveIoRequest::ServerCreateDriveRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::DeviceCloseRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::DeviceReadRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::DeviceWriteRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::ServerDriveQueryInformationRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::ServerDriveSetInformationRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::DeviceFlushBuffersRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::ServerDriveLockControlRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::DeviceControlRequest(req) => req.header.device_id,
            ServerDriveIoRequest::ServerDriveQuerySecurityRequest(req) => req.device_io_request.device_id,
            ServerDriveIoRequest::ServerDriveSetSecurityRequest(req) => req.device_io_request.device_id,
        };
        self.current_seq = self.take_place(device_id);
        self.deferred = false;
        let out = self.handle_irp(req)?;
        if !self.deferred {
            self.ready.insert(self.current_seq, out);
        }
        Ok(self.flush())
    }

    /// A locally rejected IRP must wait for earlier JavaScript replies too.
    pub(crate) fn queue_rejection(&mut self, device_id: u32, message: SvcMessage) -> Vec<SvcMessage> {
        let place = self.take_place(device_id);
        self.ready.insert(place, vec![message]);
        self.flush()
    }

    /// After [`Self::release`], every remaining reply for this drive is already queued.
    /// Append the removal to the last such batch without waiting for later pending reads.
    pub(crate) fn queue_removal(&mut self, device_id: u32, message: SvcMessage) -> Vec<SvcMessage> {
        let Some(place) = self.last_reply.remove(&device_id) else {
            return vec![message];
        };
        self.removals.insert(device_id, place);
        self.ready.entry(place).or_default().push(message);
        Vec::new()
    }

    /// Takes the next place in the completion order.
    fn take_place(&mut self, device_id: u32) -> u64 {
        let place = self.next_seq;
        self.next_seq += 1;
        self.last_reply.insert(device_id, place);
        place
    }

    /// Takes the completions that are next in order.
    fn flush(&mut self) -> Vec<SvcMessage> {
        let mut out = Vec::new();
        while let Some(messages) = self.ready.remove(&self.next_out) {
            out.extend(messages);
            self.next_out += 1;
        }
        self.removals.retain(|_, place| *place >= self.next_out);
        self.last_reply.retain(|_, place| *place >= self.next_out);
        out
    }

    fn handle_irp(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(create) => {
                let io = create.device_io_request;
                let delete_on_close = create.create_options.bits() & FILE_DELETE_ON_CLOSE != 0;
                let directory = create.create_options.bits() & FILE_DIRECTORY_FILE != 0;
                let path = path_names(&create.path);
                let op = DriveOp::Create {
                    path: create.path,
                    desired_access: create.desired_access.bits(),
                    disposition: create.create_disposition.into(),
                    options: create.create_options.bits(),
                    attributes: create.file_attributes.bits(),
                    share_access: create.shared_access.bits(),
                };
                self.defer(
                    &io.clone(),
                    op,
                    Pending::Create {
                        io,
                        delete_on_close,
                        directory,
                        path,
                    },
                )
            }
            ServerDriveIoRequest::DeviceCloseRequest(close) => {
                let io = close.device_io_request;
                let key = (io.device_id, io.file_id);
                self.listings.remove(&key);
                let file = self.files.remove(&key).unwrap_or_default();
                // A close reports what [2.1.5.5] Server Requests Closing an
                // Open reports: a deleted file's name, or the changes made
                // through the handle and not yet reported.
                //
                // [2.1.5.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/d142c93a-72bc-4b05-9d96-8e00371c3308
                let change = if file.delete_on_close {
                    name_change(file.directory)
                } else {
                    file.changes
                };
                let watches = file.watch.map(|watch| watch.waiting).unwrap_or_default();
                if !file.dirty {
                    // Nothing waits on this close: JavaScript handles requests in
                    // order, so the handle is gone before the next one runs.
                    if self.has_drive(io.device_id) {
                        let _ = self.proxy.send(DriveRequest {
                            id: 0,
                            device_id: io.device_id,
                            file_id: io.file_id,
                            op: DriveOp::Close,
                        });
                    }
                    return Ok(closed(io, NtStatus::SUCCESS, watches));
                }
                self.defer(
                    &io.clone(),
                    DriveOp::Close,
                    Pending::Close {
                        io,
                        path: file.path,
                        change,
                        watches,
                    },
                )
            }
            ServerDriveIoRequest::DeviceReadRequest(read) => {
                let io = read.device_io_request;
                if read.length > MAX_READ {
                    return fail(Pending::Read(io), NtStatus::INVALID_PARAMETER);
                }
                let op = DriveOp::Read {
                    offset: read.offset,
                    length: read.length,
                };
                self.defer(&io.clone(), op, Pending::Read(io))
            }
            ServerDriveIoRequest::DeviceWriteRequest(write) => {
                let io = write.device_io_request;
                self.touch((io.device_id, io.file_id));
                let op = DriveOp::Write {
                    offset: write.offset,
                    data: write.write_data,
                };
                self.defer(&io.clone(), op, Pending::Write(io))
            }
            ServerDriveIoRequest::ServerDriveQueryInformationRequest(query) => {
                let io = query.device_io_request;
                let class = query.file_info_class_lvl;
                if !matches!(
                    class,
                    FileInformationClassLevel::FILE_BASIC_INFORMATION
                        | FileInformationClassLevel::FILE_STANDARD_INFORMATION
                        | FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION
                ) {
                    return fail(Pending::Information(io, class), NtStatus::NOT_SUPPORTED);
                }
                if let Some(stat) = self
                    .files
                    .get(&(io.device_id, io.file_id))
                    .and_then(|file| file.stat.as_ref())
                {
                    let info = file_information(class, stat);
                    return Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveQueryInformationResponse(
                        ClientDriveQueryInformationResponse {
                            device_io_response: DeviceIoResponse::new(io, NtStatus::SUCCESS),
                            buffer: Some(info),
                        },
                    ))]);
                }
                self.defer(&io.clone(), DriveOp::Stat, Pending::Information(io, class))
            }
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(query) => {
                let io = query.device_io_request;
                let class = query.file_info_class_lvl;
                let key = (io.device_id, io.file_id);
                if query.initial_query == 0 {
                    let entry = self.listings.get_mut(&key).and_then(VecDeque::pop_front);
                    if self.listings.get(&key).is_some_and(VecDeque::is_empty) {
                        self.listings.remove(&key);
                    }
                    return directory_response(io, class, entry.ok_or(NtStatus::NO_MORE_FILES));
                }
                // An initial query restarts the enumeration.
                self.listings.remove(&key);
                self.defer(
                    &io.clone(),
                    DriveOp::List { path: query.path },
                    Pending::List(io, class),
                )
            }
            ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(query) => {
                let io = query.device_io_request;
                let class = query.fs_info_class_lvl;
                match class {
                    FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION
                    | FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION => {
                        self.defer(&io.clone(), DriveOp::Volume, Pending::Volume(io, class))
                    }
                    _ => {
                        let info = local_volume_information(class, self.drive_name(io.device_id), io.device_id);
                        Ok(vec![volume_response(io, info)])
                    }
                }
            }
            ServerDriveIoRequest::ServerDriveSetInformationRequest(set) => {
                let op = match &set.set_buffer {
                    FileInformationClass::Basic(info) => DriveOp::SetBasic {
                        created: filetime_to_ms(info.creation_time),
                        accessed: filetime_to_ms(info.last_access_time),
                        written: filetime_to_ms(info.last_write_time),
                        changed: filetime_to_ms(info.change_time),
                        attributes: info.file_attributes.bits(),
                    },
                    FileInformationClass::EndOfFile(info) => DriveOp::SetSize { size: info.end_of_file },
                    FileInformationClass::Disposition(info) => DriveOp::SetDelete {
                        delete: info.delete_pending != 0,
                    },
                    FileInformationClass::Rename(info) => DriveOp::Rename {
                        to: info.file_name.clone(),
                        replace: info.replace_if_exists == Boolean::True,
                    },
                    // The allocation size is only a hint.
                    FileInformationClass::Allocation(_) => {
                        return set_response(&set, NtStatus::SUCCESS);
                    }
                    _ => return set_response(&set, NtStatus::NOT_SUPPORTED),
                };
                let io = set.device_io_request.clone();
                self.touch((io.device_id, io.file_id));
                self.defer(&io, op, Pending::Set(set))
            }
            ServerDriveIoRequest::DeviceFlushBuffersRequest(flush) => {
                let io = flush.device_io_request;
                let dirty = self
                    .files
                    .get(&(io.device_id, io.file_id))
                    .is_some_and(|file| file.dirty);
                if dirty {
                    self.defer(&io, DriveOp::Flush, Pending::Flush(io.clone()))
                } else {
                    // A handle that changed nothing has nothing to save.
                    Ok(vec![flush_response(io, NtStatus::SUCCESS)])
                }
            }
            // Byte-range locks are granted without enforcement, like FreeRDP does.
            ServerDriveIoRequest::ServerDriveLockControlRequest(lock) => {
                Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveLockControlResponse(
                    ClientDriveLockControlResponse::new(lock.device_io_request, NtStatus::SUCCESS),
                ))])
            }
            ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(notify) => Ok(self.watch(notify)),
            ServerDriveIoRequest::DeviceControlRequest(control) => {
                let status = fsctl_status(control.io_control_code.0);
                Ok(vec![SvcMessage::from(RdpdrPdu::DeviceControlResponse(
                    DeviceControlResponse {
                        device_io_reply: DeviceIoResponse::new(control.header, status),
                        output_buffer: None,
                    },
                ))])
            }
            ServerDriveIoRequest::ServerDriveQuerySecurityRequest(query) => Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQuerySecurityResponse(ClientDriveQuerySecurityResponse {
                    device_io_response: DeviceIoResponse::new(query.device_io_request, NtStatus::NOT_SUPPORTED),
                    security_descriptor: None,
                }),
            )]),
            ServerDriveIoRequest::ServerDriveSetSecurityRequest(set) => {
                let response =
                    ClientDriveSetSecurityResponse::new(&set, NtStatus::NOT_SUPPORTED).map_err(|e| encode_err!(e))?;
                Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveSetSecurityResponse(
                    response,
                ))])
            }
        }
    }

    /// Completes the IRP JavaScript answered. A reply to an unknown or stale
    /// request is ignored.
    pub(crate) fn complete(&mut self, reply: DriveReply) -> PduResult<Vec<SvcMessage>> {
        let Some((seq, pending)) = self.pending.remove(&reply.id) else {
            debug!(id = reply.id, "Ignoring a drive reply without a pending request");
            return Ok(Vec::new());
        };
        let messages = self.completion(pending, reply)?;
        self.ready.insert(seq, messages);
        Ok(self.flush())
    }

    /// Builds the completion of a deferred IRP from JavaScript's reply.
    fn completion(&mut self, pending: Pending, reply: DriveReply) -> PduResult<Vec<SvcMessage>> {
        let status = NtStatus::from(reply.status);
        let ok = status == NtStatus::SUCCESS;
        let message = match pending {
            Pending::Create {
                io,
                delete_on_close,
                directory,
                path,
            } => {
                let device_id = io.device_id;
                let response = SvcMessage::from(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(io, status),
                    file_id: if ok { reply.file_id } else { 0 },
                    information: if ok {
                        Information::from_bits_retain(reply.information.min(3))
                    } else {
                        Information::empty()
                    },
                }));
                if !ok {
                    return Ok(vec![response]);
                }
                let directory = directory || reply.stat.as_ref().is_some_and(|stat| stat.directory);
                // A create that made a file adds its name, and one that
                // superseded or overwrote a file changes it ([2.1.5.1] Server
                // Requests an Open of a File).
                //
                // [2.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/8ada5fbe-db4e-49fd-aef6-20d54b748e40
                let change = match reply.information {
                    FILE_OPENED => 0,
                    FILE_CREATED => name_change(directory),
                    _ => FILE_NOTIFY_CHANGE_ATTRIBUTES | WRITTEN,
                };
                let changes = if change != 0 {
                    self.forget_stats(device_id);
                    self.changed(device_id, &[(&path, change)])
                } else {
                    Vec::new()
                };
                self.files.insert(
                    (device_id, reply.file_id),
                    OpenFile {
                        stat: reply.stat,
                        // An emptied file is saved when its handle closes, as a written one is.
                        dirty: delete_on_close || matches!(reply.information, FILE_SUPERSEDED | FILE_OVERWRITTEN),
                        path,
                        directory,
                        delete_on_close,
                        changes: 0,
                        watch: None,
                        marked_deleted: false,
                    },
                );
                return Ok(core::iter::once(response).chain(changes).collect());
            }
            Pending::Close {
                io,
                path,
                change,
                watches,
            } => {
                let device_id = io.device_id;
                // A close always succeeds ([MS-FSA] 2.1.5.5 defines no failure).
                let mut out = closed(io, NtStatus::SUCCESS, watches);
                out.extend(self.changed(device_id, &[(&path, change)]));
                return Ok(out);
            }
            Pending::Flush(io) => flush_response(io, status),
            Pending::Read(io) => SvcMessage::from(RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
                device_io_reply: DeviceIoResponse::new(io, status),
                read_data: if ok { reply.data } else { Vec::new() },
            })),
            Pending::Write(io) => {
                // A write that succeeded is a change the handle's close reports,
                // as file systems report a written file's new time and size when
                // its handle is cleaned up.
                if ok && let Some(file) = self.files.get_mut(&(io.device_id, io.file_id)) {
                    file.changes |= WRITTEN;
                }
                SvcMessage::from(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(io, status),
                    length: if ok { reply.length } else { 0 },
                }))
            }
            Pending::Information(io, class) => {
                let buffer = match (ok, reply.stat) {
                    (true, Some(stat)) => {
                        let info = file_information(class, &stat);
                        if let Some(file) = self.files.get_mut(&(io.device_id, io.file_id)) {
                            file.stat = Some(stat);
                        }
                        Some(info)
                    }
                    (true, None) => return fail(Pending::Information(io, class), NtStatus::UNSUCCESSFUL),
                    (false, _) => None,
                };
                SvcMessage::from(RdpdrPdu::ClientDriveQueryInformationResponse(
                    ClientDriveQueryInformationResponse {
                        device_io_response: DeviceIoResponse::new(io, status),
                        buffer,
                    },
                ))
            }
            Pending::List(io, class) => {
                if !ok {
                    return directory_response(io, class, Err(status));
                }
                let mut entries: VecDeque<DriveStat> = reply.entries.into();
                // No match on an initial query is STATUS_NO_SUCH_FILE ([MS-FSA] 2.1.5.6.3).
                let first = entries.pop_front().ok_or(NtStatus::NO_SUCH_FILE);
                if first.is_ok() && !entries.is_empty() {
                    self.listings.insert((io.device_id, io.file_id), entries);
                }
                return directory_response(io, class, first);
            }
            Pending::Volume(io, class) => {
                if !ok {
                    return fail(Pending::Volume(io, class), status);
                }
                let info = size_information(class, reply.total_bytes, reply.free_bytes);
                volume_response(io, info)
            }
            Pending::Set(set) => {
                let mut out = set_response(&set, status)?;
                if ok {
                    out.extend(self.set_changed(&set));
                }
                return Ok(out);
            }
        };
        Ok(vec![message])
    }

    /// Records what a set-information request that succeeded changed.
    ///
    /// A rename removes the name from one directory and adds it to another
    /// ([2.1.5.15.12] FileRenameInformation): it answers the change
    /// notifications that see it, and follows the renamed handles to their new
    /// path. New times and attributes ([2.1.5.15.2] FileBasicInformation) or a
    /// new size are changes the handle's close reports, as is a delete; marking
    /// a directory for deletion also ends the change notifications on it, as
    /// [`Watch`] explains.
    ///
    /// [2.1.5.15.12]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/87f86c9b-6c2a-4803-84b7-131a74a434fa
    /// [2.1.5.15.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/a36513b4-73c8-4888-ad29-8f3a196567e8
    fn set_changed(&mut self, set: &ServerDriveSetInformationRequest) -> Vec<SvcMessage> {
        let io = &set.device_io_request;
        let Some(file) = self.files.get_mut(&(io.device_id, io.file_id)) else {
            return Vec::new();
        };
        let (path, directory) = (file.path.clone(), file.directory);
        match &set.set_buffer {
            FileInformationClass::Rename(info) => {
                let to = path_names(&info.file_name);
                self.moved(io.device_id, &path, &to);
                let change = name_change(directory);
                self.changed(io.device_id, &[(&path, change), (&to, change)])
            }
            FileInformationClass::Disposition(info) => {
                file.delete_on_close = info.delete_pending != 0;
                if !(file.delete_on_close && directory) {
                    return Vec::new();
                }
                file.marked_deleted = true;
                self.files
                    .iter_mut()
                    .filter(|((device, _), other)| *device == io.device_id && other.path == path)
                    .filter_map(|(_, other)| other.watch.take())
                    .flat_map(|watch| watch.waiting)
                    .map(|waiting| notify_response(waiting, NtStatus::DELETE_PENDING))
                    .collect()
            }
            FileInformationClass::Basic(_) => {
                file.changes |= TIMES_AND_ATTRIBUTES;
                Vec::new()
            }
            FileInformationClass::EndOfFile(_) => {
                file.changes |= WRITTEN;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Follows the handles at and below `from`, which a rename moved, to `to`,
    /// with the creates and closes still waiting for JavaScript.
    fn moved(&mut self, device_id: u32, from: &[String], to: &[String]) {
        if from.is_empty() {
            return;
        }
        let open = self
            .files
            .iter_mut()
            .filter(|((device, _), _)| *device == device_id)
            .map(|(_, file)| &mut file.path);
        let waiting = self.pending.values_mut().filter_map(|(_, pending)| match pending {
            Pending::Create { io, path, .. } | Pending::Close { io, path, .. } if io.device_id == device_id => {
                Some(path)
            }
            _ => None,
        });
        for path in open.chain(waiting) {
            if path.starts_with(from) {
                path.splice(..from.len(), to.iter().cloned());
            }
        }
    }
}

/// FSCTL_IS_VOLUME_MOUNTED.
const FSCTL_IS_VOLUME_MOUNTED: u32 = 0x0009_0028;
/// FSCTL_GET_REPARSE_POINT.
const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
/// STATUS_NOT_A_REPARSE_POINT.
const STATUS_NOT_A_REPARSE_POINT: u32 = 0xC000_0275;

/// Answers a filesystem control request without output, as a file system
/// without reparse points or object IDs does. A success without the output
/// the caller asked for would claim, for example, that every file is a link:
/// Explorer asks FSCTL_GET_REPARSE_POINT for each file and then tries to
/// resolve it, and link tracking waits on FSCTL_CREATE_OR_GET_OBJECT_ID.
fn fsctl_status(code: u32) -> NtStatus {
    match code {
        FSCTL_IS_VOLUME_MOUNTED => NtStatus::SUCCESS,
        FSCTL_GET_REPARSE_POINT => NtStatus::from(STATUS_NOT_A_REPARSE_POINT),
        _ => NtStatus::INVALID_DEVICE_REQUEST,
    }
}

fn file_information(class: FileInformationClassLevel, stat: &DriveStat) -> FileInformationClass {
    match class {
        FileInformationClassLevel::FILE_STANDARD_INFORMATION => {
            FileInformationClass::Standard(FileStandardInformation {
                allocation_size: allocation(stat.size()),
                end_of_file: stat.size(),
                number_of_links: 1,
                delete_pending: if stat.delete_pending {
                    Boolean::True
                } else {
                    Boolean::False
                },
                directory: if stat.directory { Boolean::True } else { Boolean::False },
            })
        }
        FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION => {
            FileInformationClass::AttributeTag(FileAttributeTagInformation {
                file_attributes: stat.attributes(),
                reparse_tag: 0,
            })
        }
        _ => FileInformationClass::Basic(FileBasicInformation {
            creation_time: ms_to_filetime(stat.created),
            last_access_time: ms_to_filetime(stat.accessed),
            last_write_time: ms_to_filetime(stat.written),
            change_time: ms_to_filetime(stat.changed),
            file_attributes: stat.attributes(),
        }),
    }
}

/// Rounds a size up to the reported allocation unit.
fn allocation(size: i64) -> i64 {
    let unit = i64::from(BYTES_PER_SECTOR * SECTORS_PER_UNIT);
    size.saturating_add(unit - 1) / unit * unit
}

fn directory_response(
    io: DeviceIoRequest,
    class: FileInformationClassLevel,
    entry: Result<DriveStat, NtStatus>,
) -> PduResult<Vec<SvcMessage>> {
    let (status, buffer) = match entry {
        Err(status) => (status, None),
        Ok(stat) => {
            let created = ms_to_filetime(stat.created);
            let accessed = ms_to_filetime(stat.accessed);
            let written = ms_to_filetime(stat.written);
            let changed = ms_to_filetime(stat.changed);
            let size = stat.size();
            let attributes = stat.attributes();
            let name = stat.name;
            let info = match class {
                FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => {
                    let mut info =
                        FileBothDirectoryInformation::new(created, accessed, written, changed, size, attributes, name);
                    info.allocation_size = allocation(size);
                    Some(FileInformationClass::BothDirectory(info))
                }
                FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => {
                    let mut info =
                        FileFullDirectoryInformation::new(created, accessed, written, changed, size, attributes, name);
                    info.allocation_size = allocation(size);
                    Some(FileInformationClass::FullDirectory(info))
                }
                FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => {
                    let mut info =
                        FileDirectoryInformation::new(created, accessed, written, changed, size, attributes, name);
                    info.allocation_size = allocation(size);
                    Some(FileInformationClass::Directory(info))
                }
                FileInformationClassLevel::FILE_NAMES_INFORMATION => {
                    Some(FileInformationClass::Names(FileNamesInformation::new(name)))
                }
                _ => None,
            };
            match info {
                Some(info) => (NtStatus::SUCCESS, Some(info)),
                None => (NtStatus::NOT_SUPPORTED, None),
            }
        }
    };
    Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveQueryDirectoryResponse(
        ClientDriveQueryDirectoryResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            buffer,
        },
    ))])
}

/// Volume information that needs no local filesystem.
fn local_volume_information(
    class: FileSystemInformationClassLevel,
    label: &str,
    device_id: u32,
) -> Option<FileSystemInformationClass> {
    match class {
        FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION => Some(
            FileSystemInformationClass::FileFsVolumeInformation(FileFsVolumeInformation {
                volume_creation_time: 0,
                volume_serial_number: 0x7E4D_0000 | (device_id & 0xFFFF),
                supports_objects: Boolean::False,
                volume_label: label.chars().take(32).collect::<String>().into(),
            }),
        ),
        // NTFS, so Windows does not refuse files over 4 GiB as it does for FAT32.
        FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION => Some(
            FileSystemInformationClass::FileFsAttributeInformation(FileFsAttributeInformation {
                file_system_attributes: FileSystemAttributes::FILE_CASE_PRESERVED_NAMES
                    | FileSystemAttributes::FILE_UNICODE_ON_DISK,
                max_component_name_len: 255,
                file_system_name: "NTFS".into(),
            }),
        ),
        FileSystemInformationClassLevel::FILE_FS_DEVICE_INFORMATION => Some(
            FileSystemInformationClass::FileFsDeviceInformation(FileFsDeviceInformation {
                device_type: FILE_DEVICE_DISK,
                characteristics: Characteristics::empty(),
            }),
        ),
        _ => None,
    }
}

fn size_information(
    class: FileSystemInformationClassLevel,
    total: f64,
    free: f64,
) -> Option<FileSystemInformationClass> {
    let unit = f64::from(BYTES_PER_SECTOR * SECTORS_PER_UNIT);
    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, reason = "clamped to i64")]
    let units = |bytes: f64| (bytes.max(0.0) / unit).min(9.0e15) as i64;
    let total_units = units(total);
    let free_units = units(free).min(total_units);
    match class {
        FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION => Some(
            FileSystemInformationClass::FileFsSizeInformation(FileFsSizeInformation {
                total_alloc_units: total_units,
                available_alloc_units: free_units,
                sectors_per_alloc_unit: SECTORS_PER_UNIT,
                bytes_per_sector: BYTES_PER_SECTOR,
            }),
        ),
        FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION => Some(
            FileSystemInformationClass::FileFsFullSizeInformation(FileFsFullSizeInformation {
                total_alloc_units: total_units,
                caller_available_alloc_units: free_units,
                actual_available_alloc_units: free_units,
                sectors_per_alloc_unit: SECTORS_PER_UNIT,
                bytes_per_sector: BYTES_PER_SECTOR,
            }),
        ),
        _ => None,
    }
}

fn volume_response(io: DeviceIoRequest, info: Option<FileSystemInformationClass>) -> SvcMessage {
    let status = if info.is_some() {
        NtStatus::SUCCESS
    } else {
        NtStatus::NOT_SUPPORTED
    };
    SvcMessage::from(RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
        ClientDriveQueryVolumeInformationResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            buffer: info,
        },
    ))
}

fn set_response(set: &ServerDriveSetInformationRequest, status: NtStatus) -> PduResult<Vec<SvcMessage>> {
    Ok(vec![SvcMessage::from(RdpdrPdu::ClientDriveSetInformationResponse(
        ClientDriveSetInformationResponse::new(set, status).map_err(|e| encode_err!(e))?,
    ))])
}

/// Completes a deferred IRP with an error and no data.
fn fail(pending: Pending, status: NtStatus) -> PduResult<Vec<SvcMessage>> {
    let message = match pending {
        Pending::Create { io, .. } => SvcMessage::from(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            file_id: 0,
            information: Information::empty(),
        })),
        Pending::Close { io, watches, .. } => return Ok(closed(io, status, watches)),
        Pending::Flush(io) => flush_response(io, status),
        Pending::Read(io) => SvcMessage::from(RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            read_data: Vec::new(),
        })),
        Pending::Write(io) => SvcMessage::from(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            length: 0,
        })),
        Pending::Information(io, _) => SvcMessage::from(RdpdrPdu::ClientDriveQueryInformationResponse(
            ClientDriveQueryInformationResponse {
                device_io_response: DeviceIoResponse::new(io, status),
                buffer: None,
            },
        )),
        Pending::List(io, class) => return directory_response(io, class, Err(status)),
        Pending::Volume(io, _) => volume_response_with_status(io, status),
        Pending::Set(set) => return set_response(&set, status),
    };
    Ok(vec![message])
}

fn volume_response_with_status(io: DeviceIoRequest, status: NtStatus) -> SvcMessage {
    SvcMessage::from(RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
        ClientDriveQueryVolumeInformationResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            buffer: None,
        },
    ))
}

/// Completes a close, after the change notifications that waited on the
/// handle, as its cleanup completes them on Windows.
fn closed(io: DeviceIoRequest, status: NtStatus, watches: VecDeque<DeviceIoRequest>) -> Vec<SvcMessage> {
    let cleanups = watches
        .into_iter()
        .map(|watch| notify_response(watch, NtStatus::from(STATUS_NOTIFY_CLEANUP)));
    let close = SvcMessage::from(RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
        device_io_response: DeviceIoResponse::new(io, status),
    }));
    cleanups.chain(core::iter::once(close)).collect()
}

fn flush_response(io: DeviceIoRequest, status: NtStatus) -> SvcMessage {
    SvcMessage::from(RdpdrPdu::DeviceFlushBuffersResponse(DeviceFlushBuffersResponse {
        device_io_response: DeviceIoResponse::new(io, status),
    }))
}

/// The change type of a name added, removed or renamed.
fn name_change(directory: bool) -> u32 {
    if directory {
        FILE_NOTIFY_CHANGE_DIR_NAME
    } else {
        FILE_NOTIFY_CHANGE_FILE_NAME
    }
}

/// Answers a change notification with no list of changes.
fn notify_response(io: DeviceIoRequest, status: NtStatus) -> SvcMessage {
    SvcMessage::from(RdpdrPdu::ClientDriveNotifyChangeDirectoryResponse(
        ClientDriveNotifyChangeDirectoryResponse::new(io, status, Vec::new()),
    ))
}

/// The names of a `\`-separated path below the drive root, in lower case, as
/// Windows matches them.
fn path_names(path: &str) -> Vec<String> {
    path.split('\\')
        .filter(|name| !name.is_empty())
        .map(str::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use ironrdp::rdpdr::pdu::efs::{
        CreateDisposition, CreateOptions, DesiredAccess, DeviceCloseRequest, DeviceCreateRequest, DeviceReadRequest,
        MajorFunction, MinorFunction, ServerDriveQueryDirectoryRequest, SharedAccess,
    };

    use super::*;

    fn backend() -> (WasmDriveBackend, mpsc::UnboundedReceiver<RdpInputEvent>) {
        let (tx, rx) = mpsc::unbounded();
        let drives = vec![DriveSpec {
            device_id: 100,
            name: "Work".to_owned(),
        }];
        (WasmDriveBackend::new(drives, WasmDriveProxy::new(tx)), rx)
    }

    fn io(file_id: u32, completion_id: u32, major_function: MajorFunction) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id: 100,
            file_id,
            completion_id,
            major_function,
            minor_function: MinorFunction::from(0),
        }
    }

    fn next_request(rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>) -> DriveRequest {
        match rx.try_recv() {
            Ok(RdpInputEvent::DriveRequest(request)) => request,
            other => panic!("expected a drive request, got {other:?}"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn create_is_deferred_and_completed_with_the_reply() {
        let (mut backend, mut rx) = backend();
        let out = backend
            .handle(ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                device_io_request: io(0, 7, MajorFunction::Create),
                desired_access: DesiredAccess::GENERIC_READ,
                allocation_size: 0,
                file_attributes: FileAttributes::empty(),
                shared_access: SharedAccess::FILE_SHARE_READ,
                create_disposition: CreateDisposition::FILE_OPEN,
                create_options: CreateOptions::empty(),
                path: "\\docs\\a.txt".to_owned(),
            }))
            .unwrap();
        assert!(out.is_empty());
        let request = next_request(&mut rx);
        assert_eq!(request.device_id, 100);
        assert!(matches!(&request.op, DriveOp::Create { path, disposition: 1, .. } if path == "\\docs\\a.txt"));

        let out = backend
            .complete(DriveReply {
                id: request.id,
                file_id: 5,
                information: 1,
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(out.len(), 1);
        // A second reply to the same request is ignored.
        assert!(
            backend
                .complete(DriveReply {
                    id: request.id,
                    ..DriveReply::default()
                })
                .unwrap()
                .is_empty()
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn reset_drops_pending_requests() {
        let (mut backend, mut rx) = backend();
        backend
            .handle(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
                device_io_request: io(5, 8, MajorFunction::Read),
                length: 10,
                offset: 0,
            }))
            .unwrap();
        let request = next_request(&mut rx);
        backend.reset();
        assert_eq!(next_request(&mut rx).op, DriveOp::Reset);
        assert!(
            backend
                .complete(DriveReply {
                    id: request.id,
                    data: vec![1, 2, 3],
                    ..DriveReply::default()
                })
                .unwrap()
                .is_empty()
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn oversized_reads_fail_without_a_round_trip() {
        let (mut backend, mut rx) = backend();
        let out = backend
            .handle(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
                device_io_request: io(5, 8, MajorFunction::Read),
                length: MAX_READ + 1,
                offset: 0,
            }))
            .unwrap();
        assert_eq!(out.len(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_listing_is_fetched_once_and_served_from_memory() {
        let (mut backend, mut rx) = backend();
        let query = |file_id, completion_id, initial_query| {
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(ServerDriveQueryDirectoryRequest {
                device_io_request: io(file_id, completion_id, MajorFunction::DirectoryControl),
                file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
                initial_query,
                path: "\\docs\\*".to_owned(),
            })
        };
        assert!(backend.handle(query(3, 1, 1)).unwrap().is_empty());
        let request = next_request(&mut rx);
        assert_eq!(
            request.op,
            DriveOp::List {
                path: "\\docs\\*".to_owned()
            }
        );
        let entry = |name: &str| DriveStat {
            name: name.to_owned(),
            ..DriveStat::default()
        };
        let out = backend
            .complete(DriveReply {
                id: request.id,
                entries: vec![entry("."), entry(".."), entry("a.txt")],
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(out.len(), 1);
        // The next two entries come without a request, then the listing ends.
        for completion_id in 2..=4 {
            assert_eq!(backend.handle(query(3, completion_id, 0)).unwrap().len(), 1);
        }
        assert!(rx.try_recv().is_err());
        assert!(backend.listings.is_empty());

        // Closing the handle forgets a listing that was not finished.
        backend.handle(query(3, 5, 1)).unwrap();
        let request = next_request(&mut rx);
        backend
            .complete(DriveReply {
                id: request.id,
                entries: vec![entry("."), entry("..")],
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(backend.listings.len(), 1);
        backend
            .handle(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest {
                device_io_request: io(3, 6, MajorFunction::Close),
            }))
            .unwrap();
        assert!(backend.listings.is_empty());
    }

    fn open(backend: &mut WasmDriveBackend, rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>, completion_id: u32) {
        backend
            .handle(ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                device_io_request: io(0, completion_id, MajorFunction::Create),
                desired_access: DesiredAccess::GENERIC_READ,
                allocation_size: 0,
                file_attributes: FileAttributes::empty(),
                shared_access: SharedAccess::FILE_SHARE_READ,
                create_disposition: CreateDisposition::FILE_OPEN,
                create_options: CreateOptions::empty(),
                path: "\\a.txt".to_owned(),
            }))
            .unwrap();
        let request = next_request(rx);
        backend
            .complete(DriveReply {
                id: request.id,
                file_id: 5,
                information: 1,
                stat: Some(DriveStat {
                    size: 3,
                    ..DriveStat::default()
                }),
                ..DriveReply::default()
            })
            .unwrap();
    }

    fn query_information(backend: &mut WasmDriveBackend, completion_id: u32) -> usize {
        backend
            .handle(ServerDriveIoRequest::ServerDriveQueryInformationRequest(
                ironrdp::rdpdr::pdu::efs::ServerDriveQueryInformationRequest {
                    device_io_request: io(5, completion_id, MajorFunction::QueryInformation),
                    file_info_class_lvl: FileInformationClassLevel::FILE_STANDARD_INFORMATION,
                },
            ))
            .unwrap()
            .len()
    }

    fn close(backend: &mut WasmDriveBackend, completion_id: u32) -> usize {
        backend
            .handle(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest {
                device_io_request: io(5, completion_id, MajorFunction::Close),
            }))
            .unwrap()
            .len()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_handle_that_changed_nothing_is_answered_locally() {
        let (mut backend, mut rx) = backend();
        open(&mut backend, &mut rx, 1);
        // The metadata came with the create and the close needs no reply.
        assert_eq!(query_information(&mut backend, 2), 1);
        assert!(rx.try_recv().is_err());
        assert_eq!(close(&mut backend, 3), 1);
        let request = next_request(&mut rx);
        assert_eq!((request.id, request.op), (0, DriveOp::Close));
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_write_makes_metadata_and_close_go_to_javascript() {
        let (mut backend, mut rx) = backend();
        open(&mut backend, &mut rx, 1);
        backend
            .handle(ServerDriveIoRequest::DeviceWriteRequest(
                ironrdp::rdpdr::pdu::efs::DeviceWriteRequest {
                    device_io_request: io(5, 2, MajorFunction::Write),
                    offset: 0,
                    write_data: vec![1],
                },
            ))
            .unwrap();
        next_request(&mut rx);
        assert_eq!(query_information(&mut backend, 3), 0);
        assert_eq!(next_request(&mut rx).op, DriveOp::Stat);
        assert_eq!(close(&mut backend, 4), 0);
        let request = next_request(&mut rx);
        assert!(request.id != 0 && request.op == DriveOp::Close);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn completions_go_out_in_the_order_the_irps_arrived() {
        use ironrdp::rdpdr::backend::RdpdrBackend as _;

        // oracle: mutant a cached answer sent before the earlier read, or a waiting change
        // notification holding up the completions after it.
        let (mut backend, mut rx) = backend();
        open(&mut backend, &mut rx, 1);
        // A read goes to JavaScript; a later metadata query is answered from the cache.
        let read = backend
            .handle(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
                device_io_request: io(5, 2, MajorFunction::Read),
                length: 3,
                offset: 0,
            }))
            .unwrap();
        assert!(read.is_empty());
        let request = next_request(&mut rx);
        // The cached answer waits for the read.
        assert_eq!(query_information(&mut backend, 3), 0);
        // oracle: mutant a channel-generated rejection overtakes the pending read.
        let rejection = SvcMessage::from(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(io(0, 6, MajorFunction::Create), NtStatus::OBJECT_NAME_INVALID),
            file_id: 0,
            information: Information::empty(),
        }));
        let mut browser = crate::rdpdr::WasmRdpdrBackend::new(None, Vec::new(), Some(backend));
        assert!(browser.queue_drive_rejection(100, rejection).is_empty());
        let backend = browser.drive_mut().unwrap();
        // A change notification waits for a change and holds nothing up.
        backend
            .handle(ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(
                ServerDriveNotifyChangeDirectoryRequest {
                    device_io_request: io(5, 4, MajorFunction::DirectoryControl),
                    watch_tree: 0,
                    completion_filter: 1,
                },
            ))
            .unwrap();
        let out = backend
            .complete(DriveReply {
                id: request.id,
                data: vec![1, 2, 3],
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(2, 0), (3, 0), (6, u32::from(NtStatus::OBJECT_NAME_INVALID))]
        );
        assert_eq!(query_information(backend, 5), 1);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn filesystem_controls_report_no_reparse_points() {
        assert_eq!(
            fsctl_status(FSCTL_GET_REPARSE_POINT),
            NtStatus::from(STATUS_NOT_A_REPARSE_POINT)
        );
        assert_eq!(fsctl_status(FSCTL_IS_VOLUME_MOUNTED), NtStatus::SUCCESS);
        // FSCTL_CREATE_OR_GET_OBJECT_ID
        assert_eq!(fsctl_status(0x0009_00C0), NtStatus::INVALID_DEVICE_REQUEST);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn times_round_trip_through_milliseconds() {
        let ms = 1_700_000_000_123.0;
        // Compare bit patterns: the round trip must be exact, not just close.
        assert_eq!(filetime_to_ms(ms_to_filetime(ms)).to_bits(), ms.to_bits());
        assert_eq!(filetime_to_ms(0).to_bits(), 0.0f64.to_bits());
        assert_eq!(filetime_to_ms(-1).to_bits(), 0.0f64.to_bits());
        assert_eq!(ms_to_filetime(0.0), 0);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn sizes_round_up_to_the_allocation_unit() {
        assert_eq!(allocation(0), 0);
        assert_eq!(allocation(1), 4096);
        assert_eq!(allocation(4096), 4096);
    }

    /// Opens or creates `path` as the handle `file_id`, JavaScript answering with `information`,
    /// and returns the completions that went out.
    fn create_at(
        backend: &mut WasmDriveBackend,
        rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>,
        ids: (u32, u32),
        path: &str,
        information: u8,
    ) -> Vec<(u32, u32)> {
        create_with(backend, rx, ids, path, information, CreateOptions::empty())
    }

    /// As [`create_at`], with the create options `create_options`.
    fn create_with(
        backend: &mut WasmDriveBackend,
        rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>,
        (completion_id, file_id): (u32, u32),
        path: &str,
        information: u8,
        create_options: CreateOptions,
    ) -> Vec<(u32, u32)> {
        backend
            .handle(create_request(completion_id, path, create_options))
            .unwrap();
        let request = next_request(rx);
        let out = backend
            .complete(DriveReply {
                id: request.id,
                file_id,
                information,
                ..DriveReply::default()
            })
            .unwrap();
        out.iter().map(completed).collect()
    }

    /// A request to open or create `path`.
    fn create_request(completion_id: u32, path: &str, create_options: CreateOptions) -> ServerDriveIoRequest {
        ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
            device_io_request: io(0, completion_id, MajorFunction::Create),
            desired_access: DesiredAccess::GENERIC_READ,
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            shared_access: SharedAccess::FILE_SHARE_READ,
            create_disposition: CreateDisposition::FILE_OPEN_IF,
            create_options,
            path: path.to_owned(),
        })
    }

    /// Asks for a change notification on the handle `file_id`, for names added, removed or renamed.
    fn watch(backend: &mut WasmDriveBackend, completion_id: u32, file_id: u32, tree: bool) -> Vec<(u32, u32)> {
        // FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME ([MS-SMB2] 2.2.35)
        watch_for(backend, (completion_id, file_id), tree, 0x3)
    }

    /// Asks for a change notification on the handle `file_id`, for the changes in `filter`.
    fn watch_for(
        backend: &mut WasmDriveBackend,
        (completion_id, file_id): (u32, u32),
        tree: bool,
        filter: u32,
    ) -> Vec<(u32, u32)> {
        let out = backend
            .handle(ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(
                ServerDriveNotifyChangeDirectoryRequest {
                    device_io_request: io(file_id, completion_id, MajorFunction::DirectoryControl),
                    watch_tree: u8::from(tree),
                    completion_filter: filter,
                },
            ))
            .unwrap();
        out.iter().map(completed).collect()
    }

    /// The (completion ID, IoStatus) of an encoded completion: a DR_DEVICE_IOCOMPLETION
    /// ([MS-RDPEFS] 2.2.1.5) is the RDPDR_HEADER (Component, PacketId) at 0, then DeviceId at 4,
    /// CompletionId at 8 and IoStatus at 12.
    fn completed(message: &SvcMessage) -> (u32, u32) {
        let pdu = message.encode_unframed_pdu().expect("encode completion");
        let word = |at: usize| u32::from_le_bytes(pdu[at..at + 4].try_into().expect("four bytes"));
        (word(8), word(12))
    }

    /// Writes a byte to the handle `file_id` and answers the write.
    fn write(
        backend: &mut WasmDriveBackend,
        rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>,
        completion_id: u32,
        file_id: u32,
    ) {
        backend
            .handle(ServerDriveIoRequest::DeviceWriteRequest(
                ironrdp::rdpdr::pdu::efs::DeviceWriteRequest {
                    device_io_request: io(file_id, completion_id, MajorFunction::Write),
                    offset: 0,
                    write_data: vec![1],
                },
            ))
            .unwrap();
        assert_eq!(answer(backend, rx), [(completion_id, 0)]);
    }

    /// Asks to close the handle `file_id`.
    fn close_handle(backend: &mut WasmDriveBackend, completion_id: u32, file_id: u32) -> Vec<(u32, u32)> {
        let out = backend
            .handle(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest {
                device_io_request: io(file_id, completion_id, MajorFunction::Close),
            }))
            .unwrap();
        out.iter().map(completed).collect()
    }

    /// Sets a new LastWriteTime on the handle `file_id` and answers the request.
    fn set_times(
        backend: &mut WasmDriveBackend,
        rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>,
        completion_id: u32,
        file_id: u32,
    ) {
        backend
            .handle(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                ServerDriveSetInformationRequest {
                    device_io_request: io(file_id, completion_id, MajorFunction::SetInformation),
                    set_buffer: FileInformationClass::Basic(FileBasicInformation {
                        creation_time: 0,
                        last_access_time: 0,
                        last_write_time: FILETIME_UNIX_EPOCH + 1,
                        change_time: 0,
                        file_attributes: FileAttributes::empty(),
                    }),
                },
            ))
            .unwrap();
        assert_eq!(answer(backend, rx), [(completion_id, 0)]);
    }

    /// Asks to rename the handle `file_id` to `to`.
    fn rename(backend: &mut WasmDriveBackend, completion_id: u32, file_id: u32, to: &str) {
        backend
            .handle(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                ServerDriveSetInformationRequest {
                    device_io_request: io(file_id, completion_id, MajorFunction::SetInformation),
                    set_buffer: FileInformationClass::Rename(ironrdp::rdpdr::pdu::efs::FileRenameInformation {
                        replace_if_exists: Boolean::False,
                        file_name: to.to_owned(),
                    }),
                },
            ))
            .unwrap();
    }

    /// Sends JavaScript's answer to the request it was given last.
    fn answer(backend: &mut WasmDriveBackend, rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>) -> Vec<(u32, u32)> {
        let request = next_request(rx);
        let out = backend
            .complete(DriveReply {
                id: request.id,
                ..DriveReply::default()
            })
            .unwrap();
        out.iter().map(completed).collect()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_folder_the_session_creates_answers_the_watch_on_its_parent() {
        // oracle: spec MS-FSA §2.1.5.1 a create that made a file reports FILE_ACTION_ADDED, and
        // §2.1.4.1 to the watch on its immediate parent; an open reports nothing.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\Docs", FILE_OPENED);
        assert!(watch(&mut backend, 2, 5, false).is_empty());

        // Opening what is there changes nothing.
        assert_eq!(
            create_at(&mut backend, &mut rx, (3, 6), "\\docs\\a.txt", FILE_OPENED),
            [(3, 0)]
        );
        assert_eq!(
            create_at(&mut backend, &mut rx, (4, 7), "\\docs\\New folder", FILE_CREATED),
            [(4, 0), (2, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_change_below_a_directory_answers_only_a_watch_on_its_tree() {
        // oracle: spec MS-FSA §2.1.4.1 an ancestor's watch sees a change only with WatchTree.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\", FILE_OPENED);
        watch(&mut backend, 2, 5, false);
        create_at(&mut backend, &mut rx, (3, 6), "\\", FILE_OPENED);
        watch(&mut backend, 4, 6, true);

        assert_eq!(
            create_at(&mut backend, &mut rx, (5, 7), "\\docs\\a.txt", FILE_CREATED),
            [(5, 0), (4, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_change_while_nothing_waits_answers_the_next_watch_at_once() {
        // oracle: spec MS-FSA §2.1.5.11 a handle's first request starts keeping its changes, and
        // §2.1.5.11.1 a request completes once a change is kept.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        watch(&mut backend, 2, 5, false);
        create_at(&mut backend, &mut rx, (3, 6), "\\docs\\a.txt", FILE_CREATED);

        assert_eq!(
            create_at(&mut backend, &mut rx, (4, 7), "\\docs\\b.txt", FILE_CREATED),
            [(4, 0)]
        );
        assert_eq!(watch(&mut backend, 5, 5, false), [(5, STATUS_NOTIFY_ENUM_DIR)]);
        assert!(watch(&mut backend, 6, 5, false).is_empty());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_change_waits_for_the_completions_of_earlier_irps() {
        // oracle: mutant a notification answered before the completions of earlier IRPs.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\", FILE_OPENED);
        watch(&mut backend, 2, 5, false);
        backend
            .handle(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
                device_io_request: io(5, 3, MajorFunction::Read),
                length: 1,
                offset: 0,
            }))
            .unwrap();
        let read = next_request(&mut rx);

        assert!(create_at(&mut backend, &mut rx, (4, 6), "\\a.txt", FILE_CREATED).is_empty());
        let out = backend
            .complete(DriveReply {
                id: read.id,
                data: vec![1],
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(3, 0), (4, 0), (2, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn closing_a_watched_handle_answers_its_watches_before_the_close() {
        // oracle: spec MS-FSA §2.1.5.5 closing an Open completes its change notifications with
        // STATUS_NOTIFY_CLEANUP.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        watch(&mut backend, 2, 5, false);

        assert_eq!(close_handle(&mut backend, 3, 5), [(2, STATUS_NOTIFY_CLEANUP), (3, 0)]);

        // JavaScript is told of the close, which answers at once.
        assert!(matches!(next_request(&mut rx).op, DriveOp::Close));

        // A close that waits for JavaScript completes them first too.
        create_at(&mut backend, &mut rx, (4, 6), "\\papers", FILE_OPENED);
        watch(&mut backend, 5, 6, false);
        set_times(&mut backend, &mut rx, 6, 6);
        assert!(close_handle(&mut backend, 7, 6).is_empty());
        assert_eq!(answer(&mut backend, &mut rx), [(5, STATUS_NOTIFY_CLEANUP), (7, 0)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_folder_the_reply_names_a_directory_is_renamed_as_one() {
        // oracle: spec MS-FSA §2.1.5.15.12 renaming a directory reports FILE_NOTIFY_CHANGE_DIR_NAME.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        // FILE_NOTIFY_CHANGE_DIR_NAME ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (2, 5), false, 0x2);
        // An existing folder, opened without asking for a directory.
        backend
            .handle(create_request(3, "\\docs\\old", CreateOptions::empty()))
            .unwrap();
        let request = next_request(&mut rx);
        backend
            .complete(DriveReply {
                id: request.id,
                file_id: 6,
                information: FILE_OPENED,
                stat: Some(DriveStat {
                    directory: true,
                    ..DriveStat::default()
                }),
                ..DriveReply::default()
            })
            .unwrap();

        rename(&mut backend, 4, 6, "\\docs\\new");
        assert_eq!(answer(&mut backend, &mut rx), [(4, 0), (2, STATUS_NOTIFY_ENUM_DIR)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_written_file_answers_the_watch_when_it_closes() {
        // oracle: reference microsoft/Windows-driver-samples@bc620750290b:filesys/fastfat/dirsup.c
        // FatUpdateDirentFromFcb, at cleanup, reports FILE_NOTIFY_CHANGE_LAST_WRITE and SIZE for a
        // handle that wrote.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        // FILE_NOTIFY_CHANGE_SIZE ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (2, 5), false, 0x8);
        create_at(&mut backend, &mut rx, (3, 6), "\\docs\\a.txt", FILE_OPENED);
        write(&mut backend, &mut rx, 4, 6);

        assert!(close_handle(&mut backend, 5, 6).is_empty());
        assert_eq!(answer(&mut backend, &mut rx), [(5, 0), (2, STATUS_NOTIFY_ENUM_DIR)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_write_that_failed_is_no_change_when_the_file_closes() {
        // oracle: reference microsoft/Windows-driver-samples@bc620750290b:filesys/fastfat/write.c
        // marks the file object modified only when the write succeeded.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        // FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (2, 5), false, 0x18);
        create_at(&mut backend, &mut rx, (3, 6), "\\docs\\a.txt", FILE_OPENED);
        backend
            .handle(ServerDriveIoRequest::DeviceWriteRequest(
                ironrdp::rdpdr::pdu::efs::DeviceWriteRequest {
                    device_io_request: io(6, 4, MajorFunction::Write),
                    offset: 0,
                    write_data: vec![1],
                },
            ))
            .unwrap();
        let request = next_request(&mut rx);
        let failed = backend
            .complete(DriveReply {
                id: request.id,
                status: u32::from(NtStatus::DISK_FULL),
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(
            failed.iter().map(completed).collect::<Vec<_>>(),
            [(4, u32::from(NtStatus::DISK_FULL))]
        );

        assert!(close_handle(&mut backend, 5, 6).is_empty());
        assert_eq!(answer(&mut backend, &mut rx), [(5, 0)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_rename_answers_both_folders_and_the_renamed_folder_keeps_its_watch() {
        // oracle: spec MS-FSA §2.1.5.15.12 a rename reports the name removed from one directory and
        // added to another, and §2.1.4.1 to the watches on the file and on each directory.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\a", FILE_OPENED);
        watch(&mut backend, 2, 5, false);
        create_at(&mut backend, &mut rx, (3, 6), "\\b", FILE_OPENED);
        watch(&mut backend, 4, 6, false);
        create_at(&mut backend, &mut rx, (5, 7), "\\a\\New folder", FILE_CREATED);
        watch(&mut backend, 6, 7, false);
        watch(&mut backend, 7, 5, false);

        rename(&mut backend, 8, 7, "\\b\\Projects");
        let mut out = answer(&mut backend, &mut rx);
        out[1..].sort_unstable();
        assert_eq!(
            out,
            [
                (8, 0),
                (4, STATUS_NOTIFY_ENUM_DIR),
                (6, STATUS_NOTIFY_ENUM_DIR),
                (7, STATUS_NOTIFY_ENUM_DIR)
            ]
        );

        // oracle: spec MS-FSA §2.1.4.1 a watch belongs to the directory's File, not to its name.
        watch(&mut backend, 9, 7, false);
        assert_eq!(
            create_at(&mut backend, &mut rx, (10, 8), "\\B\\projects\\c.txt", FILE_CREATED),
            [(10, 0), (9, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_close_that_waited_on_a_rename_reports_under_the_new_name() {
        // oracle: spec MS-FSA §2.1.4.1 a watch belongs to the directory's File, so it sees a change
        // to a file in it after the directory was renamed.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        create_at(&mut backend, &mut rx, (2, 6), "\\docs\\a.txt", FILE_OPENED);
        write(&mut backend, &mut rx, 3, 6);
        // FILE_NOTIFY_CHANGE_SIZE ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (4, 5), false, 0x8);

        rename(&mut backend, 5, 5, "\\papers");
        assert!(close_handle(&mut backend, 6, 6).is_empty());
        assert_eq!(answer(&mut backend, &mut rx), [(5, 0)]);
        assert_eq!(answer(&mut backend, &mut rx), [(6, 0), (4, STATUS_NOTIFY_ENUM_DIR)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_create_that_waited_on_a_rename_reports_under_the_new_name() {
        // oracle: spec MS-FSA §2.1.4.1 a watch belongs to the directory's File, so it sees a file
        // created in it after the directory was renamed, which §2.1.5.1 reports as added.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_with(
            &mut backend,
            &mut rx,
            (1, 5),
            "\\docs",
            FILE_OPENED,
            CreateOptions::FILE_DIRECTORY_FILE,
        );
        // FILE_NOTIFY_CHANGE_FILE_NAME ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (2, 5), false, 0x1);
        backend
            .handle(create_request(3, "\\docs\\a.txt", CreateOptions::empty()))
            .unwrap();
        let create = next_request(&mut rx);

        // JavaScript answers the rename of the folder first.
        rename(&mut backend, 4, 5, "\\papers");
        assert!(answer(&mut backend, &mut rx).is_empty());
        let out = backend
            .complete(DriveReply {
                id: create.id,
                file_id: 6,
                information: FILE_CREATED,
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(3, 0), (2, STATUS_NOTIFY_ENUM_DIR), (4, 0)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_deleted_file_answers_the_watch_when_its_handle_closes() {
        // oracle: spec MS-FSA §2.1.5.5 closing the Open of a deleted file reports its name removed.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        create_at(&mut backend, &mut rx, (2, 6), "\\docs\\a.txt", FILE_OPENED);
        // FILE_NOTIFY_CHANGE_FILE_NAME ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (3, 5), false, 0x1);
        backend
            .handle(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                ServerDriveSetInformationRequest {
                    device_io_request: io(6, 4, MajorFunction::SetInformation),
                    set_buffer: FileInformationClass::Disposition(
                        ironrdp::rdpdr::pdu::efs::FileDispositionInformation { delete_pending: 1 },
                    ),
                },
            ))
            .unwrap();
        assert_eq!(answer(&mut backend, &mut rx), [(4, 0)]);

        assert!(close_handle(&mut backend, 5, 6).is_empty());
        assert_eq!(answer(&mut backend, &mut rx), [(5, 0), (3, STATUS_NOTIFY_ENUM_DIR)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_folder_marked_for_deletion_ends_its_watches() {
        // oracle: spec MS-FSA §2.1.5.15.3 marking a directory for deletion completes the change
        // notifications on its File with STATUS_DELETE_PENDING, and §2.1.5.11 fails a later
        // request on the Open that marked it the same way.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        watch(&mut backend, 2, 5, false);
        create_with(
            &mut backend,
            &mut rx,
            (3, 6),
            "\\Docs",
            FILE_OPENED,
            CreateOptions::FILE_DIRECTORY_FILE,
        );
        watch(&mut backend, 4, 6, false);
        backend
            .handle(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                ServerDriveSetInformationRequest {
                    device_io_request: io(6, 5, MajorFunction::SetInformation),
                    set_buffer: FileInformationClass::Disposition(
                        ironrdp::rdpdr::pdu::efs::FileDispositionInformation { delete_pending: 1 },
                    ),
                },
            ))
            .unwrap();

        let delete_pending = u32::from(NtStatus::DELETE_PENDING);
        let mut out = answer(&mut backend, &mut rx);
        out[1..].sort_unstable();
        assert_eq!(out, [(5, 0), (2, delete_pending), (4, delete_pending)]);
        assert_eq!(watch(&mut backend, 6, 6, false), [(6, delete_pending)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn times_set_on_a_file_are_reported_when_it_closes() {
        // oracle: spec MS-FSA §2.1.5.15.2 a new LastWriteTime sets FILE_NOTIFY_CHANGE_LAST_WRITE in
        // the file's pending notifications, and §2.1.5.5 closing the Open reports them.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        create_at(&mut backend, &mut rx, (2, 6), "\\docs\\a.txt", FILE_OPENED);
        // FILE_NOTIFY_CHANGE_LAST_WRITE ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (3, 5), false, 0x10);
        set_times(&mut backend, &mut rx, 4, 6);

        assert!(close_handle(&mut backend, 5, 6).is_empty());
        assert_eq!(answer(&mut backend, &mut rx), [(5, 0), (3, STATUS_NOTIFY_ENUM_DIR)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_overwritten_file_answers_a_watch_on_its_size() {
        // oracle: spec MS-FSA §2.1.5.1.2 a create that overwrote a file reports FILE_ACTION_MODIFIED
        // with the attributes it changed, here the size it emptied.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        // FILE_NOTIFY_CHANGE_SIZE ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (2, 5), false, 0x8);

        // FILE_OVERWRITTEN ([MS-RDPEFS] 2.2.1.5.1)
        assert_eq!(
            create_at(&mut backend, &mut rx, (3, 6), "\\docs\\a.txt", 3),
            [(3, 0), (2, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_change_outside_the_filter_answers_nothing() {
        // oracle: spec MS-FSA §2.1.4.1 a change is reported only when one of its flags is in the
        // CompletionFilter, and §2.1.5.1 a new directory's flag is FILE_NOTIFY_CHANGE_DIR_NAME.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        // FILE_NOTIFY_CHANGE_DIR_NAME ([MS-SMB2] 2.2.35)
        watch_for(&mut backend, (2, 5), false, 0x2);

        assert_eq!(
            create_at(&mut backend, &mut rx, (3, 6), "\\docs\\a.txt", FILE_CREATED),
            [(3, 0)]
        );
        assert_eq!(
            create_with(
                &mut backend,
                &mut rx,
                (4, 7),
                "\\docs\\New folder",
                FILE_CREATED,
                CreateOptions::FILE_DIRECTORY_FILE
            ),
            [(4, 0), (2, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_later_request_keeps_what_the_first_watches() {
        // oracle: spec MS-FSA §2.1.5.11 a later request on an Open finds the ChangeNotifyEntry the
        // first made, with its WatchTree and CompletionFilter.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\", FILE_OPENED);
        watch(&mut backend, 2, 5, true);
        create_at(&mut backend, &mut rx, (3, 6), "\\docs\\a.txt", FILE_CREATED);

        // FILE_NOTIFY_CHANGE_SIZE ([MS-SMB2] 2.2.35)
        assert!(watch_for(&mut backend, (4, 5), false, 0x8).is_empty());
        assert_eq!(
            create_at(&mut backend, &mut rx, (5, 7), "\\docs\\b.txt", FILE_CREATED),
            [(5, 0), (4, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_change_answers_the_oldest_waiting_request() {
        // oracle: spec MS-FSA §2.1.5.11.1 requests on the same Open complete in FIFO order, the
        // oldest taking every change kept.
        // oracle: mutant each answer sent before the completion of the IRP that made its change.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        watch(&mut backend, 2, 5, false);
        watch(&mut backend, 3, 5, false);

        assert_eq!(
            create_at(&mut backend, &mut rx, (4, 6), "\\docs\\a.txt", FILE_CREATED),
            [(4, 0), (2, STATUS_NOTIFY_ENUM_DIR)]
        );
        assert_eq!(
            create_at(&mut backend, &mut rx, (5, 7), "\\docs\\b.txt", FILE_CREATED),
            [(5, 0), (3, STATUS_NOTIFY_ENUM_DIR)]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_watch_on_a_handle_no_create_returned_fails() {
        // oracle: spec MS-RDPEFS §3.1.5.2 a request whose FileId no create returned SHOULD complete
        // with STATUS_UNSUCCESSFUL.
        let (mut backend, _rx) = backend();
        assert_eq!(
            watch(&mut backend, 1, 9, false),
            [(1, u32::from(NtStatus::UNSUCCESSFUL))]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_watch_past_the_limit_fails() {
        // oracle: mutant a request past the limit left held.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (2, 5), "\\docs", FILE_OPENED);
        for completion_id in 3..11 {
            assert!(watch(&mut backend, completion_id, 5, false).is_empty());
        }
        assert_eq!(
            watch(&mut backend, 11, 5, false),
            [(11, u32::from(NtStatus::INSUFFICIENT_RESOURCES))]
        );
    }

    /// A three-byte read on file 5 of the drive `device_id`.
    fn read_on(device_id: u32, completion_id: u32) -> ServerDriveIoRequest {
        ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: DeviceIoRequest {
                device_id,
                ..io(5, completion_id, MajorFunction::Read)
            },
            length: 3,
            offset: 0,
        })
    }

    /// A drive added during the session.
    fn thesis() -> DriveSpec {
        DriveSpec {
            device_id: 200,
            name: "Thesis".to_owned(),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_drive_added_during_the_session_is_served_until_forgotten() {
        // oracle: mutant a drive served before it is added or after it is forgotten.
        let (mut backend, _rx) = backend();
        backend.add(thesis()).unwrap();
        assert!(backend.has_drive(200));
        // oracle: spec MS-RDPEFS §2.2.1.3 (device IDs are unique on the channel).
        assert!(backend.add(thesis()).is_err());
        assert_eq!(backend.drive_name(200), "Thesis");

        backend.forget(200);
        assert!(!backend.has_drive(200));
        assert!(backend.has_drive(100), "the other drive stays");
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn releasing_a_drive_cancels_its_pending_requests() {
        // oracle: spec MS-RDPEFS §3.1.5.2 (a request stays incomplete until answered, and an answer for a removed device ends the channel, so the drive's requests are answered as it is released).
        let (mut backend, mut rx) = backend();
        backend.add(thesis()).unwrap();
        assert!(backend.handle(read_on(200, 1)).unwrap().is_empty());
        let on_released = next_request(&mut rx);
        assert!(backend.handle(read_on(100, 2)).unwrap().is_empty());
        let on_kept = next_request(&mut rx);

        let out = backend.release(200).unwrap();
        // oracle: mutant a cancellation answered with a status other than STATUS_CANCELLED.
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(1, u32::from(NtStatus::CANCELLED))]
        );
        // oracle: mutant a late answer for a released drive completed again, or the other drive's answer dropped.
        assert!(
            backend
                .complete(DriveReply {
                    id: on_released.id,
                    data: vec![1],
                    ..DriveReply::default()
                })
                .unwrap()
                .is_empty()
        );
        let out = backend
            .complete(DriveReply {
                id: on_kept.id,
                data: vec![1, 2, 3],
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(out.iter().map(completed).collect::<Vec<_>>(), [(2, 0)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_withdrawn_drive_departs_after_its_cancellations() {
        // oracle: spec MS-RDPEFS §3.1.5.2 (an answer for a removed device ends the channel, so the removal follows the drive's last answer).
        let (mut backend, mut rx) = backend();
        backend.add(thesis()).unwrap();
        backend.handle(read_on(100, 1)).unwrap();
        let first = next_request(&mut rx);
        backend.handle(read_on(200, 2)).unwrap();
        next_request(&mut rx);

        // oracle: mutant a cancellation sent ahead of an earlier request's completion.
        assert!(backend.withdraw(200).unwrap().is_empty());
        assert!(backend.departing().is_empty(), "the removal waits for the cancellation");
        // oracle: intent crates/ironrdp-web/INTENT.md §removal
        assert!(backend.add(thesis()).is_err());

        let out = backend
            .complete(DriveReply {
                id: first.id,
                data: vec![1, 2, 3],
                ..DriveReply::default()
            })
            .unwrap();
        // oracle: mutant a cancellation answered with a status other than STATUS_CANCELLED.
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(1, 0), (2, u32::from(NtStatus::CANCELLED))]
        );
        assert_eq!(backend.departing(), [200]);
        assert!(backend.add(thesis()).is_err(), "until the channel releases the drive");
        assert!(backend.release(200).unwrap().is_empty());
        assert!(backend.departing().is_empty());
        assert!(backend.add(thesis()).is_ok(), "the device ID is free again");
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_request_for_a_released_drive_is_cancelled_without_reaching_javascript() {
        // oracle: spec MS-RDPEFS §3.1.5.2 (a request stays incomplete until answered).
        let (mut backend, mut rx) = backend();
        backend.add(thesis()).unwrap();
        backend.release(200).unwrap();
        assert!(!backend.has_drive(200));

        let out = backend.handle(read_on(200, 1)).unwrap();
        // oracle: mutant a cancellation answered with a status other than STATUS_CANCELLED.
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(1, u32::from(NtStatus::CANCELLED))]
        );
        // oracle: mutant a released drive's request or close sent to JavaScript, or its close failed.
        let out = backend
            .handle(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest {
                device_io_request: DeviceIoRequest {
                    device_id: 200,
                    ..io(5, 2, MajorFunction::Close)
                },
            }))
            .unwrap();
        assert_eq!(out.iter().map(completed).collect::<Vec<_>>(), [(2, 0)]);
        assert!(rx.try_recv().is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_released_drives_handles_and_listings_do_not_outlive_it() {
        // oracle: intent crates/ironrdp-web/INTENT.md §removal
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        let query = |completion_id, initial_query| {
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(ServerDriveQueryDirectoryRequest {
                device_io_request: io(5, completion_id, MajorFunction::DirectoryControl),
                file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
                initial_query,
                path: "\\docs\\*".to_owned(),
            })
        };
        backend.handle(query(2, 1)).unwrap();
        let request = next_request(&mut rx);
        let entry = |name: &str| DriveStat {
            name: name.to_owned(),
            ..DriveStat::default()
        };
        backend
            .complete(DriveReply {
                id: request.id,
                entries: vec![entry("."), entry("..")],
                ..DriveReply::default()
            })
            .unwrap();

        backend.release(100).unwrap();
        backend
            .add(DriveSpec {
                device_id: 100,
                name: "Work".to_owned(),
            })
            .unwrap();

        assert_eq!(
            watch(&mut backend, 3, 5, false),
            [(3, u32::from(NtStatus::UNSUCCESSFUL))]
        );
        let out = backend.handle(query(4, 0)).unwrap();
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(4, u32::from(NtStatus::NO_MORE_FILES))]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_rejected_drives_device_id_is_free_at_once() {
        // The channel releases a drive the server rejected without withdrawing it.
        let (mut backend, mut rx) = backend();
        backend.add(thesis()).unwrap();
        backend.handle(read_on(100, 1)).unwrap();
        next_request(&mut rx);
        backend.handle(read_on(200, 2)).unwrap();
        next_request(&mut rx);

        // oracle: mutant a cancellation sent ahead of an earlier request's completion.
        assert!(backend.release(200).unwrap().is_empty());
        // oracle: mutant a rejected drive's device ID held, as a withdrawn drive's is, until its cancellations have gone out.
        assert!(backend.departing().is_empty());
        assert!(backend.add(thesis()).is_ok());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn releasing_a_drive_cancels_its_watches() {
        // oracle: spec MS-RDPEFS §3.1.5.2 (a request stays incomplete until answered, and an answer for a removed device ends the channel, so the drive's change notifications are answered as it is released).
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\docs", FILE_OPENED);
        watch(&mut backend, 2, 5, false);

        let out = backend.release(100).unwrap();
        // oracle: mutant a cancellation answered with a status other than STATUS_CANCELLED.
        assert_eq!(
            out.iter().map(completed).collect::<Vec<_>>(),
            [(2, u32::from(NtStatus::CANCELLED))]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_drive_that_was_not_added_is_reported_to_javascript() {
        // oracle: intent crates/ironrdp-web/INTENT.md §announcement-answers
        let (mut backend, mut rx) = backend();
        backend.not_added(300);
        let request = next_request(&mut rx);
        assert_eq!((request.id, request.device_id), (0, 300));
        assert_eq!(
            request.op,
            DriveOp::Announced {
                accepted: false,
                result_code: u32::from(NtStatus::UNSUCCESSFUL),
            }
        );
    }

    fn flush(backend: &mut WasmDriveBackend, file_id: u32, completion_id: u32) -> Vec<(u32, u32)> {
        let out = backend
            .handle(ServerDriveIoRequest::DeviceFlushBuffersRequest(
                ironrdp::rdpdr::pdu::efs::DeviceFlushBuffersRequest {
                    device_io_request: io(file_id, completion_id, MajorFunction::FlushBuffers),
                },
            ))
            .unwrap();
        out.iter().map(completed).collect()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_flush_after_a_write_waits_for_javascript_and_answers_its_status() {
        // oracle: reference Win32 FlushFileBuffers (it returns once the file's buffered data is written, and fails when it cannot be).
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\a.txt", FILE_OPENED);
        write(&mut backend, &mut rx, 2, 5);

        assert!(flush(&mut backend, 5, 3).is_empty());
        let request = next_request(&mut rx);
        assert_eq!(request.op, DriveOp::Flush);
        let disk_full = 0xC000_007F;
        let out = backend
            .complete(DriveReply {
                id: request.id,
                status: disk_full,
                ..DriveReply::default()
            })
            .unwrap();
        assert_eq!(out.iter().map(completed).collect::<Vec<_>>(), [(3, disk_full)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_flush_of_a_handle_that_changed_nothing_is_answered_at_once() {
        // oracle: mutant a flush with nothing to save sent to JavaScript, or answered with an error.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\a.txt", FILE_OPENED);

        assert_eq!(flush(&mut backend, 5, 2), [(2, 0)]);
        assert!(rx.try_recv().is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_close_of_a_file_a_create_emptied_waits_for_javascript() {
        // oracle: mutant an emptied file's close completed before JavaScript saves it.
        let (mut backend, mut rx) = backend();
        create_at(&mut backend, &mut rx, (1, 5), "\\a.txt", FILE_OVERWRITTEN);

        assert!(close_handle(&mut backend, 2, 5).is_empty());
        let request = next_request(&mut rx);
        assert_eq!(request.op, DriveOp::Close);
        assert_ne!(request.id, 0, "a request JavaScript answers, not a notification");
    }
}
