//! The client's geometry tracking channel ([MS-RDPEGT]), which every channel drawing over session windows shares, and
//! the placement it gives Teams video elements.
//!
//! [MS-RDPEGT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegt/

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStage, ActiveStageBuilder};
use ironrdp_client::__test_attach_geometry;
use ironrdp_client::teams::{ElementGeometry, SessionRect, VideoGeometry};
use ironrdp_core::encode_vec;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_dvc::pdu::{ClosePdu, CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::mcs::SendDataIndication;
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_pdu::x224::X224;
use ironrdp_rdpegt::{GeometryEvent, GeometryObserver};
use ironrdp_svc::StaticChannelSet;

const USER_CHANNEL: u16 = 1002;
const DRDYNVC: u16 = 1004;

/// The mapping of the specification examples.
const MAPPING_ID: u64 = 0x8000_7ABA_0004_0222;

/// MS-RDPEGT 4.1, followed by its reserved byte.
const UPDATE: &str = "78000000 01000000 22020400 BA7A0080 01000000 00000000 E2010300 00000000 \
                      10000000 8A000000 F0010000 7E010000 23010000 72000000 78040000 CA020000 \
                      02000000 30000000 20000000 01000000 01000000 00000000 00000000 00000000 \
                      E0010000 F4000000 00000000 00000000 E0010000 F4000000 00";

/// MS-RDPEGT 4.2, followed by its reserved byte.
const CLEAR: &str = "48000000 01000000 22020400 BA7A0080 02000000 00000000 00000000 00000000 \
                     00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 \
                     00000000 00000000 00";

fn bytes(fixture: &str) -> Vec<u8> {
    let digits: Vec<u8> = fixture.bytes().filter(u8::is_ascii_hexdigit).collect();
    digits
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).expect("ASCII digits"), 16).expect("hex digits"))
        .collect()
}

/// A stage whose DRDYNVC client carries the geometry tracking channel as a session with Teams WebRTC redirection
/// registers it.
fn stage(tracked: &VideoGeometry, observers: Vec<GeometryObserver>) -> ActiveStage {
    let drdynvc = __test_attach_geometry(DrdynvcClient::new(), Some(tracked.clone()), observers);
    let mut channels = StaticChannelSet::new();
    channels.insert(drdynvc);
    channels.attach_channel_id(core::any::TypeId::of::<DrdynvcClient>(), DRDYNVC);
    ActiveStageBuilder {
        static_channels: channels,
        user_channel_id: USER_CHANNEL,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build()
}

fn server_sends(stage: &mut ActiveStage, pdu: DrdynvcServerPdu) {
    let pdu = encode_vec(&pdu).expect("encode DRDYNVC PDU");
    let mut data = encode_vec(&ChannelPduHeader {
        length: u32::try_from(pdu.len()).expect("fits"),
        flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
    })
    .expect("encode channel header");
    data.extend_from_slice(&pdu);
    let frame = encode_vec(&X224(SendDataIndication {
        initiator_id: USER_CHANNEL,
        channel_id: DRDYNVC,
        user_data: Cow::Owned(data),
    }))
    .expect("encode X224");
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 8, 8);
    stage
        .process(&mut image, Action::X224, &frame, None)
        .expect("process DRDYNVC PDU");
}

fn open(stage: &mut ActiveStage, channel_id: u32) {
    server_sends(
        stage,
        DrdynvcServerPdu::Create(CreateRequestPdu::new(
            channel_id,
            ironrdp_rdpegt::CHANNEL_NAME.to_owned(),
        )),
    );
}

fn send(stage: &mut ActiveStage, channel_id: u32, packet: Vec<u8>) {
    server_sends(
        stage,
        DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(channel_id, packet))),
    );
}

/// Each change an observer saw, as its mapping ID and whether the mapping has geometry.
type Recorded = Arc<Mutex<Vec<(u64, bool)>>>;

/// An observer recording each change it sees.
fn recorder() -> (Recorded, GeometryObserver) {
    let events: Recorded = Arc::default();
    let recorded = Arc::clone(&events);
    let observer: GeometryObserver = Box::new(move |event| {
        recorded.lock().unwrap().push(match event {
            GeometryEvent::Updated { mapping_id, .. } => (mapping_id, true),
            GeometryEvent::Cleared { mapping_id } => (mapping_id, false),
        });
    });
    (events, observer)
}

// oracle: spec MS-RDPEGT §4.1 (the tracked rectangle 16, 138 to 496, 382 relative to the top-level rectangle at 291, 114 is 307, 252 to 787, 496 on the virtual desktop, and the region covers all of it)
#[test]
fn teams_elements_take_the_mapping_rectangle_on_the_virtual_desktop() {
    let tracked = VideoGeometry::new();
    let mut stage = stage(&tracked, Vec::new());
    open(&mut stage, 5);

    send(&mut stage, 5, bytes(UPDATE));

    let whole = SessionRect::new(307, 252, 787, 496);
    assert_eq!(
        tracked.get(MAPPING_ID),
        Some(ElementGeometry {
            rect: whole,
            visible: vec![whole],
        })
    );
}

// oracle: spec MS-RDPEGT §2.2.1.1 (the region rectangles are relative to the tracked rectangle, and only their parts inside it are visible)
#[test]
fn teams_elements_show_only_the_visible_parts_of_the_mapping() {
    let tracked = VideoGeometry::new();
    let mut stage = stage(&tracked, Vec::new());
    open(&mut stage, 5);
    let mut packet = bytes(UPDATE);
    // The region of MS-RDPEGT 4.1 with two rectangles instead of one: 0, 0 to 100, 50 and 400, 200 to 600, 300,
    // the second reaching past the 480 by 244 tracked rectangle.
    packet[0] = 0x88; // cbGeometryData: 16 more bytes
    packet[68] = 0x40; // cbGeometryBuffer: two rectangles
    packet[80] = 0x02; // nCount
    // rcBound: 0, 0 to 600, 300, which bounds both rectangles.
    let bound = [0i32, 0, 600, 300].iter().flat_map(|value| value.to_le_bytes());
    packet.splice(88..104, bound);
    let rectangles: [[i32; 4]; 2] = [[0, 0, 100, 50], [400, 200, 600, 300]];
    let region = rectangles.iter().flatten().flat_map(|value| value.to_le_bytes());
    packet.splice(104..120, region);

    send(&mut stage, 5, packet);

    let geometry = tracked.get(MAPPING_ID).expect("the mapping has geometry");
    assert_eq!(geometry.rect, SessionRect::new(307, 252, 787, 496));
    assert_eq!(
        geometry.visible,
        [
            SessionRect::new(307, 252, 407, 302),
            SessionRect::new(707, 452, 787, 496)
        ]
    );
}

// oracle: spec MS-RDPEGT §4.2 (a GEOMETRY_CLEAR packet deletes the mapping)
#[test]
fn a_cleared_mapping_unplaces_its_teams_elements() {
    let tracked = VideoGeometry::new();
    let mut stage = stage(&tracked, Vec::new());
    open(&mut stage, 5);
    send(&mut stage, 5, bytes(UPDATE));

    send(&mut stage, 5, bytes(CLEAR));

    assert_eq!(tracked.get(MAPPING_ID), None);
}

// oracle: mutant a subscriber starved because the channel serves only one of them, or only its first opening
#[test]
fn every_subscriber_follows_every_opening_of_the_channel() {
    let tracked = VideoGeometry::new();
    let (first, first_observer) = recorder();
    let (second, second_observer) = recorder();
    let mut stage = stage(&tracked, vec![first_observer, second_observer]);

    open(&mut stage, 5);
    send(&mut stage, 5, bytes(UPDATE));
    server_sends(&mut stage, DrdynvcServerPdu::Close(ClosePdu::new(5)));
    open(&mut stage, 6);
    send(&mut stage, 6, bytes(UPDATE));

    assert!(tracked.get(MAPPING_ID).is_some());
    send(&mut stage, 6, bytes(CLEAR));
    assert_eq!(tracked.get(MAPPING_ID), None);
    // Closing the channel clears its mappings.
    let expected = [
        (MAPPING_ID, true),
        (MAPPING_ID, false),
        (MAPPING_ID, true),
        (MAPPING_ID, false),
    ];
    assert_eq!(*first.lock().unwrap(), expected);
    assert_eq!(*second.lock().unwrap(), expected);
}
