use core::time::Duration;
use std::time::Instant;

use ironrdp_rdpsnd_native::DeviceRetry;

// oracle: mutant a missing device polls rapidly forever or reports each failed attempt.
#[test]
fn a_device_that_never_opened_keeps_its_one_second_interval() {
    let mut retry = DeviceRetry::default();
    let mut warnings = 0;
    let now = Instant::now();
    for seconds in 0..4 {
        let delay = retry.failed(now + Duration::from_secs(seconds), || warnings += 1);
        assert_eq!(delay, Duration::from_secs(1));
    }
    assert_eq!(warnings, 1);
}

// oracle: mutant a failed reopen restarts the short retry window or silences the next outage.
#[test]
fn each_disconnect_gets_a_bounded_fast_retry_window_and_one_warning() {
    let start = Instant::now();
    let mut warnings = 0;
    for outage in [0, 10] {
        let lost = start + Duration::from_secs(outage);
        let mut retry = DeviceRetry::after_disconnect(lost);
        for (age, wait) in [
            (0, 100),
            (499, 100),
            (500, 250),
            (1999, 250),
            (2000, 1000),
            (7000, 1000),
        ] {
            let delay = retry.failed(lost + Duration::from_millis(age), || warnings += 1);
            assert_eq!(delay, Duration::from_millis(wait), "outage age {age} ms");
        }
    }
    assert_eq!(warnings, 2);
}
