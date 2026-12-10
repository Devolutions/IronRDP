//! Sharing manager (server) side of the multiparty virtual channel.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::impl_as_any;
use ironrdp_pdu::gcc::{ChannelName, ChannelOptions};
use ironrdp_pdu::{PduResult, decode_err};
use ironrdp_svc::{SvcMessage, SvcProcessor, SvcProcessorMessages, SvcServerProcessor};
use tracing::{debug, trace};

use super::CHANNEL_NAME;
use super::pdu::{ChangeParticipantControlLevelPdu, EncomspOrder, OrderBatch, ShowWindowPdu, decode_orders};
use crate::{CHANNEL_OPTIONS, channel_message};

/// Messages for the participant, returned by [`EncomspServer`] functions.
pub type EncomspServerMessages = SvcProcessorMessages<EncomspServer>;

/// Receives the participant's requests.
///
/// Each method returns the orders to send back to the participant, all packed in one channel message.
pub trait EncomspServerHandler: Send + fmt::Debug {
    /// The participant asks for a different control level.
    ///
    /// Per [MS-RDPEMC] section 3.3.5.2.3, the sharing manager checks that the participant is entitled to the
    /// requested permissions and, when granting them, announces the new control level with a Participant-Created
    /// order.
    ///
    /// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
    fn change_participant_control_level(&mut self, pdu: ChangeParticipantControlLevelPdu) -> Vec<EncomspOrder>;

    /// The participant asks to display a shared window on the host desktop.
    ///
    /// The default ignores the request.
    fn show_window(&mut self, _pdu: ShowWindowPdu) -> Vec<EncomspOrder> {
        Vec::new()
    }
}

/// Server processor for the `encomsp` static virtual channel.
///
/// It decodes the participant's orders and reports them to an [`EncomspServerHandler`].
/// The sharing manager sends its notifications with [`EncomspServer::encode_orders`].
#[derive(Debug)]
pub struct EncomspServer {
    handler: Box<dyn EncomspServerHandler>,
}

impl EncomspServer {
    pub const NAME: ChannelName = CHANNEL_NAME;

    pub fn new(handler: Box<dyn EncomspServerHandler>) -> Self {
        Self { handler }
    }

    /// Packs `orders` in one channel message, or returns no message when `orders` is empty.
    pub fn encode_orders(orders: Vec<EncomspOrder>) -> EncomspServerMessages {
        if orders.is_empty() {
            Vec::new().into()
        } else {
            vec![channel_message(OrderBatch { orders })].into()
        }
    }

    fn handle_order(&mut self, order: EncomspOrder) -> Vec<EncomspOrder> {
        match order {
            EncomspOrder::ChangeParticipantControlLevel(pdu) => self.handler.change_participant_control_level(pdu),
            EncomspOrder::ShowWindow(pdu) => self.handler.show_window(pdu),
            EncomspOrder::Unknown(order) => {
                trace!(order_type = order.order_type, "Ignored unknown order");
                Vec::new()
            }
            order => {
                debug!(
                    order_type = order.order_type(),
                    "Ignored sharing manager order sent by the client"
                );
                Vec::new()
            }
        }
    }
}

impl_as_any!(EncomspServer);

impl SvcProcessor for EncomspServer {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn channel_options(&self) -> ChannelOptions {
        CHANNEL_OPTIONS
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        // All orders are decoded before any is reported, so a malformed message reports nothing.
        let orders = decode_orders(payload).map_err(|e| decode_err!(e))?;
        let mut responses = Vec::new();
        for order in orders {
            responses.extend(self.handle_order(order));
        }
        Ok(Self::encode_orders(responses).into())
    }
}

impl SvcServerProcessor for EncomspServer {}
