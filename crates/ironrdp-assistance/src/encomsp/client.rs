//! Participant (client) side of the multiparty virtual channel.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::impl_as_any;
use ironrdp_pdu::gcc::{ChannelName, ChannelOptions};
use ironrdp_pdu::{PduResult, decode_err};
use ironrdp_svc::{SvcClientProcessor, SvcMessage, SvcProcessor, SvcProcessorMessages};
use tracing::{debug, trace};

use super::CHANNEL_NAME;
use super::pdu::{
    ApplicationCreatedPdu, ApplicationRemovedPdu, ChangeParticipantControlLevelPdu,
    ChangeParticipantControlLevelResponsePdu, ControlLevelFlags, EncomspOrder, FilterStateUpdatedPdu,
    ParticipantCreatedPdu, ParticipantFlags, ParticipantRemovedPdu, ShowWindowPdu, WindowCreatedPdu,
    WindowRegionUpdatePdu, WindowRemovedPdu, decode_orders,
};
use crate::{CHANNEL_OPTIONS, channel_message};

/// Messages for the sharing manager, returned by [`EncomspClient`] methods.
pub type EncomspClientMessages = SvcProcessorMessages<EncomspClient>;

/// Receives the sharing manager's notifications.
///
/// Every method defaults to ignoring the notification, as [MS-RDPEMC] section 3.1.1 lets a participant discard any
/// of them.
/// Applications, windows and participants are announced and updated by the same orders: a created order for an ID
/// already known replaces that record.
///
/// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
pub trait EncomspClientHandler: Send + fmt::Debug {
    /// Application filtering was enabled or disabled; the sharing manager is about to send updated application and
    /// window lists, so the current ones should be cleared.
    fn filter_state_updated(&mut self, _pdu: FilterStateUpdatedPdu) {}

    /// An application was created or its information changed.
    fn application_created(&mut self, _pdu: ApplicationCreatedPdu) {}

    /// An application, and every window it owns, was removed.
    fn application_removed(&mut self, _pdu: ApplicationRemovedPdu) {}

    /// A window was created or its information changed.
    fn window_created(&mut self, _pdu: WindowCreatedPdu) {}

    /// A window was removed.
    fn window_removed(&mut self, _pdu: WindowRemovedPdu) {}

    /// The rectangle of an application window changed.
    fn window_region_updated(&mut self, _pdu: WindowRegionUpdatePdu) {}

    /// A participant joined or its control level changed.
    ///
    /// [`ParticipantFlags::IS_PARTICIPANT`] marks the order describing this participant.
    fn participant_created(&mut self, _pdu: ParticipantCreatedPdu) {}

    /// A participant left the sharing session.
    fn participant_removed(&mut self, _pdu: ParticipantRemovedPdu) {}

    /// The sharing manager accepted or rejected a control level change request.
    fn control_level_change_response(&mut self, _pdu: ChangeParticipantControlLevelResponsePdu) {}

    /// The host suspended sharing.
    fn graphics_stream_paused(&mut self) {}

    /// The host resumed sharing.
    fn graphics_stream_resumed(&mut self) {}
}

/// Client processor for the `encomsp` static virtual channel.
///
/// It decodes the sharing manager's orders, reports them to an [`EncomspClientHandler`], and builds the
/// participant's control level and show window requests.
#[derive(Debug)]
pub struct EncomspClient {
    handler: Box<dyn EncomspClientHandler>,
    participant_id: Option<u32>,
}

impl EncomspClient {
    pub const NAME: ChannelName = CHANNEL_NAME;

    pub fn new(handler: Box<dyn EncomspClientHandler>) -> Self {
        Self {
            handler,
            participant_id: None,
        }
    }

    /// The ID the sharing manager assigned to this participant, once a Participant-Created order with
    /// [`ParticipantFlags::IS_PARTICIPANT`] was received.
    pub fn participant_id(&self) -> Option<u32> {
        self.participant_id
    }

    /// Asks the sharing manager for the control level described by `flags`.
    ///
    /// The request names this participant's ID, or 0 while the sharing manager has not assigned one.
    pub fn change_control_level(&self, flags: ControlLevelFlags) -> EncomspClientMessages {
        let pdu = ChangeParticipantControlLevelPdu {
            flags,
            participant_id: self.participant_id.unwrap_or(0),
        };
        vec![channel_message(pdu)].into()
    }

    /// Asks to view and interact with the shared desktop.
    pub fn request_control(&self) -> EncomspClientMessages {
        self.change_control_level(ControlLevelFlags::REQUEST_VIEW | ControlLevelFlags::REQUEST_INTERACT)
    }

    /// Gives up interaction and keeps viewing the shared desktop.
    pub fn release_control(&self) -> EncomspClientMessages {
        self.change_control_level(ControlLevelFlags::REQUEST_VIEW)
    }

    /// Asks the sharing manager to display the shared window `wnd_id` on the host desktop.
    pub fn show_window(wnd_id: u32) -> EncomspClientMessages {
        vec![channel_message(ShowWindowPdu { wnd_id })].into()
    }

    fn handle_order(&mut self, order: EncomspOrder) {
        match order {
            EncomspOrder::FilterStateUpdated(pdu) => self.handler.filter_state_updated(pdu),
            EncomspOrder::ApplicationCreated(pdu) => self.handler.application_created(pdu),
            EncomspOrder::ApplicationRemoved(pdu) => self.handler.application_removed(pdu),
            EncomspOrder::WindowCreated(pdu) => self.handler.window_created(pdu),
            EncomspOrder::WindowRemoved(pdu) => self.handler.window_removed(pdu),
            EncomspOrder::WindowRegionUpdate(pdu) => self.handler.window_region_updated(pdu),
            EncomspOrder::ParticipantCreated(pdu) => {
                if pdu.flags.contains(ParticipantFlags::IS_PARTICIPANT) {
                    debug!(participant_id = pdu.participant_id, "Received own participant ID");
                    self.participant_id = Some(pdu.participant_id);
                }
                self.handler.participant_created(pdu);
            }
            EncomspOrder::ParticipantRemoved(pdu) => {
                if self.participant_id == Some(pdu.participant_id) {
                    self.participant_id = None;
                }
                self.handler.participant_removed(pdu);
            }
            EncomspOrder::ChangeParticipantControlLevelResponse(pdu) => self.handler.control_level_change_response(pdu),
            EncomspOrder::GraphicsStreamPaused(_) => self.handler.graphics_stream_paused(),
            EncomspOrder::GraphicsStreamResumed(_) => self.handler.graphics_stream_resumed(),
            EncomspOrder::ShowWindow(_) | EncomspOrder::ChangeParticipantControlLevel(_) => {
                debug!(
                    order_type = order.order_type(),
                    "Ignored participant order sent by the server"
                );
            }
            EncomspOrder::Unknown(order) => {
                trace!(order_type = order.order_type, "Ignored unknown order");
            }
        }
    }
}

impl_as_any!(EncomspClient);

impl SvcProcessor for EncomspClient {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn channel_options(&self) -> ChannelOptions {
        CHANNEL_OPTIONS
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        // All orders are decoded before any is reported, so a malformed message reports nothing.
        let orders = decode_orders(payload).map_err(|e| decode_err!(e))?;
        for order in orders {
            self.handle_order(order);
        }
        Ok(Vec::new())
    }
}

impl SvcClientProcessor for EncomspClient {}
