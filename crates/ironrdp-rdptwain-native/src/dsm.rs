//! Backend that runs requests on the 64-bit TWAIN 2 data source manager, `TWAINDSM.dll`, inside this process.
//!
//! It follows the proxy of the Windows client ([`PROTOCOL.md`]): requests go to the open data source, or to the
//! selected scanner when none is open, and `MSG_ENABLEDS` waits for the source to post a message.
//! The client presents itself as a TWAIN 1.9 application, so containers and transferred images are global memory and
//! source events arrive through `DAT_EVENT`.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md

use core::ffi::c_void;
use std::sync::Arc;

use ironrdp_rdptwain::twain::{
    DG_CONTROL, DG_IMAGE, Identity, MSG_CLOSEDS, MSG_CLOSEDSOK, MSG_CLOSEDSREQ, MSG_ENABLEDS, MSG_GET, MSG_OPENDS,
    MSG_SET, MSG_XFERREADY, Operation, RequestBody, ResponseBody, TWRC_FAILURE, TWRC_SUCCESS, TWRC_XFERDONE, TwStr,
    TwainRequest, TwainResponse, Version,
};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{FreeLibrary, GlobalFree, HGLOBAL, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::core::{s, w};

use crate::file_transfer::FileTransfer;
use crate::layout::{
    IMAGE_INFO_SIZE, capability_from_native, container_to_native, image_info_to_wire, packed_dib_len, request_body,
    response_from_body,
};
use crate::window::{HiddenWindow, dispatch, next_message, wait_for_message};
use crate::worker::{Backend, StopSignal};

type DsmEntry = unsafe extern "system" fn(
    origin: *mut c_void,
    destination: *mut c_void,
    data_group: u32,
    data_argument_type: u16,
    message: u16,
    data: *mut c_void,
) -> u16;

const DAT_EVENT: u16 = 0x0002;
const DAT_IDENTITY: u16 = 0x0003;
const DAT_PARENT: u16 = 0x0004;
const MSG_GETDEFAULT: u16 = 0x0003;
const MSG_GETFIRST: u16 = 0x0004;
const MSG_GETNEXT: u16 = 0x0005;
const MSG_OPENDSM: u16 = 0x0301;
const MSG_CLOSEDSM: u16 = 0x0302;
const MSG_DISABLEDS: u16 = 0x0501;
const MSG_PROCESSEVENT: u16 = 0x0601;
const TWRC_DSEVENT: u16 = 4;
/// `DF_DS2`, which the Windows client clears from the identity it reports.
const DF_DS2: u32 = 0x4000_0000;
/// `TWMF_APPOWNS | TWMF_POINTER`: the buffer of a memory transfer is application memory passed by pointer.
const TWMF_APPOWNS_POINTER: u32 = 0x0001 | 0x0008;
/// Largest buffer a memory transfer request may ask for.
const MAX_MEMORY_TRANSFER: u32 = 64 * 1024 * 1024;
const POINTER_SIZE: usize = size_of::<usize>();

/// A `TW_IDENTITY` at a stable, aligned address, as the data source manager may keep pointers to it.
#[repr(C, align(8))]
#[derive(Clone)]
struct IdentityBuffer([u8; Identity::SIZE]);

impl IdentityBuffer {
    fn from_identity(identity: &Identity) -> Box<Self> {
        let body = request_body(&TwainRequest {
            msg: MSG_GET,
            body: RequestBody::Identity(Some(*identity)),
        });
        let mut buffer = Box::new(Self([0; Identity::SIZE]));
        buffer.0.copy_from_slice(&body[..Identity::SIZE]);
        buffer
    }

    fn identity(&self) -> Identity {
        match response_from_body(Operation::Identity, TWRC_SUCCESS, &self.0).map(|response| response.body) {
            Some(ResponseBody::Identity(identity)) => identity,
            _ => Identity::default(),
        }
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

/// Bytes passed to `DSM_Entry` as `pData`, aligned for any TWAIN structure.
struct DataBuffer(Vec<u64>, usize);

impl DataBuffer {
    fn zeroed(len: usize) -> Self {
        Self(vec![0; len.div_ceil(8).max(1)], len)
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: The vector holds at least `self.1` initialized bytes.
        unsafe { core::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.1) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: The vector holds at least `self.1` initialized bytes.
        unsafe { core::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast::<u8>(), self.1) }
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }

    fn write_pointer(&mut self, offset: usize, pointer: usize) {
        self.bytes_mut()[offset..offset + POINTER_SIZE].copy_from_slice(&pointer.to_le_bytes());
    }

    fn read_pointer(&self, offset: usize) -> usize {
        let mut bytes = [0; POINTER_SIZE];
        bytes.copy_from_slice(&self.bytes()[offset..offset + POINTER_SIZE]);
        usize::from_le_bytes(bytes)
    }
}

/// Global memory owned by the client, freed on drop.
struct GlobalMemory(HGLOBAL);

impl GlobalMemory {
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        // SAFETY: Allocates zero-initialized movable memory.
        let memory = Self(unsafe { GlobalAlloc(GHND, bytes.len().max(1)) }.ok()?);
        // SAFETY: The handle was just allocated.
        let pointer = unsafe { GlobalLock(memory.0) };
        if pointer.is_null() {
            return None;
        }
        // SAFETY: The locked block holds at least `bytes.len()` bytes.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len()) };
        // SAFETY: Balances the lock above; the result only reports the remaining lock count.
        let _ = unsafe { GlobalUnlock(memory.0) };
        Some(memory)
    }

    /// Takes ownership of a handle the data source allocated.
    fn adopt(handle: usize) -> Option<Self> {
        (handle != 0).then(|| Self(HGLOBAL(core::ptr::with_exposed_provenance_mut(handle))))
    }

    /// Reads up to `limit` bytes of the container a data source returned as `handle`.
    ///
    /// A source either fills the container the client `supplied` or returns one of its own: the client keeps owning
    /// the first, and takes and frees the second.
    fn read_returned(handle: usize, supplied: Option<&Self>, limit: usize) -> Option<Vec<u8>> {
        match supplied {
            Some(supplied) if supplied.handle() == handle => Some(supplied.read(limit)),
            _ => Self::adopt(handle).map(|returned| returned.read(limit)),
        }
    }

    fn handle(&self) -> usize {
        self.0.0.expose_provenance()
    }

    /// Copies up to `limit` bytes of the block.
    fn read(&self, limit: usize) -> Vec<u8> {
        // SAFETY: Queries the size of a valid handle.
        let size = unsafe { GlobalSize(self.0) }.min(limit);
        // SAFETY: The handle is valid.
        let pointer = unsafe { GlobalLock(self.0) };
        if pointer.is_null() {
            return Vec::new();
        }
        // SAFETY: The locked block holds at least `size` bytes.
        let bytes = unsafe { core::slice::from_raw_parts(pointer.cast::<u8>(), size) }.to_vec();
        // SAFETY: Balances the lock above.
        let _ = unsafe { GlobalUnlock(self.0) };
        bytes
    }
}

impl Drop for GlobalMemory {
    fn drop(&mut self) {
        // SAFETY: The handle is owned and freed once.
        if unsafe { GlobalFree(Some(self.0)) }.is_err() {
            warn!("Failed to free TWAIN global memory");
        }
    }
}

struct Library {
    module: HMODULE,
    entry: DsmEntry,
}

impl Library {
    fn load() -> Option<Self> {
        // SAFETY: Loads the DLL from System32 only, so that no other directory can plant it.
        let module = unsafe { LoadLibraryExW(w!("TWAINDSM.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
        // SAFETY: Looks up an export of the loaded module.
        let Some(entry) = (unsafe { GetProcAddress(module, s!("DSM_Entry")) }) else {
            // SAFETY: The module was loaded above and is released once.
            let _ = unsafe { FreeLibrary(module) };
            return None;
        };
        // SAFETY: `DSM_Entry` has this signature in TWAIN 2 (`twain.h`).
        let entry = unsafe { core::mem::transmute::<unsafe extern "system" fn() -> isize, DsmEntry>(entry) };
        Some(Self { module, entry })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: The module is owned and released once, after the data source manager closed.
        let _ = unsafe { FreeLibrary(self.module) };
    }
}

/// The open data source manager, with the selected scanner and the open source.
struct Session {
    library: Library,
    app: Box<IdentityBuffer>,
    window: HiddenWindow,
    selected: Option<Box<IdentityBuffer>>,
    /// The open data source; its identity is the one the data source manager filled in.
    source: Option<Box<IdentityBuffer>>,
}

impl Session {
    fn open(scanner: Option<&str>) -> Option<Self> {
        let library = Library::load()?;
        let window = match HiddenWindow::new() {
            Ok(window) => window,
            Err(error) => {
                warn!(%error, "Failed to create the TWAIN window");
                return None;
            }
        };
        let mut session = Self {
            library,
            app: IdentityBuffer::from_identity(&application_identity()),
            window,
            selected: None,
            source: None,
        };
        let mut parent = DataBuffer::zeroed(POINTER_SIZE);
        parent.write_pointer(0, session.window.handle().0.expose_provenance());
        let return_code = session.entry(
            core::ptr::null_mut(),
            DG_CONTROL,
            DAT_PARENT,
            MSG_OPENDSM,
            parent.as_ptr(),
        );
        if return_code != TWRC_SUCCESS {
            warn!(return_code, "Failed to open the TWAIN data source manager");
            return None;
        }
        session.selected = session.select(scanner);
        match &session.selected {
            Some(selected) => {
                let identity = selected.identity();
                info!(
                    manufacturer = %crate::ansi::decode(identity.manufacturer.text()),
                    product = %crate::ansi::decode(identity.product_name.text()),
                    "Redirecting a TWAIN scanner"
                );
            }
            None => warn!("No TWAIN scanner is available"),
        }
        Some(session)
    }

    fn entry(
        &mut self,
        destination: *mut c_void,
        data_group: u32,
        data_argument_type: u16,
        message: u16,
        data: *mut c_void,
    ) -> u16 {
        let app = self.app.as_ptr();
        // SAFETY: The identities and `data` point to live structures of the layout the triplet requires.
        unsafe { (self.library.entry)(app, destination, data_group, data_argument_type, message, data) }
    }

    /// Picks the source whose product name is `scanner`, or the default source.
    fn select(&mut self, scanner: Option<&str>) -> Option<Box<IdentityBuffer>> {
        if let Some(scanner) = scanner {
            let mut candidate = IdentityBuffer::from_identity(&Identity::default());
            let mut message = MSG_GETFIRST;
            while self.entry(
                core::ptr::null_mut(),
                DG_CONTROL,
                DAT_IDENTITY,
                message,
                candidate.as_ptr(),
            ) == TWRC_SUCCESS
            {
                let name = candidate.identity().product_name;
                if crate::ansi::decode(name.text()).eq_ignore_ascii_case(scanner) {
                    return Some(candidate);
                }
                message = MSG_GETNEXT;
            }
            warn!(
                scanner,
                "The configured TWAIN scanner is not available; using the default source"
            );
        }
        let mut default = IdentityBuffer::from_identity(&Identity::default());
        (self.entry(
            core::ptr::null_mut(),
            DG_CONTROL,
            DAT_IDENTITY,
            MSG_GETDEFAULT,
            default.as_ptr(),
        ) == TWRC_SUCCESS)
            .then_some(default)
    }

    /// The destination of a request: the open source, or the selected scanner.
    fn destination(&mut self) -> Option<*mut c_void> {
        match (&mut self.source, &mut self.selected) {
            (Some(source), _) => Some(source.as_ptr()),
            (None, Some(selected)) => Some(selected.as_ptr()),
            (None, None) => None,
        }
    }

    /// Routes `message` through the open source; returns the message the source posted, if any.
    fn process_event(&mut self, message: &windows::Win32::UI::WindowsAndMessaging::MSG) -> Option<u16> {
        let source = self.source.as_mut()?.as_ptr();
        // TW_EVENT: pEvent, then TWMessage.
        let mut event = DataBuffer::zeroed(POINTER_SIZE + 2 /* TWMessage */);
        event.write_pointer(0, core::ptr::from_ref(message).expose_provenance());
        if self.entry(source, DG_CONTROL, DAT_EVENT, MSG_PROCESSEVENT, event.as_ptr()) != TWRC_DSEVENT {
            return None;
        }
        let bytes = event.bytes();
        Some(u16::from_le_bytes([bytes[POINTER_SIZE], bytes[POINTER_SIZE + 1]]))
    }

    /// Pumps this thread's messages without waiting; returns the first message a source posted.
    fn pump(&mut self) -> Option<u16> {
        while let Some(message) = next_message() {
            match self.process_event(&message) {
                Some(posted) => return Some(posted),
                None => dispatch(&message),
            }
        }
        None
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut source) = self.source.take() {
            let mut interface = DataBuffer::zeroed(2 /* ShowUI */ + 2 /* ModalUI */ + POINTER_SIZE /* hParent */);
            let source_ptr = source.as_ptr();
            self.entry(
                source_ptr,
                DG_CONTROL,
                Operation::UserInterface.data_argument_type(),
                MSG_DISABLEDS,
                interface.as_ptr(),
            );
            self.entry(core::ptr::null_mut(), DG_CONTROL, DAT_IDENTITY, MSG_CLOSEDS, source_ptr);
        }
        let mut parent = DataBuffer::zeroed(POINTER_SIZE);
        parent.write_pointer(0, self.window.handle().0.expose_provenance());
        self.entry(
            core::ptr::null_mut(),
            DG_CONTROL,
            DAT_PARENT,
            MSG_CLOSEDSM,
            parent.as_ptr(),
        );
    }
}

/// The identity this client presents to the data source manager.
fn application_identity() -> Identity {
    Identity {
        id: 0,
        version: Version {
            major_num: 1,
            minor_num: 0,
            language: 13, // TWLG_ENGLISH_USA
            country: 1,   // TWCY_USA
            info: TwStr::new(b"1.0"),
        },
        protocol_major: 1,
        protocol_minor: 9,
        supported_groups: DG_CONTROL | DG_IMAGE,
        manufacturer: TwStr::new(b"Devolutions"),
        product_family: TwStr::new(b"IronRDP"),
        product_name: TwStr::new(b"IronRDP TWAIN Redirection"),
    }
}

/// Runs requests on `TWAINDSM.dll`.
pub(crate) struct Dsm {
    scanner: Option<String>,
    session: Option<Session>,
    opened: bool,
    files: FileTransfer,
    stop: Arc<StopSignal>,
}

impl Dsm {
    /// Returns whether `TWAINDSM.dll` loads.
    pub(crate) fn available() -> bool {
        Library::load().is_some()
    }

    pub(crate) fn new(scanner: Option<String>, stop: Arc<StopSignal>) -> Self {
        Self {
            scanner,
            session: None,
            opened: false,
            files: FileTransfer::new(),
            stop,
        }
    }

    /// Opens the data source manager on first use.
    fn session(&mut self) -> Option<&mut Session> {
        if !self.opened {
            self.opened = true;
            self.session = Session::open(self.scanner.as_deref());
        }
        self.session.as_mut()
    }

    /// Calls a triplet whose data has the same bytes in memory and on the wire, and answers with those bytes.
    fn plain(&mut self, request: &TwainRequest, size: usize) -> Option<TwainResponse> {
        let operation = request.operation();
        let mut data = DataBuffer::zeroed(size);
        let body = request_body(request);
        let len = body.len().min(size);
        data.bytes_mut()[..len].copy_from_slice(&body[..len]);
        let session = self.session()?;
        let destination = session.destination()?;
        let return_code = session.entry(
            destination,
            operation.data_group(),
            operation.data_argument_type(),
            request.msg,
            data.as_ptr(),
        );
        response_from_body(operation, return_code, data.bytes())
    }

    fn identity(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let zeroed = |return_code| TwainResponse {
            return_code,
            body: ResponseBody::Identity(Identity::default()),
        };
        let session = self.session()?;
        match request.msg {
            MSG_GET => {
                let mut identity = session.selected.as_ref()?.identity();
                identity.supported_groups &= !DF_DS2;
                Some(TwainResponse {
                    return_code: TWRC_SUCCESS,
                    body: ResponseBody::Identity(identity),
                })
            }
            MSG_OPENDS => {
                if let RequestBody::Identity(Some(application)) = &request.body {
                    info!(
                        manufacturer = %crate::ansi::decode(application.manufacturer.text()),
                        product = %crate::ansi::decode(application.product_name.text()),
                        "Remote TWAIN application opens the scanner"
                    );
                }
                // UNTESTED: a second MSG_OPENDS fails without reaching DSM_Entry; no test loads a data source manager.
                if session.source.is_some() {
                    // The client tracks one open source; opening another would leave the first open until the
                    // session ends.
                    warn!("Refusing to open a TWAIN source while one is open");
                    return Some(zeroed(TWRC_FAILURE));
                }
                let mut source = session.selected.clone()?;
                let return_code = session.entry(
                    core::ptr::null_mut(),
                    DG_CONTROL,
                    DAT_IDENTITY,
                    MSG_OPENDS,
                    source.as_ptr(),
                );
                if return_code == TWRC_SUCCESS {
                    session.source = Some(source);
                }
                Some(zeroed(return_code))
            }
            MSG_CLOSEDS => {
                let Some(mut source) = session.source.take() else {
                    return Some(zeroed(TWRC_FAILURE));
                };
                let return_code = session.entry(
                    core::ptr::null_mut(),
                    DG_CONTROL,
                    DAT_IDENTITY,
                    MSG_CLOSEDS,
                    source.as_ptr(),
                );
                if return_code != TWRC_SUCCESS {
                    session.source = Some(source);
                }
                Some(zeroed(return_code))
            }
            _ => None,
        }
    }

    fn capability(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let RequestBody::Capability(capability) = &request.body else {
            return None;
        };
        let container = match container_to_native(capability) {
            Some(bytes) => Some(GlobalMemory::from_bytes(&bytes)?),
            None => None,
        };
        let mut data = DataBuffer::zeroed(2 /* Cap */ + 2 /* ConType */ + POINTER_SIZE /* hContainer */);
        data.bytes_mut()[..2].copy_from_slice(&capability.cap.to_le_bytes());
        data.bytes_mut()[2..4].copy_from_slice(&capability.container.con_type().to_le_bytes());
        data.write_pointer(4, container.as_ref().map_or(0, GlobalMemory::handle));
        let session = self.session()?;
        let destination = session.destination()?;
        let return_code = session.entry(
            destination,
            DG_CONTROL,
            Operation::Capability.data_argument_type(),
            request.msg,
            data.as_ptr(),
        );

        let bytes = data.bytes();
        let cap = u16::from_le_bytes([bytes[0], bytes[1]]);
        let con_type = u16::from_le_bytes([bytes[2], bytes[3]]);
        let handle = data.read_pointer(4);
        let returned = GlobalMemory::read_returned(handle, container.as_ref(), usize::MAX);
        Some(TwainResponse {
            return_code,
            body: ResponseBody::Capability(capability_from_native(cap, con_type, returned.as_deref())),
        })
    }

    fn user_interface(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let RequestBody::UserInterface { show_ui, modal_ui } = request.body else {
            return None;
        };
        let stop = Arc::clone(&self.stop);
        let session = self.session()?;
        // TW_USERINTERFACE: ShowUI, ModalUI, hParent; the client's own window parents the source's dialogs.
        let mut data = DataBuffer::zeroed(2 /* ShowUI */ + 2 /* ModalUI */ + POINTER_SIZE /* hParent */);
        data.bytes_mut()[..2].copy_from_slice(&show_ui.to_le_bytes());
        data.bytes_mut()[2..4].copy_from_slice(&modal_ui.to_le_bytes());
        data.write_pointer(4, session.window.handle().0.expose_provenance());
        let destination = session.destination()?;
        let mut return_code = session.entry(
            destination,
            DG_CONTROL,
            Operation::UserInterface.data_argument_type(),
            request.msg,
            data.as_ptr(),
        );
        if request.msg == MSG_ENABLEDS && return_code == TWRC_SUCCESS {
            // UNTESTED: the wait for the posted message runs against a real data source only; check with a scanner when
            // changing the event loop.
            debug!("Waiting for the TWAIN source to post a message");
            return_code = loop {
                if stop.is_requested() {
                    break TWRC_SUCCESS;
                }
                match session.pump() {
                    Some(posted @ (MSG_XFERREADY | MSG_CLOSEDSREQ | MSG_CLOSEDSOK)) => break posted,
                    Some(posted) => debug!(posted, "Ignoring a TWAIN source message"),
                    None => wait_for_message(50),
                }
            };
        }
        Some(TwainResponse {
            return_code,
            body: ResponseBody::UserInterface,
        })
    }

    fn custom_data(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let RequestBody::CustomDsData(bytes) = &request.body else {
            return None;
        };
        let supplied = if request.msg == MSG_SET {
            Some(GlobalMemory::from_bytes(bytes)?)
        } else {
            None
        };
        let mut data = DataBuffer::zeroed(4 /* InfoLength */ + POINTER_SIZE /* hData */);
        data.bytes_mut()[..4].copy_from_slice(&u32::try_from(bytes.len()).ok()?.to_le_bytes());
        data.write_pointer(4, supplied.as_ref().map_or(0, GlobalMemory::handle));
        let session = self.session()?;
        let destination = session.destination()?;
        let return_code = session.entry(
            destination,
            DG_CONTROL,
            Operation::CustomDsData.data_argument_type(),
            request.msg,
            data.as_ptr(),
        );
        let info_length = usize::try_from(u32::from_le_bytes(data.bytes()[..4].try_into().ok()?)).ok()?;
        let handle = data.read_pointer(4);
        let returned = GlobalMemory::read_returned(handle, supplied.as_ref(), info_length);
        Some(TwainResponse {
            return_code,
            body: ResponseBody::CustomDsData(returned.unwrap_or_default()),
        })
    }

    fn image_info(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let mut data = DataBuffer::zeroed(IMAGE_INFO_SIZE);
        let session = self.session()?;
        let destination = session.destination()?;
        let return_code = session.entry(
            destination,
            DG_IMAGE,
            Operation::ImageInfo.data_argument_type(),
            request.msg,
            data.as_ptr(),
        );
        response_from_body(Operation::ImageInfo, return_code, &image_info_to_wire(data.bytes())?)
    }

    fn native_transfer(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let mut data = DataBuffer::zeroed(POINTER_SIZE);
        let session = self.session()?;
        let destination = session.destination()?;
        let return_code = session.entry(
            destination,
            DG_IMAGE,
            Operation::ImageNativeXfer.data_argument_type(),
            request.msg,
            data.as_ptr(),
        );
        // The source hands over a global memory DIB, which the client frees once copied.
        let dib = GlobalMemory::adopt(data.read_pointer(0)).map(|dib| dib.read(usize::MAX));
        let dib = match dib {
            Some(dib) if return_code == TWRC_XFERDONE => {
                let len = packed_dib_len(&dib).unwrap_or(dib.len());
                dib[..len].to_vec()
            }
            _ => Vec::new(),
        };
        Some(TwainResponse {
            return_code,
            body: ResponseBody::ImageNativeXfer(dib),
        })
    }

    fn memory_transfer(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let RequestBody::ImageMemXfer(xfer) = request.body else {
            return None;
        };
        if MAX_MEMORY_TRANSFER < xfer.memory_length {
            warn!(
                length = xfer.memory_length,
                "Refusing an oversized TWAIN memory transfer"
            );
            return Some(TwainResponse::failure(Operation::ImageMemXfer));
        }
        let mut buffer = vec![0u8; usize::try_from(xfer.memory_length).ok()?];
        // TW_IMAGEMEMXFER: the fields of the wire structure up to Memory.Length, then Memory.TheMem.
        let wire = request_body(request);
        let fields = wire.len();
        let mut data = DataBuffer::zeroed(fields + POINTER_SIZE /* Memory.TheMem */);
        data.bytes_mut()[..fields].copy_from_slice(&wire);
        let flags_offset = fields - 8 /* Memory.Flags, Memory.Length */;
        data.bytes_mut()[flags_offset..flags_offset + 4].copy_from_slice(&TWMF_APPOWNS_POINTER.to_le_bytes());
        data.write_pointer(fields, buffer.as_mut_ptr().expose_provenance());
        let session = self.session()?;
        let destination = session.destination()?;
        let return_code = session.entry(
            destination,
            DG_IMAGE,
            Operation::ImageMemXfer.data_argument_type(),
            request.msg,
            data.as_ptr(),
        );
        // The response keeps the server's memory flags and length, and carries the whole buffer.
        let mut body = data.bytes()[..fields].to_vec();
        body[flags_offset..].copy_from_slice(&wire[flags_offset..]);
        body.extend_from_slice(&buffer);
        response_from_body(Operation::ImageMemXfer, return_code, &body)
    }

    fn setup_file_transfer(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let RequestBody::SetupFileXfer(setup) = request.body else {
            return None;
        };
        if request.msg != MSG_SET {
            return self.plain(request, request_body(request).len());
        }
        // The source writes a fresh local file; the server's own file name stays on the server.
        let local = match self.files.set_up(&std::env::temp_dir(), setup.format) {
            Ok(path) => path.to_owned(),
            Err(error) => {
                warn!(%error, "Failed to create a TWAIN transfer file");
                return Some(TwainResponse::failure(Operation::SetupFileXfer));
            }
        };
        // TW_STR255 holds the path in the ANSI code page, with its NUL.
        let Some(local_name) = crate::ansi::encode(local.as_os_str()).filter(|name| name.len() < 255) else {
            warn!("The TWAIN transfer file path is not representable");
            self.files.discard();
            return Some(TwainResponse::failure(Operation::SetupFileXfer));
        };
        let mut local_setup = setup;
        local_setup.file_name = TwStr::new(&local_name);
        let local_request = TwainRequest {
            msg: request.msg,
            body: RequestBody::SetupFileXfer(local_setup),
        };
        let response = self.plain(&local_request, request_body(&local_request).len())?;
        Some(TwainResponse {
            return_code: response.return_code,
            body: ResponseBody::SetupFileXfer(setup),
        })
    }

    fn file_transfer(&mut self, request: &TwainRequest) -> Option<TwainResponse> {
        let RequestBody::ImageFileXfer { offset } = request.body else {
            return None;
        };
        let msg = request.msg;
        let mut files = core::mem::take(&mut self.files);
        let session = self.session();
        let response = files.request(offset, || match session {
            Some(session) => match session.destination() {
                Some(destination) => session.entry(
                    destination,
                    DG_IMAGE,
                    Operation::ImageFileXfer.data_argument_type(),
                    msg,
                    core::ptr::null_mut(),
                ),
                None => TWRC_FAILURE,
            },
            None => TWRC_FAILURE,
        });
        self.files = files;
        Some(response)
    }
}

impl Backend for Dsm {
    fn run(&mut self, request: TwainRequest) -> Option<TwainResponse> {
        let operation = request.operation();
        let response = match operation {
            // The Windows client answers no other identity message.
            Operation::Identity if !matches!(request.msg, MSG_GET | MSG_OPENDS | MSG_CLOSEDS) => return None,
            Operation::Identity => self.identity(&request),
            Operation::Capability => self.capability(&request),
            Operation::UserInterface => self.user_interface(&request),
            Operation::SetupMemXfer => self.plain(
                &request,
                4 /* MinBufSize */ + 4 /* MaxBufSize */ + 4, /* Preferred */
            ),
            Operation::Status => self.plain(&request, 2 /* ConditionCode */ + 2 /* Data */),
            Operation::PendingXfers => self.plain(&request, 2 /* Count */ + 4 /* EOJ */),
            Operation::XferGroup => self.plain(&request, 4 /* DG */),
            Operation::CustomDsData => self.custom_data(&request),
            Operation::ImageInfo => self.image_info(&request),
            Operation::ImageNativeXfer => self.native_transfer(&request),
            Operation::ImageMemXfer => self.memory_transfer(&request),
            Operation::ImageLayout => self.plain(&request, request_body(&request).len()),
            Operation::SetupFileXfer => self.setup_file_transfer(&request),
            Operation::ImageFileXfer => self.file_transfer(&request),
        };
        // Without a data source manager or a destination, the Windows client answers with a failure and zeroed data.
        Some(response.unwrap_or_else(|| TwainResponse::failure(operation)))
    }

    fn idle(&mut self) {
        if let Some(session) = self.session.as_mut()
            && let Some(posted) = session.pump()
        {
            debug!(posted, "Ignoring a TWAIN source message posted between requests");
        }
    }
}
