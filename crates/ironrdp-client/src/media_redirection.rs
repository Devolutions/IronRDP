//! Media redirection: TSMF video redirection ([MS-RDPEV]) and Azure Virtual Desktop multimedia redirection
//! (`com.microsoft.rdc.dvc.mmr.1`).
//!
//! The media is decoded on this computer with the platform's decoders (Media Foundation on Windows), and the video is
//! painted into the desktop image at the place the server gives, as video optimized remoting does.
//! Where no decoder backend exists, the client offers neither channel, and the server renders the media itself as it
//! does for any client without them.
//!
//! [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/

use core::time::Duration;
#[cfg(feature = "tsmf")]
use std::sync::Mutex;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use ironrdp_dvc::{DrdynvcClient, DvcMessageBatch};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionResult};

/// `.rdp` property enabling TSMF video redirection (IronRDP extension).
#[cfg(feature = "tsmf")]
pub const TSMF_PROPERTY: &str = "ironrdp_tsmf";

/// `.rdp` property enabling Azure Virtual Desktop multimedia redirection (IronRDP extension).
#[cfg(feature = "mmr")]
pub const MMR_PROPERTY: &str = "ironrdp_multimediaredirection";

/// How often the loop comes back while messages wait for a free dynamic channel batch.
const RETRY_INTERVAL: Duration = Duration::from_millis(1);

#[cfg(feature = "tsmf")]
mod tsmf {
    use std::sync::{Arc, Mutex};

    use ironrdp_core::impl_as_any;
    use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcProcessor};
    use ironrdp_pdu::PduResult;
    use ironrdp_rdpev::pdu::Guid;
    use ironrdp_rdpev::pdu::{AudioSupport, ClientEventId, PlatformCapability};
    use ironrdp_rdpev::{ClientCapabilities, PendingMessages, TsmfClient, TsmfSession};
    #[cfg(feature = "sound")]
    use ironrdp_rdpev_native::NativeAudioOutput;
    use ironrdp_rdpev_native::engine::{EngineEvent, MediaEngine};
    use ironrdp_rdpev_native::tsmf::{TsmfPlayer, tsmf_handler};
    use tracing::debug;

    /// State shared by the processors of every `TSMF` channel.
    #[derive(Debug)]
    pub(super) struct Shared {
        pub(super) player: TsmfPlayer,
        pub(super) session: TsmfSession,
        pub(super) outgoing: PendingMessages,
    }

    /// A `TSMF` channel processor that also gives the session loop the presentations' player.
    pub(super) struct TsmfChannel {
        client: TsmfClient,
        pub(super) shared: Arc<Mutex<Shared>>,
    }

    impl_as_any!(TsmfChannel);

    impl DvcProcessor for TsmfChannel {
        fn channel_name(&self) -> &str {
            self.client.channel_name()
        }

        fn max_message_size(&self) -> Option<usize> {
            self.client.max_message_size()
        }

        fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
            self.client.start(channel_id)
        }

        fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
            self.client.process(channel_id, payload)
        }

        fn close(&mut self, channel_id: u32) {
            self.client.close(channel_id);
        }
    }

    impl DvcClientProcessor for TsmfChannel {}

    pub(super) fn attach(drdynvc: DrdynvcClient, sound: bool) -> DrdynvcClient {
        // Without decoders the client could only refuse every format, so it does not offer the channel at all.
        let Some(backend) = ironrdp_rdpev_native::platform_backend() else {
            debug!("No media decoder backend on this platform; TSMF video redirection stays off");
            return drdynvc;
        };
        let engine = MediaEngine::new(backend);
        // Without sound redirection the remote computer's sound is left on it, or off, so redirected media is silent
        // too: the server is told there is no audio device, and the engine, given no audio output, refuses audio
        // streams.
        // UNTESTED: the capabilities sent without sound; only the engine's refusal of audio streams is tested.
        let (engine, audio_support) = match sound {
            #[cfg(feature = "sound")]
            true => (engine.with_audio(NativeAudioOutput::factory()), AudioSupport::SUPPORTED),
            _ => (engine, AudioSupport::NO_DEVICE),
        };
        let (handler, player) = tsmf_handler(engine);
        let session = TsmfSession::new(
            Box::new(handler),
            ClientCapabilities::new(PlatformCapability::MF, audio_support),
        );
        let shared = Arc::new(Mutex::new(Shared {
            player,
            session: session.clone(),
            outgoing: PendingMessages::default(),
        }));
        // The server opens one channel for the presentation's control messages and one per stream.
        drdynvc.with_dynamic_channel_factory(ironrdp_rdpev::CHANNEL_NAME, move || TsmfChannel {
            client: TsmfClient::new(session.clone()),
            shared: Arc::clone(&shared),
        })
    }

    /// Queues the acknowledgments and notifications of a poll.
    pub(super) fn queue(shared: &mut Shared, events: Vec<EngineEvent<Guid>>) {
        for event in events {
            let session = &shared.session;
            let encoded = match event {
                EngineEvent::Ack { key, stream, ack } => {
                    session.playback_ack(key, stream, ack.throttle_duration, ack.data_len)
                }
                EngineEvent::StreamEnded { key, stream } => {
                    session.client_event(key, stream, ClientEventId::END_OF_STREAM, Vec::new())
                }
                // TSMF has no message for these: the server learns the video size from the stream it sends, and a
                // stream without a decoder never acknowledges its samples.
                EngineEvent::NaturalSize { .. } | EngineEvent::DecoderFailed { .. } => continue,
            };
            match encoded {
                Ok(encoded) => shared.outgoing.push(encoded),
                // The stream's channel closed in the meantime; the server no longer waits for it.
                Err(error) => debug!(%error, "Dropping a TSMF notification"),
            }
        }
    }
}

#[cfg(feature = "mmr")]
mod mmr {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Instant;

    use ironrdp_core::impl_as_any;
    use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor};
    use ironrdp_mmr::client::{ClientRequest, MmrClient};
    use ironrdp_pdu::PduResult;
    use ironrdp_pdu::geometry::ExclusiveRectangle;
    #[cfg(feature = "sound")]
    use ironrdp_rdpev_native::NativeAudioOutput;
    use ironrdp_rdpev_native::engine::{AudioOutputFactory, DecoderBackend, MediaEngine};
    use ironrdp_rdpev_native::mmr::{MmrHandlers, MmrPlayer};
    use tracing::{debug, warn};

    /// The IDs of the open multimedia redirection channels, which their processors keep.
    pub(super) type OpenChannels = Arc<Mutex<BTreeSet<u32>>>;

    /// A multimedia redirection channel processor, with the player of its renderers.
    ///
    /// Each opening of the channel has renderers of its own, as in Windows App, so closing one leaves the others
    /// playing.
    pub(super) struct MmrChannel {
        pub(super) client: MmrClient,
        pub(super) player: MmrPlayer,
        /// Requests the player made, waiting for a dynamic channel batch of their own.
        ///
        /// They are encoded only when they leave, so that those for a renderer replaced in the meantime can be dropped.
        pub(super) waiting: Vec<ClientRequest>,
        /// The open channels, this one included while it is open.
        pub(super) open: OpenChannels,
    }

    impl_as_any!(MmrChannel);

    impl DvcProcessor for MmrChannel {
        fn channel_name(&self) -> &str {
            self.client.channel_name()
        }

        fn max_message_size(&self) -> Option<usize> {
            self.client.max_message_size()
        }

        fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
            self.waiting.clear();
            let messages = self.client.start(channel_id)?;
            self.open
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(channel_id);
            Ok(messages)
        }

        fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
            let messages = self.client.process(channel_id, payload);
            // Windows App detaches a renderer initialized again or released from its callbacks at once, so what its
            // previous local renderer reported and the session loop has not sent yet never reaches the server.
            let replaced = self.player.take_replaced();
            if !replaced.is_empty() {
                self.waiting
                    .retain(|request| request.renderer().is_none_or(|renderer| !replaced.contains(&renderer)));
            }
            messages
        }

        fn close(&mut self, channel_id: u32) {
            self.open
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&channel_id);
            self.waiting.clear();
            self.client.close(channel_id);
            self.player.take_replaced();
        }
    }

    impl DvcClientProcessor for MmrChannel {}

    pub(super) fn attach(drdynvc: DrdynvcClient, sound: bool) -> DrdynvcClient {
        // Without decoders the client could play nothing, so it does not offer the channel at all.
        let Some(backend) = ironrdp_rdpev_native::platform_backend() else {
            debug!("No media decoder backend on this platform; multimedia redirection stays off");
            return drdynvc;
        };
        // Without sound redirection redirected media is silent too: the engine, given no audio output, refuses audio
        // streams, so no audio codec is advertised.
        let audio = match sound {
            #[cfg(feature = "sound")]
            true => Some(NativeAudioOutput::factory()),
            _ => None,
        };
        drdynvc.with_dynamic_channel_factory(ironrdp_mmr::CHANNEL_NAME, channels(backend, audio))
    }

    /// Creates the processor of each opening of the channel, whose renderers play on an engine of their own on
    /// `backend`, with `audio` as the audio output.
    pub(super) fn channels(
        backend: Arc<dyn DecoderBackend>,
        audio: Option<AudioOutputFactory>,
    ) -> impl FnMut() -> MmrChannel + Send + 'static {
        let handlers = MmrHandlers::new(("IronRDP".to_owned(), env!("CARGO_PKG_VERSION").to_owned()));
        let open = OpenChannels::default();
        move || {
            let engine = MediaEngine::new(Arc::clone(&backend));
            let engine = match &audio {
                Some(audio) => engine.with_audio(Arc::clone(audio)),
                None => engine,
            };
            let (handler, player) = handlers.handler(engine);
            MmrChannel {
                client: MmrClient::new(Box::new(handler)),
                player,
                waiting: Vec::new(),
                open: Arc::clone(&open),
            }
        }
    }

    /// Shows the channel's pictures due at `now` and returns them, and sends the requests that wait when `dvc_batch`
    /// holds no messages; returns whether `dvc_batch` now holds them.
    pub(super) fn present(
        channel: &mut MmrChannel,
        now: Instant,
        desktop_width: u16,
        desktop_height: u16,
        dvc_batch: &mut Option<DvcMessageBatch>,
    ) -> (Vec<(ExclusiveRectangle, Vec<u8>)>, bool) {
        let poll = channel.player.poll(now, desktop_width, desktop_height);
        let Some(channel_id) = channel.client.channel_id() else {
            channel.waiting.clear();
            return (poll.updates, false);
        };
        channel.waiting.extend(poll.requests);
        if channel.waiting.is_empty() || dvc_batch.as_ref().is_some_and(|batch| !batch.messages().is_empty()) {
            return (poll.updates, false);
        }
        let installed = match channel.client.send(core::mem::take(&mut channel.waiting)) {
            Ok(messages) if messages.is_empty() => false,
            Ok(messages) => match DvcMessageBatch::try_new(channel_id, messages) {
                Ok(batch) => {
                    *dvc_batch = Some(batch);
                    true
                }
                Err(error) => {
                    warn!(%error, "Unable to queue multimedia redirection requests");
                    false
                }
            },
            Err(error) => {
                warn!(%error, "Failed to encode multimedia redirection requests");
                false
            }
        };
        (poll.updates, installed)
    }
}

#[cfg(all(feature = "__test", feature = "mmr"))]
pub(crate) fn __test_mmr_channels(
    backend: Arc<dyn ironrdp_rdpev_native::engine::DecoderBackend>,
) -> impl FnMut() -> (Box<dyn ironrdp_dvc::DvcProcessor>, ironrdp_rdpev_native::mmr::MmrPlayer) {
    let mut channels = mmr::channels(backend, None);
    move || {
        let channel = channels();
        let player = channel.player.clone();
        (Box::new(channel), player)
    }
}

#[cfg(all(feature = "__test", feature = "mmr"))]
pub(crate) fn __test_mmr_present(
    channel: &mut dyn ironrdp_dvc::DvcProcessor,
    now: Instant,
    dvc_batch: &mut Option<DvcMessageBatch>,
) -> Option<bool> {
    let channel = channel.as_any_mut().downcast_mut::<mmr::MmrChannel>()?;
    Some(mmr::present(channel, now, 10, 10, dvc_batch).1)
}

/// Registers the TSMF video redirection channel; `sound` tells whether the session plays the remote computer's sound.
#[cfg(feature = "tsmf")]
pub(crate) fn attach_tsmf(drdynvc: DrdynvcClient, enabled: bool, sound: bool) -> DrdynvcClient {
    if !enabled {
        return drdynvc;
    }
    tsmf::attach(drdynvc, sound)
}

#[cfg(all(feature = "__test", feature = "tsmf"))]
pub(crate) fn __test_queue_tsmf_events(
    session: ironrdp_rdpev::TsmfSession,
    player: ironrdp_rdpev_native::tsmf::TsmfPlayer,
    events: Vec<ironrdp_rdpev_native::engine::EngineEvent<ironrdp_rdpev::pdu::Guid>>,
) -> ironrdp_rdpev::PendingMessages {
    let mut shared = tsmf::Shared {
        player,
        session,
        outgoing: ironrdp_rdpev::PendingMessages::default(),
    };
    tsmf::queue(&mut shared, events);
    shared.outgoing
}

/// Registers the multimedia redirection channel when the platform has media decoders; `sound` tells whether the
/// session plays the remote computer's sound.
#[cfg(feature = "mmr")]
pub(crate) fn attach_mmr(drdynvc: DrdynvcClient, enabled: bool, sound: bool) -> DrdynvcClient {
    if !enabled {
        return drdynvc;
    }
    mmr::attach(drdynvc, sound)
}

/// The media redirection state the session loop keeps.
///
/// Every TSMF channel shares one state, which outlives the channels: once a channel was seen, the loop keeps
/// presenting and acknowledging even while the server has no channel open, or after the latest one closed.
/// Each opening of the multimedia redirection channel has renderers of its own, which close with it, so the loop
/// polls every open one.
#[derive(Default)]
pub(crate) struct MediaRedirection {
    #[cfg(feature = "tsmf")]
    shared: Option<Arc<Mutex<tsmf::Shared>>>,
    /// The open multimedia redirection channels, found through the first channel opened.
    #[cfg(feature = "mmr")]
    mmr_channels: Option<mmr::OpenChannels>,
}

impl MediaRedirection {
    /// Returns the IDs of the open multimedia redirection channels.
    #[cfg(feature = "mmr")]
    fn mmr_channels(&mut self, active_stage: &ActiveStage) -> Vec<u32> {
        if self.mmr_channels.is_none() {
            let channel = active_stage.get_dvc::<mmr::MmrChannel>();
            self.mmr_channels = channel.map(|channel| Arc::clone(&channel.processor().open));
        }
        self.mmr_channels
            .as_ref()
            .map(|open| {
                open.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(feature = "tsmf")]
    fn shared(&mut self, active_stage: &ActiveStage) -> Option<Arc<Mutex<tsmf::Shared>>> {
        if self.shared.is_none() {
            let channel = active_stage.get_dvc::<tsmf::TsmfChannel>()?;
            self.shared = Some(Arc::clone(&channel.processor().shared));
        }
        self.shared.clone()
    }
}

/// When [`present`] is due next: when the player has a picture or acknowledgment due, or shortly when messages wait
/// for a free dynamic channel batch.
///
/// UNTESTED: the retry while messages wait, and that every open multimedia redirection channel is polled. No client
/// test drives the session loop; check it when changing how the loop schedules media.
pub(crate) fn deadline(media: &mut MediaRedirection, active_stage: &ActiveStage) -> Option<tokio::time::Instant> {
    let now = Instant::now();
    let mut next: Option<Instant> = None;
    #[cfg(feature = "tsmf")]
    if let Some(shared) = media.shared(active_stage) {
        let shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let retry = (!shared.outgoing.is_empty()).then(|| now + RETRY_INTERVAL);
        next = next
            .into_iter()
            .chain(retry)
            .chain(shared.player.next_deadline(now))
            .min();
    }
    #[cfg(feature = "mmr")]
    for channel_id in media.mmr_channels(active_stage) {
        let Some(channel) = active_stage.get_dvc_by_channel_id::<mmr::MmrChannel>(channel_id) else {
            continue;
        };
        let channel = channel.processor();
        let retry = (!channel.waiting.is_empty()).then(|| now + RETRY_INTERVAL);
        next = next
            .into_iter()
            .chain(retry)
            .chain(channel.player.next_deadline(now))
            .min();
    }
    Some(tokio::time::Instant::from_std(next?))
}

/// Composites the pictures due now into `image` and queues the messages for the server.
///
/// Messages are only sent when the iteration has no other non-empty dynamic channel batch; otherwise they stay queued
/// for a later iteration. Returns whether `dvc_batch` now holds them, in which case they must be routed for their own
/// channel rather than for the request that produced the iteration.
///
/// UNTESTED: that queued messages join only an iteration without another batch, the caller's reset of the reply route,
/// and that every open multimedia redirection channel is polled. The queue's own rules are tested on
/// [`ironrdp_rdpev::PendingMessages`]; no client test drives the session loop.
pub(crate) fn present(
    media: &mut MediaRedirection,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    outputs: &mut Vec<ActiveStageOutput>,
    dvc_batch: &mut Option<DvcMessageBatch>,
) -> SessionResult<bool> {
    let now = Instant::now();
    let mut updates = Vec::new();
    let mut installed = false;

    #[cfg(feature = "tsmf")]
    if let Some(shared) = media.shared(active_stage) {
        let mut shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let poll = shared.player.poll(now, image.width(), image.height());
        tsmf::queue(&mut shared, poll.events);
        updates.extend(poll.updates);
        installed |= shared.outgoing.install(dvc_batch);
    }

    #[cfg(feature = "mmr")]
    for channel_id in media.mmr_channels(active_stage) {
        let Some(mut channel) = active_stage
            .get_svc_processor_mut::<DrdynvcClient>()
            .and_then(|drdynvc| drdynvc.get_dvc_by_channel_id_mut::<mmr::MmrChannel>(channel_id))
        else {
            continue;
        };
        let (channel_updates, channel_installed) =
            mmr::present(channel.processor_mut(), now, image.width(), image.height(), dvc_batch);
        updates.extend(channel_updates);
        installed |= channel_installed;
    }

    if updates.is_empty() {
        return Ok(installed);
    }
    if let Some(region) = active_stage.composite_rgba32(image, updates)? {
        outputs.push(ActiveStageOutput::GraphicsUpdate(region));
    }
    Ok(installed)
}
