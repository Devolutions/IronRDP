//! Opening URIs with the operating system, bounded like Windows App's launch queue.

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use tracing::{debug, warn};

/// Most launches Windows App keeps outstanding; it refuses further requests as busy.
pub const MAX_OUTSTANDING_LAUNCHES: usize = 16;

/// Most bytes of UTF-16 URIs Windows App keeps queued; it refuses further requests as busy.
pub const MAX_QUEUED_URI_BYTES: usize = 256 * 1024;

/// Opens a URI; [`open_uri`] by default.
pub type UriOpener = dyn Fn(&str) -> io::Result<()> + Send + Sync;

/// Opens URIs on threads of their own, with at most [`MAX_OUTSTANDING_LAUNCHES`] launches and
/// [`MAX_QUEUED_URI_BYTES`] of URIs outstanding at once.
///
/// A launch is outstanding from [`Self::reserve`] until the opener returns or the [`LaunchSlot`] is dropped unused,
/// so URIs waiting for the user's confirmation count against the limits too.
#[derive(Clone)]
pub struct UriLauncher {
    shared: Arc<Shared>,
}

struct Shared {
    usage: Mutex<Usage>,
    opener: Box<UriOpener>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Usage {
    launches: usize,
    bytes: usize,
}

impl core::fmt::Debug for UriLauncher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let usage = *self.shared.usage.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("UriLauncher")
            .field("usage", &usage)
            .finish_non_exhaustive()
    }
}

impl Default for UriLauncher {
    fn default() -> Self {
        Self::new()
    }
}

impl UriLauncher {
    /// Creates a launcher that opens URIs with [`open_uri`].
    pub fn new() -> Self {
        Self::with_opener(Box::new(open_uri))
    }

    /// Creates a launcher that opens URIs with `opener`.
    pub fn with_opener(opener: Box<UriOpener>) -> Self {
        Self {
            shared: Arc::new(Shared {
                usage: Mutex::new(Usage::default()),
                opener,
            }),
        }
    }

    /// Reserves room to open `uri`, or returns `None` when the launch limits are reached.
    pub fn reserve(&self, uri: &str) -> Option<LaunchSlot> {
        // The limits count the URI's UTF-16 bytes, two per code unit.
        let size = uri.encode_utf16().count() * 2;
        let mut usage = self.shared.usage.lock().unwrap_or_else(PoisonError::into_inner);
        if !(usage.launches < MAX_OUTSTANDING_LAUNCHES && usage.bytes + size <= MAX_QUEUED_URI_BYTES) {
            return None;
        }
        usage.launches += 1;
        usage.bytes += size;
        Some(LaunchSlot {
            reservation: Reservation {
                shared: Arc::clone(&self.shared),
                size,
            },
            uri: uri.to_owned(),
        })
    }
}

/// Room reserved in a [`UriLauncher`] for one URI.
///
/// Dropping the slot without launching releases the room.
#[derive(Debug)]
pub struct LaunchSlot {
    reservation: Reservation,
    uri: String,
}

struct Reservation {
    shared: Arc<Shared>,
    size: usize,
}

impl core::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Reservation")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut usage = self.shared.usage.lock().unwrap_or_else(PoisonError::into_inner);
        usage.launches -= 1;
        usage.bytes -= self.size;
    }
}

impl LaunchSlot {
    /// The URI this slot opens.
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// Opens the URI on a thread of its own, and returns whether the launch could be scheduled.
    ///
    /// Like Windows App, a launch that fails once scheduled is only logged.
    pub fn launch(self) -> bool {
        let Self { reservation, uri } = self;
        let spawned = std::thread::Builder::new()
            .name("ironrdp-uri-launch".to_owned())
            .spawn(move || {
                match (reservation.shared.opener)(&uri) {
                    Ok(()) => debug!("Opened a redirected URI"),
                    Err(error) => warn!(%error, "Unable to open a redirected URI"),
                }
                drop(reservation);
            });
        match spawned {
            Ok(_) => true,
            Err(error) => {
                warn!(%error, "Unable to start a thread to open a redirected URI");
                false
            }
        }
    }
}

/// Opens `uri` with the operating system's default handler.
///
/// Windows: `ShellExecuteW` with the `open` verb, no parameters, the system directory as the working directory, and
/// `SW_SHOWNORMAL`, as Windows App does.
/// macOS: `open`.
/// Other Unix systems: `xdg-open`.
/// Elsewhere it returns an [`io::ErrorKind::Unsupported`] error.
///
/// The caller validates `uri`: it is passed to the handler as is.
pub fn open_uri(uri: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows_open_uri(uri)
    }
    #[cfg(target_os = "macos")]
    {
        run_opener("open", uri)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        run_opener("xdg-open", uri)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = uri;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "opening URIs is not supported on this platform",
        ))
    }
}

#[cfg(unix)]
fn run_opener(program: &str, uri: &str) -> io::Result<()> {
    let status = std::process::Command::new(program)
        .arg(uri)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{program} exited with {status}")))
    }
}

#[cfg(windows)]
fn windows_open_uri(uri: &str) -> io::Result<()> {
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    /// `ShellExecuteW` reports success with a value greater than 32.
    const SHELL_EXECUTE_SUCCESS_MIN: isize = 33;

    let uri: Vec<u16> = uri.encode_utf16().chain(core::iter::once(0)).collect();
    let mut directory = [0u16; 261];
    // SAFETY: `directory` is a valid buffer of its length.
    let length = unsafe { GetSystemDirectoryW(Some(&mut directory)) };
    let directory = match usize::try_from(length) {
        Ok(length) if 0 < length && length < directory.len() => PCWSTR(directory.as_ptr()),
        _ => PCWSTR::null(),
    };

    // ShellExecute may use COM; Microsoft asks callers to initialize it this way first.
    // SAFETY: No preconditions; a successful call is balanced below on the same thread.
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    // SAFETY: Every string is NUL-terminated and outlives the call.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(uri.as_ptr()),
            PCWSTR::null(),
            directory,
            SW_SHOWNORMAL,
        )
    };
    if initialized {
        // SAFETY: Balances the successful `CoInitializeEx` above on this thread.
        unsafe { CoUninitialize() };
    }

    #[expect(
        clippy::as_conversions,
        reason = "ShellExecuteW returns a status code in an HINSTANCE"
    )]
    let code = result.0 as isize;
    if SHELL_EXECUTE_SUCCESS_MIN <= code {
        Ok(())
    } else {
        Err(io::Error::other(format!("ShellExecuteW failed with {code}")))
    }
}
