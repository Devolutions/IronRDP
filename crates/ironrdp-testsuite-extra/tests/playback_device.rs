//! Output device selection of the playback backend, with a simulated driver.
//!
//! Each test drives `PlaybackTarget` the way `RdpsndBackend` does: `select` on a switch, `stream` when a wave block
//! opens a stream, `StreamTarget::open` on the playback worker, and `stream_closed` once the worker has ended.

use ironrdp_rdpsnd_native::cpal::PlaybackTarget;
use ironrdp_rdpsnd_native::{DeviceSelector, RdpsndNativeError, RdpsndNativeErrorKind, RdpsndNativeResult};

fn unavailable() -> RdpsndNativeError {
    RdpsndNativeError::new("test device unavailable", RdpsndNativeErrorKind::AudioDevice)
}

fn speakers() -> DeviceSelector {
    DeviceSelector::Default
}

fn headset() -> DeviceSelector {
    DeviceSelector::Name("headset".to_owned())
}

/// A driver on which only `working` opens, recording every device tried.
fn driver<'a>(
    working: &'a [DeviceSelector],
    tried: &'a mut Vec<DeviceSelector>,
) -> impl FnMut(&DeviceSelector) -> RdpsndNativeResult<()> + 'a {
    move |device| {
        tried.push(device.clone());
        if working.contains(device) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

// oracle: mutant drop the previous device from the stream's target, open the fallback without keeping it across rebuilds, or not adopt it when the stream closes.
#[test]
fn a_failed_switch_plays_on_and_keeps_the_previous_device() {
    let mut target = PlaybackTarget::new(speakers());
    target.select(headset());

    let stream = target.stream();
    let mut tried = Vec::new();
    assert_eq!(
        stream.open(&mut driver(&[speakers()], &mut tried)).unwrap(),
        &speakers()
    );
    assert_eq!(tried, [headset(), speakers()]);
    assert_eq!(target.current(Some(&stream)), &speakers());

    // A rebuild after a device loss reopens the device that played.
    let mut tried = Vec::new();
    stream.open(&mut driver(&[speakers(), headset()], &mut tried)).unwrap();
    assert_eq!(tried, [speakers()]);

    target.stream_closed(&stream);
    assert_eq!(target.current(None), &speakers());
}

// oracle: mutant compare a switch against the selected device rather than the one the open stream plays on.
#[test]
fn selecting_a_device_that_failed_to_open_again_retries_it() {
    let mut target = PlaybackTarget::new(speakers());
    target.select(headset());
    let stream = target.stream();
    assert_eq!(target.current(Some(&stream)), &headset());
    stream.open(&mut driver(&[speakers()], &mut Vec::new())).unwrap();

    // The backend switches only when the device differs from the current one.
    assert_ne!(target.current(Some(&stream)), &headset());
    target.stream_closed(&stream);
    target.select(headset());

    let mut tried = Vec::new();
    let stream = target.stream();
    assert_eq!(
        stream.open(&mut driver(&[speakers(), headset()], &mut tried)).unwrap(),
        &headset()
    );
    assert_eq!(tried, [headset()]);
}

// oracle: mutant make every switch's outgoing selection the device to go back to, even one that never opened.
#[test]
fn a_device_that_never_opened_is_not_one_to_go_back_to() {
    let dock = DeviceSelector::Name("dock".to_owned());
    let mut target = PlaybackTarget::new(speakers());
    target.select(dock.clone());
    let stream = target.stream();
    assert!(stream.open(&mut driver(&[], &mut Vec::new())).is_err());
    target.stream_closed(&stream);
    target.select(headset());

    let mut tried = Vec::new();
    let stream = target.stream();
    assert_eq!(
        stream.open(&mut driver(&[speakers(), dock], &mut tried)).unwrap(),
        &speakers()
    );
    assert_eq!(tried, [headset(), speakers()]);
}

// oracle: mutant keep the device to go back to once a stream has opened on the selected one.
#[test]
fn the_device_a_stream_opened_is_the_one_to_go_back_to() {
    let dock = DeviceSelector::Name("dock".to_owned());
    let mut target = PlaybackTarget::new(speakers());
    target.select(headset());
    let stream = target.stream();
    stream.open(&mut driver(&[headset()], &mut Vec::new())).unwrap();
    target.stream_closed(&stream);
    target.select(dock.clone());

    let mut tried = Vec::new();
    let stream = target.stream();
    assert_eq!(
        stream.open(&mut driver(&[speakers(), headset()], &mut tried)).unwrap(),
        &headset()
    );
    assert_eq!(tried, [dock, headset()]);
}

// oracle: mutant keep using the fallback after the selected output has successfully started.
#[test]
fn a_later_device_loss_does_not_move_playback_to_an_old_output() {
    let mut target = PlaybackTarget::new(speakers());
    target.select(headset());
    let stream = target.stream();
    stream.open(&mut driver(&[headset()], &mut Vec::new())).unwrap();

    let mut tried = Vec::new();
    assert!(stream.open(&mut driver(&[speakers()], &mut tried)).is_err());
    assert_eq!(tried, [headset()]);
    assert_eq!(target.current(Some(&stream)), &headset());
}

// oracle: mutant try only the selected device when a switch fails.
#[test]
fn both_devices_can_fail_before_the_selected_one_recovers() {
    let mut target = PlaybackTarget::new(speakers());
    target.select(headset());
    let stream = target.stream();

    let mut tried = Vec::new();
    assert!(stream.open(&mut driver(&[], &mut tried)).is_err());
    assert_eq!(tried, [headset(), speakers()]);
    assert_eq!(target.current(Some(&stream)), &headset());

    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Playback device switch (a failed open keeps the selection, and the next attempt retries it)
    let mut tried = Vec::new();
    assert_eq!(
        stream.open(&mut driver(&[speakers(), headset()], &mut tried)).unwrap(),
        &headset()
    );
    assert_eq!(tried, [headset()]);
}

// oracle: mutant mark an output active after both devices fail, suppressing the fallback on the next attempt.
#[test]
fn the_previous_device_is_tried_again_after_both_fail() {
    let mut target = PlaybackTarget::new(speakers());
    target.select(headset());
    let stream = target.stream();
    assert!(stream.open(&mut driver(&[], &mut Vec::new())).is_err());

    let mut tried = Vec::new();
    assert_eq!(
        stream.open(&mut driver(&[speakers()], &mut tried)).unwrap(),
        &speakers()
    );
    assert_eq!(tried, [headset(), speakers()]);
}
