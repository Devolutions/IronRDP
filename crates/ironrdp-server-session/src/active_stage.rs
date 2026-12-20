use alloc::vec::Vec;

use ironrdp_core::MonotonicInstant;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::capability_sets::{Rail, WindowList};
use ironrdp_pdu::rdp::headers::ShareDataPdu;
use ironrdp_pdu::rdp::server_error_info::ErrorInfo;
use ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu;
use ironrdp_pdu::window::WindowingOrder;
use ironrdp_rdpemt::TunnelSubHeader;
use ironrdp_svc::{StaticChannelId, StaticChannelSet, SvcMessage, SvcProcessor, SvcProcessorMessages};

use crate::heartbeat::HeartbeatConfig;
use crate::schedule::{LinkState, Schedule, TimerConfig};
use crate::{KeyboardEvent, MouseEvent, ServerSessionResult, autodetect, fast_path, x224};

/// Protocol state of one RDP server connection once its connection sequence has completed.
pub struct ServerActiveStage {
    x224_processor: x224::Processor,
    fast_path_processor: fast_path::Processor,
    schedule: Schedule,
}

/// Builder for [`ServerActiveStage`].
///
/// The fields are values negotiated by the connection sequence.
#[non_exhaustive]
pub struct ServerActiveStageBuilder {
    pub static_channels: StaticChannelSet,
    pub user_channel_id: u16,
    pub io_channel_id: u16,
    pub message_channel_id: Option<u16>,
    /// The client's early capability flags, from its GCC Client Core Data ([MS-RDPBCGR] 2.2.1.3.2).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub client_early_capability_flags: ClientEarlyCapabilityFlags,
    /// Whether the server measures RTT and bandwidth with auto-detect ([MS-RDPBCGR] 1.3.9).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub autodetect: bool,
    /// The values negotiated by the first activation.
    pub activation: NegotiatedActivation,
}

/// Values each activation negotiates, so a Deactivation-Reactivation Sequence can change them.
///
/// They are typically taken from `ironrdp-acceptor`'s `AcceptorResult` and `Acceptor` after the activation.
#[derive(Default)]
#[non_exhaustive]
pub struct NegotiatedActivation {
    /// The client's Remote Programs Capability Set ([MS-RDPERP] 2.2.1.1.1).
    ///
    /// RemoteApp counts as negotiated when both it and [`Self::window_list`] are present.
    ///
    /// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
    pub rail: Option<Rail>,
    /// The client's Window List Capability Set ([MS-RDPERP] 2.2.1.1.2).
    ///
    /// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
    pub window_list: Option<WindowList>,
    /// The client's Multifragment Update MaxRequestSize ([MS-RDPBCGR] 2.2.7.2.6).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub max_graphics_size: Option<usize>,
    /// Whether the client set SOFT_SYNC_TCP_TO_UDP in its multitransport flags.
    pub soft_sync_negotiated: bool,
    /// Whether the client's Initiate Multitransport Response, if one came during the connection
    /// sequence, reported success.
    pub multitransport_response_success: Option<bool>,
}

impl ServerActiveStageBuilder {
    /// Starts a builder for a client that joined `static_channels` under `user_channel_id`, with `io_channel_id` as
    /// the I/O channel.
    ///
    /// Nothing else is negotiated yet: no message channel, no early capability flags, auto-detect off, and the
    /// [`NegotiatedActivation::default`] activation.
    pub fn new(static_channels: StaticChannelSet, user_channel_id: u16, io_channel_id: u16) -> Self {
        Self {
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id: None,
            client_early_capability_flags: ClientEarlyCapabilityFlags::empty(),
            autodetect: false,
            activation: NegotiatedActivation::default(),
        }
    }

    pub fn build(self) -> ServerActiveStage {
        let Self {
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id,
            client_early_capability_flags,
            autodetect,
            activation:
                NegotiatedActivation {
                    rail,
                    window_list,
                    max_graphics_size,
                    soft_sync_negotiated,
                    multitransport_response_success,
                },
        } = self;

        ServerActiveStage {
            x224_processor: x224::Processor::new(x224::ProcessorConfig {
                static_channels,
                user_channel_id,
                io_channel_id,
                message_channel_id,
                client_early_capability_flags,
                autodetect,
                soft_sync_negotiated,
                multitransport_response_success,
            }),
            fast_path_processor: fast_path::Processor::new(remote_app(rail, window_list), max_graphics_size),
            schedule: Schedule::default(),
        }
    }
}

impl ServerActiveStage {
    /// Processes a frame received on the main transport.
    ///
    /// `now` is read from a monotonic clock when the frame is processed; auto-detect responses
    /// are timed against it, and so are the redraws [`TimerConfig::redraw_interval`] spaces.
    pub fn process(
        &mut self,
        action: Action,
        frame: &[u8],
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let outputs = match action {
            Action::FastPath => {
                let core_mouse = !self.x224_processor.advanced_input_owns_mouse();
                fast_path::process(frame, core_mouse)?
            }
            Action::X224 => self.x224_processor.process(frame, now)?,
        };
        Ok(outputs
            .into_iter()
            .filter_map(|output| match output {
                ServerActiveStageOutput::Redraw(area) => self
                    .schedule
                    .admit_redraw(now, area)
                    .map(ServerActiveStageOutput::Redraw),
                ServerActiveStageOutput::DisplaySuppressed(true) => {
                    self.schedule.drop_waiting_redraw();
                    Some(output)
                }
                output => Some(output),
            })
            .collect())
    }

    /// Processes the DRDYNVC payload of a Tunnel Data PDU received on the UDP transport.
    pub fn process_udp_payload(&mut self, payload: &[u8]) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        self.x224_processor.process_udp_payload(payload)
    }

    /// Records the auto-detect responses carried in sub-headers on the UDP
    /// tunnel, where the client may return Bandwidth Measure Results for a
    /// measurement started there ([MS-RDPBCGR] 1.3.9). Results that come
    /// back on the message channel instead go through [`Self::process`].
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn process_tunnel_sub_headers(
        &mut self,
        now: MonotonicInstant,
        sub_headers: &[TunnelSubHeader],
    ) -> Vec<ServerActiveStageOutput> {
        sub_headers
            .iter()
            .filter_map(autodetect::response_from_sub_header)
            .filter_map(|response| self.x224_processor.record_autodetect_response(now, &response))
            .collect()
    }

    /// Records that the sideband UDP transport is up.
    pub fn udp_transport_opened(&mut self) {
        self.x224_processor.udp_transport_opened();
    }

    /// Records that the sideband UDP transport is gone.
    ///
    /// Fails when dynamic channels were moved onto it, since the client has nowhere left to read
    /// them; the connection should then end.
    pub fn udp_transport_closed(&mut self) -> ServerSessionResult<()> {
        self.x224_processor.udp_transport_closed()
    }

    /// Applies the results of a Deactivation-Reactivation Sequence ([MS-RDPBCGR] 1.3.1.3).
    ///
    /// The static channels and MCS channel IDs stay as they are.
    /// Soft-Sync and a successful Initiate Multitransport Response only ever allow moving dynamic channels onto the
    /// UDP transport, so a reactivation that does not negotiate them again leaves that as it was.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn reactivate(&mut self, activation: NegotiatedActivation) {
        let NegotiatedActivation {
            rail,
            window_list,
            max_graphics_size,
            soft_sync_negotiated,
            multitransport_response_success,
        } = activation;
        self.fast_path_processor
            .reactivate(remote_app(rail, window_list), max_graphics_size);
        self.x224_processor
            .reactivate(soft_sync_negotiated, multitransport_response_success);
    }

    /// Whether the client advertised `SUPPORT_HEART_BEAT_PDU` in its GCC Client Core Data.
    pub fn client_supports_heartbeat(&self) -> bool {
        self.x224_processor.client_supports_heartbeat()
    }

    /// Starts the periodic work in `config` from `now`, each timer first due one period later.
    ///
    /// Call it when the driver's loop for the connection starts.
    /// A second call restarts the heartbeat, whose write counter belongs to the loop.
    /// It keeps the deadline of a cookie rotation or of the RTT probes that is already running with the same period,
    /// and a redraw that waits with its deadline, unless `config` has no redraw interval, which drops it.
    pub fn start_timers(&mut self, now: MonotonicInstant, link: LinkState, config: TimerConfig) {
        let heartbeat_supported = self.client_supports_heartbeat();
        let autodetect_active = self.x224_processor.can_drive_autodetect();
        self.schedule
            .start(now, link, config, heartbeat_supported, autodetect_active);
    }

    /// The next instant at which [`handle_timeout`](Self::handle_timeout) should be called, or `None` when no timer
    /// is waiting.
    ///
    /// It changes only after a call to `start_timers`, `handle_timeout`, `note_queue_idle` or `process`, which may hold
    /// back a redraw.
    pub fn poll_timeout(&self) -> Option<MonotonicInstant> {
        self.schedule.poll_timeout()
    }

    /// Runs the timers that are due at `now`, which the driver calls when `poll_timeout` has passed.
    ///
    /// INVARIANT: Every timer it ran is due again after `now`, so the next `poll_timeout` is later than `now`.
    /// A heartbeat whose tick fell while a write was queued is skipped, and is due again one period later.
    /// A redraw that comes due while a write is queued waits for the queue to drain, and at most one more redraw
    /// interval.
    /// An RTT probe that comes due returns the frames [`drive_autodetect`](Self::drive_autodetect) encodes.
    /// Fails when a Heartbeat PDU or an Auto-Detect request cannot be encoded.
    pub fn handle_timeout(
        &mut self,
        now: MonotonicInstant,
        link: LinkState,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        let due = self.schedule.expire(now, link);
        let mut outputs = Vec::new();
        if let Some(config) = due.heartbeat
            && let Some(frame) = self.encode_heartbeat(&config)?
        {
            outputs.push(ServerActiveStageOutput::ResponseFrame(frame));
        }
        if due.cookie {
            outputs.push(ServerActiveStageOutput::RotateAutoReconnectCookie);
        }
        if due.rtt_probe {
            outputs.extend(self.drive_autodetect(now)?);
        }
        outputs.extend(due.redraw.map(ServerActiveStageOutput::Redraw));
        Ok(outputs)
    }

    /// Tells the stage the driver's write queue has drained, which starts a full idle period for a heartbeat that
    /// skipped its tick for a queued write, and makes a redraw that waited for the queue due at once: `poll_timeout`
    /// is then `now` itself, and the next `handle_timeout` delivers the redraw.
    ///
    /// A driver that doesn't call it still gets the heartbeat, from the first tick that finds the queue idle, and the
    /// redraw, one redraw interval later.
    pub fn note_queue_idle(&mut self, now: MonotonicInstant, writes: u64) {
        self.schedule.note_queue_idle(now, writes);
    }

    /// Encodes SVC messages for the channel of `C`, ready to send to the client.
    ///
    /// Fails when the client did not join that channel.
    pub fn process_svc_processor_messages<C: SvcProcessor + 'static>(
        &self,
        messages: SvcProcessorMessages<C>,
    ) -> ServerSessionResult<Vec<u8>> {
        self.x224_processor.process_svc_processor_messages(messages)
    }

    /// Encodes SVC messages for a runtime-defined channel name, ready to send to the client.
    ///
    /// Fails when the client did not join that channel.
    pub fn process_svc_messages_by_name(
        &self,
        channel_name: &ChannelName,
        messages: Vec<SvcMessage>,
    ) -> ServerSessionResult<Vec<u8>> {
        self.x224_processor.process_svc_messages_by_name(channel_name, messages)
    }

    /// Routes EGFX messages over the UDP tunnel once EGFX has moved there, otherwise over TCP,
    /// and brackets large writes with a bandwidth measurement.
    ///
    /// `egfx_channel_id` is the ID of the EGFX dynamic channel, or `None` while it is not open.
    /// `now` is read from a monotonic clock.
    pub fn encode_egfx_messages(
        &mut self,
        egfx_channel_id: Option<u32>,
        messages: Vec<SvcMessage>,
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        self.x224_processor.encode_egfx_messages(egfx_channel_id, messages, now)
    }

    /// Like [`Self::encode_egfx_messages`].
    /// The one Soft-Sync request that moves EGFX onto the UDP tunnel also moves `udp_channels`.
    /// The request is the Soft-Sync Request PDU of [MS-RDPEDYC 2.2.5.1].
    /// It is sent as [MS-RDPEDYC 3.3.5.3.1] "Sending the Soft-Sync Request PDU" describes.
    /// Only the channels that are open when it is made move, and the rest stay on TCP for the whole connection.
    ///
    /// The request is made once per connection, and a channel it does not list stays on TCP.
    /// Have each channel you name open before the first EGFX frame is sent.
    /// The request says that no more data goes over TCP for the channels it lists ([MS-RDPEDYC 2.2.5.1]).
    /// Route the data of the listed channels with [`Self::encode_dvc_messages`].
    /// A channel the server sends on over TCP itself, such as Echo, isn't one to name.
    ///
    /// [MS-RDPEDYC 2.2.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/f82105dd-0abd-4126-a61b-41a7909e974f
    /// [MS-RDPEDYC 3.3.5.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/b64bcbe9-569f-4cec-906d-b02659aee043
    pub fn encode_egfx_messages_with_udp_channels(
        &mut self,
        egfx_channel_id: Option<u32>,
        udp_channels: &[u32],
        messages: Vec<SvcMessage>,
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        self.x224_processor
            .encode_egfx_messages_with_udp_channels(egfx_channel_id, udp_channels, messages, now)
    }

    /// Encodes the DRDYNVC messages a dynamic channel produced on its own, ready to send.
    ///
    /// The data of a channel that moved onto the UDP tunnel comes back as [`ServerActiveStageOutput::TunnelData`].
    /// Everything else comes back as [`ServerActiveStageOutput::ResponseFrame`] for the TCP connection.
    ///
    /// INVARIANT: The TCP messages of one call come back in one `ResponseFrame`, after the `TunnelData` outputs.
    pub fn encode_dvc_messages(
        &mut self,
        messages: Vec<SvcMessage>,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        self.x224_processor.encode_dvc_messages(messages)
    }

    /// Encodes the auto-detect requests due at an RTT probe tick, in the order they are sent.
    ///
    /// The outputs are [`ServerActiveStageOutput::ResponseFrame`]s, as `handle_timeout` returns them.
    /// Returns nothing with auto-detect off or without a message channel.
    pub fn drive_autodetect(&mut self, now: MonotonicInstant) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        self.x224_processor.drive_autodetect(now)
    }

    /// Encodes a Server Heartbeat PDU ([MS-RDPBCGR] 2.2.16.1).
    ///
    /// Returns `None` when the client did not advertise heartbeat support or no message channel was negotiated.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn encode_heartbeat(&self, config: &HeartbeatConfig) -> ServerSessionResult<Option<Vec<u8>>> {
        self.x224_processor.encode_heartbeat(config)
    }

    /// Encodes window orders as Fast-Path Orders updates ([MS-RDPERP] 2.2.1.3), all fragments back to back.
    ///
    /// `server_max_request_size` is the server's own limit on an update; the client's limit also applies.
    /// Fails when RemoteApp, or the support level an order requires, was not negotiated, or when
    /// the update exceeds the graphics limit.
    ///
    /// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
    pub fn encode_windowing_orders(
        &self,
        server_max_request_size: u32,
        orders: &[WindowingOrder],
    ) -> ServerSessionResult<Vec<u8>> {
        self.fast_path_processor
            .encode_windowing_orders(server_max_request_size, orders)
    }

    /// Encodes a Share Data PDU on the I/O channel, such as a Save Session Info PDU.
    pub fn encode_share_data(&self, pdu: ShareDataPdu) -> ServerSessionResult<Vec<u8>> {
        self.x224_processor.encode_share_data(pdu)
    }

    /// Encodes a Server Set Error Info PDU ([MS-RDPBCGR] 2.2.5.1.1).
    ///
    /// Returns `None` for a client that did not opt into it ([MS-RDPBCGR] 3.3.5.7.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn encode_error_info(&self, error_info: ErrorInfo) -> ServerSessionResult<Option<Vec<u8>>> {
        self.x224_processor.encode_error_info(error_info)
    }

    /// Encodes a Server Redirection PDU ([MS-RDPBCGR] 2.2.13.3.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn encode_server_redirection(&self, redirection: ServerRedirectionPdu) -> ServerSessionResult<Vec<u8>> {
        self.x224_processor.encode_server_redirection(redirection)
    }

    /// Encodes a Server Deactivate All PDU ([MS-RDPBCGR] 2.2.3.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn encode_deactivate_all(&self) -> ServerSessionResult<Vec<u8>> {
        self.x224_processor.encode_deactivate_all()
    }

    pub fn get_channel_id_by_name(&self, name: &ChannelName) -> Option<StaticChannelId> {
        self.x224_processor.get_channel_id_by_name(name)
    }

    pub fn get_svc_processor<T: SvcProcessor + 'static>(&self) -> Option<&T> {
        self.x224_processor.get_svc_processor()
    }

    pub fn get_svc_processor_mut<T: SvcProcessor + 'static>(&mut self) -> Option<&mut T> {
        self.x224_processor.get_svc_processor_mut()
    }

    pub fn get_channel_id_by_type<T: SvcProcessor + 'static>(&self) -> Option<StaticChannelId> {
        self.x224_processor.get_channel_id_by_type::<T>()
    }
}

/// What processing client data asks the caller to do.
#[derive(Debug)]
#[non_exhaustive]
pub enum ServerActiveStageOutput {
    Keyboard(KeyboardEvent),
    /// Mouse input from whichever input path owns the mouse.
    Mouse(MouseEvent),
    /// The client opened the Advanced Input channel; it comes before the channel's first mouse event.
    AdvancedInputOpened,
    DisplayLayout(DisplayControlMonitorLayout),
    /// The client asked the server to stop (`true`) or resume (`false`) sending display updates,
    /// with a Suppress Output PDU or, to resume, a Refresh Rect PDU ([MS-RDPBCGR] 2.2.11.3, 2.2.11.2).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    DisplaySuppressed(bool),
    /// The client asked for this area of the desktop again, with a Refresh Rect PDU ([MS-RDPBCGR] 2.2.11.2) or by
    /// resuming display updates with a Suppress Output PDU ([MS-RDPBCGR] 2.2.11.3).
    ///
    /// For a Refresh Rect PDU, it's the rectangle bounding every area the PDU lists, so a PDU costs at most one redraw
    /// of the desktop.
    /// [MS-RDPBCGR] 3.3.5.11.1 says that once the PDU is processed, "the server MUST send updated graphics data for
    /// the region specified by the PDU".
    /// For a Suppress Output PDU, it's the desktop rectangle the PDU gives, and only when the PDU ends a suppression.
    /// [MS-RDPBCGR] 3.3.5.11.2 only has the server resume sending updates, so the redraw is the server's choice.
    /// With [`TimerConfig::redraw_interval`] set, a request inside the interval comes later from `handle_timeout`,
    /// joined with the others that waited.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    Redraw(InclusiveRectangle),
    /// A client auto-detect response completed a measurement ([MS-RDPBCGR] 1.3.9).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    AutoDetect(AutoDetectMeasurement),
    ResponseFrame(Vec<u8>),
    /// One Tunnel Data PDU for the UDP transport: its RDP_TUNNEL_SUBHEADERs, then its payload, which
    /// may be empty.
    ///
    /// See [MS-RDPEMT] 2.2.2.3 "RDP_TUNNEL_DATA" and 2.2.1.1.1 "RDP_TUNNEL_SUBHEADER".
    ///
    /// [MS-RDPEMT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemt/
    TunnelData {
        sub_headers: Vec<TunnelSubHeader>,
        data: Vec<u8>,
    },
    /// The client could not establish the sideband transport, and will not attempt to create one.
    ///
    /// See [MS-RDPBCGR] 2.2.15.2 "Client Initiate Multitransport Response PDU" and 3.2.5.15.2 "Sending the Initiate Multitransport Response PDU".
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    MultitransportFailed,
    /// The Auto-Reconnect cookie ([MS-RDPBCGR] 2.2.4.2 Server Auto-Reconnect Packet) is due for rotation, at the
    /// period of [`TimerConfig::cookie_rotation`].
    ///
    /// The driver holds the cookie state, so it does the rotation.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    RotateAutoReconnectCookie,
    Disconnect,
}

/// A measurement completed by a client auto-detect response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AutoDetectMeasurement {
    /// An RTT Measure Response matched a pending probe.
    Rtt {
        /// The measured round-trip time in milliseconds.
        rtt_ms: u32,
        /// The lowest round-trip time of the connection in milliseconds (`baseRTT`, [MS-RDPBCGR] 2.2.14.1.5).
        ///
        /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
        baseline_rtt_ms: u32,
    },
    /// A Bandwidth Measure Results matched the pending measurement.
    Bandwidth {
        /// The measured bandwidth in kilobits per second, or `None` when the measurement
        /// completed without a usable figure.
        bandwidth_kbps: Option<u32>,
    },
}

fn remote_app(rail: Option<Rail>, window_list: Option<WindowList>) -> Option<fast_path::RemoteApp> {
    Some(fast_path::RemoteApp {
        rail: rail?,
        window_list: window_list?,
    })
}
