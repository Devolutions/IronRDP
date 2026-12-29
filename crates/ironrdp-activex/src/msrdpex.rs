//! Public MsRdpEx host interfaces and desktop capture.

#![allow(non_camel_case_types, non_snake_case)]
#![expect(
    clippy::transmute_ptr_to_ptr,
    reason = "the interface macro generates vtable casts for the published C++ signatures"
)]

use std::thread::ThreadId;

use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx, GetIconInfo, HCURSOR, HICON, ICONINFO};
use windows_core::interface;

use super::*;

// UNTESTED: Rust callers share these declarations and cannot detect a shifted C++ vtable.
// Check the slots, __stdcall and bool/void returns with a native caller built against
// Devolutions/MsRdpEx@2f573d3b00e9:include/MsRdpEx/RdpInstance.h, especially on x86.
#[interface("94CDA65A-EFDF-4453-B8B2-2493A12D31C7")]
pub(super) unsafe trait IMsRdpExInstance: IUnknown {
    pub(super) fn GetSessionId(&self, id: *mut GUID) -> Result<()>;
    pub(super) fn GetRdpClient(&self, out: InterfaceOut) -> Result<()>;
    pub(super) fn GetOutputMirrorObject(&self, out: InterfaceOut) -> Result<()>;
    pub(super) fn SetOutputMirrorObject(&self, object: *mut c_void) -> Result<()>;
    pub(super) fn GetOutputMirrorEnabled(&self, out: *mut bool) -> Result<()>;
    pub(super) fn SetOutputMirrorEnabled(&self, enabled: bool) -> Result<()>;
    pub(super) fn GetVideoRecordingEnabled(&self, out: *mut bool) -> Result<()>;
    pub(super) fn SetVideoRecordingEnabled(&self, enabled: bool) -> Result<()>;
    pub(super) fn GetDumpBitmapUpdates(&self, out: *mut bool) -> Result<()>;
    pub(super) fn SetDumpBitmapUpdates(&self, enabled: bool) -> Result<()>;
    pub(super) fn GetCorePropsRawPtr(&self, out: InterfaceOut) -> Result<()>;
    pub(super) fn SetCorePropsRawPtr(&self, object: *mut c_void) -> Result<()>;
    pub(super) fn AttachInputWindow(&self, window: HWND, data: *mut c_void) -> Result<()>;
    pub(super) fn GetInputWindow(&self, window: *mut HWND) -> Result<()>;
    pub(super) fn AttachOutputWindow(&self, window: HWND, data: *mut c_void) -> Result<()>;
    pub(super) fn GetOutputWindow(&self, window: *mut HWND) -> Result<()>;
    pub(super) fn AttachTscShellContainerWindow(&self, window: HWND) -> Result<()>;
    pub(super) fn GetTscShellContainerWindow(&self, window: *mut HWND) -> Result<()>;
    pub(super) fn AttachExtendedSettings(&self, settings: *mut c_void) -> Result<()>;
    pub(super) fn GetExtendedSettings(&self, out: InterfaceOut) -> bool;
    pub(super) fn GetShadowBitmap(
        &self,
        dc: *mut HDC,
        bitmap: *mut HBITMAP,
        data: *mut *mut u8,
        width: *mut u32,
        height: *mut u32,
        step: *mut u32,
    ) -> bool;
    pub(super) fn LockShadowBitmap(&self);
    pub(super) fn UnlockShadowBitmap(&self);
    pub(super) fn GetLastMousePosition(&self, x: *mut i32, y: *mut i32);
    pub(super) fn SetLastMousePosition(&self, x: i32, y: i32);
    pub(super) fn GetWTSPluginObject(&self, out: InterfaceOut) -> Result<()>;
    pub(super) fn SetWTSPluginObject(&self, object: *mut c_void) -> Result<()>;
    pub(super) fn SetCursor(&self, cursor: HCURSOR);
    pub(super) fn UpdateCursorPosition(&self, x: i32, y: i32);
    pub(super) fn HideCursor(&self);
    pub(super) fn DumpFrameWithCursor(&self);
}

#[interface("6B1E2C7A-9F4D-4B8E-A3C5-2D7F0E91B4A6")]
pub(super) unsafe trait IMsRdpExFrameSource: IUnknown {
    pub(super) fn GetFrameVersion(&self) -> u32;
}

#[derive(Default)]
pub(super) struct Capture {
    id: std::cell::OnceCell<GUID>,
    position: Cell<(i32, i32)>,
    mirror: Cell<bool>,
    shadow: Mutex<Shadow>,
    recorder: RefCell<recording::Recorder>,
    wts_plugin: RefCell<Option<IUnknown>>,
}

#[derive(Default)]
struct Shadow {
    /// INVARIANT: Only the apartment creates, writes or drops a DIB, and never while its slot is leased.
    bitmaps: [Option<PresentationBackbuffer>; 2],
    /// INVARIANT: The current slot is 0 or 1 and contains the last committed frame, if any.
    current: usize,
    version: u32,
    /// INVARIANT: A reader pins its slot across COM calls, beyond the lifetime of the mutex guard.
    reader: Option<ShadowReader>,
}

struct ShadowReader {
    owner: ThreadId,
    slot: usize,
    version: u32,
    /// INVARIANT: Only the owner's final matching unlock releases the slot, as with a Win32 critical section.
    depth: usize,
}

impl Shadow {
    fn writable_slot(&self) -> usize {
        self.reader.as_ref().map_or(self.current, |reader| reader.slot ^ 1)
    }

    fn clear(&mut self) {
        if self.reader.is_some() {
            self.current = self.writable_slot();
            self.bitmaps[self.current] = None;
        } else {
            self.bitmaps = [None, None];
        }
    }
}

impl Capture {
    pub(super) fn id(&self) -> Result<GUID> {
        if let Some(id) = self.id.get() {
            return Ok(*id);
        }
        let id = GUID::new()?;
        Ok(*self.id.get_or_init(|| id))
    }

    pub(super) fn wts_plugin_raw(&self) -> Option<*mut c_void> {
        self.wts_plugin.borrow().as_ref().map(IUnknown::as_raw)
    }

    fn shadow(&self) -> std::sync::MutexGuard<'_, Shadow> {
        self.shadow.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn clear_frame(&self) {
        self.position.set((0, 0));
        self.shadow().clear();
    }

    pub(super) fn end_session(&self) {
        self.mirror.set(false);
        if let Err(error) = self.recorder.borrow_mut().end_session() {
            tracing::error!(error = error.code().0, "Unable to finalize ActiveX recording");
        }
    }
}

impl IMsRdpExFrameSource_Impl for Control_Impl {
    unsafe fn GetFrameVersion(&self) -> u32 {
        let shadow = self.capture.shadow();
        match &shadow.reader {
            Some(reader) if reader.owner == std::thread::current().id() => reader.version,
            _ => shadow.version,
        }
    }
}

impl IMsRdpExInstance_Impl for Control_Impl {
    unsafe fn GetSessionId(&self, id: *mut GUID) -> Result<()> {
        write_out(id, self.capture.id()?)
    }

    unsafe fn GetRdpClient(&self, out: InterfaceOut) -> Result<()> {
        if out.is_null() {
            return Err(Error::from_hresult(E_POINTER));
        }
        let owner: IUnknown = self.to_interface();
        write_out(out, owner.into_raw())
    }

    unsafe fn GetOutputMirrorObject(&self, out: InterfaceOut) -> Result<()> {
        write_out(out, ptr::null_mut())?;
        unsupported()
    }

    unsafe fn SetOutputMirrorObject(&self, _object: *mut c_void) -> Result<()> {
        unsupported()
    }

    unsafe fn GetOutputMirrorEnabled(&self, out: *mut bool) -> Result<()> {
        write_out(out, CaptureFlag::Mirror.get(&self.capture))
    }

    unsafe fn SetOutputMirrorEnabled(&self, enabled: bool) -> Result<()> {
        set_capture_flag(self, CaptureFlag::Mirror, enabled)
    }

    unsafe fn GetVideoRecordingEnabled(&self, out: *mut bool) -> Result<()> {
        write_out(out, CaptureFlag::Video.get(&self.capture))
    }

    unsafe fn SetVideoRecordingEnabled(&self, enabled: bool) -> Result<()> {
        set_capture_flag(self, CaptureFlag::Video, enabled)
    }

    unsafe fn GetDumpBitmapUpdates(&self, out: *mut bool) -> Result<()> {
        write_out(out, CaptureFlag::Dump.get(&self.capture))
    }

    unsafe fn SetDumpBitmapUpdates(&self, enabled: bool) -> Result<()> {
        set_capture_flag(self, CaptureFlag::Dump, enabled)
    }

    unsafe fn GetCorePropsRawPtr(&self, out: InterfaceOut) -> Result<()> {
        write_out(out, ptr::null_mut())?;
        unsupported()
    }

    unsafe fn SetCorePropsRawPtr(&self, _object: *mut c_void) -> Result<()> {
        unsupported()
    }

    unsafe fn AttachInputWindow(&self, _window: HWND, _data: *mut c_void) -> Result<()> {
        unsupported()
    }

    unsafe fn GetInputWindow(&self, window: *mut HWND) -> Result<()> {
        write_out(window, self.activex_window.get())
    }

    unsafe fn AttachOutputWindow(&self, _window: HWND, _data: *mut c_void) -> Result<()> {
        unsupported()
    }

    unsafe fn GetOutputWindow(&self, window: *mut HWND) -> Result<()> {
        write_out(window, self.activex_window.get())
    }

    unsafe fn AttachTscShellContainerWindow(&self, _window: HWND) -> Result<()> {
        unsupported()
    }

    unsafe fn GetTscShellContainerWindow(&self, window: *mut HWND) -> Result<()> {
        let container = self.fullscreen_container_window.get();
        let hwnd = if !container.0.is_null() {
            container
        } else {
            self.native_mstsc_shell_window().unwrap_or_default()
        };
        write_out(window, hwnd)
    }

    unsafe fn AttachExtendedSettings(&self, _settings: *mut c_void) -> Result<()> {
        unsupported()
    }

    unsafe fn GetExtendedSettings(&self, out: InterfaceOut) -> bool {
        if out.is_null() {
            return false;
        }
        let settings: IMsRdpExtendedSettings = self.to_interface();
        write_out(out, settings.into_raw()).is_ok()
    }

    unsafe fn GetShadowBitmap(
        &self,
        dc: *mut HDC,
        bitmap: *mut HBITMAP,
        data: *mut *mut u8,
        width: *mut u32,
        height: *mut u32,
        step: *mut u32,
    ) -> bool {
        let shadow = self.capture.shadow();
        let slot = match &shadow.reader {
            Some(reader) if reader.owner == std::thread::current().id() => reader.slot,
            Some(_) => return false,
            None => shadow.current,
        };
        let Some(dib) = &shadow.bitmaps[slot] else {
            return false;
        };
        let _ = write_out(dc, dib.device_context);
        let _ = write_out(bitmap, dib.bitmap);
        let _ = write_out(data, dib.pixels.cast());
        let _ = write_out(width, dib.width as u32);
        let _ = write_out(height, dib.height as u32);
        let _ = write_out(step, dib.width as u32 * 4);
        true
    }

    unsafe fn LockShadowBitmap(&self) {
        let mut state = self.capture.shadow();
        let owner = std::thread::current().id();
        match &mut state.reader {
            Some(reader) if reader.owner == owner => reader.depth += 1,
            Some(_) => tracing::warn!("ActiveX shadow bitmap already has a reader"),
            None => {
                state.reader = Some(ShadowReader {
                    owner,
                    slot: state.current,
                    version: state.version,
                    depth: 1,
                });
            }
        }
    }

    unsafe fn UnlockShadowBitmap(&self) {
        let mut state = self.capture.shadow();
        let Some(reader) = state.reader.as_mut().filter(|r| r.owner == std::thread::current().id()) else {
            tracing::warn!("ActiveX shadow bitmap unlock without a matching lock on this thread");
            return;
        };
        reader.depth -= 1;
        if reader.depth == 0 {
            state.reader = None;
        }
    }

    unsafe fn GetLastMousePosition(&self, x: *mut i32, y: *mut i32) {
        let position = self.capture.position.get();
        let _ = write_out(x, position.0);
        let _ = write_out(y, position.1);
    }

    unsafe fn SetLastMousePosition(&self, x: i32, y: i32) {
        update_capture_position(self, x, y);
    }

    unsafe fn GetWTSPluginObject(&self, out: InterfaceOut) -> Result<()> {
        // Matches MsRdpEx CMsRdpExInstance::GetWTSPluginObject, which returns a borrowed pointer.
        write_out(out, self.capture.wts_plugin_raw().unwrap_or(ptr::null_mut()))
    }

    unsafe fn SetWTSPluginObject(&self, object: *mut c_void) -> Result<()> {
        // Matches MsRdpEx CMsRdpExInstance::SetWTSPluginObject: on S_OK, the control takes ownership
        // of the caller's COM reference and releases any replaced plugin outside the borrow.
        let replacement = if object.is_null() {
            None
        } else {
            Some(unsafe { IUnknown::from_raw(object) })
        };
        let previous = self.capture.wts_plugin.replace(replacement);
        drop(previous);
        Ok(())
    }

    // Cursor shape and visibility come from the RDP pointer stream, not host window hooks.
    unsafe fn SetCursor(&self, _cursor: HCURSOR) {}
    unsafe fn UpdateCursorPosition(&self, x: i32, y: i32) {
        update_capture_position(self, x, y);
    }
    unsafe fn HideCursor(&self) {}
    unsafe fn DumpFrameWithCursor(&self) {
        capture_frame(self, true, None);
    }
}

pub(super) const JIGGLER_TIMER: usize = 4301;

pub(super) fn start_jiggler(control: &Control) {
    let window = control.dispatcher.get();
    let settings = control.compatibility.borrow();
    if settings.extended.mouse_jiggler
        && !window.0.is_null()
        && unsafe {
            SetTimer(
                Some(window),
                JIGGLER_TIMER,
                settings.extended.jiggler_seconds * 1000,
                None,
            )
        } == 0
    {
        tracing::error!("Unable to start the ActiveX mouse jiggler");
    }
}

pub(super) fn stop_jiggler(control: &Control) {
    let window = control.dispatcher.get();
    if !window.0.is_null() {
        let _ = unsafe { KillTimer(Some(window), JIGGLER_TIMER) };
    }
}

pub(super) fn jiggle(control: &Control) {
    let settings = control.compatibility.borrow();
    if control.state.get() != ConnectionState::Connected || !settings.extended.mouse_jiggler {
        return;
    }
    if settings.extended.jiggler_method == 1 {
        let f15 = Scancode::from_u8(false, 0x66);
        if !control.input_database.borrow().is_key_pressed(f15) {
            control.apply_input([Operation::KeyPressed(f15), Operation::KeyReleased(f15)]);
        }
    } else {
        let old = control.input_database.borrow().mouse_position();
        let adjacent = MousePosition {
            x: old.x ^ 1,
            y: old.y ^ 1,
        };
        control.apply_input([Operation::MouseMove(adjacent), Operation::MouseMove(old)]);
    }
}

pub(super) fn update_capture_position(control: &Control, x: i32, y: i32) {
    if control.capture.position.replace((x, y)) != (x, y) {
        capture_frame(control, true, None);
    }
}

/// Captures the presentation surface into the shadow bitmap and active recorder/dumper.
///
/// Cursor-only captures and initial snapshots pass `update_region = None`, recording full-frame
/// `0x0|WxH` bounds as the intentional convention because cursor compositing redraws over the
/// shadow DIB without tracking the prior cursor rectangle across moves.
pub(super) fn capture_frame(control: &Control, cursor_only: bool, update_region: Option<InclusiveRectangle>) {
    if !control.capture.mirror.get() || (cursor_only && !control.capture.recorder.borrow().settings.cursor) {
        return;
    }
    if let Err(error) = copy_shadow(control, update_region) {
        tracing::error!(error = error.code().0, "ActiveX output capture failed");
        control.capture.recorder.borrow_mut().fail(error.code());
    }
}

fn copy_shadow(control: &Control, update_region: Option<InclusiveRectangle>) -> Result<()> {
    let surface = control.presentation_surface.borrow();
    let Some(surface) = surface.as_ref() else { return Ok(()) };
    let (width, height) = (i32::from(surface.width), i32::from(surface.height));
    let shadow = &mut *control.capture.shadow();
    let slot = shadow.writable_slot();
    let bitmap = &mut shadow.bitmaps[slot];
    if !bitmap.as_ref().is_some_and(|dib| dib.matches_extent(width, height)) {
        *bitmap = Some(PresentationBackbuffer::new(width, height)?);
    }
    let dib = bitmap.as_ref().ok_or_else(|| Error::from_hresult(E_FAIL))?;
    let count = usize::from(surface.width)
        .checked_mul(usize::from(surface.height))
        .filter(|count| *count <= isize::MAX as usize / 4)
        .ok_or_else(|| Error::from_hresult(E_OUTOFMEMORY))?;
    // Both DIBs have the same extent and are owned by the apartment.
    unsafe { ptr::copy_nonoverlapping(surface.pixels, dib.pixels, count) };
    let mut recorder = control.capture.recorder.borrow_mut();
    if recorder.settings.cursor
        && let Some(cursor) = control.pointer.borrow().handle()?
    {
        draw_cursor(dib, cursor, control.capture.position.get())?;
    }
    shadow.current = slot;
    shadow.version = shadow.version.wrapping_add(1);
    if recorder.settings.video || recorder.settings.dump {
        let pixels = unsafe { slice::from_raw_parts(dib.pixels.cast::<u8>(), count * 4) };
        recorder.submit(
            control.capture.id()?,
            surface.width,
            surface.height,
            update_region,
            pixels,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureFlag {
    Mirror,
    Video,
    Dump,
    Cursor,
}

impl CaptureFlag {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "outputmirrorenabled" => Some(Self::Mirror),
            "videorecordingenabled" => Some(Self::Video),
            "dumpbitmapupdates" => Some(Self::Dump),
            "videorecordingcursor" => Some(Self::Cursor),
            _ => None,
        }
    }

    fn get(self, capture: &Capture) -> bool {
        let recorder = capture.recorder.borrow();
        match self {
            Self::Mirror => capture.mirror.get(),
            Self::Video => recorder.settings.video && recorder.error().is_ok(),
            Self::Dump => recorder.settings.dump && recorder.error().is_ok(),
            Self::Cursor => recorder.settings.cursor,
        }
    }
}

fn set_capture_flag(control: &Control, flag: CaptureFlag, enabled: bool) -> Result<()> {
    let capture = &control.capture;
    let mut recorder = capture.recorder.borrow_mut();
    match flag {
        CaptureFlag::Mirror => {
            if !enabled && (recorder.settings.video || recorder.settings.dump) {
                return Err(Error::from_hresult(E_UNEXPECTED));
            }
            capture.mirror.set(enabled);
        }
        CaptureFlag::Video | CaptureFlag::Dump => {
            recorder.set_output(flag == CaptureFlag::Video, enabled)?;
            if enabled {
                capture.mirror.set(true);
            }
        }
        CaptureFlag::Cursor => recorder.settings.cursor = enabled,
    }
    drop(recorder);
    if !capture.mirror.get() {
        capture.shadow().clear();
    } else if enabled || flag == CaptureFlag::Cursor {
        if let Err(error) = copy_shadow(control, None) {
            capture.recorder.borrow_mut().fail(error.code());
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn set_encoder_recording(control: &Control, recording_path: Option<&str>, enabled: bool) -> Result<()> {
    if enabled && let Some(path) = recording_path.filter(|path| !path.trim().is_empty()) {
        let mut value = variant_bstr(path.to_owned());
        let result = control.capture.recorder.borrow_mut().configure("recordingpath", &value);
        free_owned_bstr_variant(&mut value);
        result?;
    }
    set_capture_flag(control, CaptureFlag::Video, enabled)
}

pub(super) fn put_capture_property(control: &Control, name: &str, value: *mut VARIANT) -> Option<Result<()>> {
    let name = name.to_ascii_lowercase();
    let flag = CaptureFlag::from_name(&name);
    if flag.is_none()
        && !matches!(
            name.as_str(),
            "videorecordingquality"
                | "videorecordingframerate"
                | "recordingpath"
                | "recordingpipename"
                | "recordingsessionid"
        )
    {
        return None;
    }
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Some(Err(Error::from_hresult(E_POINTER)));
    };
    Some(match flag {
        Some(flag) => variant_bool(value, ptr::null_mut()).and_then(|enabled| set_capture_flag(control, flag, enabled)),
        None => control.capture.recorder.borrow_mut().configure(&name, value),
    })
}

pub(super) fn get_capture_property(control: &Control, name: &str, out: *mut VARIANT) -> Option<Result<()>> {
    let name = name.to_ascii_lowercase();
    if let Some(flag) = CaptureFlag::from_name(&name) {
        return Some(write_out(out, variant_bool_value(flag.get(&control.capture))));
    }
    let recorder = control.capture.recorder.borrow();
    let settings = &recorder.settings;
    let value = match name.as_str() {
        "videorecordingquality" => variant_i32(settings.quality as i32),
        "videorecordingframerate" => variant_i32(settings.fps as i32),
        "recordingpath" => variant_bstr(settings.path.clone()),
        "recordingpipename" => variant_bstr(settings.pipe.clone()),
        "recordingsessionid" => {
            return Some(
                control
                    .capture
                    .id()
                    .and_then(|id| write_out(out, variant_bstr(settings.session_id(id)))),
            );
        }
        "recordingerror" => variant_i32(recorder.error().0),
        _ => return None,
    };
    Some(write_out(out, value))
}

fn draw_cursor(dib: &PresentationBackbuffer, cursor: HCURSOR, (x, y): (i32, i32)) -> Result<()> {
    let icon = HICON(cursor.0);
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(icon, &mut info) }?;
    for bitmap in [info.hbmMask, info.hbmColor] {
        if !bitmap.0.is_null() {
            let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };
        }
    }
    unsafe {
        DrawIconEx(
            dib.device_context,
            x.saturating_sub(info.xHotspot as i32),
            y.saturating_sub(info.yHotspot as i32),
            icon,
            0,
            0,
            0,
            None,
            DI_NORMAL,
        )?;
        GdiFlush().ok()
    }
}
