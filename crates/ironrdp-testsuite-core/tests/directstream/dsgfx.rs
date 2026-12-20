//! Expected bytes and behavior come from the Windows App 2.0.1747.0 client, the only implementation of this channel,
//! as the "DsGfx channel" section of `crates/ironrdp-directstream/PROTOCOL.md` records it.

use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_directstream::dsgfx::client::{
    DsGfxClient, DsGfxHandler, NegotiatedCapabilities, StreamTimeouts, TargetRect,
};
use ironrdp_directstream::dsgfx::pdu::{
    CapabilitySet, CapsAdvertisePdu, CapsConfirmPdu, DsGfxPdu, Point, Rect, Size, StreamCreatePdu, StreamId,
    StreamStartPdu, UpdateRectPdu, VirtualDesktopUpdatePdu,
};
use ironrdp_dvc::DvcProcessor as _;
use proptest::prelude::*;
use rstest::rstest;

const CHANNEL_ID: u32 = 7;

const STREAM_A: StreamId = StreamId([0xA1; 16]);
const STREAM_B: StreamId = StreamId([0xB2; 16]);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    CapabilitiesConfirmed(NegotiatedCapabilities),
    Announced(StreamId),
    Present(StreamId, Vec<u8>, TargetRect),
    Move(StreamId, TargetRect),
    Start(StreamId),
    Stop(StreamId),
    Destroy(StreamId),
    ResizeOutput(Size),
}

struct RecordingHandler(Arc<Mutex<Vec<Event>>>);

impl RecordingHandler {
    fn push(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

impl DsGfxHandler for RecordingHandler {
    fn capabilities_confirmed(&mut self, capabilities: &NegotiatedCapabilities) {
        self.push(Event::CapabilitiesConfirmed(*capabilities));
    }

    fn stream_announced(&mut self, stream: &StreamCreatePdu) {
        self.push(Event::Announced(stream.stream_id));
    }

    fn present_stream(&mut self, stream_id: StreamId, media_channel_name: &[u8], target: TargetRect) {
        self.push(Event::Present(stream_id, media_channel_name.to_vec(), target));
    }

    fn move_stream(&mut self, stream_id: StreamId, target: TargetRect) {
        self.push(Event::Move(stream_id, target));
    }

    fn start_stream(&mut self, stream_id: StreamId) {
        self.push(Event::Start(stream_id));
    }

    fn stop_stream(&mut self, stream_id: StreamId) {
        self.push(Event::Stop(stream_id));
    }

    fn destroy_stream(&mut self, stream_id: StreamId) {
        self.push(Event::Destroy(stream_id));
    }

    fn resize_output(&mut self, size: Size) {
        self.push(Event::ResizeOutput(size));
    }
}

struct Harness {
    client: DsGfxClient,
    events: Arc<Mutex<Vec<Event>>>,
}

impl Harness {
    /// A started client whose capability advertisement was already taken.
    fn started() -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut client = DsGfxClient::new(Box::new(RecordingHandler(Arc::clone(&events))));
        client.start(CHANNEL_ID).expect("start channel");
        Self { client, events }
    }

    /// A started client that confirmed `version` with no data.
    fn confirmed(version: u8) -> Self {
        let mut harness = Self::started();
        harness.process(&caps_confirm(version, &[]));
        harness.take_events();
        harness
    }

    fn process(&mut self, payload: &[u8]) {
        let replies = self.client.process(CHANNEL_ID, payload).expect("process PDU");
        assert!(replies.is_empty(), "the client answers no server PDU");
    }

    fn take_events(&self) -> Vec<Event> {
        core::mem::take(&mut *self.events.lock().unwrap())
    }
}

fn caps_confirm(version: u8, data: &[u8]) -> Vec<u8> {
    let set_length = u8::try_from(12 + data.len()).unwrap();
    let mut pdu = vec![
        set_length + 8,
        0x00,
        0x00,
        0x00, // pduLength
        0x02,
        0x00,
        0x00,
        0x00, // CAPS_CONFIRM
        b'C',
        b'A',
        b'P',
        b'S', // signature
        version,
        0x00,
        0x00,
        0x00, // version
        set_length,
        0x00,
        0x00,
        0x00, // length
    ];
    pdu.extend_from_slice(data);
    pdu
}

/// A stream create PDU with the default media channel, at (0, 0) with a 1920x1080 size.
fn stream_create(stream_id: StreamId) -> Vec<u8> {
    let mut pdu = vec![
        0x34, 0x00, 0x00, 0x00, // pduLength 52
        0x03, 0x00, 0x00, 0x00, // STREAM_CREATE
    ];
    pdu.extend_from_slice(&stream_id.0);
    pdu.extend_from_slice(&[
        0x01, 0x00, 0x00, 0x00, // SurfaceId
        0x80, 0x07, 0x00, 0x00, // Size.cx 1920
        0x38, 0x04, 0x00, 0x00, // Size.cy 1080
        0x00, 0x00, 0x00, 0x00, // Rect.Origin.x
        0x00, 0x00, 0x00, 0x00, // Rect.Origin.y
        0x80, 0x07, 0x00, 0x00, // Rect.Size.cx
        0x38, 0x04, 0x00, 0x00, // Rect.Size.cy
    ]);
    pdu
}

/// A stream start (command 4) or update rect (command 8) PDU at (`x`, `y`) with `Size` 800x600 and `Rect.Size` 640x480.
fn stream_geometry(cmd_id: u8, stream_id: StreamId, x: i32, y: i32) -> Vec<u8> {
    let mut pdu = vec![
        0x30, 0x00, 0x00, 0x00, // pduLength 48
        cmd_id, 0x00, 0x00, 0x00, // STREAM_START or UPDATE_RECT
    ];
    pdu.extend_from_slice(&stream_id.0);
    pdu.extend_from_slice(&[
        0x20, 0x03, 0x00, 0x00, // Size.cx 800
        0x58, 0x02, 0x00, 0x00, // Size.cy 600
    ]);
    pdu.extend_from_slice(&x.to_le_bytes()); // Rect.Origin.x
    pdu.extend_from_slice(&y.to_le_bytes()); // Rect.Origin.y
    pdu.extend_from_slice(&[
        0x80, 0x02, 0x00, 0x00, // Rect.Size.cx 640, only logged
        0xE0, 0x01, 0x00, 0x00, // Rect.Size.cy 480, only logged
    ]);
    pdu
}

fn stream_start(stream_id: StreamId, x: i32, y: i32) -> Vec<u8> {
    stream_geometry(0x04, stream_id, x, y)
}

fn virtual_desktop_update(x: i32, y: i32, cx: u32, cy: u32) -> Vec<u8> {
    let mut pdu = vec![
        0x18, 0x00, 0x00, 0x00, // pduLength 24
        0x07, 0x00, 0x00, 0x00, // VIRTUAL_DESKTOP_UPDATE
    ];
    for field in [x.to_le_bytes(), y.to_le_bytes(), cx.to_le_bytes(), cy.to_le_bytes()] {
        pdu.extend_from_slice(&field);
    }
    pdu
}

fn stream_id_pdu(cmd_id: u8, stream_id: StreamId) -> Vec<u8> {
    let mut pdu = vec![
        0x18, 0x00, 0x00, 0x00, // pduLength 24
        cmd_id, 0x00, 0x00, 0x00, // STREAM_STOP or STREAM_DESTROY
    ];
    pdu.extend_from_slice(&stream_id.0);
    pdu
}

fn target(left: i32, top: i32, right: i32, bottom: i32) -> TargetRect {
    TargetRect {
        left,
        top,
        right,
        bottom,
    }
}

fn default_channel() -> Vec<u8> {
    b"applicationsharing-video".to_vec()
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Caps advertise
#[test]
fn channel_start_advertises_versions_1_to_5() {
    let mut client = DsGfxClient::new(Box::new(RecordingHandler(Arc::default())));

    let messages = client.start(CHANNEL_ID).expect("start channel");

    let mut expected = vec![
        0x44, 0x00, 0x00, 0x00, // pduLength 68
        0x01, 0x00, 0x00, 0x00, // CAPS_ADVERTISE
    ];
    for version in 1..=5 {
        expected.extend_from_slice(&[
            b'C', b'A', b'P', b'S', // signature
            version, 0x00, 0x00, 0x00, // version
            0x0C, 0x00, 0x00, 0x00, // length
        ]);
    }
    let encoded: Vec<Vec<u8>> = messages
        .iter()
        .map(|message| encode_vec(message.as_ref()).expect("encode message"))
        .collect();
    assert_eq!(encoded, [expected]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Caps confirm
#[rstest]
#[case::version_1(1, false, false)]
#[case::version_2(2, false, false)]
#[case::version_3_adds_multi_monitor(3, true, false)]
#[case::version_4_adds_rect_updates(4, true, true)]
fn confirmed_version_enables_features(#[case] version: u8, #[case] multi_mon: bool, #[case] rect_updates: bool) {
    let mut harness = Harness::started();

    harness.process(&caps_confirm(version, &[]));

    assert_eq!(
        harness.take_events(),
        [Event::CapabilitiesConfirmed(NegotiatedCapabilities {
            version: u32::from(version),
            multi_mon_support: multi_mon,
            rect_updates_support: rect_updates,
            stream_timeouts: None,
        })]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Caps confirm, which clamps both timeouts and tests the report flag against 1
#[rstest]
#[case::within_bounds(
    [0x10, 0x27, 0, 0, 0x88, 0x13, 0, 0, 1, 0, 0, 0],
    Some(StreamTimeouts { initial_timeout_ms: 10_000, disconnect_grace_period_ms: 5_000, report_before_disconnect: true })
)]
#[case::clamped(
    [0x60, 0xEA, 0, 0, 0x30, 0x75, 0, 0, 2, 0, 0, 0],
    Some(StreamTimeouts { initial_timeout_ms: 50_000, disconnect_grace_period_ms: 25_000, report_before_disconnect: false })
)]
#[case::zero_initial_timeout_disables(
    [0, 0, 0, 0, 0x88, 0x13, 0, 0, 1, 0, 0, 0],
    None
)]
fn version_5_timeouts_are_read_from_the_set_data(#[case] data: [u8; 12], #[case] expected: Option<StreamTimeouts>) {
    let mut harness = Harness::started();

    harness.process(&caps_confirm(5, &data));

    let [Event::CapabilitiesConfirmed(capabilities)] = harness.take_events()[..] else {
        panic!("expected one confirmation");
    };
    assert_eq!(capabilities.stream_timeouts, expected);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Caps confirm, which disables the timeouts when a version 5 set is shorter than 24 bytes
#[test]
fn version_5_set_without_timeouts_disables_them() {
    let mut harness = Harness::started();

    harness.process(&caps_confirm(5, &[0x10, 0x27, 0, 0, 0x88, 0x13, 0, 0]));

    let [Event::CapabilitiesConfirmed(capabilities)] = harness.take_events()[..] else {
        panic!("expected one confirmation");
    };
    assert_eq!(capabilities.stream_timeouts, None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Caps confirm, which accepts only an advertised version and fails a second confirmation
#[rstest]
#[case::unadvertised_version(caps_confirm(6, &[]))]
#[case::wrong_signature({ let mut pdu = caps_confirm(3, &[]); pdu[8] = b'X'; pdu })]
fn unacceptable_confirmation_is_ignored(#[case] pdu: Vec<u8>) {
    let mut harness = Harness::started();

    harness.process(&pdu);

    assert_eq!(harness.take_events(), []);
    assert_eq!(harness.client.capabilities(), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Caps confirm, which fails a second confirmation
#[test]
fn second_confirmation_is_ignored() {
    let mut harness = Harness::confirmed(2);

    harness.process(&caps_confirm(4, &[]));

    assert_eq!(harness.take_events(), []);
    assert_eq!(harness.client.capabilities().map(|caps| caps.version), Some(2));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream create
#[rstest]
#[case::no_name_byte(stream_create(STREAM_A), None)]
#[case::zero_name_length({ let mut pdu = stream_create(STREAM_A); pdu[0] = 53; pdu.push(0); pdu }, None)]
#[case::named({ let mut pdu = stream_create(STREAM_A); pdu[0] = 56; pdu.extend_from_slice(b"\x03abc"); pdu }, Some(b"abc".to_vec()))]
fn stream_create_names_its_media_channel(#[case] pdu: Vec<u8>, #[case] expected_name: Option<Vec<u8>>) {
    let decoded: DsGfxPdu = ironrdp_core::decode(&pdu).expect("decode PDU");

    let DsGfxPdu::StreamCreate(create) = decoded else {
        panic!("expected a stream create PDU");
    };
    assert_eq!(create.media_channel_name, expected_name);
    assert_eq!(create.surface_id, 1);
    assert_eq!(create.size, Size { cx: 1920, cy: 1080 });
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream create, which fails a name that runs past pduLength
#[test]
fn stream_create_name_past_pdu_length_is_rejected() {
    let mut pdu = stream_create(STREAM_A);
    pdu[0] = 55; // pduLength covers only two of the three name bytes
    pdu.extend_from_slice(b"\x03abc");

    assert!(ironrdp_core::decode::<DsGfxPdu>(&pdu).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Header
#[rstest]
#[case::below_command_minimum({ let mut pdu = stream_id_pdu(0x05, STREAM_A); pdu[0] = 23; pdu })]
#[case::longer_than_message({ let mut pdu = stream_id_pdu(0x05, STREAM_A); pdu[0] = 25; pdu })]
#[case::shorter_than_header(vec![0x08, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00])]
fn pdu_length_outside_bounds_is_rejected(#[case] pdu: Vec<u8>) {
    assert!(ironrdp_core::decode::<DsGfxPdu>(&pdu).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Header, which ignores bytes after the known fields
#[test]
fn bytes_past_the_known_fields_are_ignored() {
    let mut pdu = stream_id_pdu(0x06, STREAM_A);
    pdu[0] = 28;
    pdu.extend_from_slice(&[0xEE; 4]);

    assert_eq!(
        ironrdp_core::decode::<DsGfxPdu>(&pdu).expect("decode PDU"),
        DsGfxPdu::StreamDestroy(STREAM_A)
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect, which starts a stream only once its media channel is available
#[test]
fn stream_starts_when_its_media_channel_becomes_available() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM_A));
    harness.process(&stream_start(STREAM_A, 10, 20));
    assert_eq!(
        harness.take_events(),
        [
            Event::Announced(STREAM_A),
            Event::Present(STREAM_A, default_channel(), target(10, 20, 810, 620)),
            Event::ResizeOutput(Size { cx: 800, cy: 600 }),
        ]
    );

    harness.client.media_channel_available(b"applicationsharing-video");

    assert_eq!(harness.take_events(), [Event::Start(STREAM_A)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Media channel availability, which remembers a channel no stream names yet
#[test]
fn media_channel_available_before_the_stream_starts_it_at_stream_start() {
    let mut harness = Harness::confirmed(2);
    harness.client.media_channel_available(b"applicationsharing-video");
    harness.process(&stream_create(STREAM_A));
    harness.take_events();

    harness.process(&stream_start(STREAM_A, 0, 0));

    assert_eq!(
        harness.take_events(),
        [
            Event::Present(STREAM_A, default_channel(), target(0, 0, 800, 600)),
            Event::Start(STREAM_A),
            Event::ResizeOutput(Size { cx: 800, cy: 600 }),
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Media channel availability, which marks a stream that has not started yet without starting it
#[test]
fn media_channel_available_after_stream_create_waits_for_stream_start() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM_A));
    harness.client.media_channel_available(b"applicationsharing-video");
    assert_eq!(harness.take_events(), [Event::Announced(STREAM_A)]);

    harness.process(&stream_start(STREAM_A, 0, 0));

    assert!(harness.take_events().contains(&Event::Start(STREAM_A)));
}

// oracle: reference crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Media channel availability, where this crate marks the first stream on the channel not yet marked (this client's choice for streams sharing a channel)
#[test]
fn each_report_of_a_shared_media_channel_starts_one_more_stream() {
    let mut harness = Harness::confirmed(2);
    for stream_id in [STREAM_A, STREAM_B] {
        harness.process(&stream_create(stream_id));
        harness.process(&stream_start(stream_id, 0, 0));
    }
    harness.take_events();

    harness.client.media_channel_available(b"applicationsharing-video");
    harness.client.media_channel_available(b"applicationsharing-video");

    assert_eq!(harness.take_events(), [Event::Start(STREAM_A), Event::Start(STREAM_B)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Virtual desktop update, which holds stream starts and output sizing until it arrives with multi-monitor support
#[test]
fn multi_monitor_stream_waits_for_the_virtual_desktop_update() {
    let mut harness = Harness::confirmed(3);
    harness.client.media_channel_available(b"applicationsharing-video");
    harness.process(&stream_create(STREAM_A));
    harness.process(&stream_start(STREAM_A, 100, 50));
    assert_eq!(
        harness.take_events(),
        [
            Event::Announced(STREAM_A),
            Event::Present(STREAM_A, default_channel(), target(100, 50, 900, 650)),
        ]
    );

    harness.process(&virtual_desktop_update(-1920, 0, 3840, 1080));

    assert_eq!(
        harness.take_events(),
        [
            Event::ResizeOutput(Size { cx: 3840, cy: 1080 }),
            Event::Move(STREAM_A, target(2020, 50, 2820, 650)),
            Event::Start(STREAM_A),
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect, which subtracts the last virtual desktop origin
#[test]
fn stream_start_target_is_relative_to_the_virtual_desktop() {
    let mut harness = Harness::confirmed(3);
    harness.process(&virtual_desktop_update(-1920, -100, 3840, 1180));
    harness.process(&stream_create(STREAM_A));
    harness.take_events();

    harness.process(&stream_start(STREAM_A, -1920, 0));

    assert_eq!(
        harness.take_events(),
        [Event::Present(STREAM_A, default_channel(), target(0, 100, 800, 700))]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect, which only records the position until the next virtual desktop update
#[test]
fn update_rect_moves_the_stream_at_the_next_virtual_desktop_update() {
    let mut harness = Harness::confirmed(4);
    harness.process(&virtual_desktop_update(0, 0, 1920, 1080));
    harness.process(&stream_create(STREAM_A));
    harness.process(&stream_start(STREAM_A, 0, 0));
    harness.take_events();

    harness.process(&stream_geometry(0x08, STREAM_A, 300, 200));
    assert_eq!(harness.take_events(), []);
    harness.process(&virtual_desktop_update(0, 0, 1920, 1080));

    assert_eq!(
        harness.take_events(),
        [
            Event::ResizeOutput(Size { cx: 1920, cy: 1080 }),
            Event::Move(STREAM_A, target(300, 200, 1100, 800)),
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream start and update rect, which moves an existing stream instead of creating it again
#[test]
fn second_stream_start_moves_the_stream() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM_A));
    harness.process(&stream_start(STREAM_A, 0, 0));
    harness.take_events();

    harness.process(&stream_start(STREAM_A, 5, 5));

    assert_eq!(
        harness.take_events(),
        [
            Event::Move(STREAM_A, target(5, 5, 805, 605)),
            Event::ResizeOutput(Size { cx: 800, cy: 600 }),
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream create and §Stream start and update rect, which fail a known stream create and an unknown stream start
#[rstest]
#[case::duplicate_create(stream_create(STREAM_A))]
#[case::unknown_start(stream_start(STREAM_B, 0, 0))]
#[case::unknown_update_rect(stream_geometry(0x08, STREAM_B, 0, 0))]
#[case::unknown_stop(stream_id_pdu(0x05, STREAM_B))]
#[case::unknown_destroy(stream_id_pdu(0x06, STREAM_B))]
fn pdu_for_the_wrong_stream_state_is_ignored(#[case] pdu: Vec<u8>) {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM_A));
    harness.take_events();

    harness.process(&pdu);

    assert_eq!(harness.take_events(), []);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DsGfx channel, Stream stop and stream destroy
#[test]
fn stop_keeps_the_stream_and_destroy_forgets_it() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM_A));
    harness.take_events();

    harness.process(&stream_id_pdu(0x05, STREAM_A));
    harness.process(&stream_start(STREAM_A, 0, 0));
    harness.process(&stream_id_pdu(0x06, STREAM_A));
    harness.process(&stream_start(STREAM_A, 0, 0));

    assert_eq!(
        harness.take_events(),
        [
            Event::Stop(STREAM_A),
            Event::Present(STREAM_A, default_channel(), target(0, 0, 800, 600)),
            Event::ResizeOutput(Size { cx: 800, cy: 600 }),
            Event::Destroy(STREAM_A),
        ]
    );
}

// oracle: mutant closing the channel keeps the streams the server announced
#[test]
fn closing_the_channel_destroys_every_stream() {
    let mut harness = Harness::confirmed(2);
    harness.process(&stream_create(STREAM_A));
    harness.process(&stream_create(STREAM_B));
    harness.take_events();

    harness.client.close(CHANNEL_ID);

    assert_eq!(
        harness.take_events(),
        [Event::Destroy(STREAM_A), Event::Destroy(STREAM_B)]
    );
}

fn any_size() -> impl Strategy<Value = Size> {
    (any::<u32>(), any::<u32>()).prop_map(|(cx, cy)| Size { cx, cy })
}

fn any_rect() -> impl Strategy<Value = Rect> {
    (any::<i32>(), any::<i32>(), any_size()).prop_map(|(x, y, size)| Rect {
        origin: Point { x, y },
        size,
    })
}

fn any_stream_id() -> impl Strategy<Value = StreamId> {
    any::<[u8; 16]>().prop_map(StreamId)
}

fn any_capability_set() -> impl Strategy<Value = CapabilitySet> {
    (any::<u32>(), proptest::collection::vec(any::<u8>(), 0..32))
        .prop_map(|(version, data)| CapabilitySet { version, data })
}

fn any_pdu() -> impl Strategy<Value = DsGfxPdu> {
    prop_oneof![
        proptest::collection::vec(any_capability_set(), 0..6)
            .prop_map(|capability_sets| DsGfxPdu::CapsAdvertise(CapsAdvertisePdu { capability_sets })),
        any_capability_set().prop_map(|capability_set| DsGfxPdu::CapsConfirm(CapsConfirmPdu { capability_set })),
        (
            any_stream_id(),
            any::<u32>(),
            any_size(),
            any_rect(),
            proptest::option::of(proptest::collection::vec(any::<u8>(), 1..=255)),
        )
            .prop_map(|(stream_id, surface_id, size, rect, media_channel_name)| {
                DsGfxPdu::StreamCreate(StreamCreatePdu {
                    stream_id,
                    surface_id,
                    size,
                    rect,
                    media_channel_name,
                })
            }),
        (any_stream_id(), any_size(), any_rect())
            .prop_map(|(stream_id, size, rect)| DsGfxPdu::StreamStart(StreamStartPdu { stream_id, size, rect })),
        (any_stream_id(), any_size(), any_rect())
            .prop_map(|(stream_id, size, rect)| DsGfxPdu::UpdateRect(UpdateRectPdu { stream_id, size, rect })),
        any_stream_id().prop_map(DsGfxPdu::StreamStop),
        any_stream_id().prop_map(DsGfxPdu::StreamDestroy),
        any_rect().prop_map(|rect| DsGfxPdu::VirtualDesktopUpdate(VirtualDesktopUpdatePdu { rect })),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn pdu_round_trips_through_encode_and_decode(pdu in any_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<DsGfxPdu>(&bytes).expect("decode PDU"), pdu);
    }
}

// oracle: spec STYLE.md §Choosing an error kind, where a decode error carries the cursor position past the field that
// failed, here inside the capability set that follows the eight-byte header
#[rstest]
#[case::signature(*b"CAPX", 12, "signature", 4)]
#[case::length(*b"CAPS", 40, "length", 12)]
fn malformed_capability_set_reports_the_failing_offset(
    #[case] signature: [u8; 4],
    #[case] set_length: u8,
    #[case] expected_field: &str,
    #[case] expected_offset: usize,
) {
    let mut pdu = caps_confirm(2, &[]);
    pdu[8..12].copy_from_slice(&signature);
    pdu[16] = set_length;

    let error = ironrdp_core::decode::<DsGfxPdu>(&pdu).expect_err("malformed capability set");

    match error.kind() {
        ironrdp_core::DecodeErrorKind::InvalidField { field, offset, .. } => {
            assert_eq!((*field, *offset), (expected_field, Some(expected_offset)));
        }
        other => panic!("unexpected error kind {other:?}"),
    }
}
