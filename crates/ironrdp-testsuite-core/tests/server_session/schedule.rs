//! When the session's timers are due, driven by a virtual clock.

use core::time::Duration;

use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_server_session::heartbeat::HeartbeatConfig;
use ironrdp_server_session::{LinkState, ServerActiveStage, ServerActiveStageOutput, TimerConfig};
use ironrdp_svc::StaticChannelSet;
use proptest::prelude::*;

use super::refresh_rect::{refresh_rect, send_share_data_at};
use super::{REDRAW_INTERVAL, at, builder};

fn idle(writes: u64) -> LinkState {
    LinkState::new(writes, true)
}

fn heartbeat_every(period_secs: u8) -> HeartbeatConfig {
    HeartbeatConfig {
        period_secs,
        ..HeartbeatConfig::default()
    }
}

/// A stage whose client advertised heartbeat support, with `config` started at time 0 and no writes made.
fn started_stage(config: TimerConfig) -> ServerActiveStage {
    let mut builder = builder(StaticChannelSet::new());
    builder.client_early_capability_flags = ClientEarlyCapabilityFlags::SUPPORT_HEART_BEAT_PDU;
    let mut stage = builder.build();
    stage.start_timers(at(0), idle(0), config);
    stage
}

/// How many of `outputs` are the Heartbeat PDU ([MS-RDPBCGR] 2.2.16.1) the stage encodes for a period of 5 seconds.
/// Any other response frame is not counted, so a frame another timer produces can't be mistaken for a heartbeat.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn heartbeats(stage: &ServerActiveStage, outputs: &[ServerActiveStageOutput]) -> usize {
    let heartbeat = stage
        .encode_heartbeat(&heartbeat_every(5))
        .expect("encode")
        .expect("a message channel and heartbeat support");
    outputs
        .iter()
        .filter(|output| matches!(output, ServerActiveStageOutput::ResponseFrame(frame) if *frame == heartbeat))
        .count()
}

/// A stage with auto-detect on, whose RTT probes `config` starts at time 0.
fn started_probing_stage(config: TimerConfig) -> ServerActiveStage {
    let mut builder = builder(StaticChannelSet::new());
    builder.autodetect = true;
    let mut stage = builder.build();
    stage.start_timers(at(0), idle(0), config);
    stage
}

/// The probe period of the tests.
const PROBE_PERIOD: Duration = Duration::from_millis(250);

/// The frames of `outputs`, which must all be response frames.
fn response_frames(outputs: Vec<ServerActiveStageOutput>) -> Vec<Vec<u8>> {
    outputs
        .into_iter()
        .map(|output| match output {
            ServerActiveStageOutput::ResponseFrame(frame) => frame,
            other => panic!("expected a response frame, got {other:?}"),
        })
        .collect()
}

/// The frames of the probe a fresh stage with auto-detect sends at `now`, which the timer has to send the same.
fn probe_frames_at(now_ms: u64) -> Vec<Vec<u8>> {
    let mut builder = builder(StaticChannelSet::new());
    builder.autodetect = true;
    let mut stage = builder.build();
    response_frames(stage.drive_autodetect(at(now_ms)).expect("drive auto-detect"))
}

// oracle: mutant reporting a deadline, a heartbeat or a cookie rotation for a stage whose timers were never started
#[test]
fn a_stage_with_no_timers_waits_for_nothing() {
    let mut stage = builder(StaticChannelSet::new()).build();

    assert_eq!(stage.poll_timeout(), None);
    assert!(stage.handle_timeout(at(1_000_000), idle(0)).expect("handle").is_empty());
}

// oracle: spec MS-RDPBCGR §1.3.10 (the server sends Heartbeat PDUs at a regular cadence when no other data is sent)
// oracle: mutant counting a heartbeat's own write as traffic, which skips every second heartbeat
#[test]
fn an_idle_connection_gets_a_heartbeat_each_period() {
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(heartbeat_every(5)));
    assert_eq!(stage.poll_timeout(), Some(at(5_000)));

    let outputs = stage.handle_timeout(at(5_000), idle(0)).expect("handle");
    assert_eq!(heartbeats(&stage, &outputs), 1);
    assert_eq!(stage.poll_timeout(), Some(at(10_000)));

    // Only the heartbeat was written since.
    let outputs = stage.handle_timeout(at(10_000), idle(1)).expect("handle");
    assert_eq!(heartbeats(&stage, &outputs), 1);
    assert_eq!(stage.poll_timeout(), Some(at(15_000)));
}

// oracle: spec MS-RDPBCGR §2.2.16.1 (a Heartbeat PDU SHOULD only be sent when no other PDUs were sent in the interval)
#[test]
fn traffic_in_the_interval_sends_no_heartbeat() {
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(heartbeat_every(5)));

    let outputs = stage.handle_timeout(at(5_000), idle(3)).expect("handle");

    assert_eq!(heartbeats(&stage, &outputs), 0);
    assert_eq!(stage.poll_timeout(), Some(at(10_000)));
}

// oracle: mutant treating a tick that falls while a write is queued as an idle interval, or restarting the period at
// the next tick instead of when the queue drains
#[test]
fn a_queued_write_defers_the_heartbeat_until_the_queue_drains() {
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(heartbeat_every(5)));

    let outputs = stage
        .handle_timeout(at(5_000), LinkState::new(0, false))
        .expect("handle");
    assert!(outputs.is_empty());
    assert_eq!(
        stage.poll_timeout(),
        Some(at(10_000)),
        "the tick that a write spans keeps the next one armed"
    );

    // The write drained at 7 s after four writes: A full idle period starts there.
    stage.note_queue_idle(at(7_000), 4);
    assert_eq!(stage.poll_timeout(), Some(at(12_000)));

    let outputs = stage.handle_timeout(at(12_000), idle(4)).expect("handle");
    assert_eq!(heartbeats(&stage, &outputs), 1);
}

// oracle: mutant dropping the deadline of a heartbeat whose tick a write spanned, so that a driver which never calls
// `note_queue_idle` and follows only `poll_timeout` has no heartbeat wakeup left
#[test]
fn a_driver_that_never_reports_the_queue_drained_still_gets_heartbeats() {
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(heartbeat_every(5)));

    let outputs = stage
        .handle_timeout(at(5_000), LinkState::new(4, false))
        .expect("handle");
    assert!(outputs.is_empty());

    // The queue is idle at the next tick: A full idle period starts there, with no heartbeat for this tick.
    let outputs = stage.handle_timeout(at(10_000), idle(4)).expect("handle");
    assert_eq!(heartbeats(&stage, &outputs), 0);
    assert_eq!(stage.poll_timeout(), Some(at(15_000)));

    let outputs = stage.handle_timeout(at(15_000), idle(4)).expect("handle");
    assert_eq!(heartbeats(&stage, &outputs), 1);
}

// oracle: mutant restarting the heartbeat period each time the queue is idle, which the driver reports on every pass
// of its loop
#[test]
fn a_queue_that_is_idle_again_does_not_restart_a_running_heartbeat() {
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(heartbeat_every(5)));

    stage.note_queue_idle(at(2_000), 0);

    assert_eq!(stage.poll_timeout(), Some(at(5_000)));
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (RNS_UD_CS_SUPPORT_HEARTBEAT_PDU: the client supports the Heartbeat PDU)
// oracle: spec MS-RDPBCGR §1.3.10 (the server sends Heartbeat PDUs if the client and the server both support them)
#[test]
fn a_client_without_heartbeat_support_gets_no_heartbeat_timer() {
    let mut stage = builder(StaticChannelSet::new()).build();
    stage.start_timers(
        at(0),
        idle(0),
        TimerConfig::default().with_heartbeat(heartbeat_every(5)),
    );

    assert_eq!(stage.poll_timeout(), None);
}

// oracle: mutant running a missed heartbeat tick for every period it missed, as a burst after a long stall
#[test]
fn ticks_missed_during_a_stall_are_skipped() {
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(heartbeat_every(5)));

    let outputs = stage.handle_timeout(at(23_000), idle(0)).expect("handle");

    assert_eq!(heartbeats(&stage, &outputs), 1);
    assert_eq!(stage.poll_timeout(), Some(at(25_000)));
}

// oracle: mutant a heartbeat period of zero that is due at every call, which a driver that sleeps until the deadline
// turns into a busy loop
// oracle: mutant advertising a period of zero in the Heartbeat PDU while the timer runs once a second
#[test]
fn a_period_of_zero_seconds_counts_as_one() {
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(heartbeat_every(0)));
    assert_eq!(stage.poll_timeout(), Some(at(1_000)));

    let outputs = stage.handle_timeout(at(1_000), idle(0)).expect("handle");

    let [ServerActiveStageOutput::ResponseFrame(frame)] = outputs.as_slice() else {
        panic!("expected one heartbeat frame, got {outputs:?}");
    };
    assert_eq!(frame[frame.len() - 3], 1, "the period field");
}

// oracle: spec MS-RDPBCGR §2.2.16.1 (the Heartbeat PDU ends with a security header whose flags hold SEC_HEARTBEAT, then
// reserved, period, count1 and count2)
#[test]
fn a_heartbeat_frame_ends_with_the_flag_and_the_configured_counts() {
    let config = HeartbeatConfig {
        period_secs: 5,
        warning_count: 3,
        reconnect_count: 7,
    };
    let mut stage = started_stage(TimerConfig::default().with_heartbeat(config));

    let outputs = stage.handle_timeout(at(5_000), idle(0)).expect("handle");

    let [ServerActiveStageOutput::ResponseFrame(frame)] = outputs.as_slice() else {
        panic!("expected one heartbeat frame, got {outputs:?}");
    };
    // Basic Security Header: flags 0x4000 then flagsHi 0, both little-endian, then reserved, period, count1, count2.
    assert_eq!(&frame[frame.len() - 8..], [0x00, 0x40, 0x00, 0x00, 0x00, 5, 3, 7]);
}

// oracle: mutant re-arming the cookie a period after the call that ran it, which moves the hourly rotation's phase by
// the time the driver was late, instead of the next whole period after the deadline
#[test]
fn a_cookie_rotation_that_is_late_keeps_its_phase() {
    let mut stage = started_stage(TimerConfig::default().with_cookie_rotation(Duration::from_secs(3_600)));

    // 2.78 hours in: The deadline at 1 h and the one at 2 h both passed.
    let outputs = stage.handle_timeout(at(10_000_000), idle(0)).expect("handle");

    assert!(matches!(
        outputs.as_slice(),
        [ServerActiveStageOutput::RotateAutoReconnectCookie]
    ));
    assert_eq!(stage.poll_timeout(), Some(at(10_800_000)));
}

// oracle: mutant rotating the cookie at the start of the loop instead of one period after it, or on every call
#[test]
fn the_cookie_is_due_once_each_period() {
    let mut stage = started_stage(TimerConfig::default().with_cookie_rotation(Duration::from_secs(3_600)));
    assert_eq!(stage.poll_timeout(), Some(at(3_600_000)));

    assert!(stage.handle_timeout(at(3_599_999), idle(0)).expect("handle").is_empty());

    let outputs = stage.handle_timeout(at(3_600_000), idle(0)).expect("handle");
    assert!(matches!(
        outputs.as_slice(),
        [ServerActiveStageOutput::RotateAutoReconnectCookie]
    ));
    assert_eq!(stage.poll_timeout(), Some(at(7_200_000)));
}

// oracle: mutant restarting the cookie period whenever the timers are started again, or keeping the heartbeat's old
// deadline or the write count it had before
#[test]
fn starting_the_timers_again_keeps_the_cookie_deadline_and_restarts_the_heartbeat() {
    let both = || {
        TimerConfig::default()
            .with_heartbeat(heartbeat_every(5))
            .with_cookie_rotation(Duration::from_secs(3_600))
    };
    let mut stage = started_stage(both());

    // A loop that begins when the connection has run for 3,000 s, with 7 writes made.
    stage.start_timers(at(3_000_000), idle(7), both());

    assert_eq!(stage.poll_timeout(), Some(at(3_005_000)));
    // Nothing was written since the loop began, so the heartbeat is due: A gate that still counted from the first
    // loop's writes would see the 7 as traffic.
    let outputs = stage.handle_timeout(at(3_005_000), idle(7)).expect("handle");
    assert_eq!(heartbeats(&stage, &outputs), 1);
    let outputs = stage.handle_timeout(at(3_600_000), idle(7)).expect("handle");
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, ServerActiveStageOutput::RotateAutoReconnectCookie)),
        "{outputs:?}"
    );
}

// oracle: mutant keeping the running cookie deadline when the timers are started again with another period
#[test]
fn starting_the_timers_with_another_cookie_period_arms_a_fresh_deadline() {
    let mut stage = started_stage(TimerConfig::default().with_cookie_rotation(Duration::from_secs(3_600)));

    stage.start_timers(
        at(1_000_000),
        idle(0),
        TimerConfig::default().with_cookie_rotation(Duration::from_secs(600)),
    );

    assert_eq!(stage.poll_timeout(), Some(at(1_600_000)));
}

// oracle: mutant a cookie period under a second that is due at every call, which a driver that sleeps until the
// deadline turns into a busy loop
#[test]
fn a_cookie_period_under_a_second_counts_as_a_second() {
    let stage = started_stage(TimerConfig::default().with_cookie_rotation(Duration::from_millis(10)));

    assert_eq!(stage.poll_timeout(), Some(at(1_000)));
}

// oracle: mutant reporting the later of the two deadlines, or the deadline of only one timer
#[test]
fn the_earliest_of_the_timers_is_the_deadline() {
    let stage = started_stage(
        TimerConfig::default()
            .with_heartbeat(heartbeat_every(5))
            .with_cookie_rotation(Duration::from_secs(2)),
    );

    assert_eq!(stage.poll_timeout(), Some(at(2_000)));
}

// oracle: spec MS-RDPBCGR §1.3.9 (Continuous Auto-Detection occurs on a constant basis after the connection sequence,
// by RTT Measure Requests the server sends)
// oracle: mutant running the probe at the start of the loop instead of one period after it, or with other frames than
// the probe `drive_autodetect` encodes
#[test]
fn an_rtt_probe_is_sent_each_period() {
    let mut stage = started_probing_stage(TimerConfig::default().with_rtt_probe_interval(PROBE_PERIOD));
    assert_eq!(stage.poll_timeout(), Some(at(250)));

    assert!(stage.handle_timeout(at(249), idle(0)).expect("handle").is_empty());

    let frames = response_frames(stage.handle_timeout(at(250), idle(0)).expect("handle"));
    assert!(!frames.is_empty(), "no probe was sent");
    assert_eq!(frames, probe_frames_at(250));
    assert_eq!(stage.poll_timeout(), Some(at(500)));
}

// oracle: mutant running a missed probe for every period it missed, as a burst after a long stall
#[test]
fn rtt_probes_missed_during_a_stall_are_skipped() {
    let mut stage = started_probing_stage(TimerConfig::default().with_rtt_probe_interval(PROBE_PERIOD));

    let frames = response_frames(stage.handle_timeout(at(1_000), idle(0)).expect("handle"));

    assert_eq!(frames, probe_frames_at(1_000));
    assert_eq!(stage.poll_timeout(), Some(at(1_250)));
}

// oracle: mutant sending a probe for a tick that falls while a write is queued, which a client that stops reading turns
// into a burst of probes whose round trip includes the wait in the queue
#[test]
fn a_queued_write_defers_the_rtt_probe_to_the_next_tick() {
    let mut stage = started_probing_stage(TimerConfig::default().with_rtt_probe_interval(PROBE_PERIOD));

    let outputs = stage.handle_timeout(at(250), LinkState::new(0, false)).expect("handle");
    assert!(outputs.is_empty());
    assert_eq!(
        stage.poll_timeout(),
        Some(at(500)),
        "the skipped tick keeps the next one armed"
    );

    let frames = response_frames(stage.handle_timeout(at(500), idle(0)).expect("handle"));
    assert_eq!(frames, probe_frames_at(500));
}

// oracle: mutant arming a probe timer for a stage that has no auto-detect, which wakes the driver to send nothing
#[test]
fn a_stage_without_auto_detect_gets_no_probe_timer() {
    let mut stage = started_stage(TimerConfig::default().with_rtt_probe_interval(PROBE_PERIOD));

    assert_eq!(stage.poll_timeout(), None);
    assert!(stage.handle_timeout(at(1_000), idle(0)).expect("handle").is_empty());
}

// oracle: spec MS-RDPBCGR §2.2.14.3 (the Auto-Detect Request PDU is sent only on the message channel)
// oracle: mutant arming a probe timer for a connection with no message channel to send the probes on
#[test]
fn a_connection_without_a_message_channel_gets_no_probe_timer() {
    let mut builder = builder(StaticChannelSet::new());
    builder.autodetect = true;
    builder.message_channel_id = None;
    let mut stage = builder.build();

    stage.start_timers(
        at(0),
        idle(0),
        TimerConfig::default().with_rtt_probe_interval(PROBE_PERIOD),
    );

    assert_eq!(stage.poll_timeout(), None);
}

// oracle: mutant restarting the probe period whenever the timers are started again, or keeping the old deadline when
// the period changed
#[test]
fn starting_the_timers_again_keeps_the_probe_deadline_unless_the_period_changed() {
    let mut stage = started_probing_stage(TimerConfig::default().with_rtt_probe_interval(Duration::from_secs(1)));

    // A loop that begins at 700 ms, after a Deactivation-Reactivation Sequence.
    stage.start_timers(
        at(700),
        idle(0),
        TimerConfig::default().with_rtt_probe_interval(Duration::from_secs(1)),
    );
    assert_eq!(stage.poll_timeout(), Some(at(1_000)));

    stage.start_timers(
        at(800),
        idle(0),
        TimerConfig::default().with_rtt_probe_interval(Duration::from_millis(500)),
    );
    assert_eq!(stage.poll_timeout(), Some(at(1_300)));
}

// oracle: mutant a probe period of zero that is due at every call, which a driver that sleeps until the deadline turns
// into a busy loop
#[test]
fn a_probe_period_of_zero_counts_as_a_millisecond() {
    let mut stage = started_probing_stage(TimerConfig::default().with_rtt_probe_interval(Duration::ZERO));
    assert_eq!(stage.poll_timeout(), Some(at(1)));

    stage.handle_timeout(at(1), idle(0)).expect("handle");

    assert_eq!(stage.poll_timeout(), Some(at(2)));
}

proptest! {
    // oracle: mutant leaving a timer due at or before `now` after it ran, which a driver that sleeps until the deadline
    // turns into a busy loop (the check `ironrdp-fuzzing` makes of the RDPEUDP connection)
    // oracle: mutant dropping the deadline of a heartbeat whose tick a write spanned, which a driver that follows only
    // `poll_timeout` turns into no heartbeat at all
    // oracle: mutant a redraw that the drained queue made due at `now` and that the next `handle_timeout` does not
    // deliver, which a driver that sleeps until the deadline turns into a busy loop
    // oracle: mutant leaving the RTT probe due at or before `now` after it ran
    #[test]
    fn a_handled_timeout_leaves_every_deadline_after_now(
        steps in prop::collection::vec((0u64..3_000, any::<bool>(), any::<bool>(), any::<bool>()), 1..200),
    ) {
        let mut builder = builder(StaticChannelSet::new());
        builder.client_early_capability_flags = ClientEarlyCapabilityFlags::SUPPORT_HEART_BEAT_PDU;
        builder.autodetect = true;
        let mut stage = builder.build();
        stage.start_timers(
            at(0),
            idle(0),
            TimerConfig::default()
                .with_heartbeat(heartbeat_every(1))
                .with_cookie_rotation(Duration::from_secs(1))
                .with_rtt_probe_interval(PROBE_PERIOD)
                .with_redraw_interval(REDRAW_INTERVAL),
        );

        let (mut now, mut writes) = (0u64, 0u64);
        for (advance, wrote, queue_idle, asked) in steps {
            now += advance;
            if wrote {
                writes += 1;
            }
            if asked {
                let area = InclusiveRectangle { left: 0, top: 0, right: 9, bottom: 9 };
                send_share_data_at(&mut stage, refresh_rect(vec![area]), at(now));
            }

            // A driver that follows only `poll_timeout` is never left without a wakeup, whatever its queue did.
            prop_assert!(stage.poll_timeout().is_some(), "no deadline left at {now} ms");
            if stage.poll_timeout().is_some_and(|deadline| deadline <= at(now)) {
                stage
                    .handle_timeout(at(now), LinkState::new(writes, queue_idle))
                    .expect("handle");
                prop_assert!(
                    stage.poll_timeout().is_none_or(|deadline| at(now) < deadline),
                    "a timer is still due at {now} ms"
                );
            }
            if queue_idle {
                stage.note_queue_idle(at(now), writes);
                // A redraw that waited for the queue is due at `now` itself, and the driver's next call delivers it.
                if stage.poll_timeout() == Some(at(now)) {
                    let outputs = stage.handle_timeout(at(now), idle(writes)).expect("handle");
                    prop_assert!(
                        outputs.iter().any(|output| matches!(output, ServerActiveStageOutput::Redraw(_))),
                        "nothing delivered at {now} ms: {outputs:?}"
                    );
                }
                prop_assert!(stage.poll_timeout().is_none_or(|deadline| at(now) < deadline));
            }
        }
    }
}
