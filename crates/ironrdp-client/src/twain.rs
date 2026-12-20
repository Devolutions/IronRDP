//! TWAIN scanner redirection over the `Microsoft::Windows::RDS::TWAINRedirection` channel.
//!
//! Requests run on a worker thread of `ironrdp-rdptwain-native`, which answers each one later through the session's
//! input queue.

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_rdptwain::{TwainClient, TwainHandler};
use ironrdp_rdptwain_native::{TwainRedirectionConfig, TwainResponder, create_handler};
use tracing::{debug, warn};

use crate::rdp::{DvcInstanceMessages, RdpInputEvent, RdpInputSender};

/// Registers the TWAIN redirection channel.
// UNTESTED: responses the worker thread sends later reach the server in request order on the channel that asked;
// no test runs a session with the channel.
pub(crate) fn attach(
    drdynvc: DrdynvcClient,
    config: &TwainRedirectionConfig,
    input_sender: &RdpInputSender,
) -> DrdynvcClient {
    let config = config.clone();
    let input_sender = input_sender.clone();
    drdynvc.with_dynamic_channel_factory(ironrdp_rdptwain::CHANNEL_NAME, move || {
        TwainChannel::new(&config, input_sender.clone())
    })
}

/// The TWAIN client of one channel instance, which marks the instance closed for the responses still on their way.
pub(crate) struct TwainChannel {
    client: TwainClient,
    open: Arc<AtomicBool>,
}

impl TwainChannel {
    fn new(config: &TwainRedirectionConfig, input_sender: RdpInputSender) -> Self {
        Self::with_handler(input_sender, |responder| create_handler(config, responder))
    }

    /// Creates the channel with the handler `make_handler` builds around the responder of this instance.
    pub(crate) fn with_handler(
        input_sender: RdpInputSender,
        make_handler: impl FnOnce(TwainResponder) -> Box<dyn TwainHandler>,
    ) -> Self {
        let open = Arc::new(AtomicBool::new(true));
        let instance = Arc::clone(&open);
        let responder: TwainResponder = Arc::new(move |channel_id, response| {
            if !instance.load(Ordering::Acquire) {
                debug!(channel_id, "Dropping a TWAIN response after its channel closed");
                return;
            }
            let messages = match ironrdp_rdptwain::encode_response(channel_id, &response) {
                Ok(messages) => messages,
                Err(error) => {
                    warn!(channel_id, %error, "Failed to encode a TWAIN response");
                    return;
                }
            };
            // The session drops the response if the channel closes before it is sent, even when the server reuses
            // the channel ID. The worker thread answers outside the async runtime, and waits for room rather than
            // drop a response the server waits for.
            let event = RdpInputEvent::SendDvcInstanceMessages(DvcInstanceMessages::new(
                channel_id,
                messages,
                Arc::clone(&instance),
            ));
            if !input_sender.blocking_send(event) {
                debug!(channel_id, "Dropping a TWAIN response after the session ended");
            }
        });
        Self {
            client: TwainClient::new(make_handler(responder)),
            open,
        }
    }

    fn mark_closed(&self) {
        self.open.store(false, Ordering::Release);
    }
}

impl_as_any!(TwainChannel);

impl DvcProcessor for TwainChannel {
    fn channel_name(&self) -> &str {
        self.client.channel_name()
    }

    fn max_message_size(&self) -> Option<usize> {
        self.client.max_message_size()
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.client.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.client.process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.mark_closed();
        self.client.close(channel_id);
    }
}

impl DvcClientProcessor for TwainChannel {}

impl Drop for TwainChannel {
    fn drop(&mut self) {
        self.mark_closed();
    }
}
