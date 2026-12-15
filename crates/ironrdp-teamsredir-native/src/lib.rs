#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

use std::sync::Arc;

use ironrdp_pdu::PduResult;
use ironrdp_svc::SvcMessage;

pub mod slimcore;
#[cfg(feature = "webrtc")]
pub mod webrtc;
#[cfg(all(windows, feature = "webview"))]
pub mod webview;

/// Delivers messages that a backend produces outside of the channel's `process` call, such as the answer to a request
/// that completed asynchronously.
///
/// The messages are already encoded for the dynamic channel with the given ID; the integrator forwards them through
/// its session transport.
pub type ChannelSender = Arc<dyn Fn(u32, Vec<SvcMessage>) -> PduResult<()> + Send + Sync>;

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
    sender: ChannelSender,
}

impl ChannelOutput {
    pub(crate) fn new(channel_id: u32, sender: ChannelSender) -> Self {
        Self { channel_id, sender }
    }

    /// Encodes `message` for the channel and hands it to the integrator.
    pub(crate) fn send(&self, message: ironrdp_dvc::DvcMessage) {
        let result =
            ironrdp_dvc::encode_dvc_messages(self.channel_id, vec![message], ironrdp_svc::ChannelFlags::empty())
                .map_err(|error| ironrdp_pdu::encode_err!(error))
                .and_then(|messages| (self.sender)(self.channel_id, messages));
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
