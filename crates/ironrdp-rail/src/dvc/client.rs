//! Client processors for the RAIL dynamic virtual channels.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use ironrdp_core::{ReadCursor, decode, impl_as_any};
use ironrdp_dvc::ironrdp_pdu::PduResult;
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use tracing::{debug, warn};

use super::{
    CAPABILITY_VERSION_1, CHANNEL_NAME, CapsAdvertisePdu, CapsConfirmPdu, MAX_PDU_TYPE, ORDER_TYPE_CAPS_CONFIRM,
    V2_CHANNEL_NAME, V2CapsAdvertisePdu, V2CapsConfirmPdu, read_v2_pdu_type, v2_pdu_type,
};
use crate::RailPdu;

impl DvcEncode for RailPdu {}
impl DvcEncode for CapsAdvertisePdu {}
impl DvcEncode for CapsConfirmPdu {}
impl DvcEncode for V2CapsAdvertisePdu {}
impl DvcEncode for V2CapsConfirmPdu {}

/// Host behavior for [`RailDvcClient`].
///
/// The processor calls it from the session loop, so it must return promptly.
pub trait RailDvcHandler: Send {
    /// The server confirmed the capabilities, which on this channel takes the place of the server handshake.
    ///
    /// `max_pdu_type` is the server's value capped at [`MAX_PDU_TYPE`].
    /// Returns the PDUs to send, such as client system parameters.
    /// They must not include handshake or client status PDUs, which the capability exchange replaces.
    fn channel_established(&mut self, max_pdu_type: u16, flags: u32) -> Vec<RailPdu>;

    /// A RAIL PDU arrived after the capability exchange.
    ///
    /// Returns the PDUs to send in response.
    fn rail_pdu(&mut self, pdu: RailPdu) -> Vec<RailPdu>;

    /// The channel closed, or the capability exchange failed.
    fn channel_closed(&mut self) {}
}

/// What the RAIL dynamic channel delivered to a [`RailDvcEvents`] queue.
#[derive(Debug)]
pub enum RailDvcEvent {
    /// The server confirmed the capabilities.
    Established,
    /// A RAIL PDU arrived after the capability exchange.
    Pdu(RailPdu),
    /// The channel closed, or the capability exchange failed.
    Closed,
}

/// A [`RailDvcHandler`] that queues what the RAIL dynamic channel received, in order, for the static channel's
/// [`RailClient`](crate::client::RailClient) to handle.
///
/// Clones share one queue, so the holder of a clone still learns that the channel closed after the channel
/// itself can no longer be looked up.
/// It answers nothing itself: the PDUs to send come from the `RailClient` that handles the events.
#[derive(Debug, Clone, Default)]
pub struct RailDvcEvents(Arc<Mutex<VecDeque<RailDvcEvent>>>);

impl RailDvcEvents {
    fn push(&self, event: RailDvcEvent) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push_back(event);
    }

    /// Removes and returns the queued events, oldest first.
    pub fn take(&self) -> VecDeque<RailDvcEvent> {
        core::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl RailDvcHandler for RailDvcEvents {
    fn channel_established(&mut self, max_pdu_type: u16, flags: u32) -> Vec<RailPdu> {
        debug!(max_pdu_type, flags, "RAIL dynamic channel established");
        self.push(RailDvcEvent::Established);
        Vec::new()
    }

    fn rail_pdu(&mut self, pdu: RailPdu) -> Vec<RailPdu> {
        self.push(RailDvcEvent::Pdu(pdu));
        Vec::new()
    }

    fn channel_closed(&mut self) {
        self.push(RailDvcEvent::Closed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Negotiating,
    Established { max_pdu_type: u16, flags: u32 },
    Failed,
}

/// Client processor for `Microsoft::Windows::RDS::RAIL`.
///
/// When the channel opens it advertises the client's capabilities, then waits for the server to confirm them.
/// After that it decodes every message as a [`RailPdu`] and hands it to the [`RailDvcHandler`].
/// Client-initiated PDUs are sent by boxing them as [`DvcMessage`]s on this channel.
pub struct RailDvcClient {
    handler: Box<dyn RailDvcHandler>,
    client_status_flags: u32,
    state: State,
}

impl core::fmt::Debug for RailDvcClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RailDvcClient")
            .field("client_status_flags", &self.client_status_flags)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl RailDvcClient {
    /// Creates the processor.
    ///
    /// `client_status_flags` are [`ClientStatusPdu`](crate::ClientStatusPdu) flags.
    /// The capability advertisement leaves out [`CLIENT_STATUS_FLAGS_NOT_ADVERTISED`](super::CLIENT_STATUS_FLAGS_NOT_ADVERTISED), as Windows App does.
    pub fn new(handler: Box<dyn RailDvcHandler>, client_status_flags: u32) -> Self {
        Self {
            handler,
            client_status_flags,
            state: State::Closed,
        }
    }

    /// Returns the negotiated highest PDU type and capability flags once the server confirmed the capabilities.
    pub fn negotiated(&self) -> Option<(u16, u32)> {
        match self.state {
            State::Established { max_pdu_type, flags } => Some((max_pdu_type, flags)),
            State::Closed | State::Negotiating | State::Failed => None,
        }
    }

    fn handle_caps_confirm(&mut self, payload: &[u8]) -> Vec<DvcMessage> {
        let confirm: CapsConfirmPdu = match decode(payload) {
            Ok(confirm) => confirm,
            Err(error) => {
                warn!(%error, "RAIL capability negotiation failed");
                return self.fail();
            }
        };

        // The server must confirm the capability set version the client advertised.
        let capability = confirm.capability;
        if capability.version != CAPABILITY_VERSION_1 {
            warn!(version = capability.version, "RAIL capability negotiation failed");
            return self.fail();
        }

        // Windows App reads the values only from a set of exactly the size it writes, and otherwise keeps the ones in force.
        let (max_pdu_type, flags) = if capability.trailing.is_empty() {
            (capability.max_pdu_type.min(MAX_PDU_TYPE), capability.flags)
        } else {
            self.negotiated().unwrap_or((0, 0))
        };

        debug!(max_pdu_type, flags, "RAIL capabilities confirmed");
        self.state = State::Established { max_pdu_type, flags };
        into_dvc_messages(self.handler.channel_established(max_pdu_type, flags))
    }

    fn fail(&mut self) -> Vec<DvcMessage> {
        // Windows App closes the channel; without a way to close it from here, ignore the rest of its traffic.
        // UNTESTED: how a server reacts to a client that stays silent instead of closing the channel.
        self.state = State::Failed;
        self.handler.channel_closed();
        Vec::new()
    }
}

impl_as_any!(RailDvcClient);

impl DvcProcessor for RailDvcClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "RAIL dynamic channel opened, advertising capabilities");
        self.state = State::Negotiating;
        Ok(vec![Box::new(CapsAdvertisePdu::new(self.client_status_flags))])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // Windows App drops a message shorter than the header, so a truncated one cannot fail the negotiation.
        let Some(order_type) = payload
            .get(..super::HEADER_SIZE)
            .and_then(|header| ReadCursor::new(header).try_read_u16().ok())
        else {
            warn!("Ignoring a RAIL dynamic channel message shorter than its header");
            return Ok(Vec::new());
        };

        if self.state == State::Failed {
            return Ok(Vec::new());
        }

        if order_type == ORDER_TYPE_CAPS_CONFIRM {
            return Ok(self.handle_caps_confirm(payload));
        }

        if !matches!(self.state, State::Established { .. }) {
            warn!(
                order_type,
                "Ignoring a RAIL PDU received before the capability exchange"
            );
            return Ok(Vec::new());
        }

        match decode::<RailPdu>(payload) {
            Ok(pdu) => Ok(into_dvc_messages(self.handler.rail_pdu(pdu))),
            Err(error) => {
                warn!(%error, order_type, "Ignoring malformed RAIL PDU");
                Ok(Vec::new())
            }
        }
    }

    fn close(&mut self, _channel_id: u32) {
        debug!("RAIL dynamic channel closed");
        let was_open = matches!(self.state, State::Negotiating | State::Established { .. });
        self.state = State::Closed;
        if was_open {
            self.handler.channel_closed();
        }
    }
}

impl DvcClientProcessor for RailDvcClient {}

/// Host behavior for [`RailV2DvcClient`].
///
/// The processor calls it from the session loop, so it must return promptly.
pub trait RailV2DvcHandler: Send {
    /// The server confirmed the capabilities.
    fn channel_established(&mut self, max_pdu_type: u16, flags: u32);

    /// A PDU other than a capability confirmation arrived after the capability exchange.
    ///
    /// `pdu` is the whole message, header included; see [`v2_pdu_type`] for known types.
    fn pdu_received(&mut self, pdu_type: u16, pdu: &[u8]);

    /// The channel closed.
    fn channel_closed(&mut self) {}
}

/// Client processor for `Microsoft::Windows::RDS::RAILV2`.
///
/// It performs the capability exchange and hands every later PDU, undecoded, to the [`RailV2DvcHandler`].
pub struct RailV2DvcClient {
    handler: Box<dyn RailV2DvcHandler>,
    flags: u32,
    established: bool,
}

impl core::fmt::Debug for RailV2DvcClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RailV2DvcClient")
            .field("flags", &self.flags)
            .field("established", &self.established)
            .finish_non_exhaustive()
    }
}

impl RailV2DvcClient {
    /// Creates the processor, which advertises `flags` in its capability set.
    pub fn new(handler: Box<dyn RailV2DvcHandler>, flags: u32) -> Self {
        Self {
            handler,
            flags,
            established: false,
        }
    }
}

impl_as_any!(RailV2DvcClient);

impl DvcProcessor for RailV2DvcClient {
    fn channel_name(&self) -> &str {
        V2_CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "RAIL V2 dynamic channel opened, advertising capabilities");
        self.established = false;
        Ok(vec![Box::new(V2CapsAdvertisePdu::new(self.flags))])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // Windows App drops messages shorter than the 32-bit word holding the type.
        let Some(pdu_type) = payload.get(..4).and_then(read_v2_pdu_type) else {
            warn!("Ignoring a RAIL V2 message shorter than its header");
            return Ok(Vec::new());
        };

        if pdu_type == v2_pdu_type::CAPS_CONFIRM {
            match decode::<V2CapsConfirmPdu>(payload) {
                Ok(confirm) => {
                    debug!(confirm.max_pdu_type, confirm.flags, "RAIL V2 capabilities confirmed");
                    self.established = true;
                    self.handler.channel_established(confirm.max_pdu_type, confirm.flags);
                }
                Err(error) => warn!(%error, "Ignoring malformed RAIL V2 capability confirmation"),
            }
        } else if self.established {
            self.handler.pdu_received(pdu_type, payload);
        } else {
            warn!(
                pdu_type,
                "Ignoring a RAIL V2 PDU received before the capability exchange"
            );
        }
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        debug!("RAIL V2 dynamic channel closed");
        self.established = false;
        self.handler.channel_closed();
    }
}

impl DvcClientProcessor for RailV2DvcClient {}

fn into_dvc_messages(pdus: Vec<RailPdu>) -> Vec<DvcMessage> {
    pdus.into_iter().map(|pdu| -> DvcMessage { Box::new(pdu) }).collect()
}
