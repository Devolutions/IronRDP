//! RemoteApp over the `Microsoft::Windows::RDS::RAIL` and `Microsoft::Windows::RDS::RAILV2` dynamic virtual channels.
//!
//! On the RAIL dynamic channel a capability exchange replaces the static channel's handshake, after
//! which the channel carries the ordinary RAIL PDUs. The session's [`RailClient`] handles them as it
//! does those of the `rail` static channel, which stays registered for servers that do not open the
//! dynamic channel. RAILV2 PDUs are not decoded, so that channel only logs them.

use ironrdp_dvc::{DrdynvcClient, DvcMessageBatch, DynamicChannelId};
use ironrdp_rail::dvc::client::{RailDvcClient, RailDvcEvent, RailDvcEvents, RailV2DvcClient, RailV2DvcHandler};
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionResult};
use ironrdp_svc::SvcMessage;
use tracing::{debug, trace};

use crate::config::ChannelConfig;
use crate::rail::RailClient;
use crate::svc_transport::{self, SvcRoute};

/// Logs the RAILV2 traffic, whose PDUs are not decoded.
#[derive(Debug)]
struct RailV2Log;

impl RailV2DvcHandler for RailV2Log {
    fn channel_established(&mut self, max_pdu_type: u16, flags: u32) {
        debug!(
            max_pdu_type,
            flags, "RAIL V2 dynamic channel established; its PDUs are only logged"
        );
    }

    fn pdu_received(&mut self, pdu_type: u16, pdu: &[u8]) {
        trace!(pdu_type, length = pdu.len(), "Ignoring a RAIL V2 PDU");
    }

    fn channel_closed(&mut self) {
        debug!("RAIL V2 dynamic channel closed");
    }
}

/// Registers the RAIL dynamic channels `channels` enables, and returns `rail_client` ready to handle them.
pub(crate) fn attach(drdynvc: &mut DrdynvcClient, mut rail_client: RailClient, channels: &ChannelConfig) -> RailClient {
    if channels.rail_dvc {
        // The client has neither the behavior that capability flag 0x1 turns off nor RemoteApp V2, which flag 0x2 keeps on.
        let events = RailDvcEvents::default();
        drdynvc.attach_dynamic_channel(RailDvcClient::new(
            Box::new(events.clone()),
            rail_client.client_status_flags(),
        ));
        rail_client = rail_client.with_dvc_events(events);
    }
    if channels.rail_v2_dvc {
        // UNTESTED: which capability flags a server expects; Windows App sets at most bit 0x1, of unknown meaning.
        drdynvc.attach_dynamic_channel(RailV2DvcClient::new(Box::new(RailV2Log), 0));
    }
    rail_client
}

/// Returns the RAIL dynamic channel once the server confirmed the capabilities on it, after which RAIL PDUs go there.
pub(crate) fn established_channel(active_stage: &ActiveStage) -> Option<DynamicChannelId> {
    let channel = active_stage.get_dvc::<RailDvcClient>()?;
    channel.processor().negotiated().map(|_| channel.channel_id())
}

/// Hands what the RAIL dynamic channel received to the session's [`RailClient`] and sends its answers with the iteration.
///
/// Returns whether `dvc_batch` now holds them, in which case they must be routed for the RAIL
/// channel rather than for the request that produced the iteration.
///
/// UNTESTED: this runs after every session loop iteration, including iterations that process data
/// from a Soft-Sync tunnel, because the received PDUs wait until it runs.
/// When adding a loop path that processes server data, check that it reaches this call.
pub(crate) fn pump(
    active_stage: &mut ActiveStage,
    outputs: &mut Vec<ActiveStageOutput>,
    dvc_batch: &mut Option<DvcMessageBatch>,
) -> SessionResult<bool> {
    let Some(events) = active_stage
        .get_svc_processor::<RailClient>()
        .and_then(RailClient::dvc_events)
        .cloned()
    else {
        return Ok(false);
    };

    let channel_id = active_stage
        .get_dvc::<RailDvcClient>()
        .map(|channel| channel.channel_id());
    // Only the batch reaches a Soft-Sync tunnel, so answers on a tunneled channel wait for an iteration without another batch.
    if dvc_batch.is_some()
        && channel_id.is_some_and(|channel_id| active_stage.dvc_tunnel_for_channel(channel_id).is_some())
    {
        return Ok(false);
    }

    let received = events.take();
    if received.is_empty() {
        return Ok(false);
    }
    let Some(rail_client) = active_stage.get_svc_processor_mut::<RailClient>() else {
        return Ok(false);
    };
    let mut messages: Vec<SvcMessage> = Vec::new();
    for event in received {
        let answers = match event {
            RailDvcEvent::Established => rail_client.establish_dynamic_channel(),
            RailDvcEvent::Pdu(pdu) => rail_client.process_pdu(pdu),
            RailDvcEvent::Closed => {
                // Answers meant for the closed channel can no longer be sent.
                messages.clear();
                rail_client.dynamic_channel_closed();
                continue;
            }
        };
        messages.extend(Vec::from(
            answers.map_err(|error| ironrdp_session::custom_err!("RAIL", error))?,
        ));
    }

    let Some(channel_id) = channel_id else {
        if !messages.is_empty() {
            debug!("Dropping RAIL PDUs because the RAIL dynamic channel closed");
        }
        return Ok(false);
    };
    let outgoing = SvcRoute::Dynamic(channel_id).encode(active_stage, messages)?;
    let had_batch = dvc_batch.is_some();
    svc_transport::push(outgoing, outputs, dvc_batch);
    Ok(!had_batch && dvc_batch.is_some())
}
