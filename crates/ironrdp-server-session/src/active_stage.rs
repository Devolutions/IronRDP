use alloc::vec::Vec;

use ironrdp_core::MonotonicInstant;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_pdu::Action;
use ironrdp_rdpemt::TunnelSubHeader;
use ironrdp_svc::{StaticChannelId, StaticChannelSet, SvcProcessor};

use crate::{KeyboardEvent, MouseEvent, ServerSessionResult, autodetect, fast_path, x224};

/// Protocol state of one RDP server connection once its connection sequence has completed.
pub struct ServerActiveStage {
    x224_processor: x224::Processor,
}

/// Builder for [`ServerActiveStage`].
///
/// The fields are values negotiated by the connection sequence.
/// They are typically taken from `ironrdp-acceptor`'s `AcceptorResult` after the first activation.
pub struct ServerActiveStageBuilder {
    pub static_channels: StaticChannelSet,
    pub user_channel_id: u16,
    pub io_channel_id: u16,
    pub message_channel_id: Option<u16>,
    /// Whether the server measures RTT and bandwidth with auto-detect ([MS-RDPBCGR] 1.3.9).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub autodetect: bool,
    /// Whether the client set SOFT_SYNC_TCP_TO_UDP in its multitransport flags.
    pub soft_sync_negotiated: bool,
    /// Whether the client's Initiate Multitransport Response, if one came during the connection
    /// sequence, reported success.
    pub multitransport_response_success: Option<bool>,
}

impl ServerActiveStageBuilder {
    pub fn build(self) -> ServerActiveStage {
        let Self {
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id,
            autodetect,
            soft_sync_negotiated,
            multitransport_response_success,
        } = self;

        ServerActiveStage {
            x224_processor: x224::Processor::new(x224::ProcessorConfig {
                static_channels,
                user_channel_id,
                io_channel_id,
                message_channel_id,
                autodetect,
                soft_sync_negotiated,
                multitransport_response_success,
            }),
        }
    }
}

impl ServerActiveStage {
    /// Processes a frame received on the main transport.
    ///
    /// `now` is read from a monotonic clock when the frame is processed; auto-detect responses
    /// are timed against it.
    pub fn process(
        &mut self,
        action: Action,
        frame: &[u8],
        now: MonotonicInstant,
    ) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
        match action {
            Action::FastPath => {
                let core_mouse = !self.x224_processor.advanced_input_owns_mouse();
                fast_path::process(frame, core_mouse)
            }
            Action::X224 => self.x224_processor.process(frame, now),
        }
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
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn reactivate(&mut self, soft_sync_negotiated: bool, multitransport_response_success: Option<bool>) {
        self.x224_processor
            .reactivate(soft_sync_negotiated, multitransport_response_success);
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
    Disconnect,
}

/// A measurement completed by a client auto-detect response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
