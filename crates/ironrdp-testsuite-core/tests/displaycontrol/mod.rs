use std::sync::{Arc, Mutex};

use ironrdp_core::decode;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu;
use ironrdp_displaycontrol::server::DisplayControlServer;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_testsuite_core::encode_decode_test;

encode_decode_test! {
    capabilities: pdu::DisplayControlPdu::Caps(pdu::DisplayControlCapabilities::new(
        3, 1920, 1080
    ).unwrap()),
    [
        // Header
        0x05, 0x00, 0x00, 0x00,
        0x14, 0x00, 0x00, 0x00,
        // Payload
        0x03, 0x00, 0x00, 0x00,
        0x80, 0x07, 0x00, 0x00,
        0x38, 0x04, 0x00, 0x00,
    ];

    layout: pdu::DisplayControlPdu::MonitorLayout(pdu::DisplayControlMonitorLayout::new(
        &[
            pdu::MonitorLayoutEntry::new_primary(1920, 1080).unwrap()
                .with_orientation(pdu::MonitorOrientation::LandscapeFlipped)
                .with_physical_dimensions(1000, 500).unwrap()
                .with_position(0, 0).unwrap()
                .with_device_scale_factor(pdu::DeviceScaleFactor::Scale140Percent)
                .with_desktop_scale_factor(150).unwrap(),
            pdu::MonitorLayoutEntry::new_secondary(1024, 768).unwrap()
                .with_orientation(pdu::MonitorOrientation::Portrait)
                .with_physical_dimensions(500, 500).unwrap()
                .with_position(-1024, 0).unwrap()
                .with_device_scale_factor(pdu::DeviceScaleFactor::Scale100Percent)
                .with_desktop_scale_factor(100).unwrap()
        ]
    ).unwrap()),
    [
        // Header
        0x02, 0x00, 0x00, 0x00,
        0x60, 0x00, 0x00, 0x00,
        // Payload
        0x28, 0x00, 0x00, 0x00,
        0x02, 0x00, 0x00, 0x00,

        // Monitor 1
        0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x80, 0x07, 0x00, 0x00,
        0x38, 0x04, 0x00, 0x00,
        0xE8, 0x03, 0x00, 0x00,
        0xF4, 0x01, 0x00, 0x00,
        0xB4, 0x00, 0x00, 0x00,
        0x96, 0x00, 0x00, 0x00,
        0x8C, 0x00, 0x00, 0x00,

        // Monitor 2
        0x00, 0x00, 0x00, 0x00,
        0x00, 0xFC, 0xFF, 0xFF,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x04, 0x00, 0x00,
        0x00, 0x03, 0x00, 0x00,
        0xF4, 0x01, 0x00, 0x00,
        0xF4, 0x01, 0x00, 0x00,
        0x5A, 0x00, 0x00, 0x00,
        0x64, 0x00, 0x00, 0x00,
        0x64, 0x00, 0x00, 0x00,
    ];
}

#[test]
fn invalid_caps() {
    pdu::DisplayControlCapabilities::new(2000, 100, 100).expect_err("more than 1024 monitors should not be allowed");

    pdu::DisplayControlCapabilities::new(100, 32 * 1024, 100)
        .expect_err("resolution more than 8k should not be a valid value");
}

#[test]
fn monitor_layout_entry_odd_dimensions_adjustment() {
    let odd_value = 1023;
    let entry = pdu::MonitorLayoutEntry::new_primary(odd_value, odd_value).expect("valid entry should be created");
    let (width, height) = entry.dimensions();
    assert_eq!(width, odd_value - 1);
    assert_eq!(height, odd_value);
}

#[test]
fn invalid_monitor_layout_entry() {
    pdu::MonitorLayoutEntry::new_primary(32 * 1024, 32 * 1024)
        .expect_err("resolution more than 8k should not be allowed");

    pdu::MonitorLayoutEntry::new_primary(1024, 1024)
        .unwrap()
        .with_position(-1, 1)
        .expect_err("primary monitor should always have (0, 0) position");

    pdu::MonitorLayoutEntry::new_primary(1024, 1024)
        .unwrap()
        .with_position(-1, 1)
        .expect_err("primary monitor should always have (0, 0) position");

    pdu::MonitorLayoutEntry::new_primary(1024, 1024)
        .unwrap()
        .with_desktop_scale_factor(999)
        .expect_err("invalid desktop factor should be rejected");

    pdu::MonitorLayoutEntry::new_primary(1024, 1024)
        .unwrap()
        .with_physical_dimensions(1, 9999)
        .expect_err("invalid physical dimensions should be rejected");
}

#[test]
fn only_non_optional_layout_fields_required_to_be_valid() {
    let encoded = [
        0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x80, 0x07, 0x00, 0x00, 0x38, 0x04,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00,
    ];

    let decoded = decode::<pdu::MonitorLayoutEntry>(&encoded).unwrap();

    assert!(decoded.desktop_scale_factor().is_none());
    assert!(decoded.device_scale_factor().is_none());
    assert!(decoded.orientation().is_none());
    assert!(decoded.physical_dimensions().is_none());
    assert!(decoded.position().is_none())
}

fn primary(width: u32, height: u32) -> pdu::MonitorLayoutEntry {
    pdu::MonitorLayoutEntry::new_primary(width, height).unwrap()
}

fn secondary(width: u32, height: u32, left: i32, top: i32) -> pdu::MonitorLayoutEntry {
    pdu::MonitorLayoutEntry::new_secondary(width, height)
        .unwrap()
        .with_position(left, top)
        .unwrap()
}

#[test]
fn monitor_layout_rejects_overlapping_monitors() {
    pdu::DisplayControlMonitorLayout::new(&[primary(1920, 1080), secondary(1920, 1080, 1919, 0)])
        .expect_err("monitors sharing a column of pixels overlap");
    pdu::DisplayControlMonitorLayout::new(&[
        primary(1920, 1080),
        pdu::MonitorLayoutEntry::new_secondary(800, 600).unwrap(),
    ])
    .expect_err("a secondary monitor left at the origin overlaps the primary");
}

#[test]
fn monitor_layout_requires_adjacent_monitors() {
    pdu::DisplayControlMonitorLayout::new(&[primary(1920, 1080), secondary(1920, 1080, 1922, 0)])
        .expect_err("a monitor separated by a gap is not adjacent");

    // Monitors touching on an edge, or only at a corner, are adjacent per MS-RDPEDISP 3.1.5.2.
    pdu::DisplayControlMonitorLayout::new(&[
        primary(1920, 1080),
        secondary(1920, 1080, -1920, 0),
        secondary(1080, 1920, 1920, -1920),
        secondary(1280, 1024, 0, 1080),
    ])
    .expect("edge- and corner-adjacent monitors form a valid layout");
}

#[test]
fn monitor_layout_desktop_size() {
    let layout =
        pdu::DisplayControlMonitorLayout::new(&[primary(1920, 1080), secondary(1080, 1920, 1920, -420)]).unwrap();
    assert_eq!(layout.desktop_size(), (3000, 1920));
}

#[test]
fn monitor_layout_fit_drops_monitors_beyond_the_server_maximum() {
    let layout = pdu::DisplayControlMonitorLayout::new(&[
        secondary(1920, 1080, -1920, 0),
        primary(1920, 1080),
        secondary(1920, 1080, 1920, 0),
    ])
    .unwrap();

    let fitted = layout
        .fit_to_capabilities(&pdu::DisplayControlCapabilities::new(2, 3840, 2400).unwrap())
        .unwrap();
    let monitors = fitted.monitors();
    assert_eq!(monitors.len(), 2);
    assert_eq!(monitors[0].position(), Some((-1920, 0)));
    assert!(monitors[1].is_primary());

    let fitted = layout
        .fit_to_capabilities(&pdu::DisplayControlCapabilities::new(1, 3840, 2400).unwrap())
        .unwrap();
    assert_eq!(fitted.monitors().len(), 1);
    assert!(fitted.monitors()[0].is_primary());

    layout
        .fit_to_capabilities(&pdu::DisplayControlCapabilities::new(0, 3840, 2400).unwrap())
        .expect_err("a server accepting no monitor cannot receive a layout");

    let unchanged = layout
        .fit_to_capabilities(&pdu::DisplayControlCapabilities::new(16, 3840, 2400).unwrap())
        .unwrap();
    assert_eq!(unchanged, layout);
}

#[test]
fn monitor_layout_fit_keeps_the_reduced_layout_connected() {
    // The first secondary monitor listed only touches the second one, which bridges it to the primary.
    let layout = pdu::DisplayControlMonitorLayout::new(&[
        primary(1920, 1080),
        secondary(1920, 1080, 3840, 0),
        secondary(1920, 1080, 1920, 0),
    ])
    .unwrap();

    let fitted = layout
        .fit_to_capabilities(&pdu::DisplayControlCapabilities::new(2, 3840, 2400).unwrap())
        .unwrap();
    let monitors = fitted.monitors();
    assert_eq!(monitors.len(), 2);
    assert!(monitors[0].is_primary());
    assert_eq!(monitors[1].position(), Some((1920, 0)));
}

#[test]
fn monitor_layout_fit_scales_a_single_monitor_down_to_the_maximum_area() {
    let layout = pdu::DisplayControlMonitorLayout::new_single_primary_monitor(7680, 4320, Some(200), None).unwrap();
    let capabilities = pdu::DisplayControlCapabilities::new(1, 3840, 2400).unwrap();

    let fitted = layout.fit_to_capabilities(&capabilities).unwrap();
    let [monitor] = fitted.monitors() else {
        panic!("expected a single monitor");
    };
    let (width, height) = monitor.dimensions();
    assert!(u64::from(width) * u64::from(height) <= capabilities.max_monitor_area());
    assert_eq!(width % 2, 0);
    // The 16:9 aspect ratio is preserved, give or take rounding.
    assert_eq!((width, height), (4046, 2276));
    assert_eq!(monitor.desktop_scale_factor(), Some(200));

    pdu::DisplayControlMonitorLayout::new_single_primary_monitor(1024, 768, None, None)
        .unwrap()
        .fit_to_capabilities(&pdu::DisplayControlCapabilities::new(1, 100, 100).unwrap())
        .expect_err("the minimum monitor size exceeds a 100x100 maximum area");
}

#[test]
fn monitor_layout_fit_rejects_multiple_monitors_beyond_the_maximum_area() {
    let layout = pdu::DisplayControlMonitorLayout::new(&[primary(3840, 2160), secondary(3840, 2160, 3840, 0)]).unwrap();

    layout
        .fit_to_capabilities(&pdu::DisplayControlCapabilities::new(2, 1920, 1080).unwrap())
        .expect_err("shrinking several monitors would move them relative to each other");
}

#[test]
fn single_primary_monitor_derives_orientation_and_clamps_scale() {
    let layout = pdu::DisplayControlMonitorLayout::new_single_primary_monitor(1024, 1024, Some(50), None).unwrap();
    let monitor = &layout.monitors()[0];
    assert_eq!(monitor.orientation(), Some(pdu::MonitorOrientation::Landscape));
    assert_eq!(monitor.desktop_scale_factor(), Some(100));
    assert_eq!(
        monitor.device_scale_factor(),
        Some(pdu::DeviceScaleFactor::Scale100Percent)
    );

    let layout = pdu::DisplayControlMonitorLayout::new_single_primary_monitor(1080, 1920, Some(150), None).unwrap();
    let monitor = &layout.monitors()[0];
    assert_eq!(monitor.orientation(), Some(pdu::MonitorOrientation::Portrait));
    assert_eq!(monitor.desktop_scale_factor(), Some(150));
    assert_eq!(
        monitor.device_scale_factor(),
        Some(pdu::DeviceScaleFactor::Scale140Percent)
    );

    let layout = pdu::DisplayControlMonitorLayout::new_single_primary_monitor(1920, 1080, Some(900), None).unwrap();
    let monitor = &layout.monitors()[0];
    assert_eq!(monitor.desktop_scale_factor(), Some(500));
    assert_eq!(
        monitor.device_scale_factor(),
        Some(pdu::DeviceScaleFactor::Scale180Percent)
    );
}

#[test]
fn device_scale_factor_values() {
    assert_eq!(
        pdu::DeviceScaleFactor::from_value(140),
        Some(pdu::DeviceScaleFactor::Scale140Percent)
    );
    assert_eq!(pdu::DeviceScaleFactor::from_value(125), None);
    assert_eq!(
        pdu::DeviceScaleFactor::from_desktop_scale_factor(139),
        pdu::DeviceScaleFactor::Scale100Percent
    );
    assert_eq!(
        pdu::DeviceScaleFactor::from_desktop_scale_factor(179),
        pdu::DeviceScaleFactor::Scale140Percent
    );
    assert_eq!(
        pdu::DeviceScaleFactor::from_desktop_scale_factor(180),
        pdu::DeviceScaleFactor::Scale180Percent
    );
    assert_eq!(pdu::MonitorLayoutEntry::adjust_desktop_scale_factor(0), 100);
    assert_eq!(pdu::MonitorLayoutEntry::adjust_desktop_scale_factor(250), 250);
    assert_eq!(pdu::MonitorLayoutEntry::adjust_desktop_scale_factor(501), 500);
}

#[test]
fn client_encodes_monitor_layouts_only_after_capabilities() {
    let mut client = DisplayControlClient::new(|_caps| Ok(Vec::new()));
    let layout = pdu::DisplayControlMonitorLayout::new(&[primary(1920, 1080), secondary(1920, 1080, 1920, 0)]).unwrap();

    client
        .encode_monitor_layout(1, &layout)
        .expect_err("the server capabilities bound every layout");

    let caps = ironrdp_core::encode_vec(&pdu::DisplayControlPdu::Caps(
        pdu::DisplayControlCapabilities::new(2, 3840, 2400).unwrap(),
    ))
    .unwrap();
    client.process(1, &caps).unwrap();
    assert_eq!(client.capabilities().map(|caps| caps.max_num_monitors()), Some(2));
    assert!(!client.encode_monitor_layout(1, &layout).unwrap().is_empty());
}

#[test]
fn client_process_decodes_headered_caps() {
    let received = Arc::new(Mutex::new(None));
    let received_clone = Arc::clone(&received);
    let mut client = DisplayControlClient::new(move |caps| {
        *received_clone.lock().unwrap() = Some(caps);
        Ok(Vec::new())
    });

    // DISPLAYCONTROL_HEADER (Type + Length) followed by the DISPLAYCONTROL_CAPS_PDU body,
    // per MS-RDPEDISP 2.2.2.1 -- the same bytes as the `capabilities` case above.
    let headered_caps = [
        // Header
        0x05, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, // Payload
        0x03, 0x00, 0x00, 0x00, 0x80, 0x07, 0x00, 0x00, 0x38, 0x04, 0x00, 0x00,
    ];

    assert!(!client.ready());
    client
        .process(0, &headered_caps)
        .expect("headered caps PDU should be accepted");
    assert!(client.ready());
    assert_eq!(
        received.lock().unwrap().as_ref(),
        Some(&pdu::DisplayControlCapabilities::new(3, 1920, 1080).unwrap())
    );
}

#[test]
fn client_process_rejects_monitor_layout_from_server() {
    let mut client = DisplayControlClient::new(|_caps| Ok(Vec::new()));

    // A DISPLAYCONTROL_MONITOR_LAYOUT_PDU is a client-to-server message; the server should
    // never send one, and process() must reject it rather than silently accepting it as caps.
    let layout = [
        // Header
        0x02, 0x00, 0x00, 0x00, 0x60, 0x00, 0x00, 0x00, // Payload
        0x28, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, // Monitor 1
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x07, 0x00, 0x00, 0x38, 0x04,
        0x00, 0x00, 0xE8, 0x03, 0x00, 0x00, 0xF4, 0x01, 0x00, 0x00, 0xB4, 0x00, 0x00, 0x00, 0x96, 0x00, 0x00, 0x00,
        0x8C, 0x00, 0x00, 0x00, // Monitor 2
        0x00, 0x00, 0x00, 0x00, 0x0C, 0xFE, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x03,
        0x00, 0x00, 0xF4, 0x01, 0x00, 0x00, 0xF4, 0x01, 0x00, 0x00, 0x5A, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00,
        0x64, 0x00, 0x00, 0x00,
    ];

    assert!(
        client.process(0, &layout).is_err(),
        "a MONITOR_LAYOUT_PDU from the server should be rejected"
    );
    assert!(!client.ready());
}

#[test]
fn client_process_rejects_caps_with_mismatched_length() {
    let mut client = DisplayControlClient::new(|_caps| Ok(Vec::new()));

    let mismatched_length = [
        // Header: Type = Caps, Length = 0xffff_ffff
        0x05, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, // Payload
        0x03, 0x00, 0x00, 0x00, 0x80, 0x07, 0x00, 0x00, 0x38, 0x04, 0x00, 0x00,
    ];

    assert!(
        client.process(0, &mismatched_length).is_err(),
        "a Length that doesn't match the actual payload size should be rejected"
    );
    assert!(!client.ready());
}

#[test]
fn client_process_rejects_trailing_bytes_after_caps() {
    let mut client = DisplayControlClient::new(|_caps| Ok(Vec::new()));

    let trailing_bytes = [
        // Header: Type = Caps, Length = 24 (matches the 16-byte payload below)
        0x05, 0x00, 0x00, 0x00, 0x18, 0x00, 0x00, 0x00, // Payload: valid 12-byte caps body
        0x03, 0x00, 0x00, 0x00, 0x80, 0x07, 0x00, 0x00, 0x38, 0x04, 0x00, 0x00, // + 4 trailing bytes
        0xAA, 0xAA, 0xAA, 0xAA,
    ];

    assert!(
        client.process(0, &trailing_bytes).is_err(),
        "bytes left over after decoding the caps body should be rejected"
    );
    assert!(!client.ready());
}

/// Decode a `DvcMessage` produced by `DisplayControlServer::start()` back into the
/// `DisplayControlPdu` it encodes, the same round trip a real client would perform.
fn decode_dvc(msg: &ironrdp_dvc::DvcMessage) -> pdu::DisplayControlPdu {
    let bytes = ironrdp_core::encode_vec(msg.as_ref()).expect("encode dvc message");
    decode(&bytes).expect("decode dvc message")
}

// oracle: the single_monitor() documentation, one 3840x2400 monitor, in the MS-RDPEDISP §2.2.2.1 wire format.
#[test]
fn single_monitor_capabilities_encode_one_4k_area_monitor() {
    let encoded = ironrdp_core::encode_vec(&pdu::DisplayControlPdu::Caps(
        pdu::DisplayControlCapabilities::single_monitor(),
    ))
    .unwrap();
    #[rustfmt::skip]
    let expected = [
        // Header
        0x05, 0x00, 0x00, 0x00,
        0x14, 0x00, 0x00, 0x00,
        // MaxNumMonitors
        0x01, 0x00, 0x00, 0x00,
        // MaxMonitorAreaFactorA: 3840
        0x00, 0x0F, 0x00, 0x00,
        // MaxMonitorAreaFactorB: 2400
        0x60, 0x09, 0x00, 0x00,
    ];
    assert_eq!(encoded, expected);
}

// oracle: mutant advertising capabilities other than the ones the server was created with.
#[test]
fn server_start_encodes_the_configured_capabilities() {
    let capabilities = pdu::DisplayControlCapabilities::new(2, 3840, 2400).unwrap();
    let mut server = DisplayControlServer::new(capabilities);
    let messages = server.start(0).expect("start should succeed");
    assert_eq!(messages.len(), 1);
    match decode_dvc(&messages[0]) {
        pdu::DisplayControlPdu::Caps(caps) => assert_eq!(caps, capabilities),
        other => panic!("expected DisplayControlPdu::Caps, got {other:?}"),
    }
}

// oracle: mutant dropping, reordering or repeating received layouts.
#[test]
fn server_hands_over_each_received_layout_once_in_order() {
    let layout = |width| {
        pdu::DisplayControlMonitorLayout::new(&[pdu::MonitorLayoutEntry::new_primary(width, 768).unwrap()]).unwrap()
    };
    let encode = |layout: &pdu::DisplayControlMonitorLayout| {
        ironrdp_core::encode_vec(&pdu::DisplayControlPdu::MonitorLayout(layout.clone())).unwrap()
    };
    let mut server = DisplayControlServer::new(pdu::DisplayControlCapabilities::single_monitor());
    let (first, second) = (layout(1024), layout(1280));

    server.process(0, &encode(&first)).unwrap();
    server.process(0, &encode(&second)).unwrap();

    assert_eq!(server.take_monitor_layouts(), [first, second]);
    assert!(server.take_monitor_layouts().is_empty());
}

// oracle: mutant leaving DisplayControlServer without a 64 KiB DVC message size bound.
#[test]
fn display_control_bounds_inbound_dvc_messages() {
    let server = DisplayControlServer::new(pdu::DisplayControlCapabilities::single_monitor());
    assert_eq!(server.max_message_size(), Some(64 * 1024));
}

/// MS-RDPEDISP [2.2.2.2] DISPLAYCONTROL_MONITOR_LAYOUT_PDU is an 8-byte header, `MonitorLayoutSize` and `NumMonitors`,
/// then 40 bytes per monitor, up to the `MaxNumMonitors` the server advertises.
/// The server's bound holds a layout of the most monitors its capabilities can advertise.
///
/// [2.2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/22741217-12a0-4fb8-b5a0-df43905aaf06
// oracle: spec MS-RDPEDISP §2.2.2.2
#[test]
fn display_control_bound_holds_a_layout_of_the_most_monitors_it_can_advertise() {
    // The most monitors `DisplayControlCapabilities` accepts.
    let capabilities = pdu::DisplayControlCapabilities::new(1024, 1024, 1024).unwrap();
    let monitors: Vec<_> = (0..1024)
        .map(|index| match index {
            0 => primary(200, 200),
            _ => secondary(200, 200, index * 200, 0),
        })
        .collect();
    let layout = pdu::DisplayControlPdu::MonitorLayout(pdu::DisplayControlMonitorLayout::new(&monitors).unwrap());
    let layout = ironrdp_core::encode_vec(&layout).unwrap();
    let mut server = DisplayControlServer::new(capabilities);

    assert_eq!(layout.len(), 8 + 4 + 4 + 1024 * 40);
    assert!(layout.len() <= server.max_message_size().unwrap());
    server.process(0, &layout).unwrap();
    assert_eq!(server.take_monitor_layouts().len(), 1);
}

#[test]
fn client_reopened_by_the_server_waits_for_new_caps() {
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::pdu::{ClosePdu, CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu};
    use ironrdp_svc::SvcProcessor as _;

    // xrdp closes and reopens every channel after a Deactivation-Reactivation
    // Sequence; the reopened channel is ready only once the server sends caps again.
    let mut client =
        ironrdp_dvc::DrdynvcClient::new().with_dynamic_channel(DisplayControlClient::new(|_caps| Ok(Vec::new())));
    let create = |channel_id| {
        encode_vec(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
            channel_id,
            ironrdp_displaycontrol::CHANNEL_NAME.to_owned(),
        )))
        .expect("Create Request should encode")
    };
    // DISPLAYCONTROL_CAPS_PDU ([MS-RDPEDISP] 2.2.2.1) behind its header: Type 5, Length 20,
    // then MaxNumMonitors, MaxMonitorAreaFactorA, MaxMonitorAreaFactorB.
    let caps = |channel_id, max_num_monitors: u8| {
        let mut headered_caps = vec![
            0x05,
            0x00,
            0x00,
            0x00,
            0x14,
            0x00,
            0x00,
            0x00,
            max_num_monitors,
            0x00,
            0x00,
            0x00,
        ];
        headered_caps.extend_from_slice(&[0x80, 0x07, 0x00, 0x00, 0x38, 0x04, 0x00, 0x00]);
        encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            channel_id,
            headered_caps,
        ))))
        .expect("caps should encode")
    };
    let max_num_monitors = |client: &ironrdp_dvc::DrdynvcClient| {
        client
            .get_dvc::<DisplayControlClient>()
            .expect("open")
            .processor()
            .capabilities()
            .map(|caps| caps.max_num_monitors())
    };

    client.process(&create(1)).expect("Create Request should be processed");
    client.process(&caps(1, 3)).expect("caps should be processed");
    assert_eq!(max_num_monitors(&client), Some(3));

    let close = encode_vec(&DrdynvcServerPdu::Close(ClosePdu::new(1))).expect("Close should encode");
    client.process(&close).expect("Close should be processed");
    client.process(&create(2)).expect("Create Request should be processed");
    assert_eq!(
        max_num_monitors(&client),
        None,
        "ready before the reopened channel's caps"
    );

    client.process(&caps(2, 2)).expect("caps should be processed");
    assert_eq!(max_num_monitors(&client), Some(2), "the reopened channel's own caps");
}

/// A server sends only DISPLAYCONTROL_CAPS_PDU ([MS-RDPEDISP 2.2.2.1]), which is 20 bytes,
/// so the client refuses to reassemble a Display Control message declared larger than 4 KiB.
///
/// [MS-RDPEDISP 2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/8989a211-984e-4ecc-80f3-60694fc4b476
// oracle: regression #2782
// oracle: spec MS-RDPEDISP §2.2.2.1
// oracle: mutant keeping the Display Control channel open after refusing an oversized message
#[test]
fn client_refuses_a_data_first_declaring_more_than_its_bound() {
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::pdu::{
        ClosePdu, CreateRequestPdu, DataFirstPdu, DrdynvcClientPdu, DrdynvcDataPdu, DrdynvcServerPdu,
    };
    use ironrdp_svc::SvcProcessor as _;

    let mut client =
        ironrdp_dvc::DrdynvcClient::new().with_dynamic_channel(DisplayControlClient::new(|_caps| Ok(Vec::new())));
    let create = encode_vec(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
        1,
        ironrdp_displaycontrol::CHANNEL_NAME.to_owned(),
    )))
    .expect("Create Request should encode");
    client.process(&create).expect("Create Request should be processed");

    let caps = encode_vec(&pdu::DisplayControlPdu::Caps(
        pdu::DisplayControlCapabilities::new(2, 1920, 1080).unwrap(),
    ))
    .unwrap();
    assert_eq!(caps.len(), 20);
    let data_first = |total_size: u32| {
        encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirst(DataFirstPdu::new(
            1,
            total_size,
            caps.clone(),
        ))))
        .expect("DataFirst should encode")
    };
    let ready = |client: &ironrdp_dvc::DrdynvcClient| {
        client
            .get_dvc::<DisplayControlClient>()
            .expect("open")
            .processor()
            .ready()
    };

    // The client closes only this channel, and the server can open it again.
    let responses = client
        .process(&data_first(4 * 1024 + 1))
        .expect("an oversized message closes its channel");
    assert_eq!(responses.len(), 1);
    assert_eq!(
        decode::<DrdynvcClientPdu>(&responses[0].encode_unframed_pdu().unwrap()).unwrap(),
        DrdynvcClientPdu::Close(ClosePdu::new(1))
    );
    assert!(client.get_dvc::<DisplayControlClient>().is_none());
    client.process(&create).expect("the server opens the channel again");
    assert!(!ready(&client));

    // A message of exactly the bound is still reassembled.
    assert!(client.process(&data_first(4 * 1024)).unwrap().is_empty());
    assert!(!ready(&client));

    client
        .process(&data_first(20))
        .expect("a complete caps PDU should be processed");
    assert!(ready(&client));
}
