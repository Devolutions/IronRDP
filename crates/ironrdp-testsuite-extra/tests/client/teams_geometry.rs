//! The geometry tracking channel of a session with Teams WebRTC redirection, which other channels observe as well.

use std::sync::{Arc, Mutex};

use ironrdp_client::__test_attach_geometry;
use ironrdp_client::teams::{ElementGeometry, SessionRect, VideoGeometry};
use ironrdp_core::encode_vec;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_dvc::pdu::{
    CapabilitiesRequestPdu, CapsVersion, CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu,
};
use ironrdp_rdpegt::{GeometryEvent, GeometryObserver, GeometryRect, MappedGeometry, MappedGeometryPacket};
use ironrdp_svc::SvcProcessor as _;

const CHANNEL_ID: u32 = 5;
const MAPPING_ID: u64 = 77;

/// An observer recording the mapping IDs of the updates it sees.
fn recording_observer() -> (GeometryObserver, Arc<Mutex<Vec<u64>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let observer: GeometryObserver = Box::new(move |event| {
        if let GeometryEvent::Updated { mapping_id, .. } = event {
            recorded.lock().unwrap().push(mapping_id);
        }
    });
    (observer, seen)
}

fn server_sends(client: &mut DrdynvcClient, pdu: DrdynvcServerPdu) {
    client
        .process(&encode_vec(&pdu).expect("encode DRDYNVC PDU"))
        .expect("process DRDYNVC PDU");
}

// oracle: mutant every geometry subscriber but the last starved, or a mapping update not reaching the tracked video geometry
#[test]
fn every_subscriber_sees_the_mappings_of_one_geometry_channel() {
    let tracked = VideoGeometry::new();
    let (first, first_seen) = recording_observer();
    let (second, second_seen) = recording_observer();
    let mut client = __test_attach_geometry(DrdynvcClient::new(), Some(tracked.clone()), vec![first, second]);
    let rect = GeometryRect {
        left: 10,
        top: 20,
        right: 330,
        bottom: 200,
    };
    let packet = MappedGeometryPacket {
        version: 1,
        mapping_id: MAPPING_ID,
        geometry: Some(MappedGeometry {
            top_level_id: 0,
            rect,
            top_level_rect: GeometryRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            region: None,
        }),
    };

    server_sends(
        &mut client,
        DrdynvcServerPdu::Capabilities(CapabilitiesRequestPdu::new(CapsVersion::V3, None)),
    );
    server_sends(
        &mut client,
        DrdynvcServerPdu::Create(CreateRequestPdu::new(
            CHANNEL_ID,
            ironrdp_rdpegt::CHANNEL_NAME.to_owned(),
        )),
    );
    server_sends(
        &mut client,
        DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            CHANNEL_ID,
            encode_vec(&packet).expect("encode geometry packet"),
        ))),
    );

    assert_eq!(*first_seen.lock().unwrap(), [MAPPING_ID]);
    assert_eq!(*second_seen.lock().unwrap(), [MAPPING_ID]);
    let placed = SessionRect::new(10, 20, 330, 200);
    assert_eq!(
        tracked.get(MAPPING_ID),
        Some(ElementGeometry {
            rect: placed,
            visible: vec![placed],
        })
    );
}
