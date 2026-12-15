//! TWAIN scanner redirection over the `Microsoft::Windows::RDS::TWAINRedirection` channel.
//!
//! Requests run on a worker thread of `ironrdp-rdptwain-native`, which answers each one later through the session's
//! input queue.

use std::sync::Arc;

use ironrdp_dvc::DrdynvcClient;
use ironrdp_rdptwain::TwainClient;
use ironrdp_rdptwain_native::{TwainRedirectionConfig, TwainResponder, create_handler};
use tracing::{debug, warn};

use crate::rdp::{RdpInputEvent, RdpInputSender};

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
        let input_sender = input_sender.clone();
        let responder: TwainResponder = Arc::new(move |channel_id, response| {
            let messages = match ironrdp_rdptwain::encode_response(channel_id, &response) {
                Ok(messages) => messages,
                Err(error) => {
                    warn!(channel_id, %error, "Failed to encode a TWAIN response");
                    return;
                }
            };
            // The worker thread answers outside the async runtime, and waits for room rather than drop a response the
            // server waits for.
            if !input_sender.blocking_send(RdpInputEvent::SendDvcMessages { channel_id, messages }) {
                debug!(channel_id, "Dropping a TWAIN response after the session ended");
            }
        });
        TwainClient::new(create_handler(&config, responder))
    })
}
