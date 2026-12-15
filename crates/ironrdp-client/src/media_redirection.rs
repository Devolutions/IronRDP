//! Media redirection: TSMF video redirection ([MS-RDPEV]).
//!
//! The media is decoded on this computer with the platform's decoders (Media Foundation on Windows), and the video is
//! painted into the desktop image at the place the server gives, as video optimized remoting does. Where no decoder
//! backend exists, TSMF answers every format check as unsupported so that the server keeps rendering the media
//! itself.
//!
//! [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/

use core::time::Duration;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ironrdp_dvc::pdu::DrdynvcClientPdu;
use ironrdp_dvc::{DrdynvcClient, DvcMessageBatch};
use ironrdp_rdpev_native::NativeAudioOutput;
use ironrdp_rdpev_native::engine::{AudioOutputFactory, DecoderBackend};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionResult};
use ironrdp_svc::SvcMessage;
use tracing::{debug, warn};

/// `.rdp` property enabling TSMF video redirection (IronRDP extension).
pub const TSMF_PROPERTY: &str = "ironrdp_tsmf";

/// How often the loop comes back while messages wait for a free dynamic channel batch.
const RETRY_INTERVAL: Duration = Duration::from_millis(1);

fn decoder_backend() -> Option<Arc<dyn DecoderBackend>> {
    let backend = ironrdp_rdpev_native::platform_backend();
    if backend.is_none() {
        debug!("No media decoder backend on this platform");
    }
    backend
}

fn audio_output() -> AudioOutputFactory {
    NativeAudioOutput::factory()
}

/// Messages waiting for a dynamic channel batch of their own.
#[derive(Debug, Default)]
struct Outgoing {
    batches: VecDeque<DvcMessageBatch>,
}

impl Outgoing {
    /// Queues `messages`, split into one batch per run of messages for the same channel.
    fn push(&mut self, messages: Vec<SvcMessage>) {
        let mut run: Option<(u32, Vec<SvcMessage>)> = None;
        for message in messages {
            let Some(channel_id) = channel_of(&message) else {
                warn!("Dropping a media message that is not dynamic channel data");
                continue;
            };
            match &mut run {
                Some((run_channel, run_messages)) if *run_channel == channel_id => run_messages.push(message),
                _ => {
                    if let Some((run_channel, run_messages)) = run.replace((channel_id, vec![message])) {
                        self.push_batch(run_channel, run_messages);
                    }
                }
            }
        }
        if let Some((channel_id, messages)) = run {
            self.push_batch(channel_id, messages);
        }
    }

    fn push_batch(&mut self, channel_id: u32, messages: Vec<SvcMessage>) {
        match DvcMessageBatch::try_new(channel_id, messages) {
            Ok(batch) => self.batches.push_back(batch),
            Err(error) => warn!(%error, "Unable to queue media messages"),
        }
    }

    /// Moves the next batch into `dvc_batch` when the iteration has no other one; returns whether it did.
    fn install(&mut self, dvc_batch: &mut Option<DvcMessageBatch>) -> bool {
        if dvc_batch.as_ref().is_some_and(|batch| !batch.messages().is_empty()) {
            return false;
        }
        match self.batches.pop_front() {
            Some(batch) => {
                *dvc_batch = Some(batch);
                true
            }
            None => false,
        }
    }

    fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }
}

/// Returns the dynamic channel an encoded message is addressed to.
fn channel_of(message: &SvcMessage) -> Option<u32> {
    let encoded = message.encode_unframed_pdu().ok()?;
    match ironrdp_core::decode::<DrdynvcClientPdu>(&encoded).ok()? {
        DrdynvcClientPdu::Data(data) => Some(data.channel_id()),
        _ => None,
    }
}

fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

mod tsmf {
    use std::sync::{Arc, Mutex};

    use ironrdp_core::impl_as_any;
    use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcProcessor};
    use ironrdp_pdu::PduResult;
    use ironrdp_rdpev::pdu::{AudioSupport, ClientEventId, PlatformCapability};
    use ironrdp_rdpev::{ClientCapabilities, TsmfClient, TsmfSession};
    use ironrdp_rdpev_native::engine::{MediaEngine, NoDecoders};
    use ironrdp_rdpev_native::tsmf::{TsmfEvent, TsmfPlayer, tsmf_handler};
    use ironrdp_svc::SvcMessage;
    use tracing::debug;

    use super::{Outgoing, audio_output, decoder_backend};

    /// State shared by the processors of every `TSMF` channel.
    #[derive(Debug)]
    pub(super) struct Shared {
        pub(super) player: TsmfPlayer,
        pub(super) session: TsmfSession,
        pub(super) outgoing: Outgoing,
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
        let backend = decoder_backend().unwrap_or_else(|| Arc::new(NoDecoders));
        let engine = MediaEngine::new(backend, audio_output());
        // Without sound redirection the remote computer's sound is left on it, or off, so redirected media is silent
        // too: the server is told there is no audio device, and audio streams are refused.
        let (engine, audio_support) = if sound {
            (engine, AudioSupport::SUPPORTED)
        } else {
            (engine.without_audio(), AudioSupport::NO_DEVICE)
        };
        let (handler, player) = tsmf_handler(engine);
        let session = TsmfSession::new(
            Box::new(handler),
            ClientCapabilities::new(PlatformCapability::MF, audio_support),
        );
        let shared = Arc::new(Mutex::new(Shared {
            player,
            session: session.clone(),
            outgoing: Outgoing::default(),
        }));
        // The server opens one channel for the presentation's control messages and one per stream.
        drdynvc.with_dynamic_channel_factory(ironrdp_rdpev::CHANNEL_NAME, move || TsmfChannel {
            client: TsmfClient::new(session.clone()),
            shared: Arc::clone(&shared),
        })
    }

    /// Encodes the acknowledgments and notifications of a poll.
    pub(super) fn encode(session: &TsmfSession, events: Vec<TsmfEvent>) -> Vec<SvcMessage> {
        let mut messages = Vec::new();
        for event in events {
            let encoded = match event {
                TsmfEvent::Ack {
                    presentation_id,
                    stream_id,
                    throttle_duration,
                    data_len,
                } => session.playback_ack(presentation_id, stream_id, throttle_duration, data_len),
                TsmfEvent::EndOfStream {
                    presentation_id,
                    stream_id,
                } => session.client_event(presentation_id, stream_id, ClientEventId::END_OF_STREAM, Vec::new()),
            };
            match encoded {
                Ok(encoded) => messages.extend(encoded),
                // The stream's channel closed in the meantime; the server no longer waits for it.
                Err(error) => debug!(%error, "Dropping a TSMF notification"),
            }
        }
        messages
    }
}

/// Registers the TSMF video redirection channel; `sound` tells whether the session plays the remote computer's sound.
pub(crate) fn attach_tsmf(drdynvc: DrdynvcClient, enabled: bool, sound: bool) -> DrdynvcClient {
    if !enabled {
        return drdynvc;
    }
    tsmf::attach(drdynvc, sound)
}

/// The media redirection state the session loop keeps.
///
/// Every TSMF channel shares one state, which outlives the channels: once a channel was seen, the loop keeps
/// presenting and acknowledging even while the server has no channel open, or after the latest one closed.
#[derive(Default)]
pub(crate) struct MediaRedirection {
    shared: Option<Arc<Mutex<tsmf::Shared>>>,
}

impl MediaRedirection {
    fn shared(&mut self, active_stage: &ActiveStage) -> Option<Arc<Mutex<tsmf::Shared>>> {
        if self.shared.is_none() {
            let channel = active_stage.get_dvc::<tsmf::TsmfChannel>()?;
            self.shared = Some(Arc::clone(&channel.processor().shared));
        }
        self.shared.clone()
    }
}

/// When [`present`] is due next.
pub(crate) fn deadline(media: &mut MediaRedirection, active_stage: &ActiveStage) -> Option<tokio::time::Instant> {
    let now = Instant::now();
    let shared = media.shared(active_stage)?;
    let shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
    let retry = (!shared.outgoing.is_empty()).then(|| now + RETRY_INTERVAL);
    let wait = earliest(retry, shared.player.next_deadline(now))?.saturating_duration_since(now);
    Some(tokio::time::Instant::now() + wait)
}

/// Composites the pictures due now into `image` and queues the messages for the server.
///
/// Messages are only sent when the iteration has no other non-empty dynamic channel batch; otherwise they stay queued
/// for a later iteration. Returns whether `dvc_batch` now holds them, in which case they must be routed for their own
/// channel rather than for the request that produced the iteration.
pub(crate) fn present(
    media: &mut MediaRedirection,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    outputs: &mut Vec<ActiveStageOutput>,
    dvc_batch: &mut Option<DvcMessageBatch>,
) -> SessionResult<bool> {
    let Some(shared) = media.shared(active_stage) else {
        return Ok(false);
    };
    let (updates, installed) = {
        let mut shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let poll = shared.player.poll(Instant::now(), image.width(), image.height());
        let messages = tsmf::encode(&shared.session, poll.events);
        shared.outgoing.push(messages);
        (poll.updates, shared.outgoing.install(dvc_batch))
    };

    if updates.is_empty() {
        return Ok(installed);
    }
    if let Some(region) = active_stage.composite_rgba32(image, updates)? {
        outputs.push(ActiveStageOutput::GraphicsUpdate(region));
    }
    Ok(installed)
}
