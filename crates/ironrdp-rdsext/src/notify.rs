//! UI Automation notify channel.
//!
//! The channel is unidirectional: the client sends an empty message, and Windows App ignores anything the server
//! sends.
//! Windows App sends the notification when the user presses Ctrl+Alt+Home, the shortcut that activates the client's
//! connection bar.
//! See [the notify section of `PROTOCOL.md`][protocol].
//!
//! [protocol]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#ui-automation-notify

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, trace};

/// Dynamic virtual channel name of the UI Automation notify channel.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::Notify";

/// The notification: a message with no bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NotifyPdu;

impl NotifyPdu {
    const NAME: &'static str = "UIA_NOTIFY_PDU";
}

impl Encode for NotifyPdu {
    fn encode(&self, _dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        0
    }
}

impl<'de> Decode<'de> for NotifyPdu {
    /// Decodes the notification, ignoring any bytes as Windows App does.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        src.read_remaining();
        Ok(Self)
    }
}

impl DvcEncode for NotifyPdu {}

/// Client processor for `Microsoft::Windows::RDS::Notify`.
#[derive(Debug, Default)]
pub struct NotifyClient {
    channel_id: Option<u32>,
}

impl NotifyClient {
    pub fn new() -> Self {
        Self::default()
    }

    /// Encodes the notification Windows App sends when the user activates its connection bar with Ctrl+Alt+Home.
    pub fn notify(&self) -> PduResult<Vec<SvcMessage>> {
        let Some(channel_id) = self.channel_id else {
            return Err(pdu_other_err!("NotifyClient::notify", "notify channel is not open"));
        };

        encode_dvc_messages(channel_id, vec![Box::new(NotifyPdu)], ChannelFlags::empty())
            .map_err(|error| encode_err!(error))
    }
}

impl_as_any!(NotifyClient);

impl DvcProcessor for NotifyClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = Some(channel_id);
        debug!(channel_id, "Notify channel is active");
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        trace!(
            length = payload.len(),
            "Ignoring data on the unidirectional notify channel"
        );
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        self.channel_id = None;
        debug!("Notify channel closed");
    }
}

impl DvcClientProcessor for NotifyClient {}
