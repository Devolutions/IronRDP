//! [`PrinterDriverHandler`] backed by the local printer driver.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use ironrdp_rdpexps::driver::PrinterDriverHandler;
use ironrdp_rdpexps::pdu::driver::{
    ConvertDevmodeReply, ConvertDevmodeRequest, DeviceCapabilityReply, DeviceCapabilityRequest,
    DocumentPropertiesReply, DocumentPropertiesRequest, XPSREDIR_PRINTER_PROPERTIES_FLAGS_NO_PERMISSION,
};
use ironrdp_rdpexps::{E_FAIL, E_INVALIDARG, S_OK};
use tracing::{debug, warn};
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::DEVMODEW;
use windows::Win32::Graphics::Printing::PrinterProperties;
use windows::Win32::Storage::Xps::{DeviceCapabilitiesW, PRINTER_DEVICE_CAPABILITIES};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumThreadWindows, GetForegroundWindow, GetWindowThreadProcessId, HCBT_ACTIVATE, HHOOK,
    PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_CBT, WM_CLOSE,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::{
    DM_IN_BUFFER, DM_IN_PROMPT, DM_OUT_BUFFER, E_INVALID_PRINTER_NAME, EasyPrintPrinters, OpenedPrinter, aligned_bytes,
    aligned_copy, devmode_len, hresult,
};

/// `ERROR_INSUFFICIENT_BUFFER`.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
/// `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// `ERROR_ACCESS_DENIED`.
const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_CANCELLED`.
const ERROR_CANCELLED: u32 = 1223;
/// `IDCANCEL`, which `DocumentProperties` returns when the user cancels the dialog.
const IDCANCEL: u32 = 2;

/// Outcome of a properties dialog that an asynchronous request opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertiesDialogOutcome {
    /// The printer properties dialog closed with the `BOOL` result and Win32 error of `PrinterProperties`.
    Printer { return_value: u32, error_code: u32 },
    /// The document properties dialog closed with the result and Win32 error of `DocumentProperties`, and its DEVMODE.
    Document {
        return_value: u32,
        error_code: u32,
        devmode: Vec<u8>,
    },
}

/// Receives the outcome of an asynchronous properties dialog, with the ID of the `XPSRD` channel that opened it.
///
/// Report it with `PrinterDriverClient::complete_printer_properties` or `complete_document_properties` on that
/// channel. It is called on the dialog thread.
pub type PropertiesDialogCompletion = Arc<dyn Fn(u32, PropertiesDialogOutcome) + Send + Sync>;

/// A dialog thread, identified while it runs so that it can be asked to close.
#[derive(Clone, Default)]
struct DialogThread {
    /// The thread ID, or 0 before the dialog starts and once it closed.
    ///
    /// INVARIANT: never names a thread that has finished, so that a reused thread ID is never closed.
    thread_id: Arc<AtomicU32>,
    /// Whether the dialog was asked to close, which holds for windows it opens later.
    cancelled: Arc<AtomicBool>,
}

impl DialogThread {
    /// Asks every window of the dialog thread to close, including windows it has not opened yet.
    fn close(&self) {
        // Sequentially consistent with the dialog thread, which publishes its ID and then reads `cancelled`: either
        // the thread sees the request, or this sees the thread and closes its windows.
        self.cancelled.store(true, Ordering::SeqCst);
        let thread_id = self.thread_id.load(Ordering::SeqCst);
        if thread_id == 0 {
            return;
        }
        // The result only says whether the enumeration ran to completion.
        // SAFETY: The callback only posts WM_CLOSE to the windows it is handed.
        let _ = unsafe { EnumThreadWindows(thread_id, Some(close_window), LPARAM(0)) };

        unsafe extern "system" fn close_window(window: HWND, _: LPARAM) -> BOOL {
            // SAFETY: Posting a message to a window handle the system enumerated.
            let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            BOOL::from(true)
        }
    }
}

thread_local! {
    /// The cancellation flag of the dialog running on this thread, which [`close_cancelled_dialog`] reads.
    static DIALOG_CANCELLED: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// A hook that closes every window the current thread activates once its dialog is cancelled, so that a cancellation
/// that arrives before the dialog opens its window still closes it.
// UNTESTED: a cancellation that arrives while the driver is still loading closes the dialog once it shows; check with a
// server that cancels Printing Preferences right after opening it when changing this.
struct CancellationHook(HHOOK);

impl CancellationHook {
    fn install(cancelled: Arc<AtomicBool>) -> Option<Self> {
        DIALOG_CANCELLED.with(|slot| *slot.borrow_mut() = Some(cancelled));
        // SAFETY: Reads the ID of the current thread.
        let thread_id = unsafe { GetCurrentThreadId() };
        // SAFETY: The hook is local to the current thread and removed when the guard drops, on this thread.
        match unsafe { SetWindowsHookExW(WH_CBT, Some(close_cancelled_dialog), None, thread_id) } {
            Ok(hook) => Some(Self(hook)),
            Err(error) => {
                warn!(%error, "Failed to watch an Easy Print dialog for cancellation");
                DIALOG_CANCELLED.with(|slot| slot.borrow_mut().take());
                None
            }
        }
    }
}

impl Drop for CancellationHook {
    fn drop(&mut self) {
        // SAFETY: The hook was installed by `install` on this thread and is removed once.
        if let Err(error) = unsafe { UnhookWindowsHookEx(self.0) } {
            warn!(%error, "Failed to remove an Easy Print dialog hook");
        }
        DIALOG_CANCELLED.with(|slot| slot.borrow_mut().take());
    }
}

unsafe extern "system" fn close_cancelled_dialog(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let cancelled = DIALOG_CANCELLED.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|cancelled| cancelled.load(Ordering::SeqCst))
    });
    if cancelled && u32::try_from(code).is_ok_and(|code| code == HCBT_ACTIVATE) {
        #[expect(clippy::as_conversions, reason = "HCBT_ACTIVATE passes the window handle in WPARAM")]
        let window = HWND(wparam.0 as *mut core::ffi::c_void);
        // SAFETY: Posting a message to the window the system is activating.
        let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    // SAFETY: Passes the hook notification on unchanged.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Answers `XPSRD` requests with the driver of the local queue behind the initialized printer.
///
/// Synchronous calls run on the caller's thread. Dialogs run on their own threads, owned by the foreground window when
/// it belongs to this process, because the server's window handle means nothing on the client.
/// A synchronous DOC_PROPERTIES_REQ never prompts and FunctionId 0x108 is not implemented: both would hold the channel
/// until the user closes a dialog, and the server opens its dialogs with the asynchronous requests.
pub struct WindowsPrinterDriverHandler {
    printers: EasyPrintPrinters,
    completion: PropertiesDialogCompletion,
    printer: Option<(String, OpenedPrinter)>,
    printer_dialog: DialogThread,
    document_dialog: DialogThread,
}

impl core::fmt::Debug for WindowsPrinterDriverHandler {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WindowsPrinterDriverHandler")
            .field("printer", &self.printer.as_ref().map(|(name, _)| name))
            .finish_non_exhaustive()
    }
}

impl WindowsPrinterDriverHandler {
    /// Creates a handler that resolves `ClientPrinterId` through `printers` and reports closed dialogs to `completion`.
    pub fn new(printers: EasyPrintPrinters, completion: PropertiesDialogCompletion) -> Self {
        Self {
            printers,
            completion,
            printer: None,
            printer_dialog: DialogThread::default(),
            document_dialog: DialogThread::default(),
        }
    }

    fn queue_name(&self) -> Option<&str> {
        self.printer.as_ref().map(|(name, _)| name.as_str())
    }

    /// Runs `dialog` on a new thread and reports its outcome on `channel_id`, or reports `cancelled` when the dialog is
    /// cancelled before it starts.
    fn spawn_dialog(
        &mut self,
        channel_id: u32,
        printer_dialog: bool,
        cancelled: PropertiesDialogOutcome,
        dialog: impl FnOnce(Option<HWND>) -> PropertiesDialogOutcome + Send + 'static,
    ) -> u32 {
        let slot = DialogThread::default();
        let thread_slot = slot.clone();
        let completion = Arc::clone(&self.completion);
        let owner = owner_window().map(|window| window.0 as isize);
        let spawned = std::thread::Builder::new()
            .name("ironrdp-easy-print-dialog".to_owned())
            .spawn(move || {
                // SAFETY: Reads the ID of the current thread.
                thread_slot
                    .thread_id
                    .store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
                let outcome = if thread_slot.cancelled.load(Ordering::SeqCst) {
                    cancelled
                } else {
                    let _hook = CancellationHook::install(Arc::clone(&thread_slot.cancelled));
                    dialog(owner.map(|window| HWND(window as *mut core::ffi::c_void)))
                };
                thread_slot.thread_id.store(0, Ordering::SeqCst);
                debug!(channel_id, ?outcome, "Easy Print properties dialog closed");
                completion(channel_id, outcome);
            });
        match spawned {
            Ok(_) => {
                if printer_dialog {
                    self.printer_dialog = slot;
                } else {
                    self.document_dialog = slot;
                }
                S_OK
            }
            Err(error) => {
                warn!(%error, "Failed to start an Easy Print dialog thread");
                E_FAIL
            }
        }
    }
}

impl PrinterDriverHandler for WindowsPrinterDriverHandler {
    fn initialize_printer(&mut self, client_printer_id: u32) -> u32 {
        let Some(name) = self.printers.queue_name(client_printer_id) else {
            warn!(
                client_printer_id,
                "Easy Print names a printer the client did not announce"
            );
            return E_INVALID_PRINTER_NAME;
        };
        match OpenedPrinter::open(&name, false) {
            Ok(printer) => {
                debug!(printer = name, "Opened the Easy Print printer driver");
                self.printer = Some((name, printer));
                S_OK
            }
            Err(error) => hresult(&error),
        }
    }

    fn convert_devmode(&mut self, request: ConvertDevmodeRequest) -> ConvertDevmodeReply {
        let reply = |output: Vec<u8>, needed: u32, return_value: u32, error_code: u32| ConvertDevmodeReply {
            output,
            needed,
            return_value,
            error_code,
            result: S_OK,
        };
        let Some((_, printer)) = &self.printer else {
            return reply(Vec::new(), 0, 0, ERROR_INVALID_PARAMETER);
        };
        // The client answers with the driver's current DEVMODE and ignores DevmodeIn ([MS-RDPEXPS 3.2.5.3.2.3]).
        // DocumentProperties returns it, as the driver's DrvConvertDevMode is not reachable from an application.
        // UNTESTED: CONVERT_DEVMODE_REQ answered with the current DEVMODE; no test has a printer driver.
        let (result, output) = printer.document_properties(None, None, DM_OUT_BUFFER);
        if result < 0 {
            return reply(Vec::new(), 0, 0, last_error());
        }
        let needed = u32::try_from(output.len()).unwrap_or(u32::MAX);
        if request.output_size < needed {
            return reply(Vec::new(), needed, 0, ERROR_INSUFFICIENT_BUFFER);
        }
        reply(output, needed, 1, 0)
    }

    fn device_capability(&mut self, request: DeviceCapabilityRequest) -> DeviceCapabilityReply {
        let Some((_, printer)) = &self.printer else {
            return DeviceCapabilityReply {
                return_value: u32::MAX,
                output: Vec::new(),
                result: E_FAIL,
            };
        };
        if !request.devmode.is_empty() && devmode_len(&request.devmode).is_none() {
            return DeviceCapabilityReply {
                return_value: u32::MAX,
                output: Vec::new(),
                result: E_INVALIDARG,
            };
        }
        let devmode = (!request.devmode.is_empty()).then(|| aligned_copy(&request.devmode));
        let devmode = devmode.as_ref().map(|devmode| devmode.as_ptr().cast::<DEVMODEW>());
        let capability = PRINTER_DEVICE_CAPABILITIES(request.capability);
        // SAFETY: The name is NUL-terminated and the DEVMODE header fits its bytes; without an output buffer the call only
        // returns a count or a value.
        let count = unsafe { DeviceCapabilitiesW(printer.name(), PCWSTR::null(), capability, None, devmode) };

        let element_size = capability_element_size(request.capability);
        let mut output = Vec::new();
        let mut return_value = count;
        if 0 < count
            && request.output_size != 0
            && let Some(element_size) = element_size
        {
            let size = usize::try_from(count).unwrap_or(0) * element_size;
            if usize::try_from(request.output_size).unwrap_or(usize::MAX) < size {
                // Too small a buffer gets the -1 of a failed `DeviceCapabilitiesW`, rather than part of the array as all of it.
                return DeviceCapabilityReply {
                    return_value: u32::MAX,
                    output: Vec::new(),
                    result: S_OK,
                };
            }
            let mut buffer = vec![0u64; size.div_ceil(8)];
            // SAFETY: The buffer holds `count` elements of the size this capability writes.
            return_value = unsafe {
                DeviceCapabilitiesW(
                    printer.name(),
                    PCWSTR::null(),
                    capability,
                    Some(PWSTR(buffer.as_mut_ptr().cast::<u16>())),
                    devmode,
                )
            };
            if 0 < return_value {
                let written = usize::try_from(return_value)
                    .unwrap_or(0)
                    .min(usize::try_from(count).unwrap_or(0));
                output = aligned_bytes(&buffer, written * element_size);
            }
        }
        DeviceCapabilityReply {
            return_value: u32::from_ne_bytes(return_value.to_ne_bytes()),
            output,
            result: S_OK,
        }
    }

    fn document_properties(&mut self, request: DocumentPropertiesRequest) -> DocumentPropertiesReply {
        let reply = |return_value: i32, error_code: u32, devmode: Vec<u8>| DocumentPropertiesReply {
            return_value: u32::from_ne_bytes(return_value.to_ne_bytes()),
            error_code,
            devmode,
            result: S_OK,
        };
        let Some((_, printer)) = &self.printer else {
            return reply(-1, ERROR_INVALID_PARAMETER, Vec::new());
        };
        let input = (request.mode & DM_IN_BUFFER != 0).then_some(request.devmode.as_slice());
        if input.is_some_and(|input| devmode_len(input).is_none()) {
            return reply(-1, ERROR_INVALID_PARAMETER, Vec::new());
        }
        if request.mode & DM_IN_PROMPT != 0 {
            debug!("Answering a synchronous document properties request without prompting");
        }
        let (result, devmode) = printer.document_properties(None, input, request.mode & !DM_IN_PROMPT);
        if result < 0 {
            return reply(result, last_error(), Vec::new());
        }
        if request.mode == 0 {
            // The driver returned the size of its DEVMODE, which the reply carries even when it does not fit
            // ([MS-RDPEXPS 3.2.5.3.2.8]).
            let fits = u32::try_from(result).is_ok_and(|needed| needed <= request.output_size);
            return reply(result, if fits { 0 } else { ERROR_INSUFFICIENT_BUFFER }, Vec::new());
        }
        if usize::try_from(request.output_size).unwrap_or(usize::MAX) < devmode.len() {
            return reply(-1, ERROR_INSUFFICIENT_BUFFER, Vec::new());
        }
        reply(result, 0, devmode)
    }

    fn start_document_properties(&mut self, channel_id: u32, request: DocumentPropertiesRequest) -> u32 {
        let Some(name) = self.queue_name().map(str::to_owned) else {
            return E_FAIL;
        };
        if request.mode & DM_IN_BUFFER != 0 && devmode_len(&request.devmode).is_none() {
            return E_INVALIDARG;
        }
        // UNTESTED: the dialog result is reported through the completion callback once the user closes it; check
        // with a server that opens Printing Preferences when changing this.
        let cancelled = PropertiesDialogOutcome::Document {
            return_value: IDCANCEL,
            error_code: 0,
            devmode: Vec::new(),
        };
        self.spawn_dialog(channel_id, false, cancelled, move |owner| {
            let failure = |error_code| PropertiesDialogOutcome::Document {
                return_value: u32::MAX,
                error_code,
                devmode: Vec::new(),
            };
            let printer = match OpenedPrinter::open(&name, false) {
                Ok(printer) => printer,
                Err(error) => return failure(win32_error(&error)),
            };
            let input = (request.mode & DM_IN_BUFFER != 0).then_some(request.devmode.as_slice());
            let (result, devmode) = printer.document_properties(owner, input, request.mode);
            let error_code = if result < 0 { last_error() } else { 0 };
            if 0 <= result && usize::try_from(request.output_size).unwrap_or(usize::MAX) < devmode.len() {
                // As the synchronous request does, rather than reporting success without the settings.
                return failure(ERROR_INSUFFICIENT_BUFFER);
            }
            PropertiesDialogOutcome::Document {
                return_value: u32::from_ne_bytes(result.to_ne_bytes()),
                error_code,
                devmode,
            }
        })
    }

    fn start_printer_properties(&mut self, channel_id: u32, flags: u32, _server_window: u64) -> u32 {
        let Some(name) = self.queue_name().map(str::to_owned) else {
            return E_FAIL;
        };
        let cancelled = PropertiesDialogOutcome::Printer {
            return_value: 0,
            error_code: ERROR_CANCELLED,
        };
        self.spawn_dialog(channel_id, true, cancelled, move |owner| {
            let administer = flags & XPSREDIR_PRINTER_PROPERTIES_FLAGS_NO_PERMISSION == 0;
            // A user without administrative rights still sees the properties, read-only.
            let printer = match OpenedPrinter::open(&name, administer) {
                Err(error) if administer && win32_error(&error) == ERROR_ACCESS_DENIED => {
                    OpenedPrinter::open(&name, false)
                }
                printer => printer,
            };
            let printer = match printer {
                Ok(printer) => printer,
                Err(error) => {
                    return PropertiesDialogOutcome::Printer {
                        return_value: 0,
                        error_code: win32_error(&error),
                    };
                }
            };
            // SAFETY: The printer handle is open for the call; a null owner is allowed.
            let result = unsafe { PrinterProperties(owner.unwrap_or_default(), printer.handle) };
            PropertiesDialogOutcome::Printer {
                return_value: u32::from(result.as_bool()),
                error_code: if result.as_bool() { 0 } else { last_error() },
            }
        })
    }

    fn cancel_document_properties(&mut self) -> u32 {
        self.document_dialog.close();
        S_OK
    }

    fn cancel_printer_properties(&mut self) -> u32 {
        self.printer_dialog.close();
        S_OK
    }

    fn channel_closed(&mut self) {
        self.printer_dialog.close();
        self.document_dialog.close();
        self.printer = None;
    }
}

/// Returns the size of one element that `DeviceCapabilities` writes for `capability`, or `None` when it writes none.
pub(super) fn capability_element_size(capability: u16) -> Option<usize> {
    use windows::Win32::Storage::Xps::{
        DC_BINNAMES, DC_BINS, DC_ENUMRESOLUTIONS, DC_FILEDEPENDENCIES, DC_MEDIAREADY, DC_MEDIATYPENAMES, DC_MEDIATYPES,
        DC_NUP, DC_PAPERNAMES, DC_PAPERS, DC_PAPERSIZE, DC_PERSONALITY, PRINTER_DEVICE_CAPABILITIES,
    };

    const NAME_24: usize = 24 * 2;
    const NAME_32: usize = 32 * 2;
    const NAME_64: usize = 64 * 2;
    match PRINTER_DEVICE_CAPABILITIES(capability) {
        DC_PAPERS | DC_BINS => Some(2 /* WORD */),
        DC_PAPERSIZE | DC_ENUMRESOLUTIONS => Some(8 /* POINT or two LONGs */),
        DC_BINNAMES => Some(NAME_24),
        DC_FILEDEPENDENCIES | DC_PAPERNAMES | DC_MEDIAREADY | DC_MEDIATYPENAMES => Some(NAME_64),
        DC_PERSONALITY => Some(NAME_32),
        DC_NUP | DC_MEDIATYPES => Some(4 /* DWORD */),
        _ => None,
    }
}

/// Returns the foreground window when it belongs to this process, to own a dialog.
fn owner_window() -> Option<HWND> {
    // SAFETY: Reads the foreground window handle.
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return None;
    }
    let mut process_id = 0u32;
    // SAFETY: `process_id` is writable.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process_id)) };
    // SAFETY: Reads the current process ID.
    (process_id == unsafe { GetCurrentProcessId() }).then_some(window)
}

fn last_error() -> u32 {
    // SAFETY: Reads the calling thread's last error.
    unsafe { GetLastError() }.0
}

/// Returns the Win32 error code carried in a Windows error, or `ERROR_INVALID_PARAMETER` when it holds none.
fn win32_error(error: &windows::core::Error) -> u32 {
    let code = hresult(error);
    if code & 0xFFFF_0000 == 0x8007_0000 {
        code & 0xFFFF
    } else {
        ERROR_INVALID_PARAMETER
    }
}

#[cfg(test)]
mod tests {
    use super::capability_element_size;

    // oracle: reference the DeviceCapabilitiesW documentation (the output element of each capability), with the indexes of wingdi.h
    #[test]
    fn each_capability_reply_element_has_the_documented_size() {
        let documented: &[(u16, Option<usize>)] = &[
            (1 /* DC_FIELDS */, None),
            (2 /* DC_PAPERS: WORD */, Some(2)),
            (3 /* DC_PAPERSIZE: POINT */, Some(8)),
            (6 /* DC_BINS: WORD */, Some(2)),
            (12 /* DC_BINNAMES: 24 characters */, Some(48)),
            (13 /* DC_ENUMRESOLUTIONS: two LONGs */, Some(8)),
            (14 /* DC_FILEDEPENDENCIES: 64 characters */, Some(128)),
            (16 /* DC_PAPERNAMES: 64 characters */, Some(128)),
            (25 /* DC_PERSONALITY: 32 characters */, Some(64)),
            (29 /* DC_MEDIAREADY: 64 characters */, Some(128)),
            (33 /* DC_NUP: DWORD */, Some(4)),
            (34 /* DC_MEDIATYPENAMES: 64 characters */, Some(128)),
            (35 /* DC_MEDIATYPES: DWORD */, Some(4)),
        ];
        for &(capability, size) in documented {
            assert_eq!(capability_element_size(capability), size, "capability {capability}");
        }
    }
}
