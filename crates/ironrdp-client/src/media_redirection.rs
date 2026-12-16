//! Media redirection: TSMF video redirection ([MS-RDPEV]).
//!
//! The media is decoded on this computer with the platform's decoders (Media Foundation on Windows), and the video is
//! painted into the desktop image at the place the server gives, as video optimized remoting does. Where no decoder
//! backend exists, the client does not offer the TSMF channel, and the server renders the media itself as it does for
//! any client without it.
//!
//! [MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/

use core::time::Duration;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ironrdp_dvc::{DrdynvcClient, DvcMessageBatch};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionResult};

/// `.rdp` property enabling TSMF video redirection (IronRDP extension).
pub const TSMF_PROPERTY: &str = "ironrdp_tsmf";

/// How often the loop comes back while messages wait for a free dynamic channel batch.
const RETRY_INTERVAL: Duration = Duration::from_millis(1);

mod tsmf {
    use std::sync::{Arc, Mutex};

    use ironrdp_core::impl_as_any;
    use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcProcessor};
    use ironrdp_pdu::PduResult;
    use ironrdp_rdpev::pdu::{AudioSupport, ClientEventId, PlatformCapability};
    use ironrdp_rdpev::{ClientCapabilities, PendingMessages, TsmfClient, TsmfSession};
    #[cfg(feature = "sound")]
    use ironrdp_rdpev_native::NativeAudioOutput;
    use ironrdp_rdpev_native::engine::EngineEvent;
    use ironrdp_rdpev_native::engine::MediaEngine;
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
    pub(super) fn queue(shared: &mut Shared, events: Vec<EngineEvent>) {
        for event in events {
            let session = &shared.session;
            let encoded = match event {
                EngineEvent::Ack { key, stream, ack } => {
                    session.playback_ack(key, stream, ack.throttle_duration, ack.data_len)
                }
                EngineEvent::StreamEnded { key, stream } => {
                    session.client_event(key, stream, ClientEventId::END_OF_STREAM, Vec::new())
                }
            };
            match encoded {
                Ok(encoded) => shared.outgoing.push(encoded),
                // The stream's channel closed in the meantime; the server no longer waits for it.
                Err(error) => debug!(%error, "Dropping a TSMF notification"),
            }
        }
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

/// When [`present`] is due next: when the player has a picture or acknowledgment due, or shortly when messages wait
/// for a free dynamic channel batch.
///
/// UNTESTED: the retry while messages wait. No client test drives the session loop; check it when changing how the
/// loop schedules media.
pub(crate) fn deadline(media: &mut MediaRedirection, active_stage: &ActiveStage) -> Option<tokio::time::Instant> {
    let now = Instant::now();
    let shared = media.shared(active_stage)?;
    let shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
    let retry = (!shared.outgoing.is_empty()).then(|| now + RETRY_INTERVAL);
    let next = retry.into_iter().chain(shared.player.next_deadline(now)).min()?;
    Some(tokio::time::Instant::from_std(next))
}

/// Composites the pictures due now into `image` and queues the messages for the server.
///
/// Messages are only sent when the iteration has no other non-empty dynamic channel batch; otherwise they stay queued
/// for a later iteration. Returns whether `dvc_batch` now holds them, in which case they must be routed for their own
/// channel rather than for the request that produced the iteration.
///
/// UNTESTED: that queued messages join only an iteration without another batch, and the caller's reset of the reply
/// route. The queue's own rules are tested on [`ironrdp_rdpev::PendingMessages`]; no client test drives the session
/// loop.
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
        tsmf::queue(&mut shared, poll.events);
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
