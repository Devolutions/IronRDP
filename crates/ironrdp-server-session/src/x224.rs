use alloc::collections::VecDeque;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{MonotonicInstant, decode};
use ironrdp_displaycontrol::server::DisplayControlServer;
use ironrdp_dvc::DrdynvcServer;
use ironrdp_dvc::pdu::{DrdynvcServerPdu, SoftSyncTunnelType};
use ironrdp_pdu::input::InputEventPdu;
use ironrdp_pdu::mcs::{self, SendDataRequest};
use ironrdp_pdu::rdp;
use ironrdp_pdu::rdp::headers::ShareControlPdu;
use ironrdp_pdu::x224::X224;
use ironrdp_svc::{StaticChannelId, StaticChannelSet, SvcMessage, SvcProcessor, server_encode_svc_messages};
use tracing::{debug, trace, warn};

use crate::ainput::AInputHandler;
use crate::autodetect::{AutoDetectManager, AutoDetectOutcome};
use crate::{
    AutoDetectMeasurement, MouseEvent, ServerActiveStageOutput, ServerSessionError, ServerSessionErrorExt as _,
    ServerSessionResult, ServerSessionResultExt as _,
};

/// Tunnel payloads held while a Soft-Sync response is pending; beyond this the
/// client is sending far more than the handful of messages the race allows.
const MAX_EARLY_TUNNEL_PAYLOADS: usize = 64;

/// Processes slow-path frames: MCS data on the I/O channel, the message channel and static virtual channels.
pub(crate) struct Processor {
    /// The static channels this connection negotiated.
    static_channels: StaticChannelSet,
    user_channel_id: u16,
    io_channel_id: u16,
    message_channel_id: Option<u16>,
    /// Auto-detect state, present when the server has auto-detect enabled.
    ///
    /// Probes in flight, RTT samples and the session-lifetime lowest RTT all
    /// describe this connection's network path.
    autodetect: Option<AutoDetectManager>,
    /// Whether this connection negotiated SOFT_SYNC_TCP_TO_UDP, one of the two
    /// conditions for migrating a channel onto the sideband transport (see
    /// [`Self::udp_migration_allowed`]).
    soft_sync_negotiated: bool,
    /// Whether this connection may migrate EGFX onto the sideband transport.
    /// MS-RDPEDYC 3.1.5.3/3.3.5.3.1: Soft-Sync MUST NOT be used unless both
    /// peers negotiated SOFT_SYNC_TCP_TO_UDP and a successful Initiate
    /// Multitransport Response was received. Activation sets it when the
    /// response came during finalization; the message-channel handler sets it
    /// when the response comes later, which is the usual case with mstsc,
    /// whose UDP bootstrap outlasts the TCP finalization.
    udp_migration_allowed: bool,
    /// Whether the sideband UDP transport is up.
    udp_available: bool,
    /// Whether this connection's EGFX data has started going over the
    /// sideband transport, so the switch is logged once.
    egfx_on_udp: bool,
    /// Tunnel payloads that arrived while a Soft-Sync request was waiting for
    /// its response. The client writes on the tunnel right after sending the
    /// response over TCP, so its first tunnel data can overtake it; this holds
    /// that data until the response is in instead of dropping it.
    early_tunnel_payloads: VecDeque<Vec<u8>>,
    /// Whether the client asked the server to stop sending display updates
    /// (`SuppressOutput { desktop_rect: None }`).
    display_suppressed: bool,
}

pub(crate) struct ProcessorConfig {
    pub(crate) static_channels: StaticChannelSet,
    pub(crate) user_channel_id: u16,
    pub(crate) io_channel_id: u16,
    pub(crate) message_channel_id: Option<u16>,
    pub(crate) autodetect: bool,
    pub(crate) soft_sync_negotiated: bool,
    pub(crate) multitransport_response_success: Option<bool>,
}

impl Processor {
    pub(crate) fn new(config: ProcessorConfig) -> Self {
        let ProcessorConfig {
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id,
            autodetect,
            soft_sync_negotiated,
            multitransport_response_success,
        } = config;

        Self {
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id,
            autodetect: autodetect.then(AutoDetectManager::new),
            soft_sync_negotiated,
            udp_migration_allowed: soft_sync_negotiated && multitransport_response_success == Some(true),
            udp_available: false,
            egfx_on_udp: false,
            early_tunnel_payloads: VecDeque::new(),
            display_suppressed: false,
        }
    }

    /// Applies the multitransport results of a reactivation.
    ///
    /// Both flags are only ever raised, never lowered: a deactivation-reactivation does not repeat
    /// the multitransport exchange, and must not take back a migration the session may already be using.
    pub(crate) fn reactivate(&mut self, soft_sync_negotiated: bool, multitransport_response_success: Option<bool>) {
        self.soft_sync_negotiated |= soft_sync_negotiated;
        self.udp_migration_allowed |= self.soft_sync_negotiated && multitransport_response_success == Some(true);
    }

    pub(crate) fn get_svc_processor<T: SvcProcessor + 'static>(&self) -> Option<&T> {
        self.static_channels
            .get_by_type::<T>()
            .and_then(|svc| svc.channel_processor_downcast_ref())
    }

    pub(crate) fn get_svc_processor_mut<T: SvcProcessor + 'static>(&mut self) -> Option<&mut T> {
        self.static_channels
            .get_by_type_mut::<T>()
            .and_then(|svc| svc.channel_processor_downcast_mut())
    }

    pub(crate) fn get_channel_id_by_type<T: SvcProcessor + 'static>(&self) -> Option<StaticChannelId> {
        self.static_channels.get_channel_id_by_type::<T>()
    }

    pub(crate) fn udp_transport_opened(&mut self) {
        self.udp_available = true;
    }

    /// Decides whether the connection survives the loss of its UDP transport.
    ///
    /// Soft-Sync only moves channels onto a tunnel ([MS-RDPEDYC] 2.2.5.1 "Soft-Sync Request PDU"
    /// has no TCP tunnel type), its request promised no more of their data over TCP
    /// (SOFT_SYNC_TCP_FLUSHED), and the tunnel lasts as long as the connection ([MS-RDPEMT] 1.3.3
    /// "Connection Termination"). A client whose channels moved has nowhere left to read them, so
    /// the connection ends and the client can reconnect, rather than keep a session it cannot draw.
    ///
    /// [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/
    /// [MS-RDPEMT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemt/
    pub(crate) fn udp_transport_closed(&mut self) -> ServerSessionResult<()> {
        self.udp_available = false;
        if self.egfx_on_udp {
            warn!("UDP transport lost with EGFX on it, ending the connection");
            return Err(ServerSessionError::reason(
                "UDP transport",
                "lost with dynamic channels moved onto it",
            ));
        }
        Ok(())
    }

    pub(crate) fn process(
        &mut self,
        frame: &[u8],
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let message = decode::<X224<mcs::McsMessage<'_>>>(frame).map_err(ServerSessionError::decode)?;
        match message.0 {
            mcs::McsMessage::SendDataRequest(data) => {
                if data.channel_id == self.io_channel_id {
                    return self.process_io_channel(data);
                }
                if Some(data.channel_id) == self.message_channel_id {
                    return Ok(self.process_message_channel(now, data));
                }
                let user_channel_id = self.user_channel_id;
                let Some(svc) = self.static_channels.get_by_channel_id_mut(data.channel_id) else {
                    warn!(channel_id = data.channel_id, "Unexpected channel received");
                    return Ok(Vec::new());
                };
                let messages = svc
                    .process(&data.user_data)
                    .map_err(ServerSessionError::pdu)
                    .with_context("svc process")?;
                let mut outputs = Vec::new();
                if self.get_channel_id_by_type::<DrdynvcServer>() == Some(data.channel_id) {
                    outputs.extend(self.encode_drdynvc_output(data.channel_id, messages)?);
                    outputs.extend(self.take_dvc_events());
                    if self
                        .get_svc_processor::<DrdynvcServer>()
                        .is_some_and(DrdynvcServer::soft_sync_response_received)
                    {
                        while let Some(payload) = self.early_tunnel_payloads.pop_front() {
                            outputs.extend(self.process_udp_payload(&payload)?);
                        }
                    }
                } else {
                    outputs.push(ServerActiveStageOutput::ResponseFrame(
                        server_encode_svc_messages(messages, data.channel_id, user_channel_id)
                            .map_err(ServerSessionError::encode)?,
                    ));
                }
                Ok(outputs)
            }
            mcs::McsMessage::DisconnectProviderUltimatum(pdu) if pdu.reason == mcs::DisconnectReason::UserRequested => {
                Ok(vec![ServerActiveStageOutput::Disconnect])
            }
            mcs::McsMessage::DisconnectProviderUltimatum(_) => Ok(Vec::new()),
            _ => {
                warn!(name = ironrdp_core::name(&message), "Unexpected MCS message");
                Ok(Vec::new())
            }
        }
    }

    /// Processes a DRDYNVC payload received on the UDP tunnel.
    pub(crate) fn process_udp_payload(&mut self, payload: &[u8]) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let (Some(channel_id), Some(drdynvc)) = (
            self.get_channel_id_by_type::<DrdynvcServer>(),
            self.get_svc_processor_mut::<DrdynvcServer>(),
        ) else {
            warn!("No drdynvc channel, dropping UDP tunnel payload");
            return Ok(Vec::new());
        };
        if drdynvc.soft_sync_awaiting_response() {
            if self.early_tunnel_payloads.len() < MAX_EARLY_TUNNEL_PAYLOADS {
                self.early_tunnel_payloads.push_back(payload.to_vec());
            } else {
                warn!("Too many tunnel payloads ahead of the Soft-Sync response, dropping one");
            }
            return Ok(Vec::new());
        }
        // UNTESTED: events the built-in dynamic channels receive over the UDP tunnel are taken below,
        // as the TCP path's are in `process`. Without that they wait until the next DRDYNVC frame
        // over TCP. When changing the tunnel path, check that it still takes them after processing.
        let messages = match drdynvc.process_tunnel(payload) {
            Ok(messages) => messages,
            Err(error) => {
                warn!(%error, "Failed to process UDP tunnel payload, dropping it");
                return Ok(self.take_dvc_events());
            }
        };
        let mut outputs = self.encode_drdynvc_output(channel_id, messages)?;
        outputs.extend(self.take_dvc_events());
        Ok(outputs)
    }

    /// Records a client Auto-Detect Response, whether it came on the MCS
    /// message channel or in a sub-header on the UDP tunnel.
    pub(crate) fn record_autodetect_response(
        &mut self,
        now: MonotonicInstant,
        response: &rdp::autodetect::AutoDetectResponse,
    ) -> Option<ServerActiveStageOutput> {
        let ad = self.autodetect.as_mut()?;
        match ad.handle_response(response, now.as_millis()) {
            AutoDetectOutcome::Rtt(rtt_ms) => {
                // A matched RTT sample always updates the session-lifetime low in the
                // same call (see `handle_response`'s RttResponse arm), so it is available
                // unconditionally here, not just on a new low.
                let baseline_rtt_ms = ad
                    .baseline_rtt_ms()
                    .expect("handle_response just recorded a sample above");
                debug!(
                    rtt_ms,
                    baseline_rtt_ms,
                    seq = response.sequence_number(),
                    "RTT measured"
                );
                Some(ServerActiveStageOutput::AutoDetect(AutoDetectMeasurement::Rtt {
                    rtt_ms,
                    baseline_rtt_ms,
                }))
            }
            AutoDetectOutcome::Bandwidth(bandwidth_kbps) => {
                if bandwidth_kbps.is_some() {
                    // Logging the whole response, not just the computed figure: a
                    // damage-driven video source makes any single measurement
                    // window's byte count wildly bimodal (near-idle vs. a real
                    // frame landing in it), so bandwidth_kbps alone reads as
                    // noise without the response's time_delta_ms/byte_count
                    // alongside it to show why.
                    debug!(?bandwidth_kbps, ?response, "Bandwidth measured");
                } else {
                    // The manager just cleared its own figure rather than keep
                    // reporting a stale one (see `handle_response`'s doc comment).
                    trace!(
                        seq = response.sequence_number(),
                        "Bandwidth measurement completed without a usable figure"
                    );
                }
                Some(ServerActiveStageOutput::AutoDetect(AutoDetectMeasurement::Bandwidth {
                    bandwidth_kbps,
                }))
            }
            AutoDetectOutcome::Unmatched => {
                trace!(seq = response.sequence_number(), "Unmatched auto-detect response");
                None
            }
        }
    }

    /// Whether Advanced Input owns mouse delivery on this connection.
    ///
    /// A closed channel is removed from DRDYNVC, so core mouse input is delivered again after
    /// the client closes it.
    pub(crate) fn advanced_input_owns_mouse(&self) -> bool {
        self.get_svc_processor::<DrdynvcServer>()
            .and_then(|drdynvc| {
                let id = drdynvc.get_channel_id_by_type::<AInputHandler>()?;
                drdynvc.dvc_by_id::<AInputHandler>(id)
            })
            .is_some_and(|ainput| ainput.processor().owns_mouse())
    }

    /// Encodes the DRDYNVC messages that answer a DRDYNVC PDU, routing each Data PDU of a
    /// dynamic channel moved onto the UDP tunnel there, and the rest over TCP.
    fn encode_drdynvc_output(
        &mut self,
        channel_id: u16,
        messages: Vec<SvcMessage>,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let mut outputs = Vec::new();
        let mut tcp = Vec::new();
        for message in messages {
            if self.udp_available {
                let payload = message.encode_unframed_pdu().map_err(ServerSessionError::encode)?;
                let tunneled = match decode::<DrdynvcServerPdu>(&payload) {
                    Ok(DrdynvcServerPdu::Data(data)) => self.get_svc_processor::<DrdynvcServer>().is_some_and(|d| {
                        d.tunnel_for_outgoing_channel(data.channel_id()) == Some(SoftSyncTunnelType::RELIABLE_UDP)
                    }),
                    _ => false,
                };
                if tunneled {
                    outputs.push(ServerActiveStageOutput::TunnelData {
                        sub_headers: Vec::new(),
                        data: payload,
                    });
                    continue;
                }
            }
            tcp.push(message);
        }
        if !tcp.is_empty() {
            outputs.push(ServerActiveStageOutput::ResponseFrame(
                server_encode_svc_messages(tcp, channel_id, self.user_channel_id)
                    .map_err(ServerSessionError::encode)?,
            ));
        }
        Ok(outputs)
    }

    /// Takes what the built-in dynamic channels received while processing DRDYNVC data.
    fn take_dvc_events(&mut self) -> Vec<ServerActiveStageOutput> {
        let Some(drdynvc) = self.get_svc_processor_mut::<DrdynvcServer>() else {
            return Vec::new();
        };
        let mut outputs = Vec::new();
        if let Some(id) = drdynvc.get_channel_id_by_type::<AInputHandler>()
            && let Some(mut ainput) = drdynvc.dvc_by_id_mut::<AInputHandler>(id)
        {
            let ainput = ainput.processor_mut();
            if ainput.take_opened() {
                outputs.push(ServerActiveStageOutput::AdvancedInputOpened);
            }
            outputs.extend(
                ainput
                    .take_mouse_events()
                    .into_iter()
                    .map(ServerActiveStageOutput::Mouse),
            );
        }
        if let Some(id) = drdynvc.get_channel_id_by_type::<DisplayControlServer>()
            && let Some(mut display_control) = drdynvc.dvc_by_id_mut::<DisplayControlServer>(id)
        {
            outputs.extend(
                display_control
                    .processor_mut()
                    .take_monitor_layouts()
                    .into_iter()
                    .map(ServerActiveStageOutput::DisplayLayout),
            );
        }
        outputs
    }

    fn process_message_channel(
        &mut self,
        now: MonotonicInstant,
        data: SendDataRequest<'_>,
    ) -> Vec<ServerActiveStageOutput> {
        let mut outputs = Vec::new();
        match decode::<rdp::message_channel::ClientMessageChannelPdu>(data.user_data.as_ref()) {
            Ok(rdp::message_channel::ClientMessageChannelPdu::AutoDetectResponse(pdu)) => {
                outputs.extend(self.record_autodetect_response(now, &pdu.response));
            }
            Ok(rdp::message_channel::ClientMessageChannelPdu::MultitransportResponse(pdu)) => {
                // A failure code is not a decode error: the client is correctly reporting
                // that the sideband UDP attempt failed, and the session continues on the
                // main transport either way.
                debug!(
                    request_id = pdu.request_id,
                    success = pdu.is_success(),
                    hr_response = format!("{:#x}", pdu.hr_response),
                    "Received Initiate Multitransport Response"
                );
                // E_ABORT: the client could not establish the multitransport
                // connection (MS-RDPBCGR 2.2.15.2), so no UDP handshake is coming.
                if !pdu.is_success() {
                    outputs.push(ServerActiveStageOutput::MultitransportFailed);
                }
                // A success after finalization, the usual order with mstsc,
                // completes the condition finalization could not see (see
                // `udp_migration_allowed`), so EGFX can migrate from here on.
                if pdu.is_success() && self.soft_sync_negotiated && !self.udp_migration_allowed {
                    self.udp_migration_allowed = true;
                    debug!("Multitransport confirmed after finalization, EGFX may migrate to UDP");
                }
            }
            Err(error) => {
                warn!(error = format!("{error:#}"), "Unhandled MCS message channel PDU");
            }
        }
        outputs
    }

    fn process_io_channel(&mut self, data: SendDataRequest<'_>) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let control: rdp::headers::ShareControlHeader =
            decode(data.user_data.as_ref()).map_err(ServerSessionError::decode)?;

        match control.share_control_pdu {
            ShareControlPdu::Data(header) => match header.share_data_pdu {
                rdp::headers::ShareDataPdu::Input(pdu) => {
                    return Ok(self.process_input_event(pdu));
                }

                rdp::headers::ShareDataPdu::ShutdownRequest => {
                    return Ok(vec![ServerActiveStageOutput::Disconnect]);
                }

                // Client requests the server stop or resume sending display
                // updates. mstsc sends `desktop_rect: None` on minimize and
                // `desktop_rect: Some(rect)` on refocus. Without honoring
                // this, the server keeps streaming high-bitrate EGFX/H.264
                // frames into a minimized client; on refocus the client
                // must chew through the accumulated backlog before it can
                // present the current frame, locking up its input dispatch
                // for seconds.
                rdp::headers::ShareDataPdu::SuppressOutput(pdu) => {
                    let suppress = pdu.desktop_rect.is_none();
                    debug!(suppress, "Client suppress-output state changed");
                    if self.display_suppressed != suppress {
                        self.display_suppressed = suppress;
                        return Ok(vec![ServerActiveStageOutput::DisplaySuppressed(suppress)]);
                    }
                }

                // Client asks the server to redraw a rectangle — typical on
                // refocus after a minimize. Clear the suppress state and
                // treat this as "client wants updates again." (The state would
                // also be cleared by the `SuppressOutput { Some(rect) }` that
                // usually accompanies this; clearing here is belt-and-braces
                // against clients that send only one of the two.)
                rdp::headers::ShareDataPdu::RefreshRectangle(_) => {
                    if core::mem::take(&mut self.display_suppressed) {
                        debug!("Client RefreshRectangle cleared suppress-output state");
                        return Ok(vec![ServerActiveStageOutput::DisplaySuppressed(false)]);
                    }
                }

                unexpected => {
                    warn!(?unexpected, "Unexpected share data pdu");
                }
            },

            unexpected => {
                warn!(?unexpected, "Unexpected share control");
            }
        }

        Ok(Vec::new())
    }

    fn process_input_event(&self, input: InputEventPdu) -> Vec<ServerActiveStageOutput> {
        let core_mouse = !self.advanced_input_owns_mouse();
        let mouse_output = |event: MouseEvent| core_mouse.then_some(ServerActiveStageOutput::Mouse(event));
        input
            .0
            .into_iter()
            .filter_map(|event| match event {
                ironrdp_pdu::input::InputEvent::ScanCode(key) => {
                    Some(ServerActiveStageOutput::Keyboard((key.key_code, key.flags).into()))
                }
                ironrdp_pdu::input::InputEvent::Unicode(key) => {
                    Some(ServerActiveStageOutput::Keyboard((key.unicode_code, key.flags).into()))
                }
                ironrdp_pdu::input::InputEvent::Sync(sync) => {
                    Some(ServerActiveStageOutput::Keyboard(sync.flags.into()))
                }
                ironrdp_pdu::input::InputEvent::Mouse(mouse) => mouse_output(mouse.into()),
                ironrdp_pdu::input::InputEvent::MouseX(mouse) => mouse_output(mouse.into()),
                ironrdp_pdu::input::InputEvent::MouseRel(mouse) => mouse_output(mouse.into()),
                ironrdp_pdu::input::InputEvent::Unused(_) => None,
            })
            .collect()
    }
}
