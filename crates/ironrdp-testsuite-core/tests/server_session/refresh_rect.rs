//! Refresh Rect and Suppress Output PDUs, which ask the server to send or withhold display updates.

use ironrdp_core::{MonotonicInstant, encode_vec};
use ironrdp_pdu::Action;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::headers::{
    CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_pdu::rdp::refresh_rectangle::RefreshRectanglePdu;
use ironrdp_pdu::rdp::suppress_output::SuppressOutputPdu;
use ironrdp_server_session::{LinkState, ServerActiveStage, ServerActiveStageOutput, TimerConfig};
use rstest::rstest;

use super::{IO_CHANNEL_ID, REDRAW_INTERVAL, USER_CHANNEL_ID, at, builder, client_frame, now};

/// Hands the stage one client Share Data PDU on the I/O channel.
fn send_share_data(stage: &mut ServerActiveStage, share_data_pdu: ShareDataPdu) -> Vec<ServerActiveStageOutput> {
    send_share_data_at(stage, share_data_pdu, now())
}

/// Hands the stage one client Share Data PDU on the I/O channel at `at`.
pub(super) fn send_share_data_at(
    stage: &mut ServerActiveStage,
    share_data_pdu: ShareDataPdu,
    at: MonotonicInstant,
) -> Vec<ServerActiveStageOutput> {
    let header = ShareControlHeader {
        share_id: 0,
        pdu_source: USER_CHANNEL_ID,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu,
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: ironrdp_pdu::rdp::client_info::CompressionType::K8,
        }),
    };
    let frame = client_frame(IO_CHANNEL_ID, encode_vec(&header).expect("encode the Share Data PDU"));
    stage.process(Action::X224, &frame, at).expect("process the frame")
}

pub(super) fn refresh_rect(areas_to_refresh: Vec<InclusiveRectangle>) -> ShareDataPdu {
    ShareDataPdu::RefreshRectangle(RefreshRectanglePdu { areas_to_refresh })
}

fn area(left: u16, top: u16, right: u16, bottom: u16) -> InclusiveRectangle {
    InclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

// oracle: spec MS-RDPBCGR §3.3.5.11.1 requires updated graphics data for the region the PDU specifies
// oracle: mutant redrawing nothing, only the first area, or another rectangle than the one bounding them
#[test]
fn a_refresh_rect_asks_for_the_area_bounding_its_areas() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(
        &mut stage,
        refresh_rect(vec![area(10, 20, 30, 40), area(100, 5, 110, 15)]),
    );

    assert!(
        matches!(
            outputs.as_slice(),
            [ServerActiveStageOutput::Redraw(redraw)] if *redraw == area(10, 5, 110, 40)
        ),
        "{outputs:?}"
    );
}

// oracle: mutant bounding a reversed rectangle with the others, or asking to redraw when every one is reversed
#[test]
fn a_refresh_rect_leaves_out_reversed_areas() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(
        &mut stage,
        refresh_rect(vec![area(10, 20, 30, 40), area(200, 300, 100, 5)]),
    );

    assert!(
        matches!(
            outputs.as_slice(),
            [ServerActiveStageOutput::Redraw(redraw)] if *redraw == area(10, 20, 30, 40)
        ),
        "{outputs:?}"
    );

    let outputs = send_share_data(&mut stage, refresh_rect(vec![area(30, 20, 10, 40)]));

    assert!(outputs.is_empty(), "{outputs:?}");
}

// oracle: mutant dropping the resume, or the redraw, when the Refresh Rect PDU ends a suppression.
#[test]
fn a_refresh_rect_after_suppress_output_resumes_then_redraws() {
    let mut stage = builder(Default::default()).build();
    let outputs = send_share_data(
        &mut stage,
        ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect: None }),
    );
    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::DisplaySuppressed(true)]),
        "{outputs:?}"
    );

    let outputs = send_share_data(&mut stage, refresh_rect(vec![area(0, 0, 63, 63)]));

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::DisplaySuppressed(false),
                ServerActiveStageOutput::Redraw(redraw),
            ] if *redraw == area(0, 0, 63, 63)
        ),
        "{outputs:?}"
    );
}

// oracle: mutant asking for a redraw when the PDU lists no area.
#[test]
fn a_refresh_rect_without_areas_asks_for_nothing() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(&mut stage, refresh_rect(Vec::new()));

    assert!(outputs.is_empty(), "{outputs:?}");
}

fn suppress_output(desktop_rect: Option<InclusiveRectangle>) -> ShareDataPdu {
    ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect })
}

// oracle: spec MS-RDPBCGR §2.2.11.3.1 (the redraw covers desktopRect; that it redraws at all is the server's choice)
// oracle: mutant dropping the resume, dropping the redraw, redrawing on the suppression, or redrawing another rectangle
#[test]
fn resuming_after_suppress_output_redraws_the_desktop_rectangle() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(&mut stage, suppress_output(None));

    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::DisplaySuppressed(true)]),
        "{outputs:?}"
    );

    let outputs = send_share_data(&mut stage, suppress_output(Some(area(0, 0, 1023, 767))));

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::DisplaySuppressed(false),
                ServerActiveStageOutput::Redraw(redraw),
            ] if *redraw == area(0, 0, 1023, 767)
        ),
        "{outputs:?}"
    );
}

// oracle: mutant redrawing for a resume that ends no suppression, which is what a client sends as it connects
#[test]
fn a_resume_that_ends_no_suppression_asks_for_nothing() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(&mut stage, suppress_output(Some(area(0, 0, 1023, 767))));
    assert!(outputs.is_empty(), "{outputs:?}");

    send_share_data(&mut stage, suppress_output(None));
    send_share_data(&mut stage, suppress_output(Some(area(0, 0, 1023, 767))));

    let outputs = send_share_data(&mut stage, suppress_output(Some(area(0, 0, 1023, 767))));
    assert!(outputs.is_empty(), "{outputs:?}");
}

// oracle: mutant redrawing a reversed rectangle, whichever axis is reversed, or leaving the display suppressed
#[rstest]
#[case::left_past_right(area(1023, 0, 0, 767))]
#[case::top_past_bottom(area(0, 767, 1023, 0))]
#[case::both(area(1023, 767, 0, 0))]
fn resuming_with_a_reversed_rectangle_draws_nothing_again(#[case] reversed: InclusiveRectangle) {
    let mut stage = builder(Default::default()).build();
    send_share_data(&mut stage, suppress_output(None));

    let outputs = send_share_data(&mut stage, suppress_output(Some(reversed)));

    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::DisplaySuppressed(false)]),
        "{outputs:?}"
    );
}

// oracle: spec MS-RDPBCGR §3.3.5.11.1 requires updated graphics data for the region the PDU specifies
// oracle: spec MS-RDPBCGR §2.2.11.1 (right and bottom are inclusive, so equal edges name a pixel, column or row)
// oracle: mutant treating an area with equal edges, which names the pixel or the line on them, as reversed
#[rstest]
#[case::one_pixel(area(5, 5, 5, 5))]
#[case::one_column(area(5, 5, 5, 40))]
#[case::one_row(area(5, 5, 30, 5))]
fn a_refresh_rect_keeps_an_area_with_equal_edges(#[case] equal_edges: InclusiveRectangle) {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(&mut stage, refresh_rect(vec![equal_edges.clone()]));

    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::Redraw(redraw)] if *redraw == equal_edges),
        "{outputs:?}"
    );
}

// oracle: spec MS-RDPBCGR §2.2.11.3.1 (the redraw covers desktopRect)
// oracle: spec MS-RDPBCGR §3.3.5.11.2 (the server MUST stop or resume sending graphics updates, and the section says
// nothing of redrawing, so that it redraws at all is the server's choice)
// oracle: spec MS-RDPBCGR §2.2.11.1 (right and bottom are inclusive, so equal edges name a pixel, column or row)
// oracle: mutant treating a desktop rectangle with equal edges, which names the pixel or the line on them, as reversed
#[rstest]
#[case::one_pixel(area(5, 5, 5, 5))]
#[case::one_column(area(5, 5, 5, 40))]
#[case::one_row(area(5, 5, 30, 5))]
fn resuming_with_a_rectangle_with_equal_edges_redraws_it(#[case] equal_edges: InclusiveRectangle) {
    let mut stage = builder(Default::default()).build();
    send_share_data(&mut stage, suppress_output(None));

    let outputs = send_share_data(&mut stage, suppress_output(Some(equal_edges.clone())));

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::DisplaySuppressed(false),
                ServerActiveStageOutput::Redraw(redraw),
            ] if *redraw == equal_edges
        ),
        "{outputs:?}"
    );
}

// oracle: mutant redrawing at a resume that follows a Refresh Rect PDU which already ended the suppression
#[test]
fn a_resume_after_a_refresh_rect_ended_the_suppression_asks_for_nothing() {
    let mut stage = builder(Default::default()).build();
    send_share_data(&mut stage, suppress_output(None));
    send_share_data(&mut stage, refresh_rect(vec![area(0, 0, 63, 63)]));

    let outputs = send_share_data(&mut stage, suppress_output(Some(area(0, 0, 1023, 767))));

    assert!(outputs.is_empty(), "{outputs:?}");
}

/// A stage that spaces redraws by [`REDRAW_INTERVAL`], started at time 0.
fn paced_stage() -> ServerActiveStage {
    let mut stage = builder(Default::default()).build();
    stage.start_timers(
        at(0),
        LinkState::new(0, true),
        TimerConfig::default().with_redraw_interval(REDRAW_INTERVAL),
    );
    stage
}

/// The areas of the redraws in `outputs`.
fn redraws(outputs: &[ServerActiveStageOutput]) -> Vec<InclusiveRectangle> {
    outputs
        .iter()
        .filter_map(|output| match output {
            ServerActiveStageOutput::Redraw(area) => Some(area.clone()),
            _ => None,
        })
        .collect()
}

// oracle: mutant holding back a redraw when no redraw interval is set
#[test]
fn without_a_redraw_interval_each_refresh_rect_is_redrawn_at_once() {
    let mut stage = builder(Default::default()).build();

    let first = send_share_data(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]));
    let second = send_share_data(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]));

    assert_eq!(redraws(&first), [area(0, 0, 9, 9)]);
    assert_eq!(redraws(&second), [area(20, 20, 29, 29)]);
    assert_eq!(stage.poll_timeout(), None);
}

// oracle: mutant redrawing each request inside the interval, dropping one of them, or redrawing before the interval
// ends
#[test]
fn refresh_rects_inside_the_redraw_interval_are_joined_and_redrawn_at_its_end() {
    let mut stage = paced_stage();

    let outputs = send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    assert_eq!(redraws(&outputs), [area(0, 0, 9, 9)]);
    assert_eq!(stage.poll_timeout(), None);

    let outputs = send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));
    assert!(outputs.is_empty(), "{outputs:?}");
    let outputs = send_share_data_at(&mut stage, refresh_rect(vec![area(40, 0, 49, 9)]), at(200));
    assert!(outputs.is_empty(), "{outputs:?}");
    assert_eq!(stage.poll_timeout(), Some(at(300)));

    let outputs = stage.handle_timeout(at(300), LinkState::new(1, true)).expect("handle");
    assert_eq!(redraws(&outputs), [area(20, 0, 49, 29)]);
    assert_eq!(stage.poll_timeout(), None);
}

// oracle: mutant timing the interval from the first request, or from the request that was held back, or redrawing at
// 700 ms without the area held back at 500 ms
#[test]
fn the_redraw_interval_runs_from_the_last_redraw() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));
    stage.handle_timeout(at(300), LinkState::new(1, true)).expect("handle");

    let outputs = send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(500));
    assert!(outputs.is_empty(), "{outputs:?}");
    let outputs = send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 4, 4)]), at(700));
    assert_eq!(redraws(&outputs), [area(0, 0, 9, 9)]);
    assert_eq!(stage.poll_timeout(), None);
}

// oracle: mutant holding back a request that comes exactly at the end of the interval, or redrawing it without the
// waiting area
#[test]
fn a_refresh_rect_at_the_end_of_the_interval_is_redrawn_at_once_with_the_waiting_area() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));

    let outputs = send_share_data_at(&mut stage, refresh_rect(vec![area(40, 0, 49, 9)]), at(300));

    assert_eq!(redraws(&outputs), [area(20, 0, 49, 29)]);
    assert_eq!(stage.poll_timeout(), None);
}

// oracle: mutant starting the redraw pacing afresh when the timers are started again, which loses a waiting redraw
#[test]
fn starting_the_timers_again_keeps_a_waiting_redraw() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));

    stage.start_timers(
        at(200),
        LinkState::new(1, true),
        TimerConfig::default().with_redraw_interval(REDRAW_INTERVAL),
    );

    assert_eq!(stage.poll_timeout(), Some(at(300)));
    let outputs = stage.handle_timeout(at(300), LinkState::new(1, true)).expect("handle");
    assert_eq!(redraws(&outputs), [area(20, 20, 29, 29)]);
}

// oracle: mutant redrawing into a queued write, or never redrawing after the queue drains
#[test]
fn a_waiting_redraw_waits_for_the_queue_to_drain() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));

    let outputs = stage.handle_timeout(at(300), LinkState::new(1, false)).expect("handle");
    assert!(redraws(&outputs).is_empty(), "{outputs:?}");
    assert_eq!(stage.poll_timeout(), Some(at(600)));

    stage.note_queue_idle(at(350), 2);
    assert_eq!(stage.poll_timeout(), Some(at(350)));
    let outputs = stage.handle_timeout(at(350), LinkState::new(2, true)).expect("handle");
    assert_eq!(redraws(&outputs), [area(20, 20, 29, 29)]);
    assert_eq!(stage.poll_timeout(), None);
}

// oracle: spec MS-RDPBCGR §3.3.5.11.1 (the server MUST send updated graphics data for the region specified by the PDU)
// oracle: mutant putting the redraw off again while the queue stays busy, which a queue that is never idle at a
// deadline turns into no redraw at all
#[test]
fn a_waiting_redraw_waits_at_most_one_more_interval_for_a_busy_queue() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));
    stage.handle_timeout(at(300), LinkState::new(1, false)).expect("handle");

    let outputs = stage.handle_timeout(at(600), LinkState::new(2, false)).expect("handle");

    assert_eq!(redraws(&outputs), [area(20, 20, 29, 29)]);
    assert_eq!(stage.poll_timeout(), None);
}

// oracle: mutant putting the redraw off again when a write is queued between `note_queue_idle` and the next
// `handle_timeout`, which a driver that races its writes against the timer can repeat without end
#[test]
fn a_redraw_the_drained_queue_made_due_comes_even_if_a_write_was_queued_since() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));
    stage.handle_timeout(at(300), LinkState::new(1, false)).expect("handle");
    stage.note_queue_idle(at(350), 2);

    let outputs = stage.handle_timeout(at(350), LinkState::new(3, false)).expect("handle");

    assert_eq!(redraws(&outputs), [area(20, 20, 29, 29)]);
}

// oracle: mutant redrawing for a client that stopped display updates, or joining the dropped area to the redraw of
// the resume
#[test]
fn suppress_output_drops_a_waiting_redraw() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, refresh_rect(vec![area(20, 20, 29, 29)]), at(100));

    let outputs = send_share_data_at(&mut stage, suppress_output(None), at(150));
    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::DisplaySuppressed(true)]),
        "{outputs:?}"
    );
    assert_eq!(stage.poll_timeout(), None);
    let outputs = stage.handle_timeout(at(300), LinkState::new(1, true)).expect("handle");
    assert!(redraws(&outputs).is_empty(), "{outputs:?}");

    // The dropped area does not come back with the resume, which redraws what it names and only that.
    let outputs = send_share_data_at(&mut stage, suppress_output(Some(area(0, 0, 1023, 767))), at(400));
    assert_eq!(redraws(&outputs), [area(0, 0, 1023, 767)]);
}

// oracle: mutant redrawing a resume inside the interval at once, or dropping it
#[test]
fn a_resume_inside_the_redraw_interval_waits_for_its_end() {
    let mut stage = paced_stage();
    send_share_data_at(&mut stage, refresh_rect(vec![area(0, 0, 9, 9)]), at(0));
    send_share_data_at(&mut stage, suppress_output(None), at(50));

    let outputs = send_share_data_at(&mut stage, suppress_output(Some(area(0, 0, 1023, 767))), at(200));
    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::DisplaySuppressed(false)]),
        "{outputs:?}"
    );
    assert_eq!(stage.poll_timeout(), Some(at(300)));

    let outputs = stage.handle_timeout(at(300), LinkState::new(1, true)).expect("handle");
    assert_eq!(redraws(&outputs), [area(0, 0, 1023, 767)]);
}
