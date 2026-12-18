mod shell_execute;

use core::time::Duration;

use ironrdp_core::encode_vec;
use ironrdp_rdsext::monitor_config::pdu::{
    MonitorConfigPdu, MonitorKey, MonitorProperty, MonitorPropertyKind, MonitorRecord, MonitorRecordKind,
    SetMonitorConfigurationPdu,
};
use ironrdp_rdsext::named_pipe::client::NamedPipeHandler as _;
use ironrdp_rdsext::named_pipe::pdu::{PipeId, PipeName};
use ironrdp_rdsext_native::monitors::{
    DescriptionOptions, DisplayMode, LayoutMonitor, MonitorDescription, NativeMonitor, changes, describe_monitors,
    edid, edid_physical_size, full_update, physical_size, scale, sdr_white_level, supported_mode,
};
use ironrdp_rdsext_native::named_pipe::{MAX_QUEUED_BYTES, OPEN_PIPE_TIMEOUT, PipeBridge, PipeEvent, SharedPipe};
use rstest::rstest;
use tokio::sync::mpsc;

const KEY_A: MonitorKey = MonitorKey {
    adapter_id_low: 0x1234,
    adapter_id_high: 0,
    target_id: 0x1100,
    source_id: 0,
};
const KEY_B: MonitorKey = MonitorKey {
    adapter_id_low: 0x1234,
    adapter_id_high: 0,
    target_id: 0x1101,
    source_id: 1,
};
const KEY_C: MonitorKey = MonitorKey {
    adapter_id_low: 0x1234,
    adapter_id_high: 0,
    target_id: 0x1102,
    source_id: 2,
};

/// Encodes `property` alone in a set monitor configuration PDU and returns its bytes, which end the PDU.
fn property_on_the_wire(property: MonitorProperty) -> Vec<u8> {
    let size = 8 /* Size, Kind */ + property.data.len();
    let pdu = MonitorConfigPdu::SetMonitorConfiguration(SetMonitorConfigurationPdu {
        sequence_number: 1,
        incremental: false,
        records: vec![MonitorRecord {
            kind: MonitorRecordKind::ADDED,
            key: KEY_A,
            properties: vec![property],
        }],
    });
    let encoded = encode_vec(&pdu).unwrap();
    encoded.split_at(encoded.len() - size).1.to_vec()
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor properties, kind 1 (32 bytes: width, height, refresh rate numerator and denominator, 8 unknown bytes)
#[test]
fn supported_mode_property_takes_32_bytes() {
    let property = supported_mode(DisplayMode {
        width: 1920,
        height: 1080,
        refresh_rate_numerator: 60000,
        refresh_rate_denominator: 1001,
    });

    assert_eq!(
        property_on_the_wire(property),
        [
            0x20, 0x00, 0x00, 0x00, // size
            0x01, 0x00, 0x00, 0x00, // kind: supported mode
            0x80, 0x07, 0x00, 0x00, // width
            0x38, 0x04, 0x00, 0x00, // height
            0x60, 0xEA, 0x00, 0x00, // refresh rate numerator
            0xE9, 0x03, 0x00, 0x00, // refresh rate denominator
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // unknown
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor properties, kinds 3, 4 and 6 (16, 16 and 12 bytes)
#[rstest]
#[case::scale(scale(150, 140), [0x10, 0, 0, 0, 0x03, 0, 0, 0, 0x96, 0, 0, 0, 0x8C, 0, 0, 0].to_vec())]
#[case::physical_size(physical_size(600, 340), [0x10, 0, 0, 0, 0x04, 0, 0, 0, 0x58, 0x02, 0, 0, 0x54, 0x01, 0, 0].to_vec())]
#[case::sdr_white_level(sdr_white_level(240), [0x0C, 0, 0, 0, 0x06, 0, 0, 0, 0xF0, 0, 0, 0].to_vec())]
fn fixed_size_properties_match_the_recorded_layout(#[case] property: MonitorProperty, #[case] expected: Vec<u8>) {
    assert_eq!(property_on_the_wire(property), expected);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor properties, kind 7 (12 + EDID bytes: the value 1, then the blob)
#[test]
fn edid_property_carries_one_before_the_blob() {
    let blob = [0x00, 0xFF, 0xFF, 0xFF];

    assert_eq!(
        property_on_the_wire(edid(&blob)),
        [
            0x10, 0x00, 0x00, 0x00, // size: 12 + 4
            0x07, 0x00, 0x00, 0x00, // kind: EDID
            0x01, 0x00, 0x00, 0x00, // set to 1
            0x00, 0xFF, 0xFF, 0xFF, // blob
        ]
    );
}

/// A 128-byte EDID base block whose first detailed timing descriptor has the pixel clock `pixel_clock`.
fn edid_block(pixel_clock: u16) -> Vec<u8> {
    let mut blob = vec![0u8; 128];
    blob[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    // Basic display parameters: 60 cm by 34 cm.
    blob[21] = 60;
    blob[22] = 34;
    blob[54..56].copy_from_slice(&pixel_clock.to_le_bytes());
    // Detailed timing descriptor: 597 mm (0x255) by 336 mm (0x150).
    blob[54 + 12] = 0x55;
    blob[54 + 13] = 0x50;
    blob[54 + 14] = 0x21;
    blob
}

// oracle: spec VESA E-EDID 1.4 §3.10.2 (image size in millimeters in bytes 12 to 14 of a detailed timing descriptor) and §3.6.2 (screen size in centimeters in bytes 21 and 22)
#[rstest]
#[case::detailed_timing_in_millimeters(edid_block(14850), Some((597, 336)))]
#[case::basic_parameters_without_a_timing(edid_block(0), Some((600, 340)))]
#[case::truncated_blob(vec![0u8; 20], None)]
fn edid_physical_size_reads_the_image_size(#[case] blob: Vec<u8>, #[case] expected: Option<(u32, u32)>) {
    assert_eq!(edid_physical_size(&blob), expected);
}

fn layout_monitor(left: i32, width: u32) -> LayoutMonitor {
    LayoutMonitor {
        left,
        top: 0,
        width,
        height: 1080,
        physical_size: Some((510, 290)),
        desktop_scale_factor: Some(100),
        device_scale_factor: Some(100),
    }
}

fn native_monitor(key: MonitorKey, left: i32) -> NativeMonitor {
    NativeMonitor {
        key,
        left,
        top: 0,
        width: 1920,
        height: 1080,
        modes: vec![DisplayMode {
            width: 1920,
            height: 1080,
            refresh_rate_numerator: 60,
            refresh_rate_denominator: 1,
        }],
        effective_dpi: Some(144),
        device_scale_factor: Some(140),
        physical_size: Some((597, 336)),
        sdr_white_level: Some(240),
        edid: Some(vec![0x00, 0xFF]),
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor properties (DPI percentage `(100 × dpiX + 48) / 96`, EDID and SDR white level only when their connection properties are set)
#[rstest]
#[case::without_optional_properties(DescriptionOptions::default(), 3)]
#[case::with_edid_and_hdr(DescriptionOptions { edid: true, hdr: true }, 5)]
fn native_monitor_is_described_from_the_display_path(#[case] options: DescriptionOptions, #[case] count: usize) {
    let all = [
        supported_mode(DisplayMode {
            width: 1920,
            height: 1080,
            refresh_rate_numerator: 60,
            refresh_rate_denominator: 1,
        }),
        scale(150, 140),
        physical_size(597, 336),
        sdr_white_level(240),
        edid(&[0x00, 0xFF]),
    ];

    let described = describe_monitors(&[layout_monitor(0, 1920)], &[native_monitor(KEY_A, 0)], options);

    assert_eq!(
        described,
        [MonitorDescription {
            key: KEY_A,
            properties: all[..count].to_vec(),
        }]
    );
}

// oracle: mutant a layout monitor with no native monitor at its position and size keyed by something other than its index, or described with native properties
#[test]
fn unmatched_layout_monitor_is_keyed_by_its_index() {
    let described = describe_monitors(
        &[layout_monitor(0, 1920), layout_monitor(1920, 1280)],
        &[native_monitor(KEY_A, 0)],
        DescriptionOptions::default(),
    );

    assert_eq!(described[0].key, KEY_A);
    assert_eq!(
        described[1],
        MonitorDescription {
            key: MonitorKey {
                adapter_id_low: 0,
                adapter_id_high: 0,
                target_id: 1,
                source_id: 1,
            },
            properties: vec![scale(100, 100), physical_size(510, 290)],
        }
    );
}

fn description(key: MonitorKey, dpi_percentage: u32) -> MonitorDescription {
    MonitorDescription {
        key,
        properties: vec![scale(dpi_percentage, 100), physical_size(510, 290)],
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Set monitor configuration (a full update lists every monitor as kind 1 with all its properties)
#[test]
fn full_update_adds_every_monitor() {
    let monitors = [description(KEY_A, 100), description(KEY_B, 150)];

    let records = full_update(&monitors);

    assert_eq!(
        records,
        [
            MonitorRecord {
                kind: MonitorRecordKind::ADDED,
                key: KEY_A,
                properties: monitors[0].properties.clone(),
            },
            MonitorRecord {
                kind: MonitorRecordKind::ADDED,
                key: KEY_B,
                properties: monitors[1].properties.clone(),
            },
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Set monitor configuration (new monitors as kind 1, changed ones as kind 2 with only the changed properties, gone ones as kind 3 with none)
#[test]
fn incremental_update_adds_changes_and_removes() {
    let previous = [description(KEY_A, 100), description(KEY_B, 100)];
    let current = [description(KEY_A, 150), description(KEY_C, 100)];

    let records = changes(&previous, &current).expect("incremental update");

    assert_eq!(
        records,
        [
            MonitorRecord {
                kind: MonitorRecordKind::CHANGED,
                key: KEY_A,
                properties: vec![scale(150, 100)],
            },
            MonitorRecord {
                kind: MonitorRecordKind::ADDED,
                key: KEY_C,
                properties: current[1].properties.clone(),
            },
            MonitorRecord::removed(KEY_B),
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior (no PDU when there is no record to send)
#[test]
fn unchanged_layout_has_no_records() {
    let monitors = [description(KEY_A, 100)];

    assert_eq!(changes(&monitors, &monitors), Some(Vec::new()));
}

// oracle: mutant a property kind a kept monitor lost left out of the update, which would leave the session host with the stale property
#[test]
fn lost_property_kind_needs_a_full_update() {
    let previous = [MonitorDescription {
        key: KEY_A,
        properties: vec![scale(100, 100), physical_size(600, 340)],
    }];
    let current = [MonitorDescription {
        key: KEY_A,
        properties: vec![scale(100, 100)],
    }];

    assert_eq!(changes(&previous, &current), None);
}

// oracle: mutant a changed list of supported modes sent without its unchanged modes, which would leave the session host with a partial list
#[test]
fn changed_modes_are_sent_whole() {
    let mode = |width| {
        supported_mode(DisplayMode {
            width,
            height: 1080,
            refresh_rate_numerator: 60,
            refresh_rate_denominator: 1,
        })
    };
    let previous = [MonitorDescription {
        key: KEY_A,
        properties: vec![mode(1920), mode(1280), scale(100, 100)],
    }];
    let current = [MonitorDescription {
        key: KEY_A,
        properties: vec![mode(1920), mode(1600), scale(100, 100)],
    }];

    let records = changes(&previous, &current).expect("incremental update");

    assert_eq!(records.len(), 1);
    assert_eq!(records[0].properties, [mode(1920), mode(1600)]);
    assert_eq!(records[0].properties[0].kind, MonitorPropertyKind::SUPPORTED_MODE);
}

fn bridge(
    pipes: Vec<SharedPipe>,
) -> (
    PipeBridge,
    ironrdp_rdsext_native::named_pipe::PipeBridgeHandle,
    mpsc::Receiver<PipeEvent>,
) {
    let (sender, receiver) = mpsc::channel(8);
    let (bridge, handle) = PipeBridge::new(pipes, sender, tokio::runtime::Handle::current());
    (bridge, handle, receiver)
}

// oracle: mutant a configured pipe not shared once the channel is ready, or shared with another target process identifier
#[tokio::test]
async fn ready_channel_shares_each_pipe() {
    let (mut bridge, _handle, mut events) = bridge(vec![
        SharedPipe {
            name: "first".to_owned(),
            target_process_id: 10,
        },
        SharedPipe {
            name: "second".to_owned(),
            target_process_id: 20,
        },
    ]);

    bridge.ready(1);

    assert_eq!(
        events.recv().await,
        Some(PipeEvent::Share {
            name: PipeName::new("first".to_owned()).unwrap(),
            target_process_id: 10,
        })
    );
    assert_eq!(
        events.recv().await,
        Some(PipeEvent::Share {
            name: PipeName::new("second".to_owned()).unwrap(),
            target_process_id: 20,
        })
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection, Client behavior (the client waits up to 20 seconds for the open pipe result, then removes the pipe)
#[tokio::test(start_paused = true)]
async fn unanswered_open_times_out_after_twenty_seconds() {
    let (_bridge, handle, mut events) = bridge(Vec::new());
    let start = tokio::time::Instant::now();

    handle.pipe_shared(PipeId(3), "pipe");

    let event = events.recv().await;
    assert!(
        matches!(event, Some(PipeEvent::OpenTimedOut { pipe_id: PipeId(3), .. })),
        "unexpected event: {event:?}"
    );
    assert_eq!(start.elapsed(), OPEN_PIPE_TIMEOUT);
}

// oracle: mutant an event about an earlier pipe accepted once the processor reuses its identifier, or an event about the current pipe turned away
#[tokio::test(start_paused = true)]
async fn event_about_an_earlier_pipe_with_the_same_identifier_is_not_current() {
    let (_bridge, handle, mut events) = bridge(Vec::new());
    handle.pipe_shared(PipeId(3), "pipe");
    let event = events.recv().await.expect("open timeout");
    assert!(handle.is_current(&event));

    handle.pipe_removed(PipeId(3));
    handle.pipe_shared(PipeId(3), "pipe");

    assert!(!handle.is_current(&event));
    assert!(handle.is_current(&PipeEvent::Share {
        name: PipeName::new("pipe".to_owned()).unwrap(),
        target_process_id: 0,
    }));
}

// oracle: mutant a pipe closed while what waits for its local end is at the limit, or kept open past it
#[tokio::test]
async fn pipe_whose_local_end_falls_too_far_behind_is_closed() {
    const CHUNK: usize = 64 * 1024;
    let (mut bridge, handle, mut events) = bridge(Vec::new());
    let pipe_id = PipeId(4);
    handle.pipe_shared(pipe_id, "ironrdp-rdsext-native-never-read");
    bridge.open_pipe_result(pipe_id, 0);
    bridge.pipe_connected(pipe_id);

    // The test never yields, so the connection task takes nothing off the queue.
    for _ in 0..MAX_QUEUED_BYTES / CHUNK {
        bridge.message_received(pipe_id, &[0; CHUNK]);
    }
    assert!(events.try_recv().is_err(), "closed at the limit");

    bridge.message_received(pipe_id, &[0]);

    let event = events.try_recv().expect("close");
    assert!(
        matches!(event, PipeEvent::Close { pipe_id: id, .. } if id == pipe_id),
        "unexpected event: {event:?}"
    );
    assert!(handle.is_current(&event));
}

// oracle: mutant an answered open timed out by its timer
#[tokio::test(start_paused = true)]
async fn answered_open_does_not_time_out() {
    let (mut bridge, handle, mut events) = bridge(Vec::new());
    handle.pipe_shared(PipeId(3), "pipe");
    bridge.open_pipe_result(PipeId(3), 0);

    let event = tokio::time::timeout(OPEN_PIPE_TIMEOUT * 2, events.recv()).await;

    assert!(event.is_err(), "unexpected event: {event:?}");
}

// oracle: mutant a pipe shared again under the same identifier timed out by the timer of the earlier share
#[tokio::test(start_paused = true)]
async fn a_pipe_shared_again_is_not_timed_out_by_the_earlier_share() {
    let (mut bridge, handle, mut events) = bridge(Vec::new());
    handle.pipe_shared(PipeId(3), "pipe");
    tokio::time::advance(OPEN_PIPE_TIMEOUT / 2).await;
    handle.pipe_removed(PipeId(3));
    handle.pipe_shared(PipeId(3), "pipe");
    bridge.open_pipe_result(PipeId(3), 0);

    let event = tokio::time::timeout(OPEN_PIPE_TIMEOUT * 2, events.recv()).await;

    assert!(event.is_err(), "unexpected event: {event:?}");
}

#[cfg(windows)]
mod windows {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

    use super::*;

    const WAIT: Duration = Duration::from_secs(10);

    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Named pipe redirection (a connected pipe's messages travel between the session and the local pipe server, and the client closes a pipe whose local end breaks)
    #[tokio::test]
    async fn connected_pipe_moves_messages_to_and_from_the_local_server() {
        let name = format!("ironrdp-rdsext-native-{}", std::process::id());
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .pipe_mode(PipeMode::Message)
            .create(format!(r"\\.\pipe\{name}"))
            .unwrap();
        let (mut bridge, handle, mut events) = bridge(Vec::new());
        let pipe_id = PipeId(5);
        handle.pipe_shared(pipe_id, &name);
        bridge.open_pipe_result(pipe_id, 0);

        bridge.pipe_connected(pipe_id);
        tokio::time::timeout(WAIT, server.connect()).await.unwrap().unwrap();

        server.write_all(b"from the server").await.unwrap();
        let event = tokio::time::timeout(WAIT, events.recv()).await.unwrap();
        assert!(
            matches!(&event, Some(PipeEvent::Message { pipe_id: id, data, .. }) if *id == pipe_id && data == b"from the server"),
            "unexpected event: {event:?}"
        );

        bridge.message_received(pipe_id, b"from the session");
        let mut buffer = [0u8; 64];
        let read = tokio::time::timeout(WAIT, server.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(buffer.get(..read), Some(&b"from the session"[..]));

        server.disconnect().unwrap();
        let event = tokio::time::timeout(WAIT, events.recv()).await.unwrap();
        assert!(
            matches!(event, Some(PipeEvent::Close { pipe_id: id, .. }) if id == pipe_id),
            "unexpected event: {event:?}"
        );
    }

    // oracle: mutant a pipe the session connects to left open when no local server listens
    #[tokio::test]
    async fn missing_local_server_closes_the_pipe() {
        let (mut bridge, handle, mut events) = bridge(Vec::new());
        let pipe_id = PipeId(6);
        handle.pipe_shared(pipe_id, "ironrdp-rdsext-native-no-such-pipe");
        bridge.open_pipe_result(pipe_id, 0);

        bridge.pipe_connected(pipe_id);

        let event = tokio::time::timeout(WAIT, events.recv()).await.unwrap();
        assert!(
            matches!(event, Some(PipeEvent::Close { pipe_id: id, .. }) if id == pipe_id),
            "unexpected event: {event:?}"
        );
    }
}

// oracle: mutant a pipe the session connects to left open on a client with no named pipes
#[cfg(not(windows))]
#[tokio::test]
async fn connected_pipe_closes_outside_windows() {
    let (mut bridge, handle, mut events) = bridge(Vec::new());
    handle.pipe_shared(PipeId(5), "pipe");
    bridge.open_pipe_result(PipeId(5), 0);

    bridge.pipe_connected(PipeId(5));

    let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap();
    assert!(
        matches!(event, Some(PipeEvent::Close { pipe_id: PipeId(5), .. })),
        "unexpected event: {event:?}"
    );
}
