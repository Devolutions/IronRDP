mod chunked_fetch;
mod delayed_rendering;
mod delayed_rendering_integration;
mod file_contents_state_machine;
mod file_contents_validation;
mod file_list_format;
mod file_transfer_capabilities;
mod format;
mod format_data_correlation;
mod format_list_limits;
mod lock_lifecycle;
mod lock_strategy;
mod lock_timeout;
mod loop_detector;
mod path_sanitization;
mod preferred_drop_effect;
mod server_role;
mod upload_and_cleanup;

use expect_test::expect;
use ironrdp_cliprdr::pdu::{
    Capabilities, CapabilitySet, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, ClipboardPdu, ClipboardProtocolVersion, FileContentsFlags, FileContentsRequest,
    FileContentsResponse, FormatDataRequest, FormatDataResponse, FormatList, FormatListResponse, GeneralCapabilitySet,
    LockDataId, PackedMetafileMappingMode,
};
use ironrdp_testsuite_core::encode_decode_test;

// Test blobs from [MS-RDPECLIP]
encode_decode_test! {
    capabilities:
        ClipboardPdu::Capabilities(
            Capabilities {
                capabilities: vec![
                    CapabilitySet::General(
                        GeneralCapabilitySet {
                            version: ClipboardProtocolVersion::V2,
                            general_flags: ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
                                | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
                                | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS,
                        }
                    )
                ]
            }
        ),
        [
            0x07, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x0c, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00,
        ];

    monitor_ready:
        ClipboardPdu::MonitorReady,
        [
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];

    format_list_response:
        ClipboardPdu::FormatListResponse(FormatListResponse::Ok),
        [
            0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];

    lock:
        ClipboardPdu::LockData(LockDataId(8)),
        [
            0x0a, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
            0x08, 0x00, 0x00, 0x00,
        ];

    unlock:
        ClipboardPdu::UnlockData(LockDataId(8)),
        [
            0x0b, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
            0x08, 0x00, 0x00, 0x00,
        ];

    format_data_request:
        ClipboardPdu::FormatDataRequest(FormatDataRequest {
            format: ClipboardFormatId::new(0x0d),
        }),
        [
            0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
            0x0d, 0x00, 0x00, 0x00,
        ];

    format_data_response:
        ClipboardPdu::FormatDataResponse(
            FormatDataResponse::new_data(b"h\0e\0l\0l\0o\0 \0w\0o\0r\0l\0d\0\0\0".as_slice()),
        ),
        [
            0x05, 0x00, 0x01, 0x00, 0x18, 0x00, 0x00, 0x00,
            0x68, 0x00, 0x65, 0x00, 0x6c, 0x00, 0x6c, 0x00,
            0x6f, 0x00, 0x20, 0x00, 0x77, 0x00, 0x6f, 0x00,
            0x72, 0x00, 0x6c, 0x00, 0x64, 0x00, 0x00, 0x00,
        ];

    file_contents_request_size:
        ClipboardPdu::FileContentsRequest(FileContentsRequest {
            stream_id: 2,
            index: 1,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        }),
        [
            0x08, 0x00, 0x00, 0x00, 0x18, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00,
        ];

    file_contents_request_range:
        ClipboardPdu::FileContentsRequest(FileContentsRequest {
            stream_id: 2,
            index: 1,
            flags: FileContentsFlags::RANGE,
            position: 0,
            requested_size: 65536,
            data_id: None,
        }),
        [
            0x08, 0x00, 0x00, 0x00, 0x18, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        ];

    file_contents_response_size:
        ClipboardPdu::FileContentsResponse(FileContentsResponse::new_size_response(2, 44)),
        [
            0x09, 0x00, 0x01, 0x00, 0x0c, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];

    file_contents_response_data:
        ClipboardPdu::FileContentsResponse(FileContentsResponse::new_data_response(
            2,
            b"The quick brown fox jumps over the lazy dog.".as_slice()
        )),
        [
            0x09, 0x00, 0x01, 0x00, 0x30, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x54, 0x68, 0x65, 0x20,
            0x71, 0x75, 0x69, 0x63, 0x6b, 0x20, 0x62, 0x72,
            0x6f, 0x77, 0x6e, 0x20, 0x66, 0x6f, 0x78, 0x20,
            0x6a, 0x75, 0x6d, 0x70, 0x73, 0x20, 0x6f, 0x76,
            0x65, 0x72, 0x20, 0x74, 0x68, 0x65, 0x20, 0x6c,
            0x61, 0x7a, 0x79, 0x20, 0x64, 0x6f, 0x67, 0x2e,
        ];
}

#[test]
fn client_temp_dir_encode_decode_ms_1() {
    // Test blob from [MS-RDPECLIP]
    let input = include_bytes!("../../test_data/pdu/clipboard/client_temp_dir.pdu");

    let decoded_pdu: ClipboardPdu<'_> = ironrdp_core::decode(input).unwrap();

    if let ClipboardPdu::TemporaryDirectory(client_temp_dir) = &decoded_pdu {
        let path = client_temp_dir.temporary_directory_path().unwrap();
        expect![[r"C:\DOCUME~1\ELTONS~1.NTD\LOCALS~1\Temp\cdepotslhrdp_1\_TSABD.tmp"]].assert_eq(&path);
    } else {
        panic!("Expected ClientTemporaryDirectory");
    }

    let encoded = ironrdp_core::encode_vec(&decoded_pdu).unwrap();

    assert_eq!(&encoded, input);
}

#[test]
fn format_list_ms_1() {
    // Test blob from [MS-RDPECLIP]
    let input = include_bytes!("../../test_data/pdu/clipboard/format_list.pdu");

    let decoded_pdu: ClipboardPdu<'_> = ironrdp_core::decode(input).unwrap();

    if let ClipboardPdu::FormatList(format_list) = &decoded_pdu {
        let formats = format_list.get_formats(true).unwrap();

        expect![[r#"
            [
                ClipboardFormat {
                    id: ClipboardFormatId(
                        49156,
                    ),
                    name: Some(
                        ClipboardFormatName(
                            "Native",
                        ),
                    ),
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        3,
                    ),
                    name: None,
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        8,
                    ),
                    name: None,
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        17,
                    ),
                    name: None,
                },
            ]
        "#]]
        .assert_debug_eq(&formats);

        formats
    } else {
        panic!("Expected FormatList");
    };

    let encoded = ironrdp_core::encode_vec(&decoded_pdu).unwrap();

    assert_eq!(&encoded, input);
}

#[test]
fn format_list_ms_2() {
    // Test blob from [MS-RDPECLIP]
    let input = include_bytes!("../../test_data/pdu/clipboard/format_list_2.pdu");

    let decoded_pdu: ClipboardPdu<'_> = ironrdp_core::decode(input).unwrap();

    if let ClipboardPdu::FormatList(format_list) = &decoded_pdu {
        let formats = format_list.get_formats(true).unwrap();

        expect![[r#"
            [
                ClipboardFormat {
                    id: ClipboardFormatId(
                        49290,
                    ),
                    name: Some(
                        ClipboardFormatName(
                            "Rich Text Format",
                        ),
                    ),
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        49477,
                    ),
                    name: Some(
                        ClipboardFormatName(
                            "Rich Text Format Without Objects",
                        ),
                    ),
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        49475,
                    ),
                    name: Some(
                        ClipboardFormatName(
                            "RTF As Text",
                        ),
                    ),
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        1,
                    ),
                    name: None,
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        13,
                    ),
                    name: None,
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        49156,
                    ),
                    name: Some(
                        ClipboardFormatName(
                            "Native",
                        ),
                    ),
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        49166,
                    ),
                    name: Some(
                        ClipboardFormatName(
                            "Object Descriptor",
                        ),
                    ),
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        3,
                    ),
                    name: None,
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        16,
                    ),
                    name: None,
                },
                ClipboardFormat {
                    id: ClipboardFormatId(
                        7,
                    ),
                    name: None,
                },
            ]
        "#]]
        .assert_debug_eq(&formats);

        formats
    } else {
        panic!("Expected FormatList");
    };

    let encoded = ironrdp_core::encode_vec(&decoded_pdu).unwrap();

    assert_eq!(&encoded, input);
}

fn fake_format_list(use_ascii: bool, use_long_format: bool) -> FormatList<'static> {
    let formats = vec![
        ClipboardFormat::new(ClipboardFormatId::new(42)).with_name(ClipboardFormatName::new("Hello")),
        ClipboardFormat::new(ClipboardFormatId::new(24)),
        ClipboardFormat::new(ClipboardFormatId::new(11)).with_name(ClipboardFormatName::new("World")),
    ];

    if use_ascii {
        FormatList::new_ascii(&formats, use_long_format).unwrap()
    } else {
        FormatList::new_unicode(&formats, use_long_format).unwrap()
    }
}

#[test]
fn format_list_all_encodings() {
    // ASCII, short format names
    fake_format_list(true, false);
    // ASCII, long format names
    fake_format_list(true, true);
    // Unicode, short format names
    fake_format_list(false, false);
    // Unicode, long format names
    fake_format_list(false, true);
}

fn short_format_names(formats: &[ClipboardFormat], use_ascii: bool) -> Vec<String> {
    let list = if use_ascii {
        FormatList::new_ascii(formats, false).unwrap()
    } else {
        FormatList::new_unicode(formats, false).unwrap()
    };
    let decoded = list.get_formats(false).unwrap();
    assert_eq!(decoded.len(), formats.len());
    decoded
        .iter()
        .zip(formats)
        .map(|(decoded, format)| {
            assert_eq!(decoded.id, format.id);
            decoded
                .name
                .as_ref()
                .map(|name| name.value().to_owned())
                .unwrap_or_default()
        })
        .collect()
}

// A short format name is a 32-byte null-terminated block, and a name that does not fit MUST be
// truncated ([MS-RDPECLIP] 2.2.3.1.1.1): 15 UTF-16 units or 31 ANSI bytes, before the terminator.
// Each entry stays in its own 36 bytes, so the formats after a long name keep their IDs and names.
#[test]
fn short_format_names_truncate_long_names() {
    let formats = [
        ClipboardFormat::new(ClipboardFormatId::new(0xC001))
            .with_name(ClipboardFormatName::new("FileGroupDescriptorW")),
        ClipboardFormat::new(ClipboardFormatId::new(0xC002))
            .with_name(ClipboardFormatName::new("application/x-moz-nativehtml-long")),
        ClipboardFormat::new(ClipboardFormatId::new(0xC003)).with_name(ClipboardFormatName::new("HTML Format")),
        ClipboardFormat::new(ClipboardFormatId::new(13)),
    ];

    expect![[r#"
        [
            "FileGroupDescri",
            "application/x-m",
            "HTML Format",
            "",
        ]
    "#]]
    .assert_debug_eq(&short_format_names(&formats, false));
    expect![[r#"
        [
            "FileGroupDescriptorW",
            "application/x-moz-nativehtml-lo",
            "HTML Format",
            "",
        ]
    "#]]
    .assert_debug_eq(&short_format_names(&formats, true));
}

// Truncation cuts between characters: a character whose encoding would cross the 32-byte block's
// terminator is dropped whole, so the name never ends in half a surrogate pair or UTF-8 sequence.
#[test]
fn short_format_names_truncate_between_characters() {
    // 14 UTF-16 units, then a surrogate pair that would take the 15th and 16th.
    let unicode = format!("{}😀", "a".repeat(14));
    // 30 bytes, then a two-byte character that would take the 31st and 32nd.
    let ansi = format!("{}é", "a".repeat(30));
    let formats = [
        ClipboardFormat::new(ClipboardFormatId::new(0xC001)).with_name(ClipboardFormatName::new(unicode)),
        ClipboardFormat::new(ClipboardFormatId::new(0xC002)).with_name(ClipboardFormatName::new(ansi)),
    ];

    let unicode_names = short_format_names(&formats, false);
    assert_eq!(unicode_names[0], "a".repeat(14));
    let ansi_names = short_format_names(&formats, true);
    assert_eq!(ansi_names[1], "a".repeat(30));
}

#[test]
fn metafile_pdu_ms() {
    // Test blob from [MS-RDPECLIP]
    let input = include_bytes!("../../test_data/pdu/clipboard/metafile.pdu");

    let decoded_pdu: ClipboardPdu<'_> = ironrdp_core::decode(input).unwrap();

    if let ClipboardPdu::FormatDataResponse(response) = &decoded_pdu {
        let metafile = response.to_metafile().unwrap();

        assert_eq!(metafile.mapping_mode, PackedMetafileMappingMode::ANISOTROPIC);
        assert_eq!(metafile.x_ext, 556);
        assert_eq!(metafile.y_ext, 423);

        // Just check some known arbitrary byte in raw metafile data
        assert_eq!(metafile.data[metafile.data.len() - 6], 0x03);
    } else {
        panic!("Expected FormatDataResponse");
    };

    let encoded = ironrdp_core::encode_vec(&decoded_pdu).unwrap();

    assert_eq!(&encoded, input);
}

#[test]
fn palette_pdu_ms() {
    // Test blob from [MS-RDPECLIP]
    let input = include_bytes!("../../test_data/pdu/clipboard/palette.pdu");

    let decoded_pdu: ClipboardPdu<'_> = ironrdp_core::decode(input).unwrap();

    if let ClipboardPdu::FormatDataResponse(response) = &decoded_pdu {
        let palette = response.to_palette().unwrap();

        assert_eq!(palette.entries.len(), 216);

        // Chack known palette color
        assert_eq!(palette.entries[53].red, 0xff);
        assert_eq!(palette.entries[53].green, 0x66);
        assert_eq!(palette.entries[53].blue, 0x33);
        assert_eq!(palette.entries[53].extra, 0x00);
    } else {
        panic!("Expected FormatDataResponse");
    };

    let encoded = ironrdp_core::encode_vec(&decoded_pdu).unwrap();

    assert_eq!(&encoded, input);
}

#[test]
fn file_list_pdu_ms() {
    // Test blob from [MS-RDPECLIP]
    let input = include_bytes!("../../test_data/pdu/clipboard/file_list.pdu");

    let decoded_pdu: ClipboardPdu<'_> = ironrdp_core::decode(input).unwrap();

    if let ClipboardPdu::FormatDataResponse(response) = &decoded_pdu {
        let file_list = response.to_file_list().unwrap();

        expect![[r#"
            [
                FileDescriptor {
                    attributes: Some(
                        ClipboardFileAttributes(
                            ARCHIVE,
                        ),
                    ),
                    last_write_time: Some(
                        129010042240261384,
                    ),
                    file_size: Some(
                        44,
                    ),
                    name: "File1.txt",
                    relative_path: None,
                },
                FileDescriptor {
                    attributes: Some(
                        ClipboardFileAttributes(
                            ARCHIVE,
                        ),
                    ),
                    last_write_time: Some(
                        129010042240261384,
                    ),
                    file_size: Some(
                        10,
                    ),
                    name: "File2.txt",
                    relative_path: None,
                },
            ]
        "#]]
        .assert_debug_eq(&file_list.files)
    } else {
        panic!("Expected FormatDataResponse");
    };

    let encoded = ironrdp_core::encode_vec(&decoded_pdu).unwrap();

    assert_eq!(&encoded, input);
}

// oracle: spec MS-RDPECLIP §2.2.2.3 requires a terminated path within the 520-byte field.
#[test]
fn temporary_directory_reserves_a_terminator() {
    use ironrdp_cliprdr::pdu::ClientTemporaryDirectory;
    let path = format!("C:\\{}{}", "a".repeat(254), "\u{1f600}");
    let directory = ClientTemporaryDirectory::new(&path).unwrap();
    assert_eq!(directory.temporary_directory_path().unwrap(), path);
    assert!(ClientTemporaryDirectory::new(&format!("{path}b")).is_err());
    assert!(ClientTemporaryDirectory::new("C:\\a\0b").is_err());
}

// oracle: spec MS-RDPECLIP §2.2.5.2.3.1. The receiver would truncate the name at the first embedded null.
#[test]
fn file_descriptor_rejects_embedded_nulls() {
    let file = ironrdp_cliprdr::pdu::FileDescriptor::new("safe\0other");
    assert!(ironrdp_core::encode_vec(&file).is_err());
}

// oracle: mutant drops the last complete unit of an unterminated field
#[test]
fn clipboard_names_keep_all_unterminated_units() {
    assert_clipboard_names(&[b'A', 0].repeat(260), &"A".repeat(260));
}

// oracle: spec MS-RDPECLIP 2.2.2.3 and 2.2.5.2.3.1 require null-terminated fields.
#[test]
fn clipboard_names_stop_at_the_first_null() {
    let mut name = [b'A', 0].repeat(260);
    name[2] = 0;
    assert_clipboard_names(&name, "A");
}

fn assert_clipboard_names(name: &[u8], expected: &str) {
    use ironrdp_cliprdr::pdu::{ClientTemporaryDirectory, FileDescriptor};
    let mut descriptor = vec![0; 72];
    descriptor.extend_from_slice(name);
    let file = ironrdp_core::decode::<FileDescriptor>(&descriptor).unwrap();
    assert_eq!(file.name, expected);

    let mut directory = vec![0; 2];
    directory.extend_from_slice(&520u32.to_le_bytes());
    directory.extend_from_slice(name);
    let dir = ironrdp_core::decode::<ClientTemporaryDirectory<'_>>(&directory).unwrap();
    assert_eq!(dir.temporary_directory_path().unwrap(), expected);
}

// oracle: mutant. Scanning beyond the aligned terminator would include the lone surrogate.
#[test]
fn unicode_clipboard_text_ignores_invalid_units_after_the_terminator() {
    let response = ironrdp_cliprdr::pdu::FormatDataResponse::new_data(vec![65, 0, 0, 0, 0, 0xd8]);
    assert_eq!(response.to_unicode_string().unwrap(), "A");
}
