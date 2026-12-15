//! The platform-independent parts of `ironrdp-rdptwain-native`: the conversions between the wire structures and the
//! ones `DSM_Entry` takes, the file transfer state, the framing of Windows App's proxy pipe, and the bound on the
//! requests that wait for the worker thread.
//!
//! Expected layouts come from the TWAIN 2.4 specification (`twain.h`, 2-byte packing) and from
//! `crates/ironrdp-rdptwain/PROTOCOL.md`.

use std::fs;
use std::path::PathBuf;

use ironrdp_rdptwain::twain::{
    Capability, Container, Operation, Range, ResponseBody, TWRC_FAILURE, TWRC_XFERDONE, TwainResponse,
};
use ironrdp_rdptwain_native::file_transfer::{FileTransfer, MAX_CHUNK_SIZE};
use ironrdp_rdptwain_native::layout::{
    IMAGE_INFO_SIZE, capability_from_native, container_to_native, image_info_to_wire, packed_dib_len,
};
use ironrdp_rdptwain_native::pending::{MAX_PENDING_BYTES, MAX_PENDING_REQUESTS, PendingRequests};
use ironrdp_rdptwain_native::proxy_frame::{Attachment, attach_request, parse_attach_response, with_trailer};
use rstest::rstest;

const TWTY_UINT16: u16 = 4;
const TWTY_FRAME: u16 = 8;
const TWON_ARRAY: u16 = 3;
const TWON_ENUMERATION: u16 = 4;
const TWON_ONEVALUE: u16 = 5;
const TWON_RANGE: u16 = 6;

// oracle: spec TWAIN 2.4 twain.h, whose TW_ONEVALUE holds Item in a TW_UINT32 slot
#[test]
fn one_value_item_smaller_than_32_bits_fills_a_32_bit_slot() {
    let capability = Capability {
        cap: 0x0101,
        container: Container::OneValue {
            item_type: TWTY_UINT16,
            item: vec![0x02, 0x00],
        },
    };

    assert_eq!(
        container_to_native(&capability),
        Some(vec![
            0x04, 0x00, // ItemType
            0x02, 0x00, 0x00, 0x00, // Item slot
        ])
    );
}

// oracle: spec TWAIN 2.4 specification, chapter 4, which stores a TW_ONEVALUE item larger than 32 bits in full
#[test]
fn one_value_item_larger_than_32_bits_keeps_its_size() {
    let frame: Vec<u8> = (1..=16).collect();
    let capability = Capability {
        cap: 0x1154,
        container: Container::OneValue {
            item_type: TWTY_FRAME,
            item: frame.clone(),
        },
    };

    let mut expected = vec![0x08, 0x00];
    expected.extend_from_slice(&frame);
    assert_eq!(container_to_native(&capability), Some(expected));
}

// oracle: spec TWAIN 2.4 twain.h, whose TW_ARRAY, TW_ENUMERATION and TW_RANGE have the wire layout in memory
#[rstest]
#[case::array(
    Container::Array { item_type: TWTY_UINT16, num_items: 2, items: vec![0x01, 0x00, 0x02, 0x00] },
    vec![
        0x04, 0x00, // ItemType
        0x02, 0x00, 0x00, 0x00, // NumItems
        0x01, 0x00, 0x02, 0x00, // ItemList
    ],
)]
#[case::enumeration(
    Container::Enumeration {
        item_type: TWTY_UINT16,
        num_items: 2,
        current_index: 1,
        default_index: 0,
        items: vec![0x01, 0x00, 0x02, 0x00],
    },
    vec![
        0x04, 0x00, // ItemType
        0x02, 0x00, 0x00, 0x00, // NumItems
        0x01, 0x00, 0x00, 0x00, // CurrentIndex
        0x00, 0x00, 0x00, 0x00, // DefaultIndex
        0x01, 0x00, 0x02, 0x00, // ItemList
    ],
)]
#[case::range(
    Container::Range(Range {
        item_type: TWTY_UINT16,
        min_value: 75,
        max_value: 600,
        step_size: 75,
        default_value: 150,
        current_value: 300,
    }),
    vec![
        0x04, 0x00, // ItemType
        0x4B, 0x00, 0x00, 0x00, // MinValue
        0x58, 0x02, 0x00, 0x00, // MaxValue
        0x4B, 0x00, 0x00, 0x00, // StepSize
        0x96, 0x00, 0x00, 0x00, // DefaultValue
        0x2C, 0x01, 0x00, 0x00, // CurrentValue
    ],
)]
fn container_memory_round_trips_through_the_wire_layout(#[case] container: Container, #[case] native: Vec<u8>) {
    let capability = Capability { cap: 0x0118, container };

    assert_eq!(container_to_native(&capability).as_ref(), Some(&native));
    assert_eq!(
        capability_from_native(0x0118, capability.container.con_type(), Some(&native)),
        capability
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Capability, where a MSG_GET request carries TWON_DONTCARE16 and no container
#[test]
fn container_without_memory_has_no_native_bytes() {
    let capability = Capability {
        cap: 0x0101,
        container: Container::Other(0xFFFF),
    };

    assert_eq!(container_to_native(&capability), None);
}

// oracle: spec TWAIN 2.4 twain.h, whose TW_ONEVALUE holds a TW_UINT16 item in the low bytes of a TW_UINT32 slot
#[test]
fn one_value_memory_drops_the_unused_bytes_of_its_slot() {
    let native = [
        0x04, 0x00, // ItemType
        0x02, 0x00, 0xCC, 0xCC, // Item slot with unused high bytes
    ];

    assert_eq!(
        capability_from_native(0x0101, TWON_ONEVALUE, Some(&native)),
        Capability {
            cap: 0x0101,
            container: Container::OneValue {
                item_type: TWTY_UINT16,
                item: vec![0x02, 0x00],
            },
        }
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Bodies, where the proxy answers a container it cannot read with Cap 0 and ConType 0
#[rstest]
#[case::no_memory(TWON_ONEVALUE, None)]
#[case::one_value_shorter_than_its_slot(TWON_ONEVALUE, Some(vec![0x04, 0x00, 0x02, 0x00]))]
#[case::array_items_past_the_memory(TWON_ARRAY, Some(vec![0x04, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00]))]
#[case::enumeration_without_its_indexes(TWON_ENUMERATION, Some(vec![0x04, 0x00, 0x00, 0x00, 0x00, 0x00]))]
#[case::range_cut_short(TWON_RANGE, Some(vec![0x04, 0x00, 0x01, 0x00, 0x00, 0x00]))]
fn unreadable_container_memory_yields_the_failure_capability(#[case] con_type: u16, #[case] native: Option<Vec<u8>>) {
    assert_eq!(
        capability_from_native(0x0101, con_type, native.as_deref()),
        Capability::default()
    );
}

// oracle: spec TWAIN 2.4 twain.h TW_IMAGEINFO, with the reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Image info, which sends BitsPerPixel before BitsPerSample
#[test]
fn image_info_moves_bits_per_pixel_before_bits_per_sample() {
    let mut native = vec![0u8; IMAGE_INFO_SIZE];
    native[..16].copy_from_slice(&[0x11; 16]); // XResolution, YResolution, ImageWidth, ImageLength
    native[16..18].copy_from_slice(&[0x03, 0x00]); // SamplesPerPixel
    native[18..34].copy_from_slice(&[
        0x08, 0x00, 0x08, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]); // BitsPerSample
    native[34..36].copy_from_slice(&[0x18, 0x00]); // BitsPerPixel
    native[36..42].copy_from_slice(&[0x00, 0x00, 0x02, 0x00, 0x05, 0x00]); // Planar, PixelType, Compression

    let wire = image_info_to_wire(&native).expect("image info fits");

    let mut expected = native[..18].to_vec();
    expected.extend_from_slice(&[0x18, 0x00]); // BitsPerPixel
    expected.extend_from_slice(&native[18..34]); // BitsPerSample
    expected.extend_from_slice(&native[36..42]);
    assert_eq!(wire.as_slice(), expected.as_slice());
    assert_eq!(image_info_to_wire(&native[..IMAGE_INFO_SIZE - 1]), None);
}

/// Returns a packed DIB with a 40-byte `BITMAPINFOHEADER` followed by `trailing` zero bytes.
fn dib(
    width: i32,
    height: i32,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    colors_used: u32,
    trailing: usize,
) -> Vec<u8> {
    let mut dib = Vec::with_capacity(40 + trailing);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&width.to_le_bytes()); // biWidth
    dib.extend_from_slice(&height.to_le_bytes()); // biHeight
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&bit_count.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&compression.to_le_bytes()); // biCompression
    dib.extend_from_slice(&size_image.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&[0; 8]); // biXPelsPerMeter, biYPelsPerMeter
    dib.extend_from_slice(&colors_used.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&[0; 4]); // biClrImportant
    dib.resize(40 + trailing, 0);
    dib
}

// oracle: spec Win32 BITMAPINFOHEADER documentation: 4-byte aligned rows, a 1 << biBitCount palette when biClrUsed is 0 at 8
// bits per pixel or fewer, and three color masks after a 40-byte header with BI_BITFIELDS
#[rstest]
#[case::eight_bits_with_a_full_palette(dib(2, 2, 8, 0, 0, 0, 2000), 40 + 256 * 4 + 4 * 2)]
#[case::one_bit_with_a_short_palette(dib(9, -3, 1, 0, 0, 2, 100), 40 + 2 * 4 + 4 * 3)]
#[case::twenty_four_bits_with_padded_rows(dib(3, 2, 24, 0, 0, 0, 100), 40 + 12 * 2)]
#[case::bitfields_with_color_masks(dib(3, 1, 32, 3, 0, 0, 100), 40 + 3 * 4 + 12)]
#[case::size_image_given(dib(3, 2, 24, 0, 30, 0, 100), 40 + 30)]
#[case::pixels_cut_short(dib(100, 100, 24, 0, 0, 0, 10), 50)]
fn packed_dib_length_counts_the_header_palette_and_pixels(#[case] dib: Vec<u8>, #[case] expected: usize) {
    assert_eq!(packed_dib_len(&dib), Some(expected));
}

// oracle: spec Win32 BITMAPINFOHEADER documentation, whose biSize is 40 where a BITMAPCOREHEADER's is 12
#[test]
fn packed_dib_without_a_bitmap_info_header_has_no_length() {
    let mut short_header = dib(1, 1, 24, 0, 0, 0, 8);
    short_header[..4].copy_from_slice(&12u32.to_le_bytes()); // BITMAPCOREHEADER

    assert_eq!(packed_dib_len(&short_header), None);
    assert_eq!(packed_dib_len(&[0x28, 0x00]), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Proxy pipe
#[test]
fn attach_request_carries_the_process_id() {
    assert_eq!(
        attach_request(0x1234_5678),
        [
            0x1C, 0x00, // operation: attach request
            0x00, 0x00, // msg
            0x0C, 0x00, 0x00, 0x00, // frameLength
            0x78, 0x56, 0x34, 0x12, // ProcessId
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Proxy pipe
#[rstest]
#[case::attach_response(
    vec![0x1D, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x00, 0x00, 0x00],
    Some(Attachment { cookie: 0x0403_0201, attachment_id: 5 }),
)]
#[case::other_operation(
    vec![0x1C, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x00, 0x00, 0x00],
    None,
)]
#[case::frame_length_mismatch(
    vec![0x1D, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x00, 0x00, 0x00],
    None,
)]
#[case::without_the_attachment_id(vec![0x1D, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04], None)]
fn attach_response_yields_the_cookie_and_attachment_id(#[case] frame: Vec<u8>, #[case] expected: Option<Attachment>) {
    assert_eq!(parse_attach_response(&frame), expected);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Proxy pipe, whose forwarded requests count the trailer in frameLength
#[test]
fn forwarded_request_ends_with_the_attachment_trailer() {
    let request = [
        0x09, 0x00, // operation: status request
        0x01, 0x00, // MSG_GET
        0x08, 0x00, 0x00, 0x00, // frameLength
    ];
    let attachment = Attachment {
        cookie: 0xAABB_CCDD,
        attachment_id: 7,
    };

    assert_eq!(
        with_trailer(&request, attachment),
        Some(vec![
            0x09, 0x00, // operation
            0x01, 0x00, // msg
            0x14, 0x00, 0x00, 0x00, // frameLength: 8 + 12
            b'T', b'W', b'N', b'1', // magic
            0xDD, 0xCC, 0xBB, 0xAA, // cookie
            0x07, 0x00, 0x00, 0x00, // attachment ID
        ])
    );
    assert_eq!(with_trailer(&request[..7], attachment), None);
}

/// A fresh directory for the transfer files of one test, removed when dropped.
struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ironrdp-twain-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test directory");
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The total size, offset and bytes of a file transfer chunk, or `None` for another response.
fn chunk_of(response: &TwainResponse) -> Option<(u32, u32, &[u8])> {
    match &response.body {
        ResponseBody::ImageFileXfer {
            total_size,
            offset,
            chunk,
        } => Some((*total_size, *offset, chunk)),
        _ => None,
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Image file transfer
#[test]
fn file_transfer_runs_once_then_serves_chunks_and_deletes_the_file() {
    let directory = TestDirectory::new("chunks");
    let mut transfer = FileTransfer::new();
    let file = transfer.set_up(&directory.0, 0).expect("set up").to_owned();
    let content: Vec<u8> = (0..MAX_CHUNK_SIZE + 5)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    let mut runs = 0;

    assert!(file.file_name().unwrap().to_string_lossy().starts_with("TWN"));
    assert_eq!(file.extension().unwrap(), "tif");
    let first = transfer.request(Some(0), || {
        runs += 1;
        fs::write(&file, &content).expect("write transfer file");
        TWRC_XFERDONE
    });
    let second = transfer.request(Some(u32::try_from(MAX_CHUNK_SIZE).unwrap()), || {
        runs += 1;
        TWRC_FAILURE
    });

    assert_eq!(runs, 1);
    assert_eq!(first.return_code, TWRC_XFERDONE);
    let total_size = u32::try_from(content.len()).unwrap();
    assert_eq!(chunk_of(&first), Some((total_size, 0, &content[..MAX_CHUNK_SIZE])));
    assert_eq!(second.return_code, TWRC_XFERDONE);
    assert_eq!(
        chunk_of(&second),
        Some((
            total_size,
            u32::try_from(MAX_CHUNK_SIZE).unwrap(),
            &content[MAX_CHUNK_SIZE..]
        ))
    );
    // The chunk that reaches the end of the file deletes it.
    assert!(!file.exists());
    assert_eq!(transfer.file(), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Image file transfer
#[test]
fn file_transfer_reports_a_failed_transfer_and_keeps_the_file_set_up() {
    let directory = TestDirectory::new("failed");
    let mut transfer = FileTransfer::new();
    let file = transfer.set_up(&directory.0, 2).expect("set up").to_owned();

    let response = transfer.request(None, || 0x0004 /* TWRC_CANCEL */);

    assert_eq!(
        response,
        TwainResponse {
            return_code: 0x0004,
            body: ResponseBody::empty(Operation::ImageFileXfer),
        }
    );
    assert_eq!(file.extension().unwrap(), "bmp");
    assert_eq!(transfer.file(), Some(file.as_path()));
    // A chunk past the start before the transfer ran is refused.
    assert_eq!(
        transfer.request(Some(10), || panic!("the transfer must not run")),
        TwainResponse::failure(Operation::ImageFileXfer)
    );
    drop(transfer);
    assert!(!file.exists());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Image file transfer, where every request needs a file set up by the last MSG_SET
#[test]
fn file_transfer_without_a_set_up_file_fails() {
    let mut transfer = FileTransfer::new();

    assert_eq!(
        transfer.request(Some(0), || panic!("the transfer must not run")),
        TwainResponse::failure(Operation::ImageFileXfer)
    );
}

// oracle: mutant the bound admits a request past MAX_PENDING_REQUESTS, or never gives back a released one
#[test]
fn pending_requests_stop_at_the_request_bound_until_one_is_released() {
    let pending = PendingRequests::default();
    for _ in 0..MAX_PENDING_REQUESTS {
        assert!(pending.try_admit(16));
    }

    assert!(!pending.try_admit(16));
    pending.release(16);
    assert!(pending.try_admit(16));
}

// oracle: mutant the bound admits bytes past MAX_PENDING_BYTES, or overflows on a huge request
#[test]
fn pending_requests_stop_at_the_byte_bound() {
    let pending = PendingRequests::default();
    assert!(!pending.try_admit(usize::MAX));
    assert!(pending.try_admit(MAX_PENDING_BYTES - 1));

    assert!(!pending.try_admit(2));
    assert!(pending.try_admit(1));
    pending.release(MAX_PENDING_BYTES - 1);
    assert!(pending.try_admit(MAX_PENDING_BYTES - 1));
}

// oracle: mutant the worker admits a request past MAX_PENDING_REQUESTS while its backend is busy, or never gives back the requests it ran
#[cfg(windows)]
#[test]
fn the_worker_refuses_requests_past_the_bound_until_its_backend_catches_up() {
    use core::time::Duration;
    use std::sync::{Arc, mpsc};

    use ironrdp_rdptwain::twain::{RequestBody, TWRC_SUCCESS, TwainRequest};

    const CHANNEL_ID: u32 = 7;
    const TIMEOUT: Duration = Duration::from_secs(10);

    let status = || TwainRequest {
        msg: 1, // MSG_GET
        body: RequestBody::Status,
    };
    let success = TwainResponse {
        return_code: TWRC_SUCCESS,
        body: ResponseBody::empty(Operation::Status),
    };
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (responses_tx, responses_rx) = mpsc::channel();
    let backend_response = success.clone();
    let mut handler = ironrdp_rdptwain_native::__test_worker_handler(
        Arc::new(move |channel_id, response| {
            let _ = responses_tx.send((channel_id, response));
        }),
        move |_| {
            let _ = started_tx.send(());
            // Blocks until the test drops the sender, as a data source showing its user interface does.
            let _ = release_rx.recv();
            Some(backend_response.clone())
        },
    );

    assert_eq!(handler.handle_request(CHANNEL_ID, status()), None);
    started_rx
        .recv_timeout(TIMEOUT)
        .expect("the backend runs the first request");
    for _ in 0..MAX_PENDING_REQUESTS {
        assert_eq!(handler.handle_request(CHANNEL_ID, status()), None);
    }
    assert_eq!(
        handler.handle_request(CHANNEL_ID, status()),
        Some(TwainResponse::failure(Operation::Status))
    );

    drop(release_tx);
    for _ in 0..=MAX_PENDING_REQUESTS {
        let response = responses_rx
            .recv_timeout(TIMEOUT)
            .expect("a queued request is answered");
        assert_eq!(response, (CHANNEL_ID, success.clone()));
    }
    assert_eq!(handler.handle_request(CHANNEL_ID, status()), None);
    let response = responses_rx
        .recv_timeout(TIMEOUT)
        .expect("a request after the queue drained is answered");
    assert_eq!(response, (CHANNEL_ID, success));
}
