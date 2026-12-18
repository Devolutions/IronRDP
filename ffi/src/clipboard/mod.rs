use tracing::error;

pub mod message;

pub mod linux;
pub mod macos;
pub mod windows;

#[diplomat::bridge]
pub mod ffi {

    use ironrdp::cliprdr::Client;

    #[diplomat::opaque]
    pub struct CliprdrBackendFactory(pub Box<dyn ironrdp::cliprdr::backend::CliprdrBackendFactory>);

    impl CliprdrBackendFactory {
        pub fn build_cliprdr(&self) -> Box<Cliprdr> {
            let backend = self.0.build_cliprdr_backend();
            let cliprdr = ironrdp::cliprdr::Cliprdr::new(backend);
            Box::new(Cliprdr(Some(cliprdr)))
        }
    }

    #[diplomat::opaque_mut]
    pub struct Cliprdr(pub Option<ironrdp::cliprdr::Cliprdr<Client>>);

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct ClipboardSvcMessage(pub Option<ironrdp::cliprdr::CliprdrSvcMessages<Client>>);
}

#[derive(Debug)]
pub struct FfiClipboardMessageProxy {
    pub sender: std::sync::mpsc::Sender<ironrdp::cliprdr::backend::ClipboardMessage>,
}

impl ironrdp::cliprdr::backend::ClipboardMessageProxy for FfiClipboardMessageProxy {
    fn send_clipboard_message(&self, message: ironrdp::cliprdr::backend::ClipboardMessage) {
        if let Err(error) = self.sender.send(message) {
            error!(?error, "Failed to send clipboard message");
        }
    }
}

fn try_next_message(
    receiver: &std::sync::mpsc::Receiver<ironrdp::cliprdr::backend::ClipboardMessage>,
) -> Result<Option<ironrdp::cliprdr::backend::ClipboardMessage>, Box<crate::error::ffi::IronRdpError>> {
    match receiver.try_recv() {
        Ok(message) => Ok(Some(message)),
        Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("clipboard message channel disconnected".into()),
    }
}
