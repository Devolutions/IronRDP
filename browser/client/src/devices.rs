//! The Windows devices a session redirects beyond what `ironrdp-client` sets up by itself: the clipboard, drives and
//! printers, location, and the keyboard layout.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use ironrdp_client::rdp::{LocationQueueError, RdpInputEvent, RdpInputSender};
use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackendFactory};
use ironrdp_cliprdr_native::WinClipboard;
use ironrdp_rdpdr_native::{
    FIRST_NAMED_DRIVE_DEVICE_ID, LogicalDriveChange, LogicalDriveSelection, LogicalDriveWatcher, RedirectedDrive,
    WindowsPrinterRedirection, WindowsPrinterSelection, WindowsRdpdrBackendFactory,
};
use tokio::sync::mpsc::error::TrySendError;

/// The session that local clipboard changes go to, once it has started.
#[derive(Clone, Debug, Default)]
pub struct SessionSlot(Arc<Mutex<Option<RdpInputSender>>>);

impl SessionSlot {
    pub fn attach(&self, input: RdpInputSender) {
        *self.0.lock().expect("clipboard session lock poisoned") = Some(input);
    }
}

impl ClipboardMessageProxy for SessionSlot {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        let session = self.0.lock().expect("clipboard session lock poisoned").clone();
        match session {
            Some(input) => {
                if input.send_clipboard(message).is_err() {
                    tracing::debug!("Dropping a clipboard change because the session has ended");
                }
            }
            None => tracing::debug!("Dropping a clipboard change made before the session started"),
        }
    }
}

/// The local clipboard, shared with the session in both directions, files included.
pub struct Clipboard {
    pub factory: Box<dyn CliprdrBackendFactory + Send>,
    pub session: SessionSlot,
}

/// Opens the local clipboard. Runs on the UI thread: the clipboard's hidden window receives its messages from that
/// thread's message loop, and pasting files into Explorer needs its single-threaded apartment.
pub fn clipboard() -> anyhow::Result<Clipboard> {
    // SAFETY: called on the UI thread before the clipboard uses COM; OLE stays initialized for the process.
    if let Err(error) = unsafe { windows::Win32::System::Ole::OleInitialize(None) } {
        tracing::warn!(%error, "OLE is unavailable; copied files cannot be pasted into Explorer");
    }
    let session = SessionSlot::default();
    let clipboard =
        WinClipboard::with_file_transfer(session.clone(), true).context("failed to open the Windows clipboard")?;
    let factory = clipboard.backend_factory();
    // The window owns one session for the life of the process, so its clipboard lives as long.
    std::mem::forget(clipboard);
    Ok(Clipboard { factory, session })
}

/// The drive name the browser server opens save choosers on.
const DOWNLOADS_DRIVE: &str = "Downloads";

/// Every local drive, including drives connected during the session, the user's Downloads folder, and every printer.
///
/// The browser server lists the drives in its file panel for page uploads, saves and downloads, and prints on the
/// printers through Easy Print. The Downloads folder is its own drive, which the server's save choosers start in.
/// The returned watcher announces drives connected later until it is dropped.
pub fn drives_and_printers(
    input: &RdpInputSender,
) -> anyhow::Result<(WindowsRdpdrBackendFactory, Option<LogicalDriveWatcher>)> {
    let selection = LogicalDriveSelection::from_letters(true, []);
    let factory = WindowsRdpdrBackendFactory::from_drives(downloads_drive().into_iter().collect())
        .context("empty drive configuration")?
        .with_logical_drives(selection.clone())
        .context("drive letters conflict")?
        .with_dynamic_drives(true)
        .with_printer_redirection(WindowsPrinterRedirection::new(WindowsPrinterSelection::All));
    let input = input.clone();
    let watcher = LogicalDriveWatcher::spawn(selection, move |change| {
        let event = match change {
            LogicalDriveChange::Arrived(drive) => RdpInputEvent::AddRdpdrDrive {
                device_id: drive.device_id(),
                name: drive.display_name(),
            },
            LogicalDriveChange::Removed(drive) => RdpInputEvent::RemoveRdpdrDrive {
                device_id: drive.device_id(),
            },
        };
        // A full queue leaves the change to the watcher's next poll; a closed one has no session to tell.
        !matches!(input.try_send(event), Err(TrySendError::Full(_)))
    })
    .inspect_err(|error| tracing::warn!(%error, "Drives connected during the session will not be redirected"))
    .ok();
    Ok((factory, watcher))
}

/// The user's Downloads folder as a drive, if it has one.
fn downloads_drive() -> Option<RedirectedDrive> {
    let folder = dirs::download_dir()?;
    RedirectedDrive::new(FIRST_NAMED_DRIVE_DEVICE_ID, DOWNLOADS_DRIVE, &folder, false)
        .inspect_err(|error| {
            tracing::warn!(%error, folder = %folder.display(), "Saves will not start in the Downloads folder");
        })
        .ok()
}

/// The keyboard layout ID (KLID) of the calling thread's active layout, such as `0x00000409` for US English, which
/// the server types keys with.
pub fn keyboard_layout() -> Option<u32> {
    let mut name = [0u16; 9];
    // SAFETY: `name` holds KL_NAMELENGTH (9) characters.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutNameW(&mut name) }.ok()?;
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    u32::from_str_radix(&String::from_utf16_lossy(&name[..length]), 16).ok()
}

/// How often the session's location is refreshed.
const LOCATION_PERIOD: Duration = Duration::from_secs(60);

/// Sends the device's location, from Windows location services, to the session until `ended` is set.
///
/// Windows decides whether desktop apps may read the location (Settings > Privacy & security > Location); when it
/// refuses, the session gets none.
pub fn share_location(input: RdpInputSender, ended: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("location".to_owned()).spawn(move || {
        if let Err(error) = run_location(&input, &ended) {
            tracing::warn!(%error, "Location is not shared with the browser");
        }
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "Failed to start sharing the location");
    }
}

fn run_location(input: &RdpInputSender, ended: &AtomicBool) -> anyhow::Result<()> {
    use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator};

    let access = Geolocator::RequestAccessAsync()
        .and_then(|operation| operation.join())
        .context("failed to ask Windows for location access")?;
    anyhow::ensure!(
        access == GeolocationAccessStatus::Allowed,
        "Windows does not let desktop apps read the location"
    );
    let locator = Geolocator::new().context("failed to open Windows location services")?;
    loop {
        match position(&locator) {
            Ok((latitude, longitude, altitude)) => {
                match input.try_send_location(latitude, longitude, altitude, LOCATION_PERIOD) {
                    Ok(_) | Err(LocationQueueError::Full) => {}
                    Err(LocationQueueError::Closed) => return Ok(()),
                }
            }
            Err(error) => tracing::debug!(%error, "No location fix"),
        }
        std::thread::sleep(LOCATION_PERIOD);
        if ended.load(Ordering::Acquire) {
            return Ok(());
        }
    }
}

fn position(locator: &windows::Devices::Geolocation::Geolocator) -> windows::core::Result<(f64, f64, i32)> {
    let position = locator
        .GetGeopositionAsync()?
        .join()?
        .Coordinate()?
        .Point()?
        .Position()?;
    #[expect(clippy::cast_possible_truncation, reason = "altitudes in metres fit an i32")]
    let altitude = position.Altitude.round() as i32;
    Ok((position.Latitude, position.Longitude, altitude))
}
