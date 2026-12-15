//! The channel processor, which needs the standard library.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::time::Duration;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_rdpsnd::client::{Clock, RdpsndClientHandler, RdpsndDvc, RdpsndDvcState};
use ironrdp_rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, QualityMode, VolumePdu};
use tracing::{debug, warn};

use super::{CHANNEL_NAME, MIN_PAYLOAD_SIZE, MSG_SET_PLAYBACK_DEVICE, SetPlaybackDevicePdu};
use crate::{AudioDeviceType, AudioEndpoint, AudioEndpointRedirection};

/// Audio output handler for one `RDPAUDIO_OUTPUT_DATA` channel.
pub trait PlaybackEndpoint: RdpsndClientHandler {
    /// Plays this channel's audio on `endpoint` from now on.
    fn select_endpoint(&mut self, endpoint: &AudioEndpoint);
}

/// Client processor for one `RDPAUDIO_OUTPUT_DATA` channel.
///
/// Created by [`AudioEndpointRedirection::output_data_channel`].
/// [MS-RDPEA] messages go to an [`RdpsndDvc`] state of the channel's own.
///
/// The client reads [`RdpsndClientHandler::get_formats`] once, when the processor is created.
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
#[derive(Debug)]
pub struct AudioOutputDataClient {
    redirection: AudioEndpointRedirection,
    endpoint: SharedPlayback,
    state: RdpsndDvcState,
    audio: RdpsndDvc,
}

impl AudioOutputDataClient {
    pub(crate) fn new(redirection: AudioEndpointRedirection, endpoint: Box<dyn PlaybackEndpoint>) -> Self {
        // UNTESTED: formats the handler reports after creation are not seen.
        let formats = endpoint.get_formats().to_vec();
        let endpoint = SharedPlayback {
            inner: Arc::new(Mutex::new(endpoint)),
            formats,
        };
        let state = RdpsndDvcState::new(Box::new(endpoint.clone()));
        let audio = state.channel();
        Self {
            redirection,
            endpoint,
            state,
            audio,
        }
    }

    /// Requests the audio quality mode, as [`RdpsndDvcState::with_quality_mode`] does.
    // UNTESTED: the quality mode reaches the MS-RDPEA state.
    #[must_use]
    pub fn with_quality_mode(mut self, quality_mode: QualityMode) -> Self {
        self.state = self.state.with_quality_mode(quality_mode);
        self
    }

    /// Measures how long wave blocks are held before being confirmed, as [`RdpsndDvcState::with_clock`] does.
    // UNTESTED: the clock reaches the MS-RDPEA state.
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.state = self.state.with_clock(clock);
        self
    }

    fn on_set_playback_device(&mut self, payload: &[u8]) {
        let pdu: SetPlaybackDevicePdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed set playback device PDU");
                return;
            }
        };
        if let Some(endpoint) = self.redirection.endpoint(AudioDeviceType::Playback, pdu.device_id) {
            debug!(
                device_id = pdu.device_id,
                endpoint_id = endpoint.endpoint_id,
                "Server selected a playback device"
            );
            self.endpoint.lock().select_endpoint(&endpoint);
        }
    }
}

impl_as_any!(AudioOutputDataClient);

impl DvcProcessor for AudioOutputDataClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.audio.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        if payload.len() < MIN_PAYLOAD_SIZE {
            warn!(len = payload.len(), "Ignoring a truncated audio output PDU");
            return Ok(Vec::new());
        }
        // Windows App checks for this message before anything else, even while it waits for the data of a
        // pre-version-8 Wave PDU, whose padding byte is zero.
        if payload[0] == MSG_SET_PLAYBACK_DEVICE {
            self.on_set_playback_device(payload);
            return Ok(Vec::new());
        }
        self.audio.process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.audio.close(channel_id);
    }
}

impl DvcClientProcessor for AudioOutputDataClient {}

/// Gives the [MS-RDPEA] state and the device selection access to the same handler.
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
#[derive(Debug, Clone)]
struct SharedPlayback {
    inner: Arc<Mutex<Box<dyn PlaybackEndpoint>>>,
    /// Snapshot of the handler's formats, because `get_formats` lends them.
    formats: Vec<AudioFormat>,
}

impl SharedPlayback {
    fn lock(&self) -> MutexGuard<'_, Box<dyn PlaybackEndpoint>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RdpsndClientHandler for SharedPlayback {
    fn get_flags(&self) -> AudioFormatFlags {
        self.lock().get_flags()
    }

    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        self.lock().choose_formats(server_formats)
    }

    fn wave(&mut self, format: &AudioFormat, ts: u32, data: Cow<'_, [u8]>) {
        self.lock().wave(format, ts, data);
    }

    fn playback_latency(&self) -> Duration {
        self.lock().playback_latency()
    }

    fn set_volume(&mut self, volume: VolumePdu) {
        self.lock().set_volume(volume);
    }

    fn set_pitch(&mut self, pitch: PitchPdu) {
        self.lock().set_pitch(pitch);
    }

    fn close(&mut self) {
        self.lock().close();
    }
}
