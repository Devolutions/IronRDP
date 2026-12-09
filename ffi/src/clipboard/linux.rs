// Like `WinCliprdr`, the bridge has no conditional compilation: on other systems `LinuxClipboard` has no values.
#[diplomat::bridge]
pub mod ffi {

    use super::LinuxClipboard;
    use crate::clipboard::FfiClipboardMessageProxy;
    use crate::clipboard::ffi::CliprdrBackendFactory;
    use crate::clipboard::message::ffi::ClipboardMessage;
    use crate::clipboard::try_next_message;
    use crate::error::ffi::IronRdpError;

    /// The Linux clipboard backend, over the Wayland data-control protocol or X11.
    ///
    /// Text and images travel in both directions; files do not.
    /// Hand every message to `ActiveStage::submit_clipboard_message`.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct LinuxCliprdr {
        clipboard: LinuxClipboard,
        receiver: std::sync::mpsc::Receiver<ironrdp::cliprdr::backend::ClipboardMessage>,
    }

    impl LinuxCliprdr {
        /// Opens the desktop clipboard and starts the thread that serves it.
        ///
        /// Fails when neither a Wayland data-control clipboard nor an X11 display can be opened, when the clipboard
        /// does not open within 10 seconds, and on systems other than Linux.
        pub fn new() -> Result<Box<LinuxCliprdr>, Box<IronRdpError>> {
            let (sender, receiver) = std::sync::mpsc::channel();
            let clipboard = LinuxClipboard::new(FfiClipboardMessageProxy { sender })?;

            Ok(Box::new(LinuxCliprdr { clipboard, receiver }))
        }

        pub fn next_clipboard_message(&self) -> Result<Option<Box<ClipboardMessage>>, Box<IronRdpError>> {
            Ok(try_next_message(&self.receiver)?.map(ClipboardMessage).map(Box::new))
        }

        pub fn backend_factory(&self) -> Box<CliprdrBackendFactory> {
            Box::new(CliprdrBackendFactory(self.clipboard.backend_factory()))
        }
    }
}

#[cfg(target_os = "linux")]
use ironrdp_cliprdr_native::LinuxClipboard;

#[cfg(not(target_os = "linux"))]
enum LinuxClipboard {}

#[cfg(not(target_os = "linux"))]
impl LinuxClipboard {
    fn new(_proxy: super::FfiClipboardMessageProxy) -> Result<LinuxClipboard, crate::error::WrongOSError> {
        Err(crate::error::WrongOSError::expected_platform("linux"))
    }

    fn backend_factory(&self) -> Box<dyn ironrdp::cliprdr::backend::CliprdrBackendFactory + Send> {
        match *self {}
    }
}
