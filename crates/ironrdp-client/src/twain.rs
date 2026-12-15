//! TWAIN scanner redirection over the `Microsoft::Windows::RDS::TWAINRedirection` channel.
//!
//! Requests run on a worker thread of `ironrdp-rdptwain-native`, which answers each one later through the session's
//! input queue.

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_rdptwain::TwainClient;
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
struct TwainChannel {
    client: TwainClient,
    open: Arc<AtomicBool>,
}

impl TwainChannel {
    fn new(config: &TwainRedirectionConfig, input_sender: RdpInputSender) -> Self {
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
            client: TwainClient::new(create_handler(config, responder)),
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

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: regression a deferred response queued before its channel closed must not reach a later instance that
    // reuses the channel ID (#2766 review)
    #[test]
    fn responses_of_a_closed_instance_are_dropped() {
        let (input_sender, _input, _ordered, _, _) = RdpInputSender::channel_with_close_signal(1);
        let mut channel = TwainChannel::new(&TwainRedirectionConfig::default(), input_sender);
        let sent = DvcInstanceMessages::new(7, Vec::new(), Arc::clone(&channel.open));
        let queued = DvcInstanceMessages::new(7, Vec::new(), Arc::clone(&channel.open));
        assert!(sent.into_open().is_some());

        channel.close(7);

        assert!(queued.into_open().is_none());
    }

    // oracle: regression a processor dropped without a close marks its instance closed too (#2766 review)
    #[test]
    fn dropping_an_instance_without_close_marks_it_closed() {
        let (input_sender, _input, _ordered, _, _) = RdpInputSender::channel_with_close_signal(1);
        let channel = TwainChannel::new(&TwainRedirectionConfig::default(), input_sender);
        let queued = DvcInstanceMessages::new(7, Vec::new(), Arc::clone(&channel.open));

        drop(channel);

        assert!(queued.into_open().is_none());
    }
}
