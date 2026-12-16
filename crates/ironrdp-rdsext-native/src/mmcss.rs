//! Multimedia Class Scheduler Service (MMCSS) priority for desktop composition and presentation.

use std::io;

/// The MMCSS task a presentation thread joins, the one the Desktop Window Manager uses for composition.
pub const PRESENTATION_TASK: &str = "Window Manager";

/// Asks the Desktop Window Manager to opt in to (`true`) or out of (`false`) MMCSS scheduling while this process
/// runs, as the Windows Remote Desktop client does when a session host enables MMCSS over RemoteApp auxiliary
/// redirection.
///
/// Returns an [`io::ErrorKind::Unsupported`] error outside Windows.
pub fn set_desktop_composition_mmcss(enabled: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        // SAFETY: No preconditions.
        unsafe { windows::Win32::Graphics::Dwm::DwmEnableMMCSS(enabled) }.map_err(io::Error::from)
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err(unsupported())
    }
}

/// The calling thread's MMCSS registration, reverted on drop.
///
/// A front end registers the thread that presents session frames when the session host raises the composition
/// priority, and drops the registration when it lowers it.
/// The registration belongs to the thread that made it, so the value is neither `Send` nor `Sync`.
#[derive(Debug)]
pub struct MmcssThread {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
    _thread_bound: core::marker::PhantomData<*const ()>,
}

impl MmcssThread {
    /// Registers the calling thread with the MMCSS task `task`, such as [`PRESENTATION_TASK`].
    ///
    /// Returns an [`io::ErrorKind::Unsupported`] error outside Windows.
    pub fn join(task: &str) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
            use windows::core::PCWSTR;

            let task: Vec<u16> = task.encode_utf16().chain(core::iter::once(0)).collect();
            let mut task_index = 0u32;
            // SAFETY: `task` is NUL-terminated and `task_index` is a valid out pointer, both alive for the call.
            let handle = unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(task.as_ptr()), &raw mut task_index) }
                .map_err(io::Error::from)?;
            Ok(Self {
                handle,
                _thread_bound: core::marker::PhantomData,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = task;
            Err(unsupported())
        }
    }
}

#[cfg(windows)]
impl Drop for MmcssThread {
    fn drop(&mut self) {
        use windows::Win32::System::Threading::AvRevertMmThreadCharacteristics;

        // SAFETY: `handle` came from `AvSetMmThreadCharacteristicsW` on this thread, as the type is not `Send`,
        // and is reverted once.
        let reverted = unsafe { AvRevertMmThreadCharacteristics(self.handle) };
        if let Err(error) = reverted {
            tracing::debug!(%error, "Unable to revert the MMCSS registration of a thread");
        }
    }
}

#[cfg(not(windows))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "MMCSS is only available on Windows")
}
