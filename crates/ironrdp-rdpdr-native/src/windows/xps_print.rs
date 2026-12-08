//! Printing of the XPS documents the server sends in XPS mode ([MS-RDPEPC 3.2.5.1.2]).
//!
//! The XPS print API (`StartXpsPrintJob`) passes the document to XPSDrv and v4 queues and converts it for GDI
//! drivers, which is how mstsc and Windows App print Easy Print jobs.
//!
//! [MS-RDPEPC 3.2.5.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/

use core::ffi::c_void;
use core::time::Duration;

use tracing::{debug, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::Xps::Printing::{
    IXpsPrintJob, IXpsPrintJobStream, StartXpsPrintJob, XPS_JOB_COMPLETED, XPS_JOB_STATUS,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Error, HSTRING};

/// How long closing a job waits for the XPS print API to finish spooling it.
const SPOOL_WAIT: Duration = Duration::from_secs(120);

/// Initializes COM on the current thread for the lifetime of the guard.
struct ComGuard;

impl ComGuard {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: Balanced by `CoUninitialize` in `Drop` on the same thread; the printer worker owns the thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with the successful `CoInitializeEx` in `new`.
        unsafe { CoUninitialize() };
    }
}

struct OwnedEvent(HANDLE);

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: The event handle is owned and closed exactly once.
        if let Err(error) = unsafe { CloseHandle(self.0) } {
            warn!(%error, "Failed to close an XPS print job event");
        }
    }
}

/// One XPS document being streamed to a local queue.
///
/// Dropping an unfinished job cancels it.
pub(super) struct XpsPrintJob {
    // Field order matters: the COM objects are released before COM is uninitialized.
    job: IXpsPrintJob,
    document: Option<IXpsPrintJobStream>,
    completion: OwnedEvent,
    finished: bool,
    _com: ComGuard,
}

// SAFETY: The job is created, used and dropped on the printer worker thread only; the worker moves it into its
// spooler before any call, and the multithreaded apartment allows the objects on any thread of the process.
unsafe impl Send for XpsPrintJob {}

impl XpsPrintJob {
    /// Starts an XPS print job on the queue named `printer_name`.
    pub(super) fn start(printer_name: &str, job_name: &str) -> windows::core::Result<Self> {
        let com = ComGuard::new()?;
        // SAFETY: Creates an unnamed manual-reset event with default security.
        let completion = OwnedEvent(unsafe { CreateEventW(None, true, false, None) }?);
        let mut job = None;
        let mut document = None;
        // SAFETY: The strings outlive the call, the event handle is valid, and the out-parameters are writable.
        unsafe {
            StartXpsPrintJob(
                &HSTRING::from(printer_name),
                &HSTRING::from(job_name),
                None,
                HANDLE::default(),
                completion.0,
                &[],
                &mut job,
                &mut document,
                core::ptr::null_mut(),
            )
        }?;
        let job = job.ok_or_else(|| Error::from_hresult(windows::Win32::Foundation::E_POINTER))?;
        debug!(printer = printer_name, "Started an XPS print job");
        Ok(Self {
            job,
            document,
            completion,
            finished: false,
            _com: com,
        })
    }

    /// Appends document bytes.
    pub(super) fn write(&mut self, mut data: &[u8]) -> windows::core::Result<()> {
        let document = self
            .document
            .as_ref()
            .ok_or_else(|| Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED))?;
        while !data.is_empty() {
            let chunk = u32::try_from(data.len()).unwrap_or(u32::MAX);
            let mut written = 0u32;
            // SAFETY: `data` is readable for `chunk` bytes and `written` is writable.
            unsafe { document.Write(data.as_ptr().cast::<c_void>(), chunk, Some(&mut written)) }.ok()?;
            if written == 0 {
                return Err(Error::from_hresult(windows::Win32::Foundation::E_FAIL));
            }
            data = &data[usize::try_from(written).unwrap_or(data.len()).min(data.len())..];
        }
        Ok(())
    }

    /// Closes the document and waits for the job to be spooled.
    pub(super) fn finish(mut self) -> windows::core::Result<()> {
        if let Some(document) = self.document.take() {
            // SAFETY: The stream is open; closing it ends the document.
            unsafe { document.Close() }?;
        }
        // The document is complete, so the job is no longer cancelled on drop.
        self.finished = true;
        // SAFETY: The event handle is valid for the lifetime of `self`.
        let wait = unsafe {
            WaitForSingleObject(
                self.completion.0,
                u32::try_from(SPOOL_WAIT.as_millis()).unwrap_or(u32::MAX),
            )
        };
        if wait != WAIT_OBJECT_0 {
            // The job keeps spooling in the background; the client cannot do more than report it.
            warn!("XPS print job did not finish spooling in time");
            return Ok(());
        }
        let mut status = XPS_JOB_STATUS::default();
        // SAFETY: `status` is writable.
        unsafe { self.job.GetJobStatus(&mut status) }?;
        if status.completion != XPS_JOB_COMPLETED {
            return Err(Error::from_hresult(if status.jobStatus.is_err() {
                status.jobStatus
            } else {
                windows::Win32::Foundation::E_FAIL
            }));
        }
        debug!(job_id = status.jobId, "XPS print job spooled");
        Ok(())
    }
}

impl Drop for XpsPrintJob {
    fn drop(&mut self) {
        if !self.finished {
            // SAFETY: The job object is valid; cancelling an unfinished job discards it.
            if let Err(error) = unsafe { self.job.Cancel() } {
                warn!(%error, "Failed to cancel an XPS print job");
            }
        }
    }
}
