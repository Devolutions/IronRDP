//! Audio input data channel.
//!
//! Each `RDPAUDIO_INPUT_DATA` channel carries the audio input protocol of [MS-RDPEAI] for one capture stream,
//! plus a message that binds the stream to one of the capture devices the client listed.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpaudio/PROTOCOL.md#input-data-channel

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, decode, ensure_size, impl_as_any,
    invalid_field_err,
};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_rdpeai::client::{AudioPacketSink, DvcUplink, RdpeaiCaptureHandler, RdpeaiClient};
use ironrdp_rdpsnd::pdu::AudioFormat;
use tracing::{debug, warn};

use crate::{AudioDeviceType, AudioEndpoint, AudioEndpointRedirection};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "RDPAUDIO_INPUT_DATA";

/// `MessageId` of [`SetCaptureDevicePdu`], next to the [MS-RDPEAI] message IDs.
///
/// [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5
pub const MSG_SET_CAPTURE_DEVICE: u8 = 0x08;

const SET_CAPTURE_DEVICE_SIZE: usize = 1 /* MessageId */ + 4 /* deviceId */;

/// Server to client: capture this channel's audio from a listed capture device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetCaptureDevicePdu {
    /// A capture `deviceId` from the client's device list.
    pub device_id: u32,
}

impl SetCaptureDevicePdu {
    const NAME: &'static str = "RDPAUDIO_SET_CAPTURE_DEVICE_PDU";
}

impl Encode for SetCaptureDevicePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u8(MSG_SET_CAPTURE_DEVICE);
        dst.write_u32(self.device_id);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        SET_CAPTURE_DEVICE_SIZE
    }
}

impl<'de> Decode<'de> for SetCaptureDevicePdu {
    /// Decodes one PDU, ignoring bytes past the device ID as Windows App does.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: SET_CAPTURE_DEVICE_SIZE);
        if src.read_u8() != MSG_SET_CAPTURE_DEVICE {
            return Err(invalid_field_err!(Self::NAME, "MessageId", "not a set capture device PDU", in: src));
        }
        Ok(Self {
            device_id: src.read_u32(),
        })
    }
}

impl DvcEncode for SetCaptureDevicePdu {}

/// Audio capture handler for one `RDPAUDIO_INPUT_DATA` channel.
pub trait CaptureEndpoint: RdpeaiCaptureHandler {
    /// Captures this channel's audio from `endpoint` from now on.
    fn select_endpoint(&mut self, endpoint: &AudioEndpoint);
}

/// Client processor for one `RDPAUDIO_INPUT_DATA` channel.
///
/// Created by [`AudioEndpointRedirection::input_data_channel`].
/// [MS-RDPEAI] messages go to an [`RdpeaiClient`] of the channel's own.
///
/// The client reads [`RdpeaiCaptureHandler::supported_formats`] once, when the processor is created.
///
/// [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5
pub struct AudioInputDataClient {
    redirection: AudioEndpointRedirection,
    endpoint: SharedCapture,
    audio: RdpeaiClient,
}

impl core::fmt::Debug for AudioInputDataClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AudioInputDataClient").finish_non_exhaustive()
    }
}

impl AudioInputDataClient {
    pub(crate) fn new(
        redirection: AudioEndpointRedirection,
        endpoint: Box<dyn CaptureEndpoint>,
        uplink: DvcUplink,
    ) -> Self {
        // UNTESTED: formats the handler reports after creation are not seen.
        let formats = endpoint.supported_formats().to_vec();
        let endpoint = SharedCapture {
            inner: Arc::new(Mutex::new(endpoint)),
            formats,
        };
        let audio = RdpeaiClient::new(Box::new(endpoint.clone()), uplink);
        Self {
            redirection,
            endpoint,
            audio,
        }
    }

    /// Queues control replies with the capture data, as [`RdpeaiClient::with_ordered_replies`] does.
    // UNTESTED: replies are queued with the capture data.
    #[must_use]
    pub fn with_ordered_replies(mut self) -> Self {
        self.audio = self.audio.with_ordered_replies();
        self
    }

    fn on_set_capture_device(&mut self, payload: &[u8]) {
        let pdu: SetCaptureDevicePdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed set capture device PDU");
                return;
            }
        };
        if let Some(endpoint) = self.redirection.endpoint(AudioDeviceType::Capture, pdu.device_id) {
            debug!(
                device_id = pdu.device_id,
                endpoint_id = endpoint.endpoint_id,
                "Server selected a capture device"
            );
            self.endpoint.lock().select_endpoint(&endpoint);
        }
    }
}

impl_as_any!(AudioInputDataClient);

impl DvcProcessor for AudioInputDataClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.audio.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        match payload.first() {
            None => {
                warn!("Ignoring an empty audio input PDU");
                Ok(Vec::new())
            }
            Some(&MSG_SET_CAPTURE_DEVICE) => {
                self.on_set_capture_device(payload);
                Ok(Vec::new())
            }
            Some(_) => self.audio.process(channel_id, payload),
        }
    }

    fn close(&mut self, channel_id: u32) {
        self.audio.close(channel_id);
    }
}

impl DvcClientProcessor for AudioInputDataClient {}

/// Gives the [MS-RDPEAI] client and the device selection access to the same handler.
///
/// [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5
#[derive(Clone)]
struct SharedCapture {
    inner: Arc<Mutex<Box<dyn CaptureEndpoint>>>,
    /// Snapshot of the handler's formats, because `supported_formats` lends them.
    formats: Vec<AudioFormat>,
}

impl SharedCapture {
    fn lock(&self) -> MutexGuard<'_, Box<dyn CaptureEndpoint>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RdpeaiCaptureHandler for SharedCapture {
    fn supported_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        self.lock().choose_formats(server_formats)
    }

    fn open(
        &mut self,
        capture_format: &AudioFormat,
        encode_format: &AudioFormat,
        packet_size: usize,
        sink: AudioPacketSink,
    ) -> i32 {
        self.lock().open(capture_format, encode_format, packet_size, sink)
    }

    fn set_format(&mut self, encode_format: &AudioFormat, packet_size: usize) -> bool {
        self.lock().set_format(encode_format, packet_size)
    }

    fn set_format_ordered(
        &mut self,
        encode_format: &AudioFormat,
        packet_size: usize,
        confirm: &mut dyn FnMut() -> PduResult<()>,
    ) -> PduResult<bool> {
        self.lock().set_format_ordered(encode_format, packet_size, confirm)
    }

    fn close(&mut self) {
        self.lock().close();
    }
}
