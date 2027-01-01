// Like `WinCliprdr`, the bridge has no conditional compilation: on other systems `MacClipboard` has no values.
#[diplomat::bridge]
pub mod ffi {

    use super::MacClipboard;
    use super::on_main_thread;
    use crate::clipboard::FfiClipboardMessageProxy;
    use crate::clipboard::ffi::CliprdrBackendFactory;
    use crate::clipboard::message::ffi::ClipboardMessage;
    use crate::clipboard::try_next_message;
    use crate::error::ffi::IronRdpError;

    /// The macOS clipboard backend, for text, images and files.
    ///
    /// Create it, poll it and dispose of it on the main thread.
    /// Released on another thread, it leaves the content it published on the clipboard and its staged files on disk.
    /// Call `poll` every few tens of milliseconds, then hand every message to `ActiveStage::submit_clipboard_message`.
    /// File transfer is enabled: also call `ActiveStage::drive_clipboard_timeouts` every few seconds.
    /// Keep a single instance alive, because Finder's file reads reach only the one created last.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct MacCliprdr {
        clipboard: MacClipboard,
        receiver: std::sync::mpsc::Receiver<ironrdp::cliprdr::backend::ClipboardMessage>,
    }

    impl MacCliprdr {
        /// Fails outside the main thread, when the file staging directory cannot be created, and on systems other than
        /// macOS.
        pub fn new() -> Result<Box<MacCliprdr>, Box<IronRdpError>> {
            // UNTESTED: Creation outside the main thread is refused, because `MacClipboard::new` panics there and a
            // panic cannot cross the FFI boundary.
            // Run the .NET smoke tests on macOS when changing this check or `on_main_thread`.
            if !on_main_thread() {
                return Err("MacCliprdr must be created on the main thread".into());
            }

            let (sender, receiver) = std::sync::mpsc::channel();
            let clipboard = MacClipboard::new(FfiClipboardMessageProxy { sender })?;

            Ok(Box::new(MacCliprdr { clipboard, receiver }))
        }

        /// Processes the pending work: requests from the remote, pasteboard changes and file reads.
        ///
        /// Fails outside the main thread.
        pub fn poll(&mut self) -> Result<(), Box<IronRdpError>> {
            // UNTESTED: Polling outside the main thread is refused, because `MacClipboard`'s pasteboard calls rely on
            // its non-`Send` marker, which does not bind a foreign caller.
            // Run the .NET smoke tests on macOS when changing this check or `on_main_thread`.
            if !on_main_thread() {
                return Err("MacCliprdr must be polled on the main thread".into());
            }

            self.clipboard.poll();

            Ok(())
        }

        pub fn next_clipboard_message(&self) -> Result<Option<Box<ClipboardMessage>>, Box<IronRdpError>> {
            Ok(try_next_message(&self.receiver)?.map(ClipboardMessage).map(Box::new))
        }

        pub fn backend_factory(&self) -> Box<CliprdrBackendFactory> {
            Box::new(CliprdrBackendFactory(self.clipboard.backend_factory()))
        }
    }
}

#[cfg(target_os = "macos")]
use ironrdp_cliprdr_native::MacClipboard;

#[cfg(target_os = "macos")]
pub(crate) fn on_main_thread() -> bool {
    objc2_foundation::MainThreadMarker::new().is_some()
}

// On other systems creation fails whatever the thread.
#[cfg(not(target_os = "macos"))]
pub(crate) fn on_main_thread() -> bool {
    true
}

#[cfg(not(target_os = "macos"))]
enum MacClipboard {}

#[cfg(not(target_os = "macos"))]
impl MacClipboard {
    fn new(_proxy: super::FfiClipboardMessageProxy) -> Result<MacClipboard, crate::error::WrongOSError> {
        Err(crate::error::WrongOSError::expected_platform("macos"))
    }

    fn poll(&mut self) {
        match *self {}
    }

    fn backend_factory(&self) -> Box<dyn ironrdp::cliprdr::backend::CliprdrBackendFactory + Send> {
        match *self {}
    }
}
