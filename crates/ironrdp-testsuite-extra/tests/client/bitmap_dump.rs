use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::PathBuf;

use ironrdp_cfg::PropertySetExt as _;
use ironrdp_client::bitmap_dump::{
    BitmapDumpConfig, BitmapDumpTracker, BitmapDumper, METADATA_FILE_NAME, METADATA_HEADER, bounding_update_region,
    generate_session_id, validate_session_id,
};
use ironrdp_client::config::{ConfigBuilder, Destination};
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_propertyset::PropertySet;
use ironrdp_viewer::cli::ViewerConfig;
use proptest::prelude::*;
use rstest::rstest;
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("ironrdp-bitmap-dump-{}", Uuid::new_v4())))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn minimal_builder() -> ConfigBuilder {
    ConfigBuilder::new()
        .with_destination(Destination::from_parts("localhost", 3389))
        .with_username("user")
        .with_password("pass")
        .with_client_name("client")
        .with_client_build(0)
        .with_client_dir(".")
        .with_platform(MajorPlatformType::WINDOWS)
}

// oracle: reference Devolutions/MsRdpEx@2f573d3b00e9:dll/Bitmap.c (32bpp top-down BMP header and pixel layout).
// oracle: reference Devolutions/MsRdpEx@2f573d3b00e9:dll/OutputMirror.c (frame_NNNN.bmp naming and frame_meta.psv schema).
#[test]
fn bmp_header_pixels_and_metadata_match_msrdpex_format() {
    let dir = TempDir::new();
    let config = BitmapDumpConfig::new(dir.0.clone());
    let mut dumper = BitmapDumper::new(&config).expect("initialize bitmap dumper");

    // 2x2 RGBA pixels.
    let frame0: [u8; 16] = [
        0x11, 0x22, 0x33, 0xFF, // (0, 0)
        0x44, 0x55, 0x66, 0x80, // (1, 0)
        0x77, 0x88, 0x99, 0x00, // (0, 1)
        0xAA, 0xBB, 0xCC, 0xFF, // (1, 1)
    ];
    dumper
        .dump_rgba_frame_at(0, 2, 2, &frame0, None)
        .expect("queue frame 0");

    // Partial update covering column x=1, rows y=0..=1.
    dumper
        .dump_rgba_frame_at(
            47,
            2,
            2,
            &frame0,
            Some(InclusiveRectangle {
                left: 1,
                top: 0,
                right: 1,
                bottom: 1,
            }),
        )
        .expect("queue frame 1");

    // Resize to 3x1: metadata must append rather than truncate and timestamps remain monotonic.
    let frame2: [u8; 12] = [0x01, 0x02, 0x03, 0xFF, 0x04, 0x05, 0x06, 0xFF, 0x07, 0x08, 0x09, 0xFF];
    dumper
        .dump_rgba_frame_at(112, 3, 1, &frame2, None)
        .expect("queue resized frame 2");

    let summary = dumper.finish().expect("finish bitmap dump");
    assert_eq!(summary.directory, dir.0);
    assert_eq!(summary.frame_count, 3);
    assert_eq!(summary.dropped_frames, 0);

    // Verify 54-byte BMP header and BGRA pixel payload of frame_0000.bmp.
    let bmp0 = fs::read(dir.0.join("frame_0000.bmp")).expect("read frame_0000.bmp");
    assert_eq!(bmp0.len(), 54 + 16);
    assert_eq!(&bmp0[0..2], b"BM");
    assert_eq!(u32::from_le_bytes(bmp0[2..6].try_into().unwrap()), 70);
    assert_eq!(u32::from_le_bytes(bmp0[10..14].try_into().unwrap()), 54);
    assert_eq!(u32::from_le_bytes(bmp0[14..18].try_into().unwrap()), 40);
    assert_eq!(i32::from_le_bytes(bmp0[18..22].try_into().unwrap()), 2);
    assert_eq!(i32::from_le_bytes(bmp0[22..26].try_into().unwrap()), -2);
    assert_eq!(u16::from_le_bytes(bmp0[26..28].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(bmp0[28..30].try_into().unwrap()), 32);
    assert_eq!(u32::from_le_bytes(bmp0[30..34].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(bmp0[34..38].try_into().unwrap()), 16);
    assert_eq!(
        &bmp0[54..],
        &[
            0x33, 0x22, 0x11, 0xFF, //
            0x66, 0x55, 0x44, 0x80, //
            0x99, 0x88, 0x77, 0x00, //
            0xCC, 0xBB, 0xAA, 0xFF, //
        ]
    );

    // Verify resized frame_0002.bmp dimensions.
    let bmp2 = fs::read(dir.0.join("frame_0002.bmp")).expect("read frame_0002.bmp");
    assert_eq!(bmp2.len(), 54 + 12);
    assert_eq!(i32::from_le_bytes(bmp2[18..22].try_into().unwrap()), 3);
    assert_eq!(i32::from_le_bytes(bmp2[22..26].try_into().unwrap()), -1);

    let metadata = fs::read_to_string(dir.0.join(METADATA_FILE_NAME)).expect("read frame_meta.psv");
    let expected = format!(
        "{METADATA_HEADER}\n\
         0|2x2|frame_0000.bmp|0x0|2x2\n\
         47|2x2|frame_0001.bmp|1x0|1x2\n\
         112|3x1|frame_0002.bmp|0x0|3x1\n"
    );
    assert_eq!(metadata, expected);
}

// oracle: reference Devolutions/MsRdpEx@2f573d3b00e9:dll/OutputMirror.c (<recordingPath>/<sessionId>/ subdirectory).
#[test]
fn session_id_places_output_in_subdirectory() {
    let dir = TempDir::new();
    let config =
        BitmapDumpConfig::new(dir.0.clone()).with_session_id(Some("550e8400-e29b-41d4-a716-446655440000".to_owned()));
    let mut dumper = BitmapDumper::new(&config).expect("initialize bitmap dumper");
    dumper
        .dump_rgba_frame_at(0, 1, 1, &[1, 2, 3, 4], None)
        .expect("queue frame");
    let summary = dumper.finish().expect("finish dump");

    let expected_dir = dir.0.join("550e8400-e29b-41d4-a716-446655440000");
    assert_eq!(summary.directory, expected_dir);
    assert!(expected_dir.join("frame_0000.bmp").is_file());
    assert!(expected_dir.join(METADATA_FILE_NAME).is_file());
}

// oracle: reference crates/ironrdp-activex/src/recording.rs (rejects relative RecordingPath).
#[test]
fn relative_base_directory_is_rejected() {
    let error = BitmapDumpConfig::new(PathBuf::from("relative-dumps"))
        .output_directory()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

// oracle: mutant rejects empty, traversal, separator, and control-character session ids so output stays inside the base dump directory.
#[rstest]
#[case::empty("")]
#[case::dot(".")]
#[case::parent("..")]
#[case::traversal("../elsewhere")]
#[case::forward_slash("a/b")]
#[case::backslash("a\\b")]
#[case::nul("abc\0def")]
#[case::newline("abc\ndef")]
fn invalid_session_id_is_rejected(#[case] session_id: &str) {
    let error = validate_session_id(session_id).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

// oracle: reference crates/ironrdp-activex/src/recording.rs (uses create_new on frame_meta.psv to avoid clobbering existing dumps).
#[test]
fn existing_metadata_file_is_not_overwritten() {
    let dir = TempDir::new();
    let config = BitmapDumpConfig::new(dir.0.clone());
    let dumper = BitmapDumper::new(&config).expect("first dumper");
    dumper.finish().expect("finish first dumper");

    let error = BitmapDumper::new(&config).err().expect("second dumper must fail");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
}

// oracle: mutant rejects zero-sized frames before allocating or queueing work.
#[test]
fn dump_rejects_zero_dimensions() {
    let dir = TempDir::new();
    let mut dumper = BitmapDumper::new(&BitmapDumpConfig::new(dir.0.clone())).expect("initialize dumper");

    let error = dumper.dump_rgba_frame_at(0, 0, 1, &[], None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(dumper.finish().expect("finish").frame_count, 0);
}

// oracle: mutant rejects pixel buffers whose byte length does not match width * height * 4.
#[test]
fn dump_rejects_mismatched_pixel_buffer_length() {
    let dir = TempDir::new();
    let mut dumper = BitmapDumper::new(&BitmapDumpConfig::new(dir.0.clone())).expect("initialize dumper");

    let error = dumper.dump_rgba_frame_at(0, 2, 2, &[0; 12], None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(dumper.finish().expect("finish").frame_count, 0);
}

// oracle: mutant rejects update regions that extend outside the framebuffer bounds.
#[test]
fn dump_rejects_out_of_bounds_update_region() {
    let dir = TempDir::new();
    let mut dumper = BitmapDumper::new(&BitmapDumpConfig::new(dir.0.clone())).expect("initialize dumper");

    let error = dumper
        .dump_rgba_frame_at(
            0,
            2,
            2,
            &[0; 16],
            Some(InclusiveRectangle {
                left: 0,
                top: 0,
                right: 2,
                bottom: 1,
            }),
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(dumper.finish().expect("finish").frame_count, 0);
}

// oracle: mutant tracks initial connect, merged dirty bounds, fallback region, resize, and reactivation resets in session dumps.
#[test]
fn tracker_records_full_frame_on_connect_resize_and_reactivation_and_dirty_bounds_between() {
    let dir = TempDir::new();
    let mut dumper = BitmapDumper::new(&BitmapDumpConfig::new(dir.0.clone())).expect("initialize dumper");
    let mut tracker = BitmapDumpTracker::new();
    let frame_10x8 = vec![0xAA; 10 * 8 * 4];
    let fallback = InclusiveRectangle {
        left: 2,
        top: 3,
        right: 5,
        bottom: 6,
    };

    // Frame 0: initial extent always records full frame.
    let r0 = tracker.next_update_region(10, 8, &[], &fallback);
    dumper.dump_rgba_frame_at(0, 10, 8, &frame_10x8, r0).unwrap();

    // Frame 1: same extent merges multiple damage regions.
    let damage = [
        InclusiveRectangle {
            left: 1,
            top: 2,
            right: 3,
            bottom: 4,
        },
        InclusiveRectangle {
            left: 6,
            top: 1,
            right: 8,
            bottom: 5,
        },
    ];
    let r1 = tracker.next_update_region(10, 8, &damage, &fallback);
    dumper.dump_rgba_frame_at(10, 10, 8, &frame_10x8, r1).unwrap();

    // Frame 2: empty damage falls back to the GraphicsUpdate region.
    let r2 = tracker.next_update_region(10, 8, &[], &fallback);
    dumper.dump_rgba_frame_at(20, 10, 8, &frame_10x8, r2).unwrap();

    // Frame 3: reactivation reset at the SAME extent records full frame again.
    tracker.reset();
    let r3 = tracker.next_update_region(10, 8, &damage, &fallback);
    dumper.dump_rgba_frame_at(30, 10, 8, &frame_10x8, r3).unwrap();

    // Frame 4: resize to new extent records full frame at the new size.
    let frame_6x4 = vec![0xBB; 6 * 4 * 4];
    let r4 = tracker.next_update_region(6, 4, &damage, &fallback);
    dumper.dump_rgba_frame_at(40, 6, 4, &frame_6x4, r4).unwrap();

    dumper.finish().expect("finish dump");

    let metadata = fs::read_to_string(dir.0.join(METADATA_FILE_NAME)).expect("read frame_meta.psv");
    let expected = format!(
        "{METADATA_HEADER}\n\
         0|10x8|frame_0000.bmp|0x0|10x8\n\
         10|10x8|frame_0001.bmp|1x1|8x5\n\
         20|10x8|frame_0002.bmp|2x3|4x4\n\
         30|10x8|frame_0003.bmp|0x0|10x8\n\
         40|6x4|frame_0004.bmp|0x0|6x4\n"
    );
    assert_eq!(metadata, expected);
}

// oracle: mutant ignores empty inputs, zero-sized framebuffers, and inverted rectangles.
#[test]
fn bounding_update_region_ignores_empty_zero_and_inverted_inputs() {
    let inverted = [InclusiveRectangle {
        left: 50,
        top: 10,
        right: 40,
        bottom: 20,
    }];
    assert_eq!(bounding_update_region(100, 50, &inverted), None);
    assert_eq!(bounding_update_region(0, 50, &inverted), None);
    assert_eq!(bounding_update_region(100, 50, &[]), None);
}

fn arb_rect() -> impl Strategy<Value = InclusiveRectangle> {
    (0u16..200, 0u16..200, 0u16..200, 0u16..200).prop_map(|(left, top, right, bottom)| InclusiveRectangle {
        left,
        top,
        right,
        bottom,
    })
}

proptest! {
    #[test]
    fn bounding_update_region_is_commutative_and_clamped(
        width in 1u16..150,
        height in 1u16..150,
        regions in proptest::collection::vec(arb_rect(), 0..16),
    ) {
        let mut reversed = regions.clone();
        reversed.reverse();

        let forward = bounding_update_region(width, height, &regions);
        let backward = bounding_update_region(width, height, &reversed);
        // oracle: property commutative (reversing the region slice yields the identical clamped bounding box).
        prop_assert_eq!(&forward, &backward);

        // oracle: mutant ensures merged bounds stay within the framebuffer and enclose every valid clamped input.
        if let Some(bounds) = forward {
            prop_assert!(bounds.left <= bounds.right);
            prop_assert!(bounds.top <= bounds.bottom);
            prop_assert!(bounds.right < width);
            prop_assert!(bounds.bottom < height);
            for rect in &regions {
                if rect.left <= rect.right && rect.top <= rect.bottom && rect.left < width && rect.top < height {
                    prop_assert!(bounds.left <= rect.left);
                    prop_assert!(bounds.top <= rect.top);
                    prop_assert!(rect.right.min(width - 1) <= bounds.right);
                    prop_assert!(rect.bottom.min(height - 1) <= bounds.bottom);
                }
            }
        }
    }
}

// oracle: reference Devolutions/MsRdpEx@2f573d3b00e9:dll/RdpSettings.cpp (DumpBitmapUpdates, RecordingPath, RecordingSessionId properties).
#[test]
fn property_set_enables_dump_with_case_insensitive_keys() {
    let dir = TempDir::new();
    let dir_str = dir.0.to_string_lossy().into_owned();

    let mut properties = PropertySet::new();
    properties.insert("DumpBitmapUpdates", 1i64);
    properties.insert("RecordingPath", dir_str.as_str());
    properties.insert("RecordingSessionId", "session-abc");

    let config = minimal_builder()
        .with_property_set(&properties)
        .expect("apply property set")
        .build()
        .expect("build config");
    assert_eq!(
        config.bitmap_dump(),
        Some(&BitmapDumpConfig::new(dir.0.clone()).with_session_id(Some("session-abc".to_owned())))
    );
}

// oracle: mutant disabling DumpBitmapUpdates via PascalCase overlay clears both bitmap_dump and exported properties.
#[test]
fn property_set_disable_clears_dump_and_exported_properties() {
    let dir = TempDir::new();
    let mut disable = PropertySet::new();
    disable.insert("DumpBitmapUpdates", 0i64);

    let disabled = minimal_builder()
        .with_bitmap_dump(Some(BitmapDumpConfig::new(dir.0.clone())))
        .with_property_set(&disable)
        .expect("apply disabling property set")
        .build()
        .expect("build disabled config");
    assert_eq!(disabled.bitmap_dump(), None);
    assert_eq!(disabled.properties().dump_bitmap_updates(), Some(false));
}

// oracle: mutant resolves RecordingPath and RecordingSessionId from merged properties across separate overlays.
#[test]
fn layered_property_sets_resolve_recording_path_and_session_id() {
    let dir = TempDir::new();
    let dir_str = dir.0.to_string_lossy().into_owned();

    let mut path_overlay = PropertySet::new();
    path_overlay.insert("RecordingPath", dir_str.as_str());
    path_overlay.insert("RecordingSessionId", "layered-session");
    let mut enable_overlay = PropertySet::new();
    enable_overlay.insert("DumpBitmapUpdates", 1i64);

    let layered = minimal_builder()
        .with_property_set(&path_overlay)
        .expect("apply path overlay")
        .with_property_set(&enable_overlay)
        .expect("apply enable overlay")
        .build()
        .expect("build layered config");
    assert_eq!(
        layered.bitmap_dump(),
        Some(&BitmapDumpConfig::new(dir.0.clone()).with_session_id(Some("layered-session".to_owned())))
    );
    assert_eq!(layered.properties().dump_bitmap_updates(), Some(true));
    assert_eq!(layered.properties().recording_path(), Some(dir_str.as_str()));
    assert_eq!(layered.properties().recording_session_id(), Some("layered-session"));
}

#[test]
fn explicit_recording_path_without_session_id_generates_unique_subdirectory() {
    let dir = TempDir::new();
    let dir_str = dir.0.to_string_lossy().into_owned();

    let mut properties = PropertySet::new();
    properties.insert("DumpBitmapUpdates", 1i64);
    properties.insert("RecordingPath", dir_str.as_str());

    let first = minimal_builder()
        .with_property_set(&properties)
        .expect("apply first")
        .build()
        .expect("build first");
    let second = minimal_builder()
        .with_property_set(&properties)
        .expect("apply second")
        .build()
        .expect("build second");

    let first_dump = first.bitmap_dump().expect("first bitmap dump");
    let second_dump = second.bitmap_dump().expect("second bitmap dump");
    // oracle: reference Devolutions/MsRdpEx@2f573d3b00e9:dll/OutputMirror.c (<recordingPath>/<sessionId>/ layout).
    assert_eq!(first_dump.directory, dir.0);
    assert_eq!(second_dump.directory, dir.0);
    assert!(first_dump.session_id.is_some());
    assert!(second_dump.session_id.is_some());
    // oracle: mutant avoids frame_meta.psv collision across repeated runs on the same RecordingPath.
    assert_ne!(first_dump.session_id, second_dump.session_id);
}

// oracle: mutant rejects path-traversal RecordingSessionId at ConfigBuilder::build time.
#[test]
fn invalid_recording_session_id_fails_config_build() {
    let dir = TempDir::new();
    let dir_str = dir.0.to_string_lossy().into_owned();

    let mut bad = PropertySet::new();
    bad.insert("DumpBitmapUpdates", 1i64);
    bad.insert("RecordingPath", dir_str.as_str());
    bad.insert("RecordingSessionId", "../escape");

    assert!(
        minimal_builder()
            .with_property_set(&bad)
            .expect("apply bad property set")
            .build()
            .is_err()
    );
}

// oracle: mutant wires viewer CLI bitmap dump flags into Config::bitmap_dump().
#[test]
fn viewer_cli_configures_bitmap_dump() {
    let dir = TempDir::new();
    let dir_str = dir.0.to_string_lossy().into_owned();

    let viewer = ViewerConfig::parse_from([
        "ironrdp-viewer",
        "localhost",
        "-u",
        "user",
        "-p",
        "pass",
        "--dump-bitmap-updates",
        "--recording-path",
        dir_str.as_str(),
        "--recording-session-id",
        "cli-session",
    ])
    .expect("parse viewer CLI");
    let viewer_config = viewer.into_config().expect("build viewer config");
    assert_eq!(
        viewer_config.bitmap_dump(),
        Some(&BitmapDumpConfig::new(dir.0.clone()).with_session_id(Some("cli-session".to_owned())))
    );
}

// oracle: mutant ensures concurrent default-directory sessions generated within the same millisecond do not collide on frame_meta.psv.
#[test]
fn generated_session_ids_are_unique_within_same_process() {
    let mut ids = HashSet::with_capacity(64);
    for _ in 0..64 {
        let id = generate_session_id();
        validate_session_id(&id).expect("valid generated session id");
        assert!(ids.insert(id), "duplicate generated session id");
    }
}

#[test]
fn dump_rgba_frame_anchors_first_timestamp_at_zero_and_stays_monotonic() {
    let dir = TempDir::new();
    let mut dumper = BitmapDumper::new(&BitmapDumpConfig::new(dir.0.clone())).expect("initialize dumper");

    dumper.dump_rgba_frame(1, 1, &[1, 2, 3, 4], None).expect("frame 0");
    dumper.dump_rgba_frame(1, 1, &[5, 6, 7, 8], None).expect("frame 1");
    let summary = dumper.finish().expect("finish");
    assert_eq!(summary.frame_count, 2);

    let metadata = fs::read_to_string(dir.0.join(METADATA_FILE_NAME)).expect("read frame_meta.psv");
    let rows: Vec<&str> = metadata.lines().collect();
    assert_eq!(rows.len(), 3);
    let t0: u64 = rows[1].split('|').next().unwrap().parse().unwrap();
    let t1: u64 = rows[2].split('|').next().unwrap().parse().unwrap();
    // oracle: reference Devolutions/MsRdpEx@2f573d3b00e9:dll/OutputMirror.c (first frame anchors FrameTime at 0 ms).
    assert_eq!(t0, 0);
    // oracle: property monotonic (subsequent FrameTime values are non-decreasing).
    assert!(t0 <= t1);
}

// oracle: mutant verifies byte-budget drop accounting widens the next written frame to full-frame bounds so delta metadata stays consistent.
#[test]
fn dropped_frame_widens_next_written_frame_to_full_bounds() {
    let dir = TempDir::new();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();

    let hook = Box::new(move |frame_index: u64| {
        if frame_index == 0 {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        } else if frame_index == 1 {
            let _ = done_tx.send(());
        }
    });

    // Budget allows only one 2x2 frame (16 bytes) in flight at a time.
    let mut dumper = BitmapDumper::__test_new_with_limits(&BitmapDumpConfig::new(dir.0.clone()), 4, 16, Some(hook))
        .expect("initialize dumper");

    let pixels = [0x11; 16];
    let partial = InclusiveRectangle {
        left: 1,
        top: 1,
        right: 1,
        bottom: 1,
    };

    // Frame 0 enters the worker and blocks on `release_rx`.
    dumper.dump_rgba_frame_at(0, 2, 2, &pixels, None).expect("frame 0");
    started_rx.recv().expect("worker received frame 0");

    // Frame 1 exceeds the 16-byte budget while frame 0 is still in flight, so it is dropped.
    dumper
        .dump_rgba_frame_at(10, 2, 2, &pixels, Some(partial.clone()))
        .expect("frame 1 drop is nonblocking");
    assert_eq!(dumper.dropped_frames(), 1);

    // Let frame 0 finish writing and release its budget, then send a partial frame 2.
    release_tx.send(()).expect("release worker");
    while dumper.__test_queued_bytes() != 0 {
        std::thread::yield_now();
    }

    // Frame 2 is queued with a partial rect, but must widen to full frame (0x0|2x2) after the drop.
    dumper
        .dump_rgba_frame_at(20, 2, 2, &pixels, Some(partial))
        .expect("frame 2");
    done_rx.recv().expect("worker received frame 2");

    let summary = dumper.finish().expect("finish");
    assert_eq!(summary.frame_count, 2);
    assert_eq!(summary.dropped_frames, 1);

    let metadata = fs::read_to_string(dir.0.join(METADATA_FILE_NAME)).expect("read frame_meta.psv");
    let expected = format!(
        "{METADATA_HEADER}\n\
         0|2x2|frame_0000.bmp|0x0|2x2\n\
         20|2x2|frame_0001.bmp|0x0|2x2\n"
    );
    assert_eq!(metadata, expected);
}

// oracle: mutant verifies worker I/O failure is surfaced via join_worker on subsequent enqueue after disconnect.
#[test]
fn worker_write_failure_surfaces_on_subsequent_enqueue() {
    let dir = TempDir::new();
    let mut dumper = BitmapDumper::new(&BitmapDumpConfig::new(dir.0.clone())).expect("initialize dumper");

    // Pre-create frame_0000.bmp so the worker fails with AlreadyExists and exits.
    fs::write(dir.0.join("frame_0000.bmp"), b"existing").expect("create conflicting bmp");
    dumper
        .dump_rgba_frame_at(0, 1, 1, &[1, 2, 3, 4], None)
        .expect("queue frame 0");

    // Retry enqueueing until the worker has exited and disconnected the channel.
    let mut observed = None;
    for ts in 1..1000 {
        match dumper.dump_rgba_frame_at(ts, 1, 1, &[1, 2, 3, 4], None) {
            Ok(()) => std::thread::sleep(core::time::Duration::from_millis(1)),
            Err(error) => {
                observed = Some(error);
                break;
            }
        }
    }
    let error = observed.expect("worker failure should surface on enqueue");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
}

// oracle: mutant ensures with_bitmap_dump(None) clears dumpbitmapupdates without erasing shared recordingpath/recordingsessionid properties.
#[test]
fn with_bitmap_dump_none_preserves_shared_recording_properties() {
    let dir = TempDir::new();
    let dir_str = dir.0.to_string_lossy().into_owned();

    let mut properties = PropertySet::new();
    properties.insert("DumpBitmapUpdates", 1i64);
    properties.insert("RecordingPath", dir_str.as_str());
    properties.insert("RecordingSessionId", "shared-session");

    let config = minimal_builder()
        .with_property_set(&properties)
        .expect("apply properties")
        .with_bitmap_dump(None)
        .build()
        .expect("build config");
    assert_eq!(config.bitmap_dump(), None);
    assert_eq!(config.properties().dump_bitmap_updates(), None);
    assert_eq!(config.properties().recording_path(), Some(dir_str.as_str()));
    assert_eq!(config.properties().recording_session_id(), Some("shared-session"));
}
