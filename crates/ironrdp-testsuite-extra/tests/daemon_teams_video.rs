//! Teams call video in the frames the RPC daemon serves.

use ironrdp_client::rdp::RdpOutputEvent;
use ironrdp_client::teams::overlay::Rect;
use ironrdp_client::teams::{ElementGeometry, ElementState, ObjectFit, SessionRect, TeamsVideoEvent, VideoFrame};
use ironrdp_daemon::daemon::Frame;
use ironrdp_daemon::teams_video::{TeamsFrames, teams_config};

const SESSION_PIXEL: u32 = 0x0012_3456;
const RED_0RGB: u32 = 0x00ff_0000;

fn session_frame() -> Frame {
    Frame {
        width: 64,
        height: 36,
        pixels: vec![SESSION_PIXEL; 64 * 36],
    }
}

fn pixel(frame: &Frame, x: usize, y: usize) -> u32 {
    frame.pixels[y * usize::from(frame.width) + x]
}

/// A visible element filling 10, 10 to 20, 20 of the session desktop.
fn placed_element() -> TeamsVideoEvent {
    let rect = SessionRect::new(10, 10, 20, 20);
    TeamsVideoEvent::ElementChanged {
        element_id: 1,
        state: ElementState {
            video_id: None,
            stream: None,
            playing: true,
            visible: true,
            mirrored: false,
            object_fit: ObjectFit::Fill,
            render_hint_id: Some(7),
            geometry: Some(ElementGeometry {
                rect,
                visible: vec![rect],
            }),
        },
    }
}

fn red_picture() -> TeamsVideoEvent {
    TeamsVideoEvent::Frame {
        element_id: 1,
        frame: VideoFrame {
            width: 1,
            height: 1,
            rgba: vec![0xff, 0, 0, 0xff],
        },
    }
}

/// Frames showing the element of [`placed_element`] with a red picture, over the frame last presented.
fn showing_red(frames: &mut TeamsFrames, presented: &mut Option<Frame>, windows: Option<&[(u32, Rect)]>) {
    frames.apply(placed_element(), presented, windows);
    frames.apply(red_picture(), presented, windows);
}

// oracle: mutant video missing from the frames an RPC consumer reads
#[test]
fn frames_show_the_video_at_the_element_geometry() {
    let mut frames = TeamsFrames::new((0, 0));
    let mut presented = Some(frames.present(session_frame(), None));

    showing_red(&mut frames, &mut presented, None);

    let frame = presented.expect("a frame");
    assert_eq!(pixel(&frame, 10, 10), RED_0RGB);
    assert_eq!(pixel(&frame, 19, 19), RED_0RGB);
    assert_eq!(pixel(&frame, 20, 20), SESSION_PIXEL);
}

// oracle: mutant a removed element left frozen in the frames, or the session image under it lost
#[test]
fn removing_the_element_restores_the_session_image() {
    let mut frames = TeamsFrames::new((0, 0));
    let mut presented = Some(frames.present(session_frame(), None));
    showing_red(&mut frames, &mut presented, None);

    assert!(frames.apply(TeamsVideoEvent::ElementRemoved { element_id: 1 }, &mut presented, None));

    assert!(
        presented
            .expect("a frame")
            .pixels
            .iter()
            .all(|&pixel| pixel == SESSION_PIXEL)
    );
}

// oracle: mutant the video of a previous connection kept over the frames of the next one
#[test]
fn a_new_connection_ends_the_video() {
    let mut frames = TeamsFrames::new((0, 0));
    let mut presented = Some(frames.present(session_frame(), None));
    showing_red(&mut frames, &mut presented, None);

    assert!(frames.end_elements(&RdpOutputEvent::Connected, &mut presented, None));

    assert!(
        presented
            .expect("a frame")
            .pixels
            .iter()
            .all(|&pixel| pixel == SESSION_PIXEL)
    );
}

// oracle: mutant the video drawn over a stale session image when a new one arrives
#[test]
fn video_stays_over_each_new_session_frame() {
    let mut frames = TeamsFrames::new((0, 0));
    let mut presented = Some(frames.present(session_frame(), None));
    showing_red(&mut frames, &mut presented, None);

    let mut next = session_frame();
    next.pixels.fill(0x0000_00ff);
    let frame = frames.present(next, None);

    assert_eq!(pixel(&frame, 15, 15), RED_0RGB);
    assert_eq!(pixel(&frame, 30, 30), 0x0000_00ff);
}

// oracle: mutant RemoteApp video drawn past the window holding it
#[test]
fn remote_app_frames_clip_the_video_to_its_window() {
    let mut frames = TeamsFrames::new((0, 0));
    // The window covers 0, 0 to 15, 15, so it holds the element's top-left quarter only.
    let windows = [(
        3,
        Rect {
            x: 0,
            y: 0,
            width: 15,
            height: 15,
        },
    )];
    let mut presented = Some(frames.present(session_frame(), Some(&windows)));

    showing_red(&mut frames, &mut presented, Some(&windows));

    let frame = presented.expect("a frame");
    assert_eq!(pixel(&frame, 14, 14), RED_0RGB);
    assert_eq!(pixel(&frame, 15, 15), SESSION_PIXEL);
}

// oracle: mutant `ironrdp_teams` entries mapped to the wrong channel, or an unknown one silently dropped
#[test]
fn teams_property_selects_the_listed_channels() {
    let (config, unrecognized) = teams_config("WebRTC, slimcore,phone");

    assert!(config.webrtc);
    assert!(!config.webview);
    assert!(config.slimcore);
    assert_eq!(unrecognized, ["phone"]);
}
