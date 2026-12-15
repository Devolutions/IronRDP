//! Streaming PCM conversion for devices that cannot open the requested capture layout.
//! Keep the fractional clock across callbacks and packet boundaries.

use cpal::StreamConfig;

// Match the playback backend's ceiling of eight interleaved channels.
const MAX_CHANNELS: usize = 8;
type Frame = [i16; MAX_CHANNELS];

pub(super) fn supported(channels: u16, rate: u32) -> bool {
    (1..=MAX_CHANNELS).contains(&usize::from(channels)) && (4_000..=192_000).contains(&rate)
}

pub(super) struct Converter {
    input_channels: u16,
    output_channels: u16,
    input_rate: u32,
    output_rate: u32,
    input: Frame,
    filled: usize,
    phase: u32,
    sum: [i64; MAX_CHANNELS],
    previous: Option<Frame>,
}

impl Converter {
    pub(super) fn new(input: &StreamConfig, output: &StreamConfig) -> Option<Self> {
        // Bound both the rate ratio and the work each device frame can trigger.
        for config in [input, output] {
            if !supported(config.channels, config.sample_rate) {
                return None;
            }
        }
        Some(Self {
            input_channels: input.channels,
            output_channels: output.channels,
            input_rate: input.sample_rate,
            output_rate: output.sample_rate,
            input: Frame::default(),
            filled: 0,
            phase: 0,
            sum: [0; MAX_CHANNELS],
            previous: None,
        })
    }

    pub(super) fn push(&mut self, samples: impl Iterator<Item = i16>, mut emit: impl FnMut(i16)) {
        let inputs = usize::from(self.input_channels);
        let channels = usize::from(self.output_channels);
        for sample in samples {
            self.input[self.filled] = sample;
            self.filled += 1;
            if self.filled != inputs {
                continue;
            }
            self.filled = 0;
            // CPAL's channel count does not identify speaker positions.
            // Preserve lane order and silence unused lanes, except for a
            // mono source mirrored to the front pair or a mono mixdown.
            let mut frame = self.input;
            if inputs == 1 && 1 < channels {
                frame[1] = frame[0];
            } else if channels == 1 && 1 < inputs {
                let sum: i32 = frame[..inputs].iter().copied().map(i32::from).sum();
                frame[0] = i16::try_from(sum / i32::from(self.input_channels)).expect("mean fits in i16");
            }
            if self.input_rate == self.output_rate {
                frame[..channels].iter().copied().for_each(&mut emit);
            } else if self.output_rate < self.input_rate {
                // Downsample by averaging the covered part of each input
                // frame. No input samples are skipped between output frames.
                let mut remaining = self.output_rate;
                while remaining > 0 {
                    let weight = remaining.min(self.input_rate - self.phase);
                    for (sum, value) in self.sum.iter_mut().zip(frame).take(channels) {
                        *sum += i64::from(value) * i64::from(weight);
                    }
                    remaining -= weight;
                    self.phase += weight;
                    if self.phase == self.input_rate {
                        self.phase = 0;
                        for sum in &mut self.sum[..channels] {
                            emit(i16::try_from(*sum / i64::from(self.input_rate)).expect("average fits in i16"));
                            *sum = 0;
                        }
                    }
                }
            } else {
                // Interpolate between consecutive frames when upsampling.
                let previous = self.previous.replace(frame).unwrap_or(frame);
                self.phase += self.output_rate;
                while self.phase >= self.input_rate {
                    self.phase -= self.input_rate;
                    for (last, current) in previous.into_iter().zip(frame).take(channels) {
                        let value = i64::from(last) * i64::from(self.phase)
                            + i64::from(current) * i64::from(self.output_rate - self.phase);
                        emit(i16::try_from(value / i64::from(self.output_rate)).expect("interpolation fits in i16"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(channels: u16, sample_rate: u32) -> StreamConfig {
        StreamConfig {
            channels,
            sample_rate,
            buffer_size: cpal::BufferSize::Default,
        }
    }

    // oracle: mutant widening the device rate range or rejecting an endpoint.
    #[test]
    fn device_rate_limits_bound_callback_work() {
        let wire = config(1, 16_000);
        assert!(Converter::new(&config(2, 3_999), &wire).is_none());
        assert!(Converter::new(&config(2, 4_000), &wire).is_some());
        assert!(Converter::new(&config(2, 192_000), &wire).is_some());
        assert!(Converter::new(&config(2, 192_001), &wire).is_none());
    }

    // oracle: mutant checking only the input device when bounding the conversion ratio.
    #[test]
    fn wire_rate_limits_bound_callback_work() {
        let device = config(2, 48_000);
        assert!(Converter::new(&device, &config(1, 3_999)).is_none());
        assert!(Converter::new(&device, &config(1, 4_000)).is_some());
        assert!(Converter::new(&device, &config(1, 192_000)).is_some());
        assert!(Converter::new(&device, &config(1, 192_001)).is_none());
    }

    // oracle: reference the arithmetic mean of six samples per output at a 3:1 rate and 2:1 channel ratio.
    #[test]
    fn downmix_and_downsample_across_an_odd_callback_boundary() {
        let mut converter = Converter::new(&config(2, 48000), &config(1, 16000)).unwrap();
        let mut out = Vec::new();
        converter.push([0, 2, 4, 6, 8].into_iter(), |s| out.push(s));
        assert!(out.is_empty());
        converter.push([10].into_iter().chain([i16::MIN; 6]), |s| out.push(s));
        assert_eq!(out, [5, i16::MIN]);
    }

    // oracle: reference linear interpolation at the midpoint and endpoint of each mono sample interval.
    #[test]
    fn mono_capture_is_interpolated_into_both_stereo_channels() {
        let mut converter = Converter::new(&config(1, 8000), &config(2, 16000)).unwrap();
        let mut out = Vec::new();
        converter.push([100, 200, -100].into_iter(), |s| out.push(s));
        assert_eq!(out, [100, 100, 100, 100, 150, 150, 200, 200, 50, 50, -100, -100]);
    }

    // oracle: reference a box filter integrating three equal sample intervals into two equal output intervals.
    // A group [a, b, c] yields [(2a + b) / 3, (b + 2c) / 3], independent of callback boundaries.
    #[test]
    fn fractional_downsampling_splits_the_middle_sample_between_output_frames() {
        let samples = [0, 1200, 0, -1200, 600, 1200];
        for split in 0..=samples.len() {
            let mut converter = Converter::new(&config(1, 48000), &config(1, 32000)).unwrap();
            let mut out = Vec::new();
            for chunk in [&samples[..split], &samples[split..]] {
                converter.push(chunk.iter().copied(), |s| out.push(s));
            }
            assert_eq!(out, [400, 400, -600, 1000], "callback boundary at {split}");
        }
    }

    // oracle: reference constant signal of duration 1 s at the destination clock rate.
    #[test]
    fn fractional_rates_do_not_drift_or_depend_on_callback_size() {
        for (input, output) in [(44100, 48000), (48000, 44100)] {
            let mut converter = Converter::new(&config(1, input), &config(1, output)).unwrap();
            let mut produced = 0;
            for _ in 0..input {
                converter.push(core::iter::once(i16::MAX), |s| {
                    assert_eq!(s, i16::MAX);
                    produced += 1;
                });
            }
            assert_eq!(produced, output);
        }
    }

    // oracle: reference per-lane means of two six-channel frames split across callbacks.
    #[test]
    fn multichannel_resampling_preserves_each_lane() {
        let mut converter = Converter::new(&config(6, 48000), &config(6, 24000)).unwrap();
        let mut out = Vec::new();
        converter.push([0, 10, 20, 30, 40].into_iter(), |s| out.push(s));
        assert!(out.is_empty());
        converter.push([50, 2, 14, 26, 38, 50, 62].into_iter(), |s| out.push(s));
        assert_eq!(out, [1, 12, 23, 34, 45, 56]);
    }

    // oracle: reference zero extension followed by the arithmetic mean of all eight lanes.
    #[test]
    fn widening_and_mixing_microphone_channels_are_bounded() {
        let mut out = Vec::new();
        let mut wider = Converter::new(&config(2, 48000), &config(8, 48000)).unwrap();
        wider.push([120, -80].into_iter(), |s| out.push(s));
        assert_eq!(out, [120, -80, 0, 0, 0, 0, 0, 0]);
        let mut mono = Converter::new(&config(8, 48000), &config(1, 48000)).unwrap();
        let mut mixed = Vec::new();
        mono.push(out.into_iter().chain([i16::MIN; 8]), |s| mixed.push(s));
        assert_eq!(mixed, [5, i16::MIN]);
        assert!(Converter::new(&config(9, 48000), &config(1, 48000)).is_none());
    }
}
