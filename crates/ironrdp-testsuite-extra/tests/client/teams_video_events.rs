//! Delivery of Teams call video events to a front end that falls behind: pictures may be dropped, element changes and
//! removals never are.

use core::num::NonZeroU16;
use core::time::Duration;

use ironrdp_client::__test_teams_video_renderer;
use ironrdp_client::output_channel::{OutputEventReceiver, output_channel};
use ironrdp_client::rdp::RdpOutputEvent;
use ironrdp_client::teams::overlay::TeamsVideoOverlay;
use ironrdp_client::teams::{ElementState, ObjectFit, TeamsVideoEvent, VideoFrame, VideoRenderer};
use proptest::prelude::*;

/// An element ID no generated event uses, whose removal marks the end of what was sent.
const LAST: u64 = u64::MAX;

/// A small session image, enough for a corner tile per element.
const SESSION: (u16, u16) = (640, 360);

fn frame(color: u8) -> VideoFrame {
    VideoFrame {
        width: 1,
        height: 1,
        rgba: vec![color, color, color, 0xFF],
    }
}

fn state(visible: bool, object_fit: ObjectFit) -> ElementState {
    showing(None, visible, object_fit)
}

fn showing(stream: Option<u64>, visible: bool, object_fit: ObjectFit) -> ElementState {
    ElementState {
        video_id: None,
        stream,
        playing: true,
        visible,
        mirrored: false,
        object_fit,
        render_hint_id: None,
        geometry: None,
    }
}

fn copy(event: &TeamsVideoEvent) -> TeamsVideoEvent {
    match event {
        TeamsVideoEvent::Frame { element_id, frame } => TeamsVideoEvent::Frame {
            element_id: *element_id,
            frame: frame.clone(),
        },
        TeamsVideoEvent::ElementChanged { element_id, state } => TeamsVideoEvent::ElementChanged {
            element_id: *element_id,
            state: state.clone(),
        },
        TeamsVideoEvent::ElementRemoved { element_id } => TeamsVideoEvent::ElementRemoved {
            element_id: *element_id,
        },
    }
}

fn render(renderer: &dyn VideoRenderer, event: TeamsVideoEvent) {
    match event {
        TeamsVideoEvent::Frame { element_id, frame } => renderer.frame(element_id, frame),
        TeamsVideoEvent::ElementChanged { element_id, state } => renderer.element_changed(element_id, &state),
        TeamsVideoEvent::ElementRemoved { element_id } => renderer.element_removed(element_id),
    }
}

/// The Teams video events the front end receives once it reads again: up to the removal of [`LAST`], then those
/// still ready, since element changes and removals may go ahead of pictures of other elements.
#[expect(clippy::panic, reason = "any other output event fails the test")]
async fn received(output: &mut OutputEventReceiver) -> Vec<TeamsVideoEvent> {
    let mut events = Vec::new();
    let mut ended = false;
    loop {
        // A zero timeout still polls the receive once, so it ends the drain only when nothing is ready; a channel
        // whose senders are gone ends it too.
        let wait = if ended { Duration::ZERO } else { Duration::from_secs(10) };
        let Ok(Some(event)) = tokio::time::timeout(wait, output.recv()).await else {
            assert!(ended, "the end marker arrives");
            return events;
        };
        match event {
            RdpOutputEvent::TeamsVideo(TeamsVideoEvent::ElementRemoved { element_id: LAST }) => ended = true,
            RdpOutputEvent::TeamsVideo(event) => events.push(event),
            other => panic!("unexpected output event {other:?}"),
        }
    }
}

/// Sends `events` through the client's renderer to a front end that reads nothing until all were sent, through an
/// output queue of one event, and returns what it then receives.
fn deliver_to_a_late_front_end(events: &[TeamsVideoEvent]) -> Vec<TeamsVideoEvent> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (sender, mut output) = output_channel(1);
        let renderer = __test_teams_video_renderer(sender);
        for event in events {
            render(renderer.as_ref(), copy(event));
        }
        renderer.element_removed(LAST);
        received(&mut output).await
    })
}

fn overlay_after(events: impl IntoIterator<Item = TeamsVideoEvent>) -> TeamsVideoOverlay {
    let mut overlay = TeamsVideoOverlay::default();
    for event in events {
        overlay.apply(event);
    }
    overlay
}

/// What the front end shows: the known elements, and the session image with their tiles drawn.
fn shown(overlay: &TeamsVideoOverlay) -> (Vec<u64>, Vec<u32>) {
    let mut image = vec![0x0012_3456; usize::from(SESSION.0) * usize::from(SESSION.1)];
    overlay.composite(&mut image, SESSION, None);
    (overlay.element_ids().collect(), image)
}

fn event_strategy() -> impl Strategy<Value = TeamsVideoEvent> {
    let element_id = 1u64..4;
    prop_oneof![
        (element_id.clone(), any::<u8>()).prop_map(|(element_id, color)| TeamsVideoEvent::Frame {
            element_id,
            frame: frame(color),
        }),
        (
            element_id.clone(),
            proptest::option::of(1u64..3),
            any::<bool>(),
            prop_oneof![Just(ObjectFit::Fill), Just(ObjectFit::Contain), Just(ObjectFit::Cover)]
        )
            .prop_map(
                |(element_id, stream, visible, object_fit)| TeamsVideoEvent::ElementChanged {
                    element_id,
                    state: showing(stream, visible, object_fit),
                }
            ),
        element_id.prop_map(|element_id| TeamsVideoEvent::ElementRemoved { element_id }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    // oracle: reference model: the same events applied in order to an overlay, as a front end that keeps up sees them
    #[test]
    fn a_late_front_end_ends_up_showing_what_a_prompt_one_shows(events in prop::collection::vec(event_strategy(), 0..40)) {
        let delivered = deliver_to_a_late_front_end(&events);

        prop_assert_eq!(shown(&overlay_after(delivered)), shown(&overlay_after(events)));
    }
}

// oracle: mutant an element removal dropped because the front end's output queue was full of pictures
#[test]
fn removal_reaches_a_front_end_that_fell_behind_on_pictures() {
    let mut events = vec![TeamsVideoEvent::ElementChanged {
        element_id: 1,
        state: state(true, ObjectFit::Fill),
    }];
    events.extend((0..200).map(|color| TeamsVideoEvent::Frame {
        element_id: 1,
        frame: frame(color),
    }));
    events.push(TeamsVideoEvent::ElementRemoved { element_id: 1 });

    let delivered = deliver_to_a_late_front_end(&events);

    assert!(matches!(
        delivered.last(),
        Some(TeamsVideoEvent::ElementRemoved { element_id: 1 })
    ));
    assert!(overlay_after(delivered).element_ids().next().is_none());
}

fn announce(renderer: &dyn VideoRenderer, element_id: u64, stream: Option<u64>) {
    renderer.element_changed(element_id, &showing(stream, true, ObjectFit::Fill));
}

// oracle: mutant Teams pictures delivered ahead of the desktop image, as must-deliver events are, so that a call that
// keeps producing pictures holds the desktop image back for as long as it runs
#[tokio::test]
async fn a_busy_call_does_not_hold_back_the_desktop_image() {
    let (sender, mut output) = output_channel(8);
    let renderer = __test_teams_video_renderer(sender.clone());
    announce(renderer.as_ref(), 1, None);
    sender
        .try_send(RdpOutputEvent::Image {
            buffer: vec![0],
            width: NonZeroU16::MIN,
            height: NonZeroU16::MIN,
        })
        .expect("images are never refused");

    let mut image_delivered = false;
    for color in 0..64 {
        renderer.frame(1, frame(color));
        if matches!(output.recv().await, Some(RdpOutputEvent::Image { .. })) {
            image_delivered = true;
            break;
        }
    }

    assert!(image_delivered);
}

// oracle: mutant a renderer of an earlier connection still delivering, which would show a stale element over the new
// session or remove a new element that reuses its ID
#[tokio::test]
async fn an_earlier_connection_delivers_nothing_more() {
    let (sender, mut output) = output_channel(8);
    let earlier = __test_teams_video_renderer(sender.clone());
    announce(earlier.as_ref(), 1, None);

    let current = __test_teams_video_renderer(sender);
    earlier.element_removed(2);
    announce(current.as_ref(), 2, None);
    current.element_removed(LAST);

    let events = received(&mut output).await;
    assert!(
        matches!(
            events.as_slice(),
            [TeamsVideoEvent::ElementChanged { element_id: 2, .. }]
        ),
        "only the current connection's element change, got {events:?}"
    );
}

// oracle: mutant a picture of the stream an element showed before staying on screen after the session gives it
// another stream, or none
#[test]
fn a_new_stream_drops_the_picture_of_the_previous_one() {
    let events = [
        TeamsVideoEvent::ElementChanged {
            element_id: 1,
            state: showing(Some(1), true, ObjectFit::Fill),
        },
        TeamsVideoEvent::Frame {
            element_id: 1,
            frame: frame(0x80),
        },
        TeamsVideoEvent::ElementChanged {
            element_id: 1,
            state: showing(None, true, ObjectFit::Fill),
        },
    ];

    let late = deliver_to_a_late_front_end(&events);
    let blank = overlay_after([TeamsVideoEvent::ElementChanged {
        element_id: 1,
        state: showing(None, true, ObjectFit::Fill),
    }]);

    assert_eq!(shown(&overlay_after(late)), shown(&blank));
    assert_eq!(shown(&overlay_after(events)), shown(&blank));
}

// oracle: mutant every element change appended while the front end is behind, so a session that keeps changing an
// element grows the queue without bound
#[test]
fn an_element_changing_faster_than_the_front_end_reads_leaves_its_latest_state() {
    let mut events = Vec::new();
    for round in 0..1000u64 {
        events.push(TeamsVideoEvent::ElementChanged {
            element_id: 1,
            state: showing(Some(round % 2), true, ObjectFit::Fill),
        });
        events.push(TeamsVideoEvent::ElementRemoved { element_id: 2 });
        events.push(TeamsVideoEvent::ElementChanged {
            element_id: 2,
            state: showing(None, round % 2 == 0, ObjectFit::Fill),
        });
    }

    let late = deliver_to_a_late_front_end(&events);

    assert!(
        late.len() <= 3,
        "at most a change of 1, and a removal and a change of 2: {late:?}"
    );
    assert_eq!(shown(&overlay_after(late)), shown(&overlay_after(events)));
}
