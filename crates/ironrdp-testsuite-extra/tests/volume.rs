//! Volume scaling unit tests for `ironrdp-rdpsnd-native` (crate has `test = false`).

use ironrdp_rdpsnd_native::cpal::{
    PlaybackConfig, PlaybackControl, RdpsndBackend, VolumeMode, apply_gain, apply_output_gain, effective_gain,
    pack_volume, split_volume, unpack_volume,
};
use rstest::rstest;

// oracle: property round-trip
#[test]
fn pack_unpack_roundtrip() {
    let packed = pack_volume(0x1234, 0xABCD);
    assert_eq!(unpack_volume(packed), (0x1234, 0xABCD));
}

// oracle: mutant unity gain altering samples
#[test]
fn full_gain_is_noop() {
    let mut samples = [i16::MAX, i16::MIN];

    apply_gain(&mut samples, 2, 0xFFFF, 0xFFFF);

    assert_eq!(samples, [i16::MAX, i16::MIN]);
}

// oracle: mutant left and right gains swapped or not applied
#[test]
fn gain_scales_each_stereo_lane() {
    let mut samples = [10_000, 10_000, -8_000, -8_000];

    apply_gain(&mut samples, 2, 0x8000, 0x4000);

    // 10000 * 0x8000 / 0xFFFF ≈ 5000 and 10000 * 0x4000 / 0xFFFF ≈ 2500.
    assert!((samples[0] - 5_000).abs() <= 1);
    assert!((samples[1] - 2_500).abs() <= 1);
    assert!((samples[2] + 4_000).abs() <= 1);
    assert!((samples[3] + 2_000).abs() <= 1);
}

// oracle: mutant mono stream scaled with the right gain
#[test]
fn mono_uses_left_gain() {
    let mut samples = [8_000, 8_000];

    apply_gain(&mut samples, 1, 0x4000, 0xFFFF);

    assert!(samples.iter().all(|sample| (sample - 2_000).abs() <= 1));
}

// oracle: mutant session level or balance taken from the wrong channel
#[test]
fn split_volume_takes_the_louder_channel_as_master() {
    let (master, left, right) = split_volume(0x8000, 0x4000);

    assert!((master - 0.5).abs() < 0.001);
    assert_eq!(left, 0xFFFF);
    assert!((i32::from(right) - 0x7FFF).abs() <= 1);
}

// oracle: mutant division by zero on silence
#[test]
fn split_volume_of_silence() {
    assert_eq!(split_volume(0, 0), (0.0, 0xFFFF, 0xFFFF));
}

// oracle: mutant full volume not mapped to 1.0
#[test]
fn split_volume_of_full_scale() {
    assert_eq!(split_volume(0xFFFF, 0xFFFF), (1.0, 0xFFFF, 0xFFFF));
}

// oracle: mutant mute clobbering stored gain, gain clearing mute, or clones diverging
#[test]
fn playback_control_mute_and_gain_are_independent_across_clones() {
    let control = PlaybackControl::new();
    let cloned = control.clone();

    assert!(!control.is_muted());
    assert!((control.gain() - 1.0).abs() < 0.0001);

    control.set_gain(0.25);
    control.set_muted(true);
    assert!(cloned.is_muted());
    assert!((cloned.gain() - 0.25).abs() < 0.001);

    // Updating gain while muted must keep the stream muted.
    cloned.set_gain(0.5);
    assert!(control.is_muted());
    assert!((control.gain() - 0.5).abs() < 0.001);

    // Unmuting restores the stored gain.
    control.set_muted(false);
    assert!(!cloned.is_muted());
    assert!((cloned.gain() - 0.5).abs() < 0.001);
}

// oracle: mutant non-finite or out-of-range gain panicking, wrapping, or corrupting mute state
#[rstest]
#[case::zero(0.0, 0.0)]
#[case::negative_zero(-0.0, 0.0)]
#[case::negative(-2.0, 0.0)]
#[case::half(0.5, 0.5)]
#[case::unity(1.0, 1.0)]
#[case::above_unity(3.5, 1.0)]
#[case::nan(f32::NAN, 0.0)]
#[case::neg_infinity(f32::NEG_INFINITY, 0.0)]
#[case::pos_infinity(f32::INFINITY, 1.0)]
fn playback_control_clamps_gain_values(#[case] input: f32, #[case] expected: f32) {
    let control = PlaybackControl::new();
    control.set_muted(true);

    control.set_gain(input);

    assert!(control.is_muted());
    assert!((control.gain() - expected).abs() < 0.001);
}

// oracle: mutant remote volume bypassing local mute or unmute failing to restore scaled samples
#[rstest]
fn muted_control_silences_full_server_volume(#[values(false, true)] session_volume: bool) {
    let control = PlaybackControl::new();
    control.set_muted(true);
    let server = pack_volume(0xFFFF, 0xFFFF);

    let mut samples = [12_000, -12_000, 6_000, -6_000];
    apply_output_gain(&mut samples, 2, server, session_volume, &control);
    assert_eq!(samples, [0, 0, 0, 0]);

    control.set_muted(false);
    let mut unmuted = [12_000, -12_000];
    apply_output_gain(&mut unmuted, 2, server, session_volume, &control);
    assert_eq!(unmuted, [12_000, -12_000]);
}

// oracle: mutant server volume and host gain overwriting instead of multiplying
#[test]
fn software_mode_composes_server_volume_and_host_gain() {
    let control = PlaybackControl::new();
    control.set_gain(0.5);
    let server = pack_volume(0x8000, 0x4000);

    let (left, right) = effective_gain(server, false, &control);
    assert!((i32::from(left) - 0x4000).abs() <= 1);
    assert!((i32::from(right) - 0x2000).abs() <= 1);

    let mut samples = [10_000, 10_000];
    apply_output_gain(&mut samples, 2, server, false, &control);
    assert!((samples[0] - 2_500).abs() <= 1);
    assert!((samples[1] - 1_250).abs() <= 1);
}

// oracle: mutant session volume double-attenuating master or dropping host gain
#[test]
fn session_volume_mode_composes_balance_and_host_gain() {
    let control = PlaybackControl::new();
    control.set_gain(0.5);
    // In session-volume mode, 0x8000 is applied via WASAPI master and software balance is (0xFFFF, 0x7FFF).
    let server = pack_volume(0x8000, 0x4000);

    let (left, right) = effective_gain(server, true, &control);
    assert!((i32::from(left) - 0x8000).abs() <= 1);
    assert!((i32::from(right) - 0x4000).abs() <= 1);
}

// oracle: mutant backend dropping configured VolumeMode or detaching shared PlaybackControl
#[test]
fn rdpsnd_backend_preserves_volume_mode_and_shared_control() {
    let control = PlaybackControl::new();
    control.set_muted(true);

    let backend = RdpsndBackend::with_config(PlaybackConfig {
        volume_mode: VolumeMode::Software,
        ..PlaybackConfig::default()
    })
    .with_control(control.clone());

    assert_eq!(backend.volume_mode(), VolumeMode::Software);
    assert!(backend.control().is_muted());

    control.set_muted(false);
    control.set_gain(0.4);
    assert!(!backend.control().is_muted());
    assert!((backend.control().gain() - 0.4).abs() < 0.001);
}
