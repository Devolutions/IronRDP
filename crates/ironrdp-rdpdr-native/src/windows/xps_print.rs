//! Printing of the XPS documents the server sends in XPS mode ([MS-RDPEPC 3.2.5.1.2]).
//!
//! The XPS print API (`StartXpsPrintJob`) passes the document to XPSDrv and v4 queues and converts it for GDI
//! drivers, which is how mstsc and Windows App print Easy Print jobs.
//!
//! [MS-RDPEPC 3.2.5.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/

use core::ffi::c_void;
use core::time::Duration;
use std::sync::mpsc::sync_channel;

use tracing::{debug, warn};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::Xps::Printing::{
    IXpsPrintJob, IXpsPrintJobStream, StartXpsPrintJob, XPS_JOB_COMPLETED, XPS_JOB_STATUS,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, ISequentialStream};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Error, HSTRING};

/// How long a finished job is watched for the XPS print API to spool it.
const SPOOL_WAIT: Duration = Duration::from_secs(120);

/// Writes all of `data` to `stream`.
pub(super) fn write_all(stream: &ISequentialStream, mut data: &[u8]) -> windows::core::Result<()> {
    while !data.is_empty() {
        let chunk = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let mut written = 0u32;
        // SAFETY: `data` is readable for `chunk` bytes and `written` is writable.
        unsafe { stream.Write(data.as_ptr().cast::<c_void>(), chunk, Some(&mut written)) }.ok()?;
        if written == 0 {
            return Err(Error::from_hresult(E_FAIL));
        }
        data = &data[usize::try_from(written).unwrap_or(data.len()).min(data.len())..];
    }
    Ok(())
}

/// Initializes COM on the current thread for the lifetime of the guard, which its owner drops on the same thread.
pub(super) struct ComGuard;

impl ComGuard {
    pub(super) fn new() -> windows::core::Result<Self> {
        // SAFETY: Balanced by `CoUninitialize` in `Drop`; each owner drops the guard on the thread that made it.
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
    /// Signaled once the job is spooled; `None` once `finish` handed it to the thread that watches the job.
    completion: Option<OwnedEvent>,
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
            completion: Some(completion),
            finished: false,
            _com: com,
        })
    }

    /// Appends document bytes.
    pub(super) fn write(&mut self, data: &[u8]) -> windows::core::Result<()> {
        let document = self
            .document
            .as_ref()
            .ok_or_else(|| Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED))?;
        write_all(document, data)
    }

    /// Closes the document and leaves the job to spool, watched by a thread of its own that logs how it ends.
    ///
    /// The printer worker serves every redirected printer, and spooling a large document takes long, so it does not
    /// wait; a job that fails to spool is not reported to the server.
    // UNTESTED: the printer worker takes the next request while the job spools; no test prints through a real queue.
    pub(super) fn finish(mut self) -> windows::core::Result<()> {
        if let Some(document) = self.document.take() {
            // SAFETY: The stream is open; closing it ends the document.
            unsafe { document.Close() }?;
        }
        // The document is complete, so the job is no longer cancelled on drop.
        self.finished = true;
        let Some(completion) = self.completion.take() else {
            return Ok(());
        };
        let spooling = Spooling {
            job: self.job.clone(),
            completion,
        };
        let (joined, joined_rx) = sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("ironrdp-xps-spool".to_owned())
            .spawn(move || {
                let com = ComGuard::new();
                // The printer worker leaves COM once this thread is in it, which keeps the job alive.
                let _ = joined.send(());
                match com {
                    Ok(_com) => spooling.wait(),
                    Err(error) => {
                        warn!(%error, "Failed to watch an XPS print job");
                        // Releasing the job needs COM; leaking it lets the job spool.
                        core::mem::forget(spooling);
                    }
                }
            });
        match spawned {
            Ok(_) => {
                let _ = joined_rx.recv();
            }
            Err(error) => warn!(%error, "Failed to watch an XPS print job"),
        }
        Ok(())
    }
}

/// A closed XPS print job still spooling, and the event signaled once it is done.
struct Spooling {
    job: IXpsPrintJob,
    completion: OwnedEvent,
}

// SAFETY: The job belongs to the multithreaded apartment, whose objects any thread in it may use; the thread it moves
// to joins the apartment before using it.
unsafe impl Send for Spooling {}

impl Spooling {
    /// Waits for the job to be spooled and logs how it ended.
    fn wait(self) {
        // SAFETY: The event handle is valid for the lifetime of `self`.
        let wait = unsafe {
            WaitForSingleObject(
                self.completion.0,
                u32::try_from(SPOOL_WAIT.as_millis()).unwrap_or(u32::MAX),
            )
        };
        if wait != WAIT_OBJECT_0 {
            warn!("XPS print job did not finish spooling in time");
            return;
        }
        let mut status = XPS_JOB_STATUS::default();
        // SAFETY: `status` is writable.
        if let Err(error) = unsafe { self.job.GetJobStatus(&mut status) } {
            warn!(%error, "Failed to read the status of an XPS print job");
        } else if status.completion != XPS_JOB_COMPLETED {
            warn!(error = %Error::from_hresult(status.jobStatus), "XPS print job failed to spool");
        } else {
            debug!(job_id = status.jobId, "XPS print job spooled");
        }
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
