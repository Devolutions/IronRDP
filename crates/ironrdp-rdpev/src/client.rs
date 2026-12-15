//! Client processor for the `TSMF` dynamic channels and the state they share.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, trace, warn};

use crate::CHANNEL_NAME;
use crate::pdu::{
    AudioSupport, CapabilityType, CheckFormatSupportResponse, ClientEventId, ClientEventNotification, E_FAIL,
    E_INVALIDARG, ExchangeCapabilitiesResponse, FailureResponse, GeometryInfo, Guid, NormalizedRect,
    PlatformCapability, PlatformCookie, PlaybackAck, QueryInterfaceResponse, RIM_CAPABILITY_VERSION_01,
    RimExchangeCapabilityResponse, S_OK, ServerDataMessage, ServerPdu, SetTopologyResponse,
    ShutdownPresentationResponse, TsAmMediaType, TsMmDataSample, TsRect, TsmmCapability,
};

/// Largest reassembled message the client accepts; samples are compressed media and stay far below it.
// UNTESTED: no test sends a message near this limit through DRDYNVC reassembly.
const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// Stream ID of the control channel of a presentation ([2.2.5.1.1]).
///
/// [2.2.5.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
const CONTROL_STREAM_ID: u32 = 0;

/// Capabilities the client sends in its Exchange Capabilities Response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientCapabilities {
    /// Protocol version; at 3 or above the client honors Set Source Video Rectangle ([3.3.5.3.2.10]).
    ///
    /// [3.3.5.3.2.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    pub version: u32,
    /// Platforms that play media on the client.
    pub platforms: PlatformCapability,
    pub audio: AudioSupport,
    /// One-way network latency in milliseconds.
    pub one_way_latency_ms: u32,
}

impl ClientCapabilities {
    /// Protocol version Windows App advertises.
    pub const VERSION: u32 = 3;

    pub fn new(platforms: PlatformCapability, audio: AudioSupport) -> Self {
        Self {
            version: Self::VERSION,
            platforms,
            audio,
            one_way_latency_ms: 0,
        }
    }

    /// Returns the capabilities in the order Windows App sends them: version, platform, audio support, latency.
    pub fn to_capabilities(&self) -> Vec<TsmmCapability> {
        vec![
            TsmmCapability::new_u32(CapabilityType::VERSION, self.version),
            TsmmCapability::new_u32(CapabilityType::PLATFORM, self.platforms.0),
            TsmmCapability::new_u32(CapabilityType::AUDIO_SUPPORT, self.audio.0),
            TsmmCapability::new_u32(CapabilityType::LATENCY, self.one_way_latency_ms),
        ]
    }
}

/// The buffer allocation properties of a Set Allocator Properties message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocatorProperties {
    pub buffers: u32,
    /// Size of each buffer in bytes, excluding the prefix.
    pub buffer_size: u32,
    pub align: u32,
    pub prefix: u32,
}

/// The media pipeline that plays redirected presentations.
///
/// The session calls these methods from the channel processors while it holds its lock, so they must return promptly
/// and must not call back into [`TsmfSession`].
/// Messages for a presentation that is not open, or for a stream that was not added, never reach the handler.
// UNTESTED: a handler that calls back into the session deadlocks; no test exercises it.
pub trait MediaHandler: Send {
    /// Returns whether `platform` on the client plays media of this type.
    ///
    /// The session asks only about platforms its capabilities advertise, in the order [`TsmfSession`] documents.
    fn is_format_supported(&mut self, platform: PlatformCookie, media_type: &TsAmMediaType) -> bool;

    /// Sets up a player for a new presentation on the platform the server prefers, and returns whether that worked.
    ///
    /// A failure makes the next Set Topology Response report the presentation as not ready.
    fn new_presentation(&mut self, presentation_id: Guid, platform_cookie: PlatformCookie) -> bool {
        let _ = (presentation_id, platform_cookie);
        true
    }

    /// Adds a stream to a presentation's player and returns whether that worked.
    ///
    /// A failure makes the next Set Topology Response report the presentation as not ready.
    fn add_stream(&mut self, presentation_id: Guid, stream_id: u32, media_type: &TsAmMediaType) -> bool;

    /// Returns whether the player is ready to play once every stream was added successfully.
    fn set_topology(&mut self, presentation_id: Guid) -> bool {
        let _ = presentation_id;
        true
    }

    fn remove_stream(&mut self, presentation_id: Guid, stream_id: u32) {
        let _ = (presentation_id, stream_id);
    }

    /// Shuts a presentation's player down; the session ignores every later message for it.
    fn shutdown_presentation(&mut self, presentation_id: Guid);

    /// Starts playback at `playback_start_offset`, in reference time.
    fn playback_started(&mut self, presentation_id: Guid, playback_start_offset: u64, is_seek: bool) {
        let _ = (presentation_id, playback_start_offset, is_seek);
    }

    fn playback_paused(&mut self, presentation_id: Guid) {
        let _ = presentation_id;
    }

    /// Restarts playback after a pause; samples with new time stamps follow.
    fn playback_restarted(&mut self, presentation_id: Guid) {
        let _ = presentation_id;
    }

    fn playback_stopped(&mut self, presentation_id: Guid) {
        let _ = presentation_id;
    }

    fn playback_rate_changed(&mut self, presentation_id: Guid, rate: f32) {
        let _ = (presentation_id, rate);
    }

    fn set_allocator(&mut self, presentation_id: Guid, stream_id: u32, properties: AllocatorProperties) {
        let _ = (presentation_id, stream_id, properties);
    }

    /// The stream sends samples to queue before playback starts.
    fn notify_preroll(&mut self, presentation_id: Guid, stream_id: u32) {
        let _ = (presentation_id, stream_id);
    }

    /// Queues a sample for playback.
    ///
    /// Once it is played, report it with [`TsmfSession::playback_ack`] so that the server keeps sending.
    fn sample(&mut self, presentation_id: Guid, stream_id: u32, sample: TsMmDataSample);

    /// Drops the samples queued for a stream.
    fn flush(&mut self, presentation_id: Guid, stream_id: u32) {
        let _ = (presentation_id, stream_id);
    }

    /// No more samples follow for this stream until playback starts again.
    fn end_of_stream(&mut self, presentation_id: Guid, stream_id: u32) {
        let _ = (presentation_id, stream_id);
    }

    /// The server renders the video into the window `video_window_id`, whose top-level parent is `hwnd_parent`.
    fn set_video_window(&mut self, presentation_id: Guid, video_window_id: u64, hwnd_parent: u64) {
        let _ = (presentation_id, video_window_id, hwnd_parent);
    }

    /// The video window moved or its visible region changed.
    fn update_geometry(&mut self, presentation_id: Guid, geometry: &GeometryInfo, visible_rects: &[TsRect]) {
        let _ = (presentation_id, geometry, visible_rects);
    }

    /// Renders only this part of the video; the whole video applies until the first call.
    fn set_source_video_rect(&mut self, presentation_id: Guid, rect: NormalizedRect) {
        let _ = (presentation_id, rect);
    }

    fn stream_volume(&mut self, presentation_id: Guid, volume: u32, muted: bool) {
        let _ = (presentation_id, volume, muted);
    }

    fn channel_volume(&mut self, presentation_id: Guid, channel_volume: u32, changed_channel: u32) {
        let _ = (presentation_id, channel_volume, changed_channel);
    }
}

/// State shared by every `TSMF` channel of a connection.
///
/// The server opens a control channel per presentation and a channel per stream, all named `TSMF`, and binds each with
/// Set Channel Parameters.
/// A client registers a factory that creates a [`TsmfClient`] on a clone of one session for each of them.
///
/// For a Check Format Support Request, the session asks the handler about the platform the server prefers, then about
/// the other one unless the server forbids rolling over, skipping platforms the capabilities do not advertise, as
/// Windows App does.
#[derive(Clone)]
pub struct TsmfSession {
    state: Arc<Mutex<SessionState>>,
}

impl core::fmt::Debug for TsmfSession {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let state = self.lock();
        f.debug_struct("TsmfSession")
            .field("capabilities", &state.capabilities)
            .field("channels", &state.channels)
            .field("presentations", &state.presentations.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl TsmfSession {
    pub fn new(handler: Box<dyn MediaHandler>, capabilities: ClientCapabilities) -> Self {
        Self {
            state: Arc::new(Mutex::new(SessionState {
                handler,
                capabilities,
                server_capabilities: Vec::new(),
                channels: BTreeMap::new(),
                presentations: BTreeMap::new(),
            })),
        }
    }

    /// Returns the capabilities of the last Exchange Capabilities Request the server sent.
    pub fn server_capabilities(&self) -> Vec<TsmmCapability> {
        self.lock().server_capabilities.clone()
    }

    /// Encodes the acknowledgment of a played sample on the channel the stream's samples arrive on.
    ///
    /// `data_duration` and `cb_data` are the sample's **ThrottleDuration** and data length ([2.2.4.1]).
    ///
    /// [2.2.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
    pub fn playback_ack(
        &self,
        presentation_id: Guid,
        stream_id: u32,
        data_duration: u64,
        cb_data: u64,
    ) -> PduResult<ChannelMessages> {
        const CONTEXT: &str = "TsmfSession::playback_ack";

        let channel_id = self
            .lock()
            .channel_of(presentation_id, stream_id)
            .ok_or_else(|| pdu_other_err!(CONTEXT, "no channel carries this stream"))?;
        let ack = PlaybackAck {
            message_id: 0,
            stream_id,
            data_duration,
            cb_data,
        };
        let messages = encode_dvc_messages(channel_id, vec![Box::new(ack)], ChannelFlags::empty())
            .map_err(|error| encode_err!(error))?;
        Ok(ChannelMessages { channel_id, messages })
    }

    /// Encodes a client event notification on the stream's channel, or on the presentation's control channel when no
    /// channel carries the stream.
    pub fn client_event(
        &self,
        presentation_id: Guid,
        stream_id: u32,
        event_id: ClientEventId,
        data: Vec<u8>,
    ) -> PduResult<ChannelMessages> {
        const CONTEXT: &str = "TsmfSession::client_event";

        let channel_id = {
            let state = self.lock();
            state
                .channel_of(presentation_id, stream_id)
                .or_else(|| state.channel_of(presentation_id, CONTROL_STREAM_ID))
        }
        .ok_or_else(|| pdu_other_err!(CONTEXT, "no channel carries this presentation"))?;
        let notification = ClientEventNotification {
            message_id: 0,
            stream_id,
            event_id,
            data,
        };
        let messages = encode_dvc_messages(channel_id, vec![Box::new(notification)], ChannelFlags::empty())
            .map_err(|error| encode_err!(error))?;
        Ok(ChannelMessages { channel_id, messages })
    }

    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Encoded messages for one dynamic channel, which the session's caller sends outside the channel's processor.
#[derive(Debug)]
pub struct ChannelMessages {
    /// The dynamic channel the messages are addressed to.
    pub channel_id: u32,
    pub messages: Vec<SvcMessage>,
}

/// Messages waiting for a dynamic channel batch of their own, in runs of messages for the same channel.
///
/// The session loop sends at most one batch per iteration, so the messages leave one run at a time, in the order
/// they were queued.
#[derive(Debug, Default)]
pub struct PendingMessages {
    runs: VecDeque<ChannelMessages>,
}

impl PendingMessages {
    /// Queues `messages`, appending them to the last run when it is for the same channel.
    pub fn push(&mut self, messages: ChannelMessages) {
        match self.runs.back_mut() {
            Some(run) if run.channel_id == messages.channel_id => run.messages.extend(messages.messages),
            _ => self.runs.push_back(messages),
        }
    }

    /// Moves the next run into `dvc_batch` unless it already holds messages; returns whether it did.
    ///
    /// A run that is not a valid batch is dropped, and the next one is tried.
    pub fn install(&mut self, dvc_batch: &mut Option<DvcMessageBatch>) -> bool {
        if dvc_batch.as_ref().is_some_and(|batch| !batch.messages().is_empty()) {
            return false;
        }
        while let Some(run) = self.runs.pop_front() {
            match DvcMessageBatch::try_new(run.channel_id, run.messages) {
                Ok(batch) => {
                    *dvc_batch = Some(batch);
                    return true;
                }
                Err(error) => warn!(%error, "Unable to queue media messages"),
            }
        }
        false
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }
}

struct Presentation {
    streams: BTreeSet<u32>,
    /// Whether setting up the player or adding a stream failed, which the Set Topology Response reports.
    setup_failed: bool,
}

struct SessionState {
    handler: Box<dyn MediaHandler>,
    capabilities: ClientCapabilities,
    server_capabilities: Vec<TsmmCapability>,
    /// Presentation and stream each open channel carries, once Set Channel Parameters bound it.
    channels: BTreeMap<u32, Option<(Guid, u32)>>,
    presentations: BTreeMap<Guid, Presentation>,
}

impl SessionState {
    fn channel_of(&self, presentation_id: Guid, stream_id: u32) -> Option<u32> {
        self.channels
            .iter()
            .find(|(_, binding)| **binding == Some((presentation_id, stream_id)))
            .map(|(channel_id, _)| *channel_id)
    }

    fn process(&mut self, channel_id: u32, pdu: ServerPdu) -> Vec<DvcMessage> {
        match pdu {
            ServerPdu::RimExchangeCapabilityRequest {
                message_id,
                capability_value,
            } => {
                debug!(
                    capability_value,
                    "Answering the interface manipulation capabilities exchange"
                );
                vec![Box::new(RimExchangeCapabilityResponse {
                    message_id,
                    capability_value: RIM_CAPABILITY_VERSION_01,
                    result: S_OK,
                })]
            }
            ServerPdu::QueryInterfaceRequest {
                interface_id,
                message_id,
                new_interface_guid,
            } => {
                debug!(%new_interface_guid, "Declining an interface query");
                vec![Box::new(QueryInterfaceResponse {
                    interface_id,
                    message_id,
                    new_interface_id: None,
                })]
            }
            ServerPdu::InterfaceRelease { interface_id, .. } => {
                debug!(interface_id, "Server released an interface");
                Vec::new()
            }
            ServerPdu::Unsupported {
                interface_id,
                message_id,
                function_id,
            } => {
                warn!(interface_id, function_id, "Rejecting an unknown TSMF function");
                vec![Box::new(FailureResponse {
                    interface_id,
                    message_id,
                })]
            }
            ServerPdu::ServerData { message_id, message } => self.process_server_data(channel_id, message_id, message),
        }
    }

    fn process_server_data(&mut self, channel_id: u32, message_id: u32, message: ServerDataMessage) -> Vec<DvcMessage> {
        match message {
            ServerDataMessage::SetChannelParams {
                presentation_id,
                stream_id,
            } => {
                debug!(channel_id, %presentation_id, stream_id, "Bound TSMF channel");
                self.channels.insert(channel_id, Some((presentation_id, stream_id)));
                Vec::new()
            }
            ServerDataMessage::ExchangeCapabilitiesRequest { capabilities } => {
                vec![Box::new(self.exchange_capabilities(message_id, capabilities))]
            }
            ServerDataMessage::NewPresentation {
                presentation_id,
                platform_cookie,
            } => {
                if self.presentations.contains_key(&presentation_id) {
                    warn!(%presentation_id, "Ignoring a new presentation that is already open");
                } else {
                    debug!(%presentation_id, platform_cookie = platform_cookie.0, "New presentation");
                    let setup_failed = !self.handler.new_presentation(presentation_id, platform_cookie);
                    self.presentations.insert(
                        presentation_id,
                        Presentation {
                            streams: BTreeSet::new(),
                            setup_failed,
                        },
                    );
                }
                Vec::new()
            }
            ServerDataMessage::CheckFormatSupportRequest {
                platform_cookie,
                no_rollover_flags,
                media_type,
            } => {
                let platform = self.check_format_support(platform_cookie, no_rollover_flags, &media_type);
                debug!(
                    supported_on = platform.map(|platform| platform.0),
                    "Checked format support"
                );
                vec![Box::new(CheckFormatSupportResponse {
                    message_id,
                    format_supported: u32::from(platform.is_some()),
                    platform_cookie: platform.unwrap_or(PlatformCookie::UNDEFINED),
                    result: S_OK,
                })]
            }
            ServerDataMessage::SetTopologyRequest { presentation_id } => {
                let (ready, result) = match self.presentations.get(&presentation_id) {
                    Some(presentation) => (
                        !presentation.setup_failed && self.handler.set_topology(presentation_id),
                        S_OK,
                    ),
                    None => (false, E_FAIL),
                };
                debug!(%presentation_id, ready, "Answering set topology");
                vec![Box::new(SetTopologyResponse {
                    message_id,
                    topology_ready: u32::from(ready),
                    result,
                })]
            }
            ServerDataMessage::ShutdownPresentationRequest { presentation_id } => {
                if self.presentations.remove(&presentation_id).is_some() {
                    debug!(%presentation_id, "Presentation shut down");
                    self.handler.shutdown_presentation(presentation_id);
                }
                vec![Box::new(ShutdownPresentationResponse {
                    message_id,
                    result: S_OK,
                })]
            }
            message => {
                // The client reports that it processed a start or stop command (3.3.5.2.2), on the channel the
                // command came on and for the presentation as a whole, as the 4.2 Client Event Notification dump shows.
                let completion = match &message {
                    ServerDataMessage::OnPlaybackStarted { presentation_id, .. } => {
                        Some((*presentation_id, ClientEventId::START_COMPLETED))
                    }
                    ServerDataMessage::OnPlaybackStopped { presentation_id } => {
                        Some((*presentation_id, ClientEventId::STOP_COMPLETED))
                    }
                    _ => None,
                }
                .filter(|(presentation_id, _)| self.presentations.contains_key(presentation_id));
                self.forward(message);
                match completion {
                    Some((_, event_id)) => vec![Box::new(ClientEventNotification {
                        message_id: 0,
                        stream_id: CONTROL_STREAM_ID,
                        event_id,
                        data: Vec::new(),
                    })],
                    None => Vec::new(),
                }
            }
        }
    }

    /// Validates the server capabilities as Windows App does and answers with the client capabilities.
    fn exchange_capabilities(
        &mut self,
        message_id: u32,
        server_capabilities: Vec<TsmmCapability>,
    ) -> ExchangeCapabilitiesResponse {
        let valid = !server_capabilities.is_empty()
            && server_capabilities.iter().all(|capability| {
                !(capability.capability_type == CapabilityType::VERSION
                    || capability.capability_type == CapabilityType::PLATFORM)
                    || capability.data.len() == 4
            });
        if !valid {
            warn!("Rejecting malformed TSMF server capabilities");
            return ExchangeCapabilitiesResponse {
                message_id,
                capabilities: Vec::new(),
                result: E_INVALIDARG,
            };
        }
        debug!(count = server_capabilities.len(), "Exchanged TSMF capabilities");
        self.server_capabilities = server_capabilities;
        ExchangeCapabilitiesResponse {
            message_id,
            capabilities: self.capabilities.to_capabilities(),
            result: S_OK,
        }
    }

    /// Returns the platform that plays the format, trying the server's preference first.
    fn check_format_support(
        &mut self,
        preferred: PlatformCookie,
        no_rollover_flags: u32,
        media_type: &TsAmMediaType,
    ) -> Option<PlatformCookie> {
        let (first, second) = if preferred == PlatformCookie::DSHOW {
            (PlatformCookie::DSHOW, PlatformCookie::MF)
        } else {
            (PlatformCookie::MF, PlatformCookie::DSHOW)
        };
        let candidates = if no_rollover_flags == 1 {
            [Some(first), None]
        } else {
            [Some(first), Some(second)]
        };
        let platforms = self.capabilities.platforms;
        let handler = &mut self.handler;
        candidates
            .into_iter()
            .flatten()
            .filter(|platform| {
                let flag = if *platform == PlatformCookie::DSHOW {
                    PlatformCapability::DSHOW
                } else {
                    PlatformCapability::MF
                };
                platforms.contains(flag)
            })
            .find(|platform| handler.is_format_supported(*platform, media_type))
    }

    /// Delivers a presentation or stream message to the handler when its presentation, and stream, are open.
    fn forward(&mut self, message: ServerDataMessage) {
        let Some(presentation_id) = message.presentation_id() else {
            return;
        };
        let Some(presentation) = self.presentations.get_mut(&presentation_id) else {
            debug!(%presentation_id, "Ignoring a message for a presentation that is not open");
            return;
        };
        let has_stream = |stream_id: &u32| {
            let known = presentation.streams.contains(stream_id);
            if !known {
                debug!(%presentation_id, stream_id, "Ignoring a message for a stream that was not added");
            }
            known
        };

        let handler = &mut self.handler;
        match message {
            ServerDataMessage::AddStream {
                stream_id, media_type, ..
            } => {
                if handler.add_stream(presentation_id, stream_id, &media_type) {
                    debug!(%presentation_id, stream_id, "Added stream");
                    presentation.streams.insert(stream_id);
                } else {
                    warn!(%presentation_id, stream_id, "Media pipeline could not add a stream");
                    presentation.setup_failed = true;
                }
            }
            ServerDataMessage::RemoveStream { stream_id, .. } => {
                if presentation.streams.remove(&stream_id) {
                    handler.remove_stream(presentation_id, stream_id);
                }
            }
            ServerDataMessage::SetSourceVideoRect { rect, .. } => {
                // A client that advertises version 2 or below ignores the source rectangle (3.3.5.3.2.10).
                if 2 < self.capabilities.version {
                    handler.set_source_video_rect(presentation_id, rect);
                }
            }
            ServerDataMessage::OnPlaybackStarted {
                playback_start_offset,
                is_seek,
                ..
            } => handler.playback_started(presentation_id, playback_start_offset, is_seek != 0),
            ServerDataMessage::OnPlaybackPaused { .. } => handler.playback_paused(presentation_id),
            ServerDataMessage::OnPlaybackRestarted { .. } => handler.playback_restarted(presentation_id),
            ServerDataMessage::OnPlaybackStopped { .. } => handler.playback_stopped(presentation_id),
            ServerDataMessage::OnPlaybackRateChanged { new_rate, .. } => {
                handler.playback_rate_changed(presentation_id, new_rate);
            }
            ServerDataMessage::SetAllocator {
                stream_id,
                buffers,
                buffer_size,
                align,
                prefix,
                ..
            } => {
                if has_stream(&stream_id) {
                    let properties = AllocatorProperties {
                        buffers,
                        buffer_size,
                        align,
                        prefix,
                    };
                    handler.set_allocator(presentation_id, stream_id, properties);
                }
            }
            ServerDataMessage::NotifyPreroll { stream_id, .. } => {
                if has_stream(&stream_id) {
                    handler.notify_preroll(presentation_id, stream_id);
                }
            }
            ServerDataMessage::OnSample { stream_id, sample, .. } => {
                if has_stream(&stream_id) {
                    trace!(%presentation_id, stream_id, len = sample.data.len(), "Sample");
                    handler.sample(presentation_id, stream_id, sample);
                }
            }
            ServerDataMessage::OnFlush { stream_id, .. } => {
                if has_stream(&stream_id) {
                    handler.flush(presentation_id, stream_id);
                }
            }
            ServerDataMessage::OnEndOfStream { stream_id, .. } => {
                if has_stream(&stream_id) {
                    handler.end_of_stream(presentation_id, stream_id);
                }
            }
            ServerDataMessage::SetVideoWindow {
                video_window_id,
                hwnd_parent,
                ..
            } => handler.set_video_window(presentation_id, video_window_id, hwnd_parent),
            ServerDataMessage::UpdateGeometryInfo {
                geometry,
                visible_rects,
                ..
            } => handler.update_geometry(presentation_id, &geometry, &visible_rects),
            ServerDataMessage::OnStreamVolume { new_volume, muted, .. } => {
                handler.stream_volume(presentation_id, new_volume, muted != 0)
            }
            ServerDataMessage::OnChannelVolume {
                channel_volume,
                changed_channel,
                ..
            } => handler.channel_volume(presentation_id, channel_volume, changed_channel),
            // Answered by process_server_data, which never forwards these.
            ServerDataMessage::SetChannelParams { .. }
            | ServerDataMessage::ExchangeCapabilitiesRequest { .. }
            | ServerDataMessage::NewPresentation { .. }
            | ServerDataMessage::CheckFormatSupportRequest { .. }
            | ServerDataMessage::SetTopologyRequest { .. }
            | ServerDataMessage::ShutdownPresentationRequest { .. } => {}
        }
    }

    /// Forgets a closed channel, and shuts down the presentations whose control channel it was.
    fn close_channel(&mut self, channel_id: u32) {
        let Some(binding) = self.channels.remove(&channel_id) else {
            return;
        };
        if let Some((presentation_id, CONTROL_STREAM_ID)) = binding
            && self.presentations.remove(&presentation_id).is_some()
        {
            debug!(%presentation_id, "Control channel closed; shutting the presentation down");
            self.handler.shutdown_presentation(presentation_id);
        }
    }
}

/// Client processor for one `TSMF` channel.
#[derive(Debug)]
pub struct TsmfClient {
    session: TsmfSession,
}

impl TsmfClient {
    pub fn new(session: TsmfSession) -> Self {
        Self { session }
    }
}

impl_as_any!(TsmfClient);

impl DvcProcessor for TsmfClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.session.lock().channels.insert(channel_id, None);
        debug!(channel_id, "TSMF channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu: ServerPdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                // Malformed messages are ignored (3.1.5).
                warn!(%error, "Ignoring malformed TSMF message");
                return Ok(Vec::new());
            }
        };
        Ok(self.session.lock().process(channel_id, pdu))
    }

    fn close(&mut self, channel_id: u32) {
        self.session.lock().close_channel(channel_id);
        debug!(channel_id, "TSMF channel closed");
    }
}

impl DvcClientProcessor for TsmfClient {}
