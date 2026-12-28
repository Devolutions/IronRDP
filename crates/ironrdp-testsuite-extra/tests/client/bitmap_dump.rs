use std::fs;
use std::io;
use std::path::PathBuf;

use ironrdp_cfg::PropertySetExt as _;
use ironrdp_client::bitmap_dump::{
    BitmapDumpConfig, BitmapDumper, METADATA_FILE_NAME, METADATA_HEADER, bounding_update_region, generate_session_id,
    validate_session_id,
};
use ironrdp_client::config::{ConfigBuilder, Destination};
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_propertyset::PropertySet;
use ironrdp_viewer::cli::ViewerConfig;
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

    // 2x2 RGBA pixels: red, green, blue, white.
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

// oracle: mutant rejects path traversal and multi-segment session ids that could write outside recordingPath.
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

// oracle: mutant prevents clobbering an existing dump directory's metadata file.
#[test]
fn existing_metadata_file_is_not_overwritten() {
    let dir = TempDir::new();
    let config = BitmapDumpConfig::new(dir.0.clone());
    let dumper = BitmapDumper::new(&config).expect("first dumper");
    dumper.finish().expect("finish first dumper");

    let error = BitmapDumper::new(&config).err().expect("second dumper must fail");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
}

// oracle: mutant validates frame geometry and update bounds before queueing work.
#[test]
fn dump_rejects_invalid_dimensions_buffer_length_and_update_region() {
    let dir = TempDir::new();
    let mut dumper = BitmapDumper::new(&BitmapDumpConfig::new(dir.0.clone())).expect("initialize dumper");

    let zero = dumper.dump_rgba_frame_at(0, 0, 1, &[], None).unwrap_err();
    assert_eq!(zero.kind(), io::ErrorKind::InvalidInput);

    let short = dumper.dump_rgba_frame_at(0, 2, 2, &[0; 12], None).unwrap_err();
    assert_eq!(short.kind(), io::ErrorKind::InvalidInput);

    let out_of_bounds = dumper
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
    assert_eq!(out_of_bounds.kind(), io::ErrorKind::InvalidInput);

    let summary = dumper.finish().expect("finish empty dumper");
    assert_eq!(summary.frame_count, 0);
}

// oracle: property commutative (bounding rectangle of disjoint damage regions is order-independent and clamped).
#[test]
fn bounding_update_region_merges_and_clamps_damage_rectangles() {
    let regions = [
        InclusiveRectangle {
            left: 10,
            top: 20,
            right: 25,
            bottom: 30,
        },
        InclusiveRectangle {
            left: 5,
            top: 15,
            right: 120,
            bottom: 40,
        },
        // Inverted rectangle must be ignored.
        InclusiveRectangle {
            left: 50,
            top: 10,
            right: 40,
            bottom: 20,
        },
    ];

    let merged = bounding_update_region(100, 50, &regions).expect("valid union");
    assert_eq!(
        merged,
        InclusiveRectangle {
            left: 5,
            top: 15,
            right: 99,
            bottom: 40,
        }
    );

    assert_eq!(bounding_update_region(0, 50, &regions), None);
    assert_eq!(bounding_update_region(100, 50, &[]), None);
}

// oracle: reference Devolutions/MsRdpEx@2f573d3b00e9:dll/RdpSettings.cpp (DumpBitmapUpdates, RecordingPath, RecordingSessionId properties).
#[test]
fn property_set_and_viewer_cli_configure_bitmap_dump() {
    let dir = TempDir::new();
    let dir_str = dir.0.to_string_lossy().into_owned();

    // Case-insensitive .rdp properties matching MsRdpEx.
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

    // Explicitly disabling via DumpBitmapUpdates:i:0 clears bitmap dumping and keeps exported properties consistent.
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

    // Layered overlays resolve RecordingPath and RecordingSessionId from merged properties when enabled later.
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

    // Invalid RecordingSessionId fails at build time.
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

    // Viewer CLI flags wire into Config::bitmap_dump().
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

// oracle: regression https://github.com/Devolutions/IronRDP/pull/2952#discussion_r5078526448
#[test]
fn generated_session_ids_are_unique_within_same_process() {
    let first = generate_session_id();
    let second = generate_session_id();
    assert_ne!(first, second);
    validate_session_id(&first).expect("valid generated session id");
    validate_session_id(&second).expect("valid generated session id");
}
