use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::encode_vec;

use ironrdp_core::{MonotonicInstant, decode};
use ironrdp_displaycontrol::server::DisplayControlServer;
use ironrdp_dvc::DrdynvcServer;
use ironrdp_dvc::pdu::{DrdynvcServerPdu, SoftSyncTunnelType};
use ironrdp_pdu::gcc::{ChannelName, ClientEarlyCapabilityFlags};
use ironrdp_pdu::geometry::{InclusiveRectangle, Rectangle as _};
use ironrdp_pdu::input::InputEventPdu;
use ironrdp_pdu::mcs::{self, SendDataIndication, SendDataRequest};
use ironrdp_pdu::rdp;
use ironrdp_pdu::rdp::headers::{ServerDeactivateAll, ShareControlPdu, ShareDataPdu};
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ServerSetErrorInfoPdu};
use ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu;
use ironrdp_pdu::x224::X224;
use ironrdp_svc::{
    StaticChannelId, StaticChannelSet, SvcMessage, SvcProcessor, SvcProcessorMessages, server_encode_svc_messages,
};
use tracing::{debug, info, trace, warn};

use crate::ainput::AInputHandler;
use crate::autodetect::{self, AutoDetectManager, AutoDetectOutcome, RTT_PROBE_MAX_AGE_MS};
use crate::heartbeat::HeartbeatConfig;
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
    /// Whether the client advertised `SUPPORT_HEART_BEAT_PDU` in its GCC
    /// Client Core Data.
    client_supports_heartbeat: bool,
    /// Whether the client advertised `SUPPORT_ERR_INFO_PDU` in its GCC Client
    /// Core Data. MS-RDPBCGR 3.3.5.7.1 forbids sending it a Server Set Error
    /// Info PDU unless it did.
    client_supports_errinfo: bool,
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
    pub(crate) client_early_capability_flags: ClientEarlyCapabilityFlags,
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
            client_early_capability_flags,
            autodetect,
            soft_sync_negotiated,
            multitransport_response_success,
        } = config;

        Self {
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id,
            client_supports_heartbeat: client_early_capability_flags
                .contains(ClientEarlyCapabilityFlags::SUPPORT_HEART_BEAT_PDU),
            client_supports_errinfo: client_early_capability_flags
                .contains(ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU),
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

    pub(crate) fn get_channel_id_by_name(&self, name: &ChannelName) -> Option<StaticChannelId> {
        self.static_channels.get_channel_id_by_channel_name(name)
    }

    pub(crate) fn client_supports_heartbeat(&self) -> bool {
        self.client_supports_heartbeat
    }

    /// Encodes SVC messages for the channel of `C`, ready to send to the client.
    pub(crate) fn process_svc_processor_messages<C: SvcProcessor + 'static>(
        &self,
        messages: SvcProcessorMessages<C>,
    ) -> ServerSessionResult<Vec<u8>> {
        let channel_id = self
            .get_channel_id_by_type::<C>()
            .ok_or_else(|| ServerSessionError::general("SVC channel not found"))?;
        server_encode_svc_messages(messages.into(), channel_id, self.user_channel_id)
            .map_err(ServerSessionError::encode)
    }

    /// Encodes SVC messages for the static channel named `channel_name`, ready to send to the client.
    pub(crate) fn process_svc_messages_by_name(
        &self,
        channel_name: &ChannelName,
        messages: Vec<SvcMessage>,
    ) -> ServerSessionResult<Vec<u8>> {
        let channel_id = self
            .get_channel_id_by_name(channel_name)
            .ok_or_else(|| ServerSessionError::general("SVC channel not found"))?;
        server_encode_svc_messages(messages, channel_id, self.user_channel_id).map_err(ServerSessionError::encode)
    }

    /// Encodes a Share Data PDU on the I/O channel, with the user channel as its `pduSource`
    /// ([MS-RDPBCGR] 2.2.8.1.1.1.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub(crate) fn encode_share_data(&self, pdu: ShareDataPdu) -> ServerSessionResult<Vec<u8>> {
        self.encode_share_data_with_source(pdu, self.user_channel_id)
    }

    /// Encodes a Server Set Error Info PDU carrying `error_info`.
    ///
    /// Returns `None` for a client that did not set RNS_UD_CS_SUPPORT_ERRINFO_PDU, which must not
    /// be sent the PDU ([MS-RDPBCGR 3.3.5.7.1]). `pduSource` is 0 ([MS-RDPBCGR 2.2.5.1.1]).
    ///
    /// [MS-RDPBCGR 2.2.5.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a21a1bd9-2303-49c1-90ec-3932435c248c
    /// [MS-RDPBCGR 3.3.5.7.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/e895ef8f-829a-4166-ad29-7d64d200c136
    pub(crate) fn encode_error_info(&self, error_info: ErrorInfo) -> ServerSessionResult<Option<Vec<u8>>> {
        if !self.client_supports_errinfo {
            return Ok(None);
        }
        let pdu = ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(error_info));
        self.encode_share_data_with_source(pdu, 0).map(Some)
    }

    /// Encodes a Server Redirection PDU ([MS-RDPBCGR] 2.2.13.3.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub(crate) fn encode_server_redirection(&self, redirection: ServerRedirectionPdu) -> ServerSessionResult<Vec<u8>> {
        self.encode_share_control(
            ShareControlPdu::ServerRedirect(Box::new(redirection)),
            self.user_channel_id,
        )
    }

    /// Encodes a Server Deactivate All PDU ([MS-RDPBCGR] 2.2.3.1), which starts a
    /// Deactivation-Reactivation Sequence.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub(crate) fn encode_deactivate_all(&self) -> ServerSessionResult<Vec<u8>> {
        self.encode_share_control(
            ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
            self.io_channel_id,
        )
    }

    /// Encodes a Server Heartbeat PDU for the MCS message channel.
    ///
    /// Like auto-detect, heartbeats are framed by a Basic Security Header
    /// (SEC_HEARTBEAT) and ride the message channel, not a Share Control /
    /// Share Data header on the I/O channel (MS-RDPBCGR 2.2.16.1).
    ///
    /// Returns `None` when the client did not advertise heartbeat support or no
    /// message channel was negotiated.
    pub(crate) fn encode_heartbeat(&self, config: &HeartbeatConfig) -> ServerSessionResult<Option<Vec<u8>>> {
        let Some(message_channel_id) = self.message_channel_id.filter(|_| self.client_supports_heartbeat) else {
            return Ok(None);
        };
        let pdu = rdp::heartbeat::HeartbeatPdu {
            security_header: rdp::headers::BasicSecurityHeader {
                flags: rdp::headers::BasicSecurityHeaderFlags::HEARTBEAT,
            },
            period: config.period_secs,
            count1: config.warning_count,
            count2: config.reconnect_count,
        };
        let user_data = encode_vec(&pdu).map_err(ServerSessionError::encode)?.into();
        encode_send_data_indication(self.user_channel_id, message_channel_id, user_data).map(Some)
    }

    /// Whether [`drive_autodetect`](Self::drive_autodetect) has requests to send: Auto-detect is on and the client
    /// joined the MCS message channel they ride.
    pub(crate) fn can_drive_autodetect(&self) -> bool {
        self.autodetect.is_some() && self.message_channel_id.is_some()
    }

    /// Encodes the auto-detect requests due at an RTT probe tick, in the order they are sent: the
    /// RTT request, the network characteristics result, then a bandwidth measurement PDU.
    ///
    /// Auto-detect requests ride the MCS message channel ([MS-RDPBCGR] 2.2.14.3). With auto-detect
    /// off, or no message channel negotiated (the client did not request it), there is nowhere to
    /// send them and there are none.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub(crate) fn drive_autodetect(
        &mut self,
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let (Some(ad), Some(message_channel_id)) = (self.autodetect.as_mut(), self.message_channel_id) else {
            return Ok(Vec::new());
        };
        let user_channel_id = self.user_channel_id;
        let now_ms = now.as_millis();
        ad.expire_stale_probes(now_ms, RTT_PROBE_MAX_AGE_MS);
        let request = ad.send_rtt_request(now_ms);
        let mut frames = vec![encode_autodetect_request(request, message_channel_id, user_channel_id)?];

        // Report the measured characteristics to the client
        // ([MS-RDPBCGR] 2.2.14.1.5). The client does not reply. Sent only
        // once both RTT and bandwidth are known, and paced independently
        // of this probe cadence, so a fast caller does not turn into a
        // fast stream of unsolicited PDUs.
        if let Some(result) = ad.build_netchar_result(now_ms) {
            frames.push(encode_autodetect_request(result, message_channel_id, user_channel_id)?);
        }

        // While no large graphics write has been bracketed recently (see
        // `encode_egfx_over_tcp` and `encode_egfx_over_udp`), measure
        // bandwidth over a window of ticks: Start on one, Stop several later,
        // with ordinary traffic in between counted by the client, then a
        // Bandwidth Measure Results PDU in reply. Until one has completed
        // there is no characteristics result to send.
        if let Some(pdu) = ad.build_bandwidth_measure() {
            frames.push(encode_autodetect_request(pdu, message_channel_id, user_channel_id)?);
        }
        Ok(frames.into_iter().map(ServerActiveStageOutput::ResponseFrame).collect())
    }

    /// Routes EGFX graphics data over the sideband UDP transport when one is
    /// up and the channel has migrated, otherwise the normal TCP path.
    ///
    /// `egfx_channel_id` is the ID of the EGFX dynamic channel, or `None` while it is not open.
    ///
    /// Opportunistically requests the migration (Soft-Sync,
    /// [`DrdynvcServer::request_reliable_udp`]) the first time EGFX has
    /// data to send after a transport exists: [MS-RDPBCGR] sequencing does not
    /// give an earlier point where EGFX's dynamic channel id is known to be
    /// open (dynamic channels open lazily, driven by the client, well after
    /// the transport could have already come up during multitransport
    /// bootstrapping). The request is made once per connection: A later attempt
    /// gets an "already requested" error from
    /// [`DrdynvcServer::request_reliable_udp`], which is expected and only
    /// traced. The request declares the TCP path flushed for the channel
    /// (SOFT_SYNC_TCP_FLUSHED, [MS-RDPEDYC] 2.2.5.1 "Soft-Sync Request PDU"), so
    /// its data goes over the tunnel from then on (3.3.5.3.1 "Sending the
    /// Soft-Sync Request PDU"), whatever the client's response lists.
    ///
    /// The outputs are in wire order and carry only [`ServerActiveStageOutput::ResponseFrame`] and
    /// [`ServerActiveStageOutput::TunnelData`].
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    /// [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/
    pub(crate) fn encode_egfx_messages(
        &mut self,
        egfx_channel_id: Option<u32>,
        messages: Vec<SvcMessage>,
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        self.encode_egfx_messages_with_udp_channels(egfx_channel_id, &[], messages, now)
    }

    /// Like [`Self::encode_egfx_messages`], and the one Soft-Sync request also moves `udp_channels`.
    /// The method of the same name on [`crate::ServerActiveStage`] documents that request and what a caller has to do.
    pub(crate) fn encode_egfx_messages_with_udp_channels(
        &mut self,
        egfx_channel_id: Option<u32>,
        udp_channels: &[u32],
        messages: Vec<SvcMessage>,
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let drdynvc_channel_id = self
            .get_channel_id_by_type::<DrdynvcServer>()
            .ok_or_else(|| ServerSessionError::general("DRDYNVC channel not found"))?;

        let mut outputs = Vec::new();
        let mut udp_route = false;

        // `udp_migration_allowed` gates the Soft-Sync Request itself
        // (`request_reliable_udp` below): MS-RDPEDYC 3.1.5.3/3.3.5.3.1 forbid
        // it unless both peers negotiated SOFT_SYNC_TCP_TO_UDP and a
        // successful Initiate Multitransport Response was actually received,
        // neither of which the sideband transport's own handshake succeeding
        // (`udp_available`) establishes on its own.
        let mut newly_on_udp = None;
        let user_channel_id = self.user_channel_id;
        if self.udp_migration_allowed
            && self.udp_available
            && let Some(drdynvc) = self.get_svc_processor_mut::<DrdynvcServer>()
        {
            let Some(egfx_dvc_id) = egfx_channel_id else {
                trace!("EGFX channel not open yet, staying on TCP");
                return self.encode_egfx_over_tcp(drdynvc_channel_id, messages, now);
            };

            // First time EGFX has data to send after the tunnel exists: ask
            // to migrate it. "Already requested" (a previous batch already
            // asked) and "channel not open" (raced with the client closing
            // it) are both expected steady-state outcomes here, not errors.
            // The request has one list.
            // `request_reliable_udp` refuses a duplicate ID in it and a channel that is not open.
            // Either would fail the whole request and keep EGFX on TCP.
            let mut channel_ids = vec![egfx_dvc_id];
            for id in udp_channels.iter().copied() {
                if !channel_ids.contains(&id) && drdynvc.is_channel_opened(id) {
                    channel_ids.push(id);
                }
            }
            match drdynvc.request_reliable_udp(channel_ids.clone()) {
                Ok(request) => {
                    let data = server_encode_svc_messages(vec![request], drdynvc_channel_id, user_channel_id)
                        .map_err(ServerSessionError::encode)?;
                    outputs.push(ServerActiveStageOutput::ResponseFrame(data));
                    debug!(
                        ?channel_ids,
                        "Soft-Sync request issued, asking to move EGFX and the other listed channels to reliable UDP"
                    );
                    let left_out: Vec<u32> = udp_channels
                        .iter()
                        .copied()
                        .filter(|id| !channel_ids.contains(id))
                        .collect();
                    if !left_out.is_empty() {
                        info!(
                            ?left_out,
                            "Channels that were not open when the Soft-Sync request was made stay on TCP for this connection"
                        );
                    }
                }
                Err(error) => trace!(%error, "No Soft-Sync request sent"),
            }

            // From the request on, not from the client's response: The request
            // carries SOFT_SYNC_TCP_FLUSHED, "no more data will be sent over
            // TCP for the specified DVCs" (MS-RDPEDYC 2.2.5.1), and the server
            // MUST keep using the tunnel it named immediately after sending it
            // (3.3.5.3.1). The client does not read the tunnel until the
            // request has arrived (3.2.5.3.1), so data that overtakes it waits.
            if drdynvc.tunnel_for_outgoing_channel(egfx_dvc_id) == Some(SoftSyncTunnelType::RELIABLE_UDP) {
                udp_route = true;
                if !self.egfx_on_udp {
                    newly_on_udp = Some(egfx_dvc_id);
                }
            }
        }
        if let Some(egfx_dvc_id) = newly_on_udp {
            self.egfx_on_udp = true;
            debug!(egfx_dvc_id, "EGFX is now sent over the UDP transport");
        }

        if udp_route {
            outputs.extend(self.encode_egfx_over_udp(messages, now)?);
        } else {
            outputs.extend(self.encode_egfx_over_tcp(drdynvc_channel_id, messages, now)?);
        }
        Ok(outputs)
    }

    /// Encodes EGFX messages for the UDP tunnel, one Tunnel Data PDU each.
    ///
    /// A batch large enough to measure is bracketed as on TCP (see
    /// [`Self::encode_egfx_over_tcp`]), except that Start and Stop travel in
    /// RDP_TUNNEL_SUBHEADERs rather than on the MCS message channel
    /// ([MS-RDPBCGR] 1.3.9): The client counts the bytes that arrive on the
    /// transport carrying Start, and the graphics are no longer on TCP. Each
    /// goes in a PDU with no data of its own, so the count is exactly the
    /// graphics payloads between them whichever way the client orders a
    /// PDU's sub-headers and data.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub(crate) fn encode_egfx_over_udp(
        &mut self,
        messages: Vec<SvcMessage>,
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let payloads = messages
            .iter()
            .map(SvcMessage::encode_unframed_pdu)
            .collect::<Result<Vec<_>, _>>()
            .map_err(ServerSessionError::encode)?;
        let len = payloads.iter().map(Vec::len).sum();

        let mut outputs = Vec::new();
        let start = self
            .autodetect
            .as_mut()
            .and_then(|ad| ad.begin_bandwidth_measure(len, now.as_millis()));
        let bracketed = start.is_some();
        if let Some(start) = start {
            trace!(len, "Bracketing a UDP graphics write for a bandwidth measurement");
            outputs.push(ServerActiveStageOutput::TunnelData {
                sub_headers: vec![autodetect::request_sub_header(&start)?],
                data: Vec::new(),
            });
        }
        outputs.extend(payloads.into_iter().map(|data| ServerActiveStageOutput::TunnelData {
            sub_headers: Vec::new(),
            data,
        }));
        if bracketed
            && let Some(stop) = self
                .autodetect
                .as_mut()
                .and_then(AutoDetectManager::end_bandwidth_measure)
        {
            outputs.push(ServerActiveStageOutput::TunnelData {
                sub_headers: vec![autodetect::request_sub_header(&stop)?],
                data: Vec::new(),
            });
        }
        Ok(outputs)
    }

    /// Encodes EGFX messages for the main transport.
    ///
    /// Measures bandwidth across this write when it is large enough to say something about the link.
    pub(crate) fn encode_egfx_over_tcp(
        &mut self,
        drdynvc_channel_id: u16,
        messages: Vec<SvcMessage>,
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let data = server_encode_svc_messages(messages, drdynvc_channel_id, self.user_channel_id)
            .map_err(ServerSessionError::encode)?;

        // Measure bandwidth across this write when it is large enough to
        // say something about the link: Start, the graphics data and Stop
        // go out back to back on the same stream, so the client times a
        // burst rather than whatever idle stretch a fixed window happens
        // to span.
        let mut outputs = Vec::new();
        if let (Some(ad), Some(message_channel_id)) = (self.autodetect.as_mut(), self.message_channel_id)
            && let Some(start) = ad.begin_bandwidth_measure(data.len(), now.as_millis())
        {
            outputs.push(ServerActiveStageOutput::ResponseFrame(encode_autodetect_request(
                start,
                message_channel_id,
                self.user_channel_id,
            )?));
        }
        outputs.push(ServerActiveStageOutput::ResponseFrame(data));
        // Only a bracket this batch opened is still pending here, so the manager
        // returns a Stop for exactly that one, and `None` when no Start was sent.
        if let Some(message_channel_id) = self.message_channel_id
            && let Some(stop) = self
                .autodetect
                .as_mut()
                .and_then(AutoDetectManager::end_bandwidth_measure)
        {
            outputs.push(ServerActiveStageOutput::ResponseFrame(encode_autodetect_request(
                stop,
                message_channel_id,
                self.user_channel_id,
            )?));
        }
        Ok(outputs)
    }

    fn encode_share_data_with_source(&self, pdu: ShareDataPdu, pdu_source: u16) -> ServerSessionResult<Vec<u8>> {
        let header = rdp::headers::ShareDataHeader {
            share_data_pdu: pdu,
            stream_priority: rdp::headers::StreamPriority::Medium,
            compression_flags: rdp::headers::CompressionFlags::empty(),
            compression_type: rdp::client_info::CompressionType::K8,
        };
        self.encode_share_control(ShareControlPdu::Data(header), pdu_source)
    }

    fn encode_share_control(&self, pdu: ShareControlPdu, pdu_source: u16) -> ServerSessionResult<Vec<u8>> {
        let pdu = rdp::headers::ShareControlHeader {
            share_id: 0,
            pdu_source,
            share_control_pdu: pdu,
        };
        let user_data = encode_vec(&pdu).map_err(ServerSessionError::encode)?.into();
        encode_send_data_indication(self.user_channel_id, self.io_channel_id, user_data)
    }

    /// Encodes DRDYNVC messages a dynamic channel produced on its own, an audio wave for one.
    /// Each Data PDU of a channel moved onto the UDP tunnel is routed there, and the rest go over TCP.
    ///
    /// INVARIANT: The TCP messages of one call come back in one `ResponseFrame`, after the `TunnelData` outputs.
    pub(crate) fn encode_dvc_messages(
        &mut self,
        messages: Vec<SvcMessage>,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let channel_id = self
            .get_channel_id_by_type::<DrdynvcServer>()
            .ok_or_else(|| ServerSessionError::general("DRDYNVC channel not found"))?;
        self.encode_drdynvc_output(channel_id, messages)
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
                ShareDataPdu::Input(pdu) => {
                    return Ok(self.process_input_event(pdu));
                }

                ShareDataPdu::ShutdownRequest => {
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
                ShareDataPdu::SuppressOutput(pdu) => {
                    let suppress = pdu.desktop_rect.is_none();
                    debug!(suppress, "Client suppress-output state changed");
                    if self.display_suppressed != suppress {
                        self.display_suppressed = suppress;
                        let mut outputs = vec![ServerActiveStageOutput::DisplaySuppressed(suppress)];
                        // The client may not have kept the picture it had before the pause.
                        // [MS-RDPBCGR] 3.3.5.11.2 only has the server resume sending updates.
                        // So the server also draws the rectangle again, as for a Refresh Rect PDU.
                        let desktop = pdu.desktop_rect.filter(names_a_region);
                        outputs.extend(desktop.map(ServerActiveStageOutput::Redraw));
                        return Ok(outputs);
                    }
                }

                // Client asks the server to redraw a rectangle — typical on
                // refocus after a minimize. Clear the suppress state and
                // treat this as "client wants updates again." (The state would
                // also be cleared by the `SuppressOutput { Some(rect) }` that
                // usually accompanies this; clearing here is belt-and-braces
                // against clients that send only one of the two.)
                ShareDataPdu::RefreshRectangle(pdu) => {
                    let mut outputs = Vec::new();
                    if core::mem::take(&mut self.display_suppressed) {
                        debug!("Client RefreshRectangle cleared suppress-output state");
                        outputs.push(ServerActiveStageOutput::DisplaySuppressed(false));
                    }
                    let areas: Vec<InclusiveRectangle> = pdu
                        .areas_to_refresh
                        .iter()
                        .filter(|area| names_a_region(area))
                        .cloned()
                        .collect();
                    if !areas.is_empty() {
                        outputs.push(ServerActiveStageOutput::Redraw(InclusiveRectangle::union_all(&areas)));
                    }
                    return Ok(outputs);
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

/// Whether `area` names a region to draw again, in a Refresh Rect PDU ([MS-RDPBCGR] 2.2.11.2) or a Suppress Output PDU
/// that resumes display updates ([MS-RDPBCGR] 2.2.11.3).
///
/// A rectangle with its corners reversed names none, so it's left out and the display is never handed one.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn names_a_region(area: &InclusiveRectangle) -> bool {
    area.left <= area.right && area.top <= area.bottom
}

/// Encodes an auto-detect request for the MCS message channel.
///
/// The request is framed by a Basic Security Header (SEC_AUTODETECT_REQ) per
/// [MS-RDPBCGR] 2.2.14.3 and carried in an MCS Send Data Indication on the
/// negotiated message channel, not as a Share Data PDU on the I/O channel.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn encode_autodetect_request(
    request: rdp::autodetect::AutoDetectRequest,
    message_channel_id: u16,
    user_channel_id: u16,
) -> ServerSessionResult<Vec<u8>> {
    let pdu = rdp::autodetect::AutoDetectReqPdu::new(request);
    let user_data = encode_vec(&pdu).map_err(ServerSessionError::encode)?.into();
    encode_send_data_indication(user_channel_id, message_channel_id, user_data)
}

fn encode_send_data_indication(
    initiator_id: u16,
    channel_id: u16,
    user_data: alloc::borrow::Cow<'_, [u8]>,
) -> ServerSessionResult<Vec<u8>> {
    encode_vec(&X224(SendDataIndication {
        initiator_id,
        channel_id,
        user_data,
    }))
    .map_err(ServerSessionError::encode)
}

/// Encodes an MCS Disconnect Provider Ultimatum with `reason`.
///
/// A server-initiated disconnection ends with one whose reason is rn-provider-initiated
/// ([MS-RDPBCGR] 3.1.5.1.1).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
pub fn encode_disconnect_provider_ultimatum(reason: mcs::DisconnectReason) -> ServerSessionResult<Vec<u8>> {
    let ultimatum = mcs::DisconnectProviderUltimatum::from_reason(reason);
    encode_vec(&X224(mcs::McsMessage::DisconnectProviderUltimatum(ultimatum))).map_err(ServerSessionError::encode)
}
