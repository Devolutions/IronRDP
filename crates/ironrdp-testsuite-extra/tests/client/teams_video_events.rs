//! Delivery of Teams call video events to a front end that falls behind: pictures may be dropped, element changes and
//! removals never are.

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
    ElementState {
        video_id: None,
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

/// The Teams video events the front end receives once it reads again, up to the removal of [`LAST`].
#[expect(clippy::panic, reason = "any other output event fails the test")]
async fn received(output: &mut OutputEventReceiver) -> Vec<TeamsVideoEvent> {
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), output.recv())
            .await
            .expect("the end marker arrives")
            .expect("the output channel stays open");
        match event {
            RdpOutputEvent::TeamsVideo(TeamsVideoEvent::ElementRemoved { element_id: LAST }) => return events,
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
    overlay.composite(&mut image, SESSION);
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
            any::<bool>(),
            prop_oneof![Just(ObjectFit::Fill), Just(ObjectFit::Contain), Just(ObjectFit::Cover)]
        )
            .prop_map(|(element_id, visible, object_fit)| TeamsVideoEvent::ElementChanged {
                element_id,
                state: state(visible, object_fit),
            }),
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
