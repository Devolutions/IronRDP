#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_svc::SvcMessage;

pub mod slimcore;
#[cfg(feature = "webrtc")]
pub mod webrtc;

#[cfg(feature = "webrtc")]
use crc as _;
#[cfg(all(windows, feature = "webview"))]
pub mod webview;

/// Delivers messages that a backend produces outside of the channel's `process` call, such as the answer to a request
/// that completed asynchronously.
///
/// The messages are already encoded for the dynamic channel with the given ID; the integrator forwards them through
/// its session transport.
/// The flag tells whether the channel instance that produced them is still open: it is cleared when the server closes
/// that instance, by the processor's `close` call on the session loop. An integrator that queues the messages checks
/// it there before sending them, so that a server that reused the channel ID never receives them.
pub type ChannelSender = Arc<dyn Fn(u32, &Arc<AtomicBool>, Vec<SvcMessage>) -> PduResult<()> + Send + Sync>;

/// How the endpoint describes itself to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    /// Application name, such as `IronRDP`.
    pub app_name: String,
    /// Application version.
    pub app_version: String,
    /// Executable name of the client process.
    pub process_name: String,
    /// Operating system version, such as `10.0.26200`.
    pub os_version: String,
}

impl Default for ClientIdentity {
    fn default() -> Self {
        Self {
            app_name: "IronRDP".to_owned(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            process_name: std::env::current_exe()
                .ok()
                .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
                .unwrap_or_default(),
            os_version: String::new(),
        }
    }
}

/// A [`ChannelSender`] bound to one opened dynamic channel.
#[derive(Clone)]
pub(crate) struct ChannelOutput {
    channel_id: u32,
    /// Cleared when the channel instance closes; see [`ChannelSender`].
    open: Arc<AtomicBool>,
    sender: ChannelSender,
}

impl ChannelOutput {
    pub(crate) fn new(channel_id: u32, sender: ChannelSender) -> Self {
        Self {
            channel_id,
            open: Arc::new(AtomicBool::new(true)),
            sender,
        }
    }

    /// Wraps the processor of the channel instance this output belongs to, so that closing it closes the output.
    pub(crate) fn bind(&self, processor: Box<dyn DvcClientProcessor>) -> Box<dyn DvcClientProcessor> {
        Box::new(InstanceProcessor {
            processor,
            open: Arc::clone(&self.open),
        })
    }

    /// Encodes `message` for the channel and hands it to the integrator, unless the channel instance has closed.
    pub(crate) fn send(&self, message: DvcMessage) {
        if !self.open.load(Ordering::Acquire) {
            tracing::debug!(
                channel_id = self.channel_id,
                "Dropping a Teams redirection message: its channel closed"
            );
            return;
        }
        let result =
            ironrdp_dvc::encode_dvc_messages(self.channel_id, vec![message], ironrdp_svc::ChannelFlags::empty())
                .map_err(|error| ironrdp_pdu::encode_err!(error))
                .and_then(|messages| (self.sender)(self.channel_id, &self.open, messages));
        if let Err(error) = result {
            tracing::warn!(%error, channel_id = self.channel_id, "Unable to send a Teams redirection message");
        }
    }
}

impl core::fmt::Debug for ChannelOutput {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ChannelOutput")
            .field("channel_id", &self.channel_id)
            .finish_non_exhaustive()
    }
}

/// Name of the endpoint operating system, as the session expects it.
#[cfg(feature = "webrtc")]
pub(crate) fn os_name() -> &'static str {
    if cfg!(windows) {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        "Unknown"
    }
}

/// A channel instance's processor, which marks the instance closed for its [`ChannelOutput`] when the server closes it.
struct InstanceProcessor {
    processor: Box<dyn DvcClientProcessor>,
    open: Arc<AtomicBool>,
}

ironrdp_pdu::impl_as_any!(InstanceProcessor);

impl DvcProcessor for InstanceProcessor {
    fn channel_name(&self) -> &str {
        self.processor.channel_name()
    }

    fn max_message_size(&self) -> Option<usize> {
        self.processor.max_message_size()
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.processor.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.processor.process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.open.store(false, Ordering::Release);
        self.processor.close(channel_id);
    }
}

impl DvcClientProcessor for InstanceProcessor {}
