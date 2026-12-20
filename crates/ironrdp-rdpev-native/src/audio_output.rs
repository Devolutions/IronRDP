//! Audio output through the native RDPSND playback backend.

use std::borrow::Cow;
use std::sync::Arc;

use ironrdp_rdpsnd::client::RdpsndClientHandler as _;
use ironrdp_rdpsnd::pdu::{AudioFormat as WaveAudioFormat, VolumePdu, WaveFormat};
use ironrdp_rdpsnd_native::cpal::RdpsndBackend;

use crate::engine::{AudioOutput, AudioOutputFactory, PcmBlock};

/// Plays decoded audio on the default output device, with the jitter buffer of [`RdpsndBackend`].
#[derive(Debug, Default)]
pub struct NativeAudioOutput {
    backend: RdpsndBackend,
}

impl NativeAudioOutput {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a factory creating one output per audio stream.
    pub fn factory() -> AudioOutputFactory {
        Arc::new(|| Box::new(Self::new()))
    }
}

impl AudioOutput for NativeAudioOutput {
    fn play(&mut self, block: &PcmBlock) {
        let block_align = block.channels.saturating_mul(2);
        let format = WaveAudioFormat {
            format: WaveFormat::PCM,
            n_channels: block.channels,
            n_samples_per_sec: block.sample_rate,
            n_avg_bytes_per_sec: block.sample_rate.saturating_mul(u32::from(block_align)),
            n_block_align: block_align,
            bits_per_sample: 16,
            data: None,
        };
        let bytes: Vec<u8> = block.samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        self.backend.wave(&format, 0, Cow::Owned(bytes));
    }

    fn set_volume(&mut self, volume: f32) {
        #[expect(
            clippy::as_conversions,
            reason = "the product lies in 0..=65535, and float casts saturate"
        )]
        #[expect(clippy::cast_possible_truncation, reason = "the product lies in 0..=65535")]
        #[expect(clippy::cast_sign_loss, reason = "the product is not negative")]
        let level = (volume.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
        self.backend.set_volume(VolumePdu {
            volume_left: level,
            volume_right: level,
        });
    }

    fn flush(&mut self) {
        self.backend.close();
    }
}
