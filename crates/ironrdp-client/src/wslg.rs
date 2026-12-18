//! WSLg's shared-memory window presentation: the Windows half of the RemoteApp graphics redirection
//! channel.
//!
//! WSLg's compositor draws each window into a file of the WSL virtual machine's shared memory mount.
//! The host exposes each file as a section named after it in the object directory WSLGd passes to
//! the RDP client (`/wslgsharedmemorypath:`), in the session's object namespace.

use core::ptr::NonNull;

use ironrdp_egfx::compositor::WindowUpdate;
use ironrdp_gfxredir::{GfxRedirBackend, SharedMemoryPool, WindowPresentation};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use tracing::{debug, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows::core::HSTRING;

use crate::output_channel::OutputEventSender;
use crate::rdp::RdpOutputEvent;

/// Maps WSLg's pool sections and presents their windows as RemoteApp window surface updates.
pub(crate) struct SharedMemoryPresenter {
    directory: String,
    output: OutputEventSender,
}

impl SharedMemoryPresenter {
    /// `directory` is the object directory of the sections, such as `WSL\{VMId}\wslg`.
    pub(crate) fn new(directory: String, output: OutputEventSender) -> Self {
        Self { directory, output }
    }
}

impl GfxRedirBackend for SharedMemoryPresenter {
    fn open_pool(&mut self, section_name: &str, size: u64) -> Option<Box<dyn SharedMemoryPool>> {
        if section_name.contains('\\') {
            warn!(
                section_name,
                "Refusing a pool section name outside the shared memory directory"
            );
            return None;
        }
        let name = format!(r"{}\{}", self.directory, section_name);
        match MappedSection::open(&name, size) {
            Ok(section) => Some(Box::new(section)),
            Err(error) => {
                warn!(%name, %error, "Could not map a WSLg shared memory pool");
                None
            }
        }
    }

    fn present(&mut self, presentation: WindowPresentation) -> bool {
        let fields = (
            u16::try_from(presentation.width),
            u16::try_from(presentation.height),
            u16::try_from(presentation.left),
            u16::try_from(presentation.top),
            u16::try_from(presentation.right),
            u16::try_from(presentation.bottom),
        );
        let (Ok(width), Ok(height), Ok(left), Ok(top), Ok(right), Ok(bottom)) = fields else {
            debug!(
                window_id = presentation.window_id,
                "Ignoring a window larger than 65535 pixels"
            );
            return true;
        };
        let region = ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        };
        let update = WindowUpdate::new(presentation.window_id, width, height, region, presentation.rgba);
        // The presentation is acknowledged once this returns, and an idle window presents nothing more,
        // so the update must not be dropped. The session loop sends deferred events after this
        // iteration, waiting for room before it reads more from the server.
        self.output.defer(RdpOutputEvent::WindowSurfaceUpdates(vec![update]));
        true
    }
}

/// A read-only view of a named section.
struct MappedSection {
    handle: HANDLE,
    view: NonNull<u8>,
    len: usize,
}

impl MappedSection {
    fn open(name: &str, size: u64) -> windows::core::Result<Self> {
        let len = usize::try_from(size)
            .map_err(|_| windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG))?;
        // SAFETY: the name is a null-terminated wide string that outlives the call.
        let handle = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, &HSTRING::from(name)) }?;
        // SAFETY: `handle` is a section handle opened above; the kernel checks that `len` fits the section.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, len) };
        let Some(view) = NonNull::new(view.Value.cast::<u8>()) else {
            let error = windows::core::Error::from_thread();
            // SAFETY: `handle` was opened above and is not used again.
            let _ = unsafe { CloseHandle(handle) };
            return Err(error);
        };
        Ok(Self { handle, view, len })
    }
}

// SAFETY: the view and the handle may be used and released from any thread.
unsafe impl Send for MappedSection {}

impl SharedMemoryPool for MappedSection {
    fn len(&self) -> usize {
        self.len
    }

    fn read(&self, offset: usize, dst: &mut [u8]) -> bool {
        if offset.checked_add(dst.len()).is_none_or(|end| end > self.len) {
            return false;
        }
        // UNTESTED: the compositor may draw into the buffer while it is copied, which can tear a
        // frame but cannot fault, because the view covers the checked range. A torn frame is
        // repaired by the next present of the window; keep the bounds check when changing this.
        // SAFETY: `offset` is within the mapped view, checked above.
        let source = unsafe { self.view.as_ptr().add(offset) };
        // SAFETY: `source..source + dst.len()` lies within the mapped view, checked above, and `dst`
        // is a distinct local buffer.
        unsafe { core::ptr::copy_nonoverlapping(source, dst.as_mut_ptr(), dst.len()) };
        true
    }
}

impl Drop for MappedSection {
    fn drop(&mut self) {
        let view = MEMORY_MAPPED_VIEW_ADDRESS {
            Value: self.view.as_ptr().cast(),
        };
        // SAFETY: this wrapper owns the view and unmaps it once.
        if let Err(error) = unsafe { UnmapViewOfFile(view) } {
            warn!(%error, "Failed to unmap a WSLg shared memory pool");
        }
        // SAFETY: this wrapper owns the handle and closes it once.
        if let Err(error) = unsafe { CloseHandle(self.handle) } {
            warn!(%error, "Failed to close a WSLg shared memory pool");
        }
    }
}
