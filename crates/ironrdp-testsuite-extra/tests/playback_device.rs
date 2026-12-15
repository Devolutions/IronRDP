//! Device selection on the playback worker, with a simulated driver.

use std::sync::OnceLock;

use ironrdp_rdpsnd_native::cpal::open_playback_device;
use ironrdp_rdpsnd_native::{DeviceSelector, RdpsndNativeError, RdpsndNativeErrorKind};

fn unavailable() -> RdpsndNativeError {
    RdpsndNativeError::new("test device unavailable", RdpsndNativeErrorKind::AudioDevice)
}

// oracle: mutant discard the previous device when spawning the worker, before starting playback.
#[rstest::rstest]
fn a_failed_switch_reopens_and_tracks_the_previous_device() {
    let old = DeviceSelector::Default;
    let new = DeviceSelector::Name("headset".to_owned());
    let opened = OnceLock::new();
    let mut tried = Vec::new();
    let result = open_playback_device(&opened, &new, Some(&old), |device| {
        tried.push(device.clone());
        if device == &new {
            return Err(unavailable());
        }
        Ok(42)
    });
    assert_eq!(result.unwrap(), (&old, 42));
    assert_eq!(tried, [new.clone(), old.clone()]);
    assert_eq!(opened.get(), Some(&old));
    open_playback_device(&opened, &new, Some(&old), |device| {
        assert_eq!(device, &old);
        Ok(())
    })
    .unwrap();
}

// oracle: mutant keep using the fallback after the selected output has successfully started.
#[rstest::rstest]
fn a_later_device_loss_does_not_move_playback_to_an_old_output() {
    let old = DeviceSelector::Default;
    let new = DeviceSelector::Name("headset".to_owned());
    let opened = OnceLock::new();
    open_playback_device(&opened, &new, Some(&old), |device| {
        assert_eq!(device, &new);
        Ok(())
    })
    .unwrap();
    let result = open_playback_device(&opened, &new, Some(&old), |device| {
        assert_eq!(device, &new);
        Err::<(), _>(unavailable())
    });
    assert!(result.is_err());
    assert_eq!(opened.get(), Some(&new));
}

// oracle: mutant mark an output active after both devices fail, suppressing the next attempt.
#[rstest::rstest]
fn both_devices_can_fail_before_the_selected_one_recovers() {
    let old = DeviceSelector::Default;
    let new = DeviceSelector::Name("headset".to_owned());
    let opened = OnceLock::new();
    let mut tried = Vec::new();
    let result = open_playback_device(&opened, &new, Some(&old), |device| {
        tried.push(device.clone());
        Err::<(), _>(unavailable())
    });
    assert!(result.is_err());
    assert_eq!(tried, [new.clone(), old.clone()]);
    assert!(opened.get().is_none());
    open_playback_device(&opened, &new, Some(&old), |device| {
        assert_eq!(device, &new);
        Ok(())
    })
    .unwrap();
    assert_eq!(opened.get(), Some(&new));
}
