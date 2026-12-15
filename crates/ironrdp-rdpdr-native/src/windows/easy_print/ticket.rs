//! [`PrintTicketHandler`] backed by the print ticket provider of `prntvpt.dll`.

use std::sync::mpsc::{RecvTimeoutError, Sender, sync_channel};
use std::time::Duration;

use ironrdp_rdpexps::pdu::ticket::{
    BindPrinterReply, DeviceNamespaceReply, DevmodeReply, SupportedVersionsReply, XmlReply,
};
use ironrdp_rdpexps::ticket::PrintTicketHandler;
use ironrdp_rdpexps::{E_FAIL, E_INVALIDARG, S_OK};
use tracing::{debug, warn};
use windows::Win32::Graphics::Gdi::DEVMODEA;
use windows::Win32::Graphics::Printing::PrintTicket::{
    HPTPROVIDER, PTCloseProvider, PTConvertDevModeToPrintTicket, PTConvertPrintTicketToDevMode, PTGetPrintCapabilities,
    PTMergeAndValidatePrintTicket, PTOpenProviderEx, PTQuerySchemaVersionSupport, PTReleaseMemory, kPTJobScope,
    kUserDefaultDevmode,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IStream};
use windows::core::HSTRING;

use super::{
    E_INVALID_PRINTER_NAME, EasyPrintPrinters, aligned_copy, default_devmode, devmode_fields, devmode_len, hresult,
    stream,
};

/// HRESULT for a call that needs a bound printer: `HRESULT_FROM_WIN32(ERROR_INVALID_HANDLE)`.
const E_NOT_BOUND: u32 = 0x8007_0006;

/// How long a call waits for the driver before it fails.
///
/// The server gives up on a reply after 60 seconds ([MS-RDPEXPS 3.1.2]), and the caller waits for the call.
///
/// [MS-RDPEXPS 3.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
// UNTESTED: a driver call that hangs fails after this long; no test has such a driver.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

type Job = Box<dyn FnOnce(&mut TicketState) + Send>;

/// Print ticket provider of one printer, owned by the worker thread that opened it.
struct TicketState {
    printers: EasyPrintPrinters,
    printer: Option<String>,
    provider: Option<HPTPROVIDER>,
}

impl TicketState {
    fn close_provider(&mut self) {
        if let Some(provider) = self.provider.take() {
            // SAFETY: The provider was opened on this thread and is closed exactly once.
            if let Err(error) = unsafe { PTCloseProvider(provider) } {
                warn!(%error, "Failed to close a print ticket provider");
            }
        }
    }
}

impl Drop for TicketState {
    fn drop(&mut self) {
        self.close_provider();
    }
}

/// Answers `TSVCTKT` requests with the print ticket provider of the local queue behind the bound printer.
///
/// A print ticket provider belongs to the thread that opened it, while the handler can be called from any thread, so
/// every call runs on a worker thread owned by the handler. Each call blocks the caller until the driver answers, for
/// at most 30 seconds: a call the driver has not answered by then fails with `E_FAIL`, which reaches the server before
/// its 60-second timer would fail the request and disconnect the channel ([MS-RDPEXPS 3.1.2]). The calls after it wait
/// their turn behind it.
///
/// [MS-RDPEXPS 3.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
pub struct WindowsPrintTicketHandler {
    jobs: Sender<Job>,
}

impl core::fmt::Debug for WindowsPrintTicketHandler {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WindowsPrintTicketHandler").finish_non_exhaustive()
    }
}

impl WindowsPrintTicketHandler {
    /// Creates a handler that resolves `ClientPrinterId` through `printers`.
    pub fn new(printers: EasyPrintPrinters) -> std::io::Result<Self> {
        let (jobs, job_rx) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("ironrdp-print-ticket".to_owned())
            .spawn(move || {
                // SAFETY: Balanced by `CoUninitialize` below on this thread.
                let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
                {
                    let mut state = TicketState {
                        printers,
                        printer: None,
                        provider: None,
                    };
                    while let Ok(job) = job_rx.recv() {
                        job(&mut state);
                    }
                }
                if com {
                    // SAFETY: Paired with the successful `CoInitializeEx` above.
                    unsafe { CoUninitialize() };
                }
            })?;
        Ok(Self { jobs })
    }

    /// Runs `job` on the worker thread and returns its result, or `failure` when the worker is gone.
    fn call<R: Send + 'static>(&self, failure: R, job: impl FnOnce(&mut TicketState) -> R + Send + 'static) -> R {
        let (reply, reply_rx) = sync_channel(1);
        let sent = self.jobs.send(Box::new(move |state| {
            let _ = reply.send(job(state));
        }));
        match sent {
            Ok(()) => match reply_rx.recv_timeout(CALL_TIMEOUT) {
                Ok(reply) => reply,
                Err(RecvTimeoutError::Timeout) => {
                    warn!(timeout = ?CALL_TIMEOUT, "The printer driver did not answer a print ticket call in time");
                    failure
                }
                Err(RecvTimeoutError::Disconnected) => failure,
            },
            Err(_) => {
                warn!("Print ticket worker stopped");
                failure
            }
        }
    }
}

impl PrintTicketHandler for WindowsPrintTicketHandler {
    fn get_supported_versions(&mut self, client_printer_id: u32) -> SupportedVersionsReply {
        let failure = |result| SupportedVersionsReply {
            versions: Vec::new(),
            result,
        };
        self.call(failure(E_FAIL), move |state| {
            let Some(printer) = state.printers.queue_name(client_printer_id) else {
                return failure(E_INVALID_PRINTER_NAME);
            };
            // SAFETY: The printer name is a valid NUL-terminated string for the call.
            match unsafe { PTQuerySchemaVersionSupport(&HSTRING::from(printer.as_str())) } {
                Ok(max_version) => SupportedVersionsReply {
                    versions: (1..=max_version).collect(),
                    result: S_OK,
                },
                Err(error) => failure(hresult(&error)),
            }
        })
    }

    fn bind_printer(&mut self, client_printer_id: u32, version: u32) -> BindPrinterReply {
        let failure = |result| BindPrinterReply {
            options: 0,
            devmode_flags: 0,
            namespaces: Vec::new(),
            result,
        };
        self.call(failure(E_FAIL), move |state| {
            let Some(printer) = state.printers.queue_name(client_printer_id) else {
                return failure(E_INVALID_PRINTER_NAME);
            };
            state.close_provider();
            let mut provider = HPTPROVIDER::default();
            let mut used_version = 0;
            // SAFETY: The printer name outlives the call and the out-parameters are writable.
            if let Err(error) = unsafe {
                PTOpenProviderEx(
                    &HSTRING::from(printer.as_str()),
                    version,
                    version,
                    &mut provider,
                    &mut used_version,
                )
            } {
                return failure(hresult(&error));
            }
            debug!(printer, version = used_version, "Bound the print ticket provider");
            state.provider = Some(provider);
            // The provider of PTOpenProviderEx does not report the DEVMODE fields it handles, so the fields the driver
            // fills in its default DEVMODE stand in for them. Options 0 is PTSHIM_DEFAULT.
            let devmode_flags = default_devmode(&printer)
                .as_deref()
                .and_then(devmode_fields)
                .unwrap_or(0);
            state.printer = Some(printer);
            BindPrinterReply {
                options: 0,
                devmode_flags,
                namespaces: Vec::new(),
                result: S_OK,
            }
        })
    }

    fn query_device_namespace(&mut self) -> DeviceNamespaceReply {
        let failure = |result| DeviceNamespaceReply {
            default_namespace: None,
            result,
        };
        self.call(failure(E_FAIL), move |state| {
            let Some(provider) = state.provider else {
                return failure(E_NOT_BOUND);
            };
            // UNTESTED: the private namespace is taken from the root element of the print capabilities document,
            // which is where drivers declare it; check against a driver with private features when changing this.
            match print_capabilities(provider, None) {
                Ok(capabilities) => DeviceNamespaceReply {
                    default_namespace: super::device_namespace(&capabilities),
                    result: S_OK,
                },
                Err(error) => failure(hresult(&error)),
            }
        })
    }

    fn print_ticket_to_devmode(&mut self, print_ticket: Vec<u8>, devmode: Vec<u8>) -> DevmodeReply {
        let failure = |result| DevmodeReply {
            devmode: Vec::new(),
            result,
        };
        if !devmode.is_empty() && devmode_len(&devmode).is_none() {
            return failure(E_INVALIDARG);
        }
        self.call(failure(E_FAIL), move |state| {
            let Some(provider) = state.provider else {
                return failure(E_NOT_BOUND);
            };
            let result = (|| {
                // The provider converts a ticket against a default DEVMODE, so `devmode` enters as the base ticket the
                // server's ticket is merged into.
                let ticket = if devmode.is_empty() {
                    stream::from_bytes(&print_ticket)?
                } else {
                    let base = devmode_to_ticket(provider, &devmode)?;
                    merge(provider, &base, Some(&stream::from_bytes(&print_ticket)?))?
                };
                ticket_to_devmode(provider, &ticket)
            })();
            match result {
                Ok(devmode) => DevmodeReply { devmode, result: S_OK },
                Err(error) => failure(hresult(&error)),
            }
        })
    }

    fn devmode_to_print_ticket(&mut self, devmode: Vec<u8>, print_ticket: Vec<u8>) -> XmlReply {
        if devmode_len(&devmode).is_none() {
            return xml_failure(E_INVALIDARG);
        }
        self.call(xml_failure(E_FAIL), move |state| {
            let Some(provider) = state.provider else {
                return xml_failure(E_NOT_BOUND);
            };
            xml_reply((|| {
                let converted = devmode_to_ticket(provider, &devmode)?;
                if print_ticket.is_empty() {
                    return stream::to_bytes(&converted);
                }
                let merged = merge(provider, &stream::from_bytes(&print_ticket)?, Some(&converted))?;
                stream::to_bytes(&merged)
            })())
        })
    }

    fn print_capabilities(&mut self, print_ticket: Option<Vec<u8>>) -> XmlReply {
        self.call(xml_failure(E_FAIL), move |state| {
            let Some(provider) = state.provider else {
                return xml_failure(E_NOT_BOUND);
            };
            xml_reply(print_capabilities(provider, print_ticket.as_deref()))
        })
    }

    fn validate_print_ticket(&mut self, print_ticket: Vec<u8>) -> XmlReply {
        self.call(xml_failure(E_FAIL), move |state| {
            let Some(provider) = state.provider else {
                return xml_failure(E_NOT_BOUND);
            };
            xml_reply((|| {
                let merged = merge(provider, &stream::from_bytes(&print_ticket)?, None)?;
                stream::to_bytes(&merged)
            })())
        })
    }
}

fn xml_failure(result: u32) -> XmlReply {
    XmlReply { document: None, result }
}

fn xml_reply(document: windows::core::Result<Vec<u8>>) -> XmlReply {
    match document {
        Ok(document) => XmlReply {
            document: Some(document),
            result: S_OK,
        },
        Err(error) => xml_failure(hresult(&error)),
    }
}

/// Converts a DEVMODE that [`devmode_len`] accepts into a job-scope print ticket.
fn devmode_to_ticket(provider: HPTPROVIDER, devmode: &[u8]) -> windows::core::Result<IStream> {
    let len = devmode_len(devmode)
        .ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG))?;
    let aligned = aligned_copy(devmode);
    let ticket = stream::empty()?;
    // SAFETY: The aligned buffer holds `len` bytes of a DEVMODE whose header fits them; prntvpt takes the Unicode
    // DEVMODE the server sent despite the ANSI pointer type of the binding.
    unsafe {
        PTConvertDevModeToPrintTicket(
            provider,
            u32::try_from(len).unwrap_or(u32::MAX),
            aligned.as_ptr().cast::<DEVMODEA>(),
            kPTJobScope,
            &ticket,
        )
    }?;
    Ok(ticket)
}

/// Converts a print ticket into the driver's DEVMODE.
fn ticket_to_devmode(provider: HPTPROVIDER, ticket: &IStream) -> windows::core::Result<Vec<u8>> {
    let mut size = 0u32;
    let mut devmode: *mut DEVMODEA = core::ptr::null_mut();
    // SAFETY: Seeking a valid stream.
    unsafe { ticket.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None) }?;
    // SAFETY: The out-parameters are writable; the returned buffer is released with PTReleaseMemory below.
    unsafe {
        PTConvertPrintTicketToDevMode(
            provider,
            ticket,
            kUserDefaultDevmode,
            kPTJobScope,
            &mut size,
            &mut devmode,
            None,
        )
    }?;
    if devmode.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: The provider returned `size` readable bytes at `devmode`.
    let bytes =
        unsafe { core::slice::from_raw_parts(devmode.cast::<u8>(), usize::try_from(size).unwrap_or(0)) }.to_vec();
    // SAFETY: The buffer came from PTConvertPrintTicketToDevMode and is released once.
    if let Err(error) = unsafe { PTReleaseMemory(devmode.cast::<core::ffi::c_void>()) } {
        warn!(%error, "Failed to release a converted DEVMODE");
    }
    Ok(bytes)
}

/// Merges `delta` into `base`, or validates `base` alone, and returns the resulting ticket.
fn merge(provider: HPTPROVIDER, base: &IStream, delta: Option<&IStream>) -> windows::core::Result<IStream> {
    let result = stream::empty()?;
    // SAFETY: Seeking valid streams.
    unsafe { base.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None) }?;
    if let Some(delta) = delta {
        // SAFETY: Seeking a valid stream.
        unsafe { delta.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None) }?;
    }
    // SAFETY: The streams are valid for the call; the error message is not requested.
    unsafe { PTMergeAndValidatePrintTicket(provider, base, delta, kPTJobScope, &result, None) }?;
    Ok(result)
}

fn print_capabilities(provider: HPTPROVIDER, print_ticket: Option<&[u8]>) -> windows::core::Result<Vec<u8>> {
    let ticket = print_ticket.map(stream::from_bytes).transpose()?;
    let capabilities = stream::empty()?;
    // SAFETY: The streams are valid for the call; the error message is not requested.
    unsafe { PTGetPrintCapabilities(provider, ticket.as_ref(), &capabilities, None) }?;
    stream::to_bytes(&capabilities)
}
