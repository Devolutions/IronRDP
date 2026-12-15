//! Audio output data channel.
//!
//! Each `RDPAUDIO_OUTPUT_DATA` channel carries the audio output protocol of [MS-RDPEA] for one playback stream,
//! plus a message that routes the stream to one of the playback devices the client listed.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpaudio/PROTOCOL.md#output-data-channel

use core::time::Duration;
use std::borrow::Cow;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, decode, ensure_size, impl_as_any,
    invalid_field_err,
};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_rdpsnd::client::{Clock, RdpsndClientHandler, RdpsndDvc, RdpsndDvcState};
use ironrdp_rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, QualityMode, VolumePdu};
use tracing::{debug, warn};

use crate::{AudioDeviceType, AudioEndpoint, AudioEndpointRedirection};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "RDPAUDIO_OUTPUT_DATA";

/// `msgType` of [`SetPlaybackDevicePdu`], next to the [MS-RDPEA] message types.
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
pub const MSG_SET_PLAYBACK_DEVICE: u8 = 0x0E;

const HEADER_SIZE: usize = 1 /* msgType */ + 1 /* bPad */ + 2 /* BodySize */;
const BODY_SIZE: u16 = 4 /* deviceId */;

/// Shortest payload Windows App processes on this channel.
const MIN_PAYLOAD_SIZE: usize = HEADER_SIZE;

/// Server to client: play this channel's audio on a listed playback device.
///
/// The PDU starts with the [MS-RDPEA] `SNDPROLOG` header.
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetPlaybackDevicePdu {
    /// A playback `deviceId` from the client's device list.
    pub device_id: u32,
}

impl SetPlaybackDevicePdu {
    const NAME: &'static str = "RDPAUDIO_SET_PLAYBACK_DEVICE_PDU";
}

impl Encode for SetPlaybackDevicePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u8(MSG_SET_PLAYBACK_DEVICE);
        dst.write_u8(0);
        dst.write_u16(BODY_SIZE);
        dst.write_u32(self.device_id);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        HEADER_SIZE + usize::from(BODY_SIZE)
    }
}

impl<'de> Decode<'de> for SetPlaybackDevicePdu {
    /// Decodes one PDU and consumes `BodySize` bytes after the header.
    ///
    /// Like Windows App, the decoder ignores `bPad` and requires a body of at least 4 bytes.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: HEADER_SIZE);
        let msg_type = src.read_u8();
        if msg_type != MSG_SET_PLAYBACK_DEVICE {
            return Err(invalid_field_err!(Self::NAME, "msgType", "not a set playback device PDU", in: src));
        }
        let _pad = src.read_u8();
        let body_size = usize::from(src.read_u16());
        if body_size < usize::from(BODY_SIZE) {
            return Err(invalid_field_err!(Self::NAME, "BodySize", "body too short for a device ID", in: src));
        }
        ensure_size!(ctx: Self::NAME, in: src, size: body_size);
        let mut body = ReadCursor::new(src.read_slice(body_size));
        Ok(Self {
            device_id: body.read_u32(),
        })
    }
}

impl DvcEncode for SetPlaybackDevicePdu {}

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
