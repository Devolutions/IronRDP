//! Local media devices: the endpoint's microphones and speakers through `ironrdp-rdpsnd-native`, with Opus, when the
//! `audio` feature is enabled.

use std::sync::Arc;

use super::media::{
    AudioPlayout, CaptureGuard, FrameSink, MediaDeviceInfo, MediaPlatform, VideoConstraints, VideoDecoder,
};

/// Creates the H.264 decoder of one remote video track.
pub type VideoDecoderFactory = Arc<dyn Fn() -> Option<Box<dyn VideoDecoder>> + Send + Sync>;

/// [`MediaPlatform`] with the endpoint's microphones and speakers, and a video decoder the client supplies.
///
/// With the `audio` feature, microphone audio is captured as 48 kHz mono PCM and encoded to Opus, and remote Opus audio
/// is played through the `ironrdp-rdpsnd-native` playback backend, which decodes it.
/// Without it, the platform lists no devices and opens neither microphones nor speakers.
/// Cameras are not offered: no camera source is connected yet, so calls send no video.
#[derive(Clone, Default)]
pub struct NativeMedia {
    video_decoder: Option<VideoDecoderFactory>,
}

impl core::fmt::Debug for NativeMedia {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NativeMedia")
            .field("video_decoder", &self.video_decoder.is_some())
            .finish()
    }
}

impl NativeMedia {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes remote video with decoders from `factory`.
    #[must_use]
    pub fn with_video_decoder(mut self, factory: VideoDecoderFactory) -> Self {
        self.video_decoder = Some(factory);
        self
    }
}

impl MediaPlatform for NativeMedia {
    fn devices(&self) -> Vec<MediaDeviceInfo> {
        audio::devices()
    }

    fn open_microphone(&self, device_id: Option<&str>, sink: FrameSink) -> Option<CaptureGuard> {
        audio::open_microphone(device_id, sink)
    }

    fn open_camera(
        &self,
        _device_id: Option<&str>,
        _constraints: VideoConstraints,
        _sink: FrameSink,
    ) -> Option<CaptureGuard> {
        None
    }

    fn open_speaker(&self, device_id: Option<&str>) -> Option<Box<dyn AudioPlayout>> {
        audio::open_speaker(device_id)
    }

    fn video_decoder(&self) -> Option<Box<dyn VideoDecoder>> {
        self.video_decoder.as_ref().and_then(|factory| factory())
    }
}

#[cfg(feature = "audio")]
mod audio {
    use core::time::Duration;
    use std::borrow::Cow;

    use ironrdp_rdpeai::client::RdpeaiCaptureHandler as _;
    use ironrdp_rdpeai::pdu::pcm_format;
    use ironrdp_rdpsnd::client::RdpsndClientHandler as _;
    use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
    use ironrdp_rdpsnd_native::capture::CaptureConfig;
    use ironrdp_rdpsnd_native::cpal::{PlaybackConfig, RdpsndBackend};
    use ironrdp_rdpsnd_native::{DeviceSelector, Direction, RdpeaiCaptureBackend, list_devices};
    use tracing::{trace, warn};

    use super::super::media::{AudioPlayout, CaptureGuard, DeviceKind, EncodedFrame, FrameSink, MediaDeviceInfo};

    const SAMPLE_RATE: u32 = 48_000;
    /// 20 ms of 48 kHz audio, the packet duration of the Opus codec the stack negotiates.
    const FRAMES_PER_PACKET: usize = 960;
    const PACKET_DURATION: Duration = Duration::from_millis(20);
    /// Largest Opus packet the encoder writes.
    const MAX_OPUS_PACKET: usize = 4000;

    pub(super) fn devices() -> Vec<MediaDeviceInfo> {
        let mut devices = Vec::new();
        for (direction, kind) in [
            (Direction::Input, DeviceKind::AudioInput),
            (Direction::Output, DeviceKind::AudioOutput),
        ] {
            devices.extend(list_devices(direction).into_iter().map(|device| MediaDeviceInfo {
                kind,
                device_id: device.id,
                label: device.name,
                is_default: device.is_default,
            }));
        }
        devices
    }

    pub(super) fn open_microphone(device_id: Option<&str>, mut sink: FrameSink) -> Option<CaptureGuard> {
        let mut encoder = match opus2::Encoder::new(SAMPLE_RATE, opus2::Channels::Mono, opus2::Application::Voip) {
            Ok(encoder) => encoder,
            Err(error) => {
                warn!(%error, "Unable to create the Opus encoder");
                return None;
            }
        };
        let mut samples = Vec::with_capacity(FRAMES_PER_PACKET);
        let mut packet = vec![0u8; MAX_OPUS_PACKET];
        let packet_sink = Box::new(move |pcm: Vec<u8>| {
            samples.clear();
            samples.extend(
                pcm.chunks_exact(2)
                    .map(|sample| i16::from_le_bytes([sample[0], sample[1]])),
            );
            match encoder.encode(&samples, &mut packet) {
                Ok(length) => sink(EncodedFrame {
                    data: packet[..length].to_vec(),
                    duration: PACKET_DURATION,
                }),
                Err(error) => trace!(%error, "Unable to encode a microphone packet"),
            }
        });

        let format = pcm_format(1, SAMPLE_RATE, 16);
        let mut capture = RdpeaiCaptureBackend::with_config(CaptureConfig {
            device: selector(device_id),
        });
        let packet_size = FRAMES_PER_PACKET * 2 /* bytes per 16-bit mono frame */;
        let hr = capture.open(&format, &format, packet_size, packet_sink);
        if hr != 0 {
            warn!(hr, "Unable to open the microphone");
            return None;
        }
        Some(Box::new(capture))
    }

    pub(super) fn open_speaker(device_id: Option<&str>) -> Option<Box<dyn AudioPlayout>> {
        let backend = RdpsndBackend::with_config(PlaybackConfig {
            device: selector(device_id),
            ..PlaybackConfig::default()
        });
        Some(Box::new(Speaker {
            backend,
            format: AudioFormat {
                format: WaveFormat::OPUS,
                n_channels: 2,
                n_samples_per_sec: SAMPLE_RATE,
                n_avg_bytes_per_sec: SAMPLE_RATE * 4, /* bytes per 16-bit stereo frame */
                n_block_align: 4,
                bits_per_sample: 16,
                data: None,
            },
        }))
    }

    fn selector(device_id: Option<&str>) -> DeviceSelector {
        device_id
            .filter(|id| !id.is_empty() && *id != "default")
            .map_or(DeviceSelector::Default, DeviceSelector::parse)
    }

    /// Plays one remote track's Opus packets.
    struct Speaker {
        backend: RdpsndBackend,
        /// 48 kHz stereo Opus, which also plays mono streams.
        format: AudioFormat,
    }

    impl AudioPlayout for Speaker {
        fn play_opus(&mut self, packet: &[u8]) {
            self.backend.wave(&self.format, 0, Cow::Borrowed(packet));
        }
    }
}

/// Without the `audio` feature, the endpoint has no audio devices.
///
/// UNTESTED: nothing here lists or opens a device, so the session sees no microphone or speaker; the test suites build
/// the crate with `audio` through the daemon's `teams` feature, so a test cannot reach this module.
#[cfg(not(feature = "audio"))]
mod audio {
    use super::super::media::{AudioPlayout, CaptureGuard, FrameSink, MediaDeviceInfo};

    pub(super) fn devices() -> Vec<MediaDeviceInfo> {
        Vec::new()
    }

    pub(super) fn open_microphone(_device_id: Option<&str>, _sink: FrameSink) -> Option<CaptureGuard> {
        None
    }

    pub(super) fn open_speaker(_device_id: Option<&str>) -> Option<Box<dyn AudioPlayout>> {
        None
    }
}
