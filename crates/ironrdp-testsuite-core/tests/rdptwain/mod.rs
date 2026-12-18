//! Expected bytes and behavior come from the Windows App 2.0.1747.0 client and its `RdpTwainProxy.exe` helper, the only
//! implementation of this channel, as `crates/ironrdp-rdptwain/PROTOCOL.md` records it.

mod codec;

use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_dvc::pdu::{DrdynvcClientPdu, DrdynvcDataPdu};
use ironrdp_rdptwain::twain::{
    Capability, Container, Fix32, ImageInfo, ImageMemXfer, Operation, RequestBody, ResponseBody, TWRC_SUCCESS,
    TWRC_XFERDONE, TwStr, TwainRequest, TwainResponse,
};
use ironrdp_rdptwain::{TwainClient, TwainHandler, encode_response};
use rstest::rstest;

const CHANNEL_ID: u32 = 5;

type Reply = Box<dyn FnMut(&TwainRequest) -> Option<TwainResponse> + Send>;

/// Records every request and answers with `reply`.
struct RecordingHandler {
    requests: Arc<Mutex<Vec<TwainRequest>>>,
    reply: Reply,
}

impl TwainHandler for RecordingHandler {
    fn handle_request(&mut self, channel_id: u32, request: TwainRequest) -> Option<TwainResponse> {
        assert_eq!(channel_id, CHANNEL_ID);
        let response = (self.reply)(&request);
        self.requests.lock().unwrap().push(request);
        response
    }
}

fn started_client(reply: Reply) -> (TwainClient, Arc<Mutex<Vec<TwainRequest>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut client = TwainClient::new(Box::new(RecordingHandler {
        requests: Arc::clone(&requests),
        reply,
    }));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, requests)
}

/// Wraps a data-plane frame in a TWAIN message PDU.
fn twain_message(frame: &[u8]) -> Vec<u8> {
    let payload_length = u64::try_from(frame.len()).unwrap();
    let mut pdu = vec![0x03, 0x00]; // TWAIN_MESSAGE
    pdu.extend_from_slice(&(18 + payload_length).to_le_bytes()); // pduLength
    pdu.extend_from_slice(&payload_length.to_le_bytes()); // payloadLength
    pdu.extend_from_slice(frame);
    pdu
}

/// Processes one channel PDU and returns the encoded replies.
fn process(client: &mut TwainClient, pdu: &[u8]) -> Vec<Vec<u8>> {
    client
        .process(CHANNEL_ID, pdu)
        .expect("process PDU")
        .iter()
        .map(|message| encode_vec(message.as_ref()).expect("encode DVC message"))
        .collect()
}

/// Returns a 34-byte `TW_STR32` holding `text`.
fn str32(text: &[u8]) -> [u8; 34] {
    let mut bytes = [0; 34];
    bytes[..text.len()].copy_from_slice(text);
    bytes
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Channel PDUs
#[test]
fn server_ready_is_answered_with_a_version_1_client_ready() {
    let (mut client, _) = started_client(Box::new(|_| None));
    let server_ready = [
        0x01, 0x00, // SERVER_READY
        0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // pduLength
        0x00, 0x00, 0x02, 0x00, // protocolVersion 2, answered with 1 regardless
        0x07, 0x00, 0x00, 0x00, // protocolFlags
    ];

    let replies = process(&mut client, &server_ready);

    assert_eq!(
        replies,
        [vec![
            0x02, 0x00, // CLIENT_READY
            0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // pduLength
            0x00, 0x00, 0x01, 0x00, // protocolVersion 1
            0x00, 0x00, 0x00, 0x00, // protocolFlags
        ]]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Identity
#[test]
fn identity_get_returns_the_scanner_identity_in_a_twain_message() {
    let (mut client, requests) = started_client(Box::new(|_| {
        Some(TwainResponse {
            return_code: TWRC_SUCCESS,
            body: ResponseBody::Identity(ironrdp_rdptwain::twain::Identity {
                id: 0x0102_0304,
                version: ironrdp_rdptwain::twain::Version {
                    major_num: 1,
                    minor_num: 2,
                    language: 13,
                    country: 1,
                    info: TwStr::new(b"1.2"),
                },
                protocol_major: 2,
                protocol_minor: 4,
                supported_groups: 0x0000_0003,
                manufacturer: TwStr::new(b"Contoso"),
                product_family: TwStr::new(b"Flatbed"),
                product_name: TwStr::new(b"Scan 1"),
            }),
        })
    }));
    let request = [
        0x01, 0x00, // operation: identity request
        0x01, 0x00, // MSG_GET
        0x08, 0x00, 0x00, 0x00, // frameLength
    ];

    let replies = process(&mut client, &twain_message(&request));

    assert_eq!(
        *requests.lock().unwrap(),
        [TwainRequest {
            msg: 0x0001,
            body: RequestBody::Identity(None),
        }]
    );
    let mut expected = vec![
        0x03, 0x00, // TWAIN_MESSAGE
        0xB6, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // pduLength: 18 + 164
        0xA4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // payloadLength
        0x02, 0x00, // operation: identity response
        0x00, 0x00, // TWRC_SUCCESS
        0xA4, 0x00, 0x00, 0x00, // frameLength: 8 + 156
        0x04, 0x03, 0x02, 0x01, // Id
        0x01, 0x00, // MajorNum
        0x02, 0x00, // MinorNum
        0x0D, 0x00, // Language
        0x01, 0x00, // Country
    ];
    expected.extend_from_slice(&str32(b"1.2")); // Info
    expected.extend_from_slice(&[
        0x02, 0x00, // ProtocolMajor
        0x04, 0x00, // ProtocolMinor
        0x03, 0x00, 0x00, 0x00, // SupportedGroups
    ]);
    expected.extend_from_slice(&str32(b"Contoso")); // Manufacturer
    expected.extend_from_slice(&str32(b"Flatbed")); // ProductFamily
    expected.extend_from_slice(&str32(b"Scan 1")); // ProductName
    assert_eq!(replies, [expected]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Capability
#[test]
fn one_value_capability_request_reaches_the_handler() {
    let (mut client, requests) = started_client(Box::new(|_| None));
    let request = [
        0x03, 0x00, // operation: capability request
        0x06, 0x00, // MSG_SET
        0x10, 0x00, 0x00, 0x00, // frameLength
        0x01, 0x01, // Cap: ICAP_PIXELTYPE
        0x05, 0x00, // ConType: TWON_ONEVALUE
        0x04, 0x00, // ItemType: TWTY_UINT16
        0x02, 0x00, // Item: TWPT_RGB
    ];

    let replies = process(&mut client, &twain_message(&request));

    assert!(replies.is_empty());
    assert_eq!(
        *requests.lock().unwrap(),
        [TwainRequest {
            msg: 0x0006,
            body: RequestBody::Capability(Capability {
                cap: 0x0101,
                container: Container::OneValue {
                    item_type: 4,
                    item: vec![0x02, 0x00],
                },
            }),
        }]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Bodies, which answers a body the proxy cannot deserialize with TWRC_FAILURE and zeroed data
#[rstest]
#[case::capability_item_type_without_size(
    vec![
        0x03, 0x00, // operation: capability request
        0x01, 0x00, // MSG_GET
        0x10, 0x00, 0x00, 0x00, // frameLength
        0x01, 0x01, // Cap
        0x05, 0x00, // ConType: TWON_ONEVALUE
        0x0F, 0x00, // ItemType: TWTY_HANDLE, which has no size
        0x00, 0x00, // Item
    ],
    vec![
        0x04, 0x00, // operation: capability response
        0x01, 0x00, // TWRC_FAILURE
        0x0C, 0x00, 0x00, 0x00, // frameLength
        0x00, 0x00, // Cap
        0x00, 0x00, // ConType
    ],
)]
#[case::capability_items_past_the_frame(
    vec![
        0x03, 0x00, // operation: capability request
        0x01, 0x00, // MSG_GET
        0x14, 0x00, 0x00, 0x00, // frameLength
        0x01, 0x01, // Cap
        0x03, 0x00, // ConType: TWON_ARRAY
        0x04, 0x00, // ItemType: TWTY_UINT16
        0x03, 0x00, 0x00, 0x00, // NumItems: 3, but only one fits
        0x02, 0x00, // ItemList
    ],
    vec![
        0x04, 0x00, // operation: capability response
        0x01, 0x00, // TWRC_FAILURE
        0x0C, 0x00, 0x00, 0x00, // frameLength
        0x00, 0x00, // Cap
        0x00, 0x00, // ConType
    ],
)]
#[case::custom_data_shorter_than_the_frame(
    vec![
        0x0F, 0x00, // operation: custom data source data request
        0x06, 0x00, // MSG_SET
        0x0F, 0x00, 0x00, 0x00, // frameLength
        0x02, 0x00, 0x00, 0x00, // InfoLength: 2, but 3 bytes follow
        0xAA, 0xBB, 0xCC,
    ],
    vec![
        0x10, 0x00, // operation: custom data source data response
        0x01, 0x00, // TWRC_FAILURE
        0x0C, 0x00, 0x00, 0x00, // frameLength
        0x00, 0x00, 0x00, 0x00, // InfoLength
    ],
)]
fn undecodable_request_body_is_answered_with_a_failure(#[case] request: Vec<u8>, #[case] expected_frame: Vec<u8>) {
    let (mut client, requests) = started_client(Box::new(|_| panic!("the handler must not run")));

    let replies = process(&mut client, &twain_message(&request));

    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(replies, [twain_message(&expected_frame)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Channel PDUs and §Header, whose checks drop these PDUs without an answer
#[rstest]
#[case::payload_length_short_of_the_pdu(vec![
    0x03, 0x00, // TWAIN_MESSAGE
    0x1A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // pduLength
    0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // payloadLength: one byte short
    0x09, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, // status request
])]
#[case::pdu_length_past_the_buffer(vec![
    0x03, 0x00, // TWAIN_MESSAGE
    0x1B, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // pduLength: one byte past the buffer
    0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // payloadLength
    0x09, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, // status request
])]
#[case::frame_length_mismatch(twain_message(&[
    0x09, 0x00, // operation: status request
    0x00, 0x00, // msg
    0x0C, 0x00, 0x00, 0x00, // frameLength: 12 for an 8-byte frame
]))]
#[case::frame_shorter_than_its_header(twain_message(&[0x09, 0x00, 0x00, 0x00, 0x08, 0x00]))]
#[case::list_devices_is_local_to_the_client(twain_message(&[
    0x19, 0x00, // operation: proxy list devices
    0x00, 0x00, // msg
    0x08, 0x00, 0x00, 0x00, // frameLength
]))]
#[case::response_operation(twain_message(&[
    0x02, 0x00, // operation: identity response
    0x00, 0x00, // msg
    0x08, 0x00, 0x00, 0x00, // frameLength
]))]
fn malformed_or_unknown_request_is_dropped(#[case] pdu: Vec<u8>) {
    let (mut client, requests) = started_client(Box::new(|_| panic!("the handler must not run")));

    let replies = process(&mut client, &pdu);

    assert!(replies.is_empty());
    assert!(requests.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Header (the response operation is the request operation plus one) and §Bodies (a failure carries zeroed data)
#[test]
fn a_handler_response_for_another_operation_becomes_a_failure_for_the_request() {
    let (mut client, _) = started_client(Box::new(|_| Some(TwainResponse::failure(Operation::Capability))));
    let status_request = [
        0x09, 0x00, // operation: status request
        0x00, 0x00, // msg
        0x08, 0x00, 0x00, 0x00, // frameLength
    ];

    let replies = process(&mut client, &twain_message(&status_request));

    assert_eq!(
        replies,
        [twain_message(&[
            0x0A, 0x00, // operation: status response
            0x01, 0x00, // TWRC_FAILURE
            0x0C, 0x00, 0x00, 0x00, // frameLength
            0x00, 0x00, // ConditionCode
            0x00, 0x00, // Data
        ])]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Channel PDUs (the client traces and ignores any PDU type other than server ready and TWAIN message)
#[test]
fn a_client_ready_pdu_from_the_server_is_ignored() {
    let (mut client, requests) = started_client(Box::new(|_| panic!("the handler must not run")));
    let client_ready = [
        0x02, 0x00, // CLIENT_READY
        0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // pduLength
        0x00, 0x00, 0x01, 0x00, // protocolVersion
        0x00, 0x00, 0x00, 0x00, // protocolFlags
    ];

    let replies = process(&mut client, &client_ready);

    assert!(replies.is_empty());
    assert!(requests.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Image info, which sends BitsPerPixel before BitsPerSample
#[test]
fn image_info_response_sends_bits_per_pixel_before_bits_per_sample() {
    let (mut client, _) = started_client(Box::new(|_| {
        Some(TwainResponse {
            return_code: TWRC_SUCCESS,
            body: ResponseBody::ImageInfo(ImageInfo {
                x_resolution: Fix32 { whole: 300, frac: 0 },
                y_resolution: Fix32 {
                    whole: 150,
                    frac: 0x8000,
                },
                image_width: 2550,
                image_length: 3300,
                samples_per_pixel: 3,
                bits_per_sample: [8, 8, 8, 0, 0, 0, 0, 0],
                bits_per_pixel: 24,
                planar: 0,
                pixel_type: 2,
                compression: 0,
            }),
        })
    }));
    let request = [
        0x11, 0x00, // operation: image info request
        0x01, 0x00, // MSG_GET
        0x08, 0x00, 0x00, 0x00, // frameLength
    ];

    let replies = process(&mut client, &twain_message(&request));

    let expected_frame = [
        0x12, 0x00, // operation: image info response
        0x00, 0x00, // TWRC_SUCCESS
        0x32, 0x00, 0x00, 0x00, // frameLength: 8 + 42
        0x2C, 0x01, 0x00, 0x00, // XResolution 300.0
        0x96, 0x00, 0x00, 0x80, // YResolution 150.5
        0xF6, 0x09, 0x00, 0x00, // ImageWidth
        0xE4, 0x0C, 0x00, 0x00, // ImageLength
        0x03, 0x00, // SamplesPerPixel
        0x18, 0x00, // BitsPerPixel
        0x08, 0x00, 0x08, 0x00, 0x08, 0x00, 0x00, 0x00, // BitsPerSample[0..4]
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // BitsPerSample[4..8]
        0x00, 0x00, // Planar
        0x02, 0x00, // PixelType: TWPT_RGB
        0x00, 0x00, // Compression
    ];
    assert_eq!(replies, [twain_message(&expected_frame)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Memory image transfer
#[test]
fn memory_transfer_carries_its_fields_and_the_whole_buffer() {
    let xfer = ImageMemXfer {
        compression: 0,
        bytes_per_row: 0x10,
        columns: 0x20,
        rows: 0x30,
        x_offset: 0x40,
        y_offset: 0x50,
        bytes_written: 1,
        memory_flags: 0x11,
        memory_length: 2,
    };
    let (mut client, requests) = started_client(Box::new(move |_| {
        Some(TwainResponse {
            return_code: TWRC_SUCCESS,
            body: ResponseBody::ImageMemXfer {
                xfer,
                buffer: vec![0xAA, 0xBB],
            },
        })
    }));
    let fields = [
        0x00, 0x00, // Compression
        0x10, 0x00, 0x00, 0x00, // BytesPerRow
        0x20, 0x00, 0x00, 0x00, // Columns
        0x30, 0x00, 0x00, 0x00, // Rows
        0x40, 0x00, 0x00, 0x00, // XOffset
        0x50, 0x00, 0x00, 0x00, // YOffset
        0x01, 0x00, 0x00, 0x00, // BytesWritten
        0x11, 0x00, 0x00, 0x00, // Memory.Flags
        0x02, 0x00, 0x00, 0x00, // Memory.Length
    ];
    let mut request = vec![
        0x15, 0x00, // operation: memory image transfer request
        0x01, 0x00, // MSG_GET
        0x2A, 0x00, 0x00, 0x00, // frameLength: 8 + 34
    ];
    request.extend_from_slice(&fields);

    let replies = process(&mut client, &twain_message(&request));

    assert_eq!(
        *requests.lock().unwrap(),
        [TwainRequest {
            msg: 0x0001,
            body: RequestBody::ImageMemXfer(xfer),
        }]
    );
    let mut expected_frame = vec![
        0x16, 0x00, // operation: memory image transfer response
        0x00, 0x00, // TWRC_SUCCESS
        0x2C, 0x00, 0x00, 0x00, // frameLength: 8 + 34 + 2
    ];
    expected_frame.extend_from_slice(&fields);
    expected_frame.extend_from_slice(&[0xAA, 0xBB]); // buffer
    assert_eq!(replies, [twain_message(&expected_frame)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Image file transfer
#[test]
fn file_transfer_chunk_carries_the_size_offset_and_bytes() {
    let (mut client, requests) = started_client(Box::new(|_| {
        Some(TwainResponse {
            return_code: TWRC_XFERDONE,
            body: ResponseBody::ImageFileXfer {
                total_size: 10,
                offset: 4,
                chunk: vec![0x01, 0x02, 0x03],
            },
        })
    }));
    let request = [
        0x22, 0x00, // operation: image file transfer request
        0x01, 0x00, // MSG_GET
        0x0C, 0x00, 0x00, 0x00, // frameLength
        0x04, 0x00, 0x00, 0x00, // Offset
    ];

    let replies = process(&mut client, &twain_message(&request));

    assert_eq!(
        *requests.lock().unwrap(),
        [TwainRequest {
            msg: 0x0001,
            body: RequestBody::ImageFileXfer { offset: Some(4) },
        }]
    );
    let expected_frame = [
        0x23, 0x00, // operation: image file transfer response
        0x06, 0x00, // TWRC_XFERDONE
        0x17, 0x00, 0x00, 0x00, // frameLength: 8 + 12 + 3
        0x0A, 0x00, 0x00, 0x00, // TotalSize
        0x04, 0x00, 0x00, 0x00, // Offset
        0x03, 0x00, 0x00, 0x00, // ChunkLength
        0x01, 0x02, 0x03, // chunk
    ];
    assert_eq!(replies, [twain_message(&expected_frame)]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §User interface, whose MSG_ENABLEDS answer waits for the data source
#[test]
fn deferred_response_is_sent_through_the_drdynvc_channel() {
    let (mut client, requests) = started_client(Box::new(|_| None));
    let request = [
        0x05, 0x00, // operation: user interface request
        0x02, 0x05, // MSG_ENABLEDS
        0x0C, 0x00, 0x00, 0x00, // frameLength
        0x01, 0x00, // ShowUI
        0x00, 0x00, // ModalUI
    ];

    let replies = process(&mut client, &twain_message(&request));
    let deferred = encode_response(
        CHANNEL_ID,
        &TwainResponse {
            return_code: 0x0101, // MSG_XFERREADY
            body: ResponseBody::UserInterface,
        },
    )
    .expect("encode deferred response");

    assert!(replies.is_empty());
    assert_eq!(requests.lock().unwrap()[0].operation(), Operation::UserInterface);
    let expected_frame = [
        0x06, 0x00, // operation: user interface response
        0x01, 0x01, // MSG_XFERREADY in place of the return code
        0x08, 0x00, 0x00, 0x00, // frameLength
    ];
    assert_eq!(dvc_payloads(&deferred), [twain_message(&expected_frame)]);
}

/// Returns the channel payloads of DRDYNVC messages, checking that each targets the test channel.
fn dvc_payloads(messages: &[ironrdp_svc::SvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| {
            let unframed = message.encode_unframed_pdu().expect("encode DRDYNVC PDU");
            let dvc: DrdynvcClientPdu = ironrdp_core::decode(&unframed).expect("decode DRDYNVC PDU");
            let DrdynvcClientPdu::Data(data_pdu) = dvc else {
                panic!("expected DRDYNVC data");
            };
            assert_eq!(data_pdu.channel_id(), CHANNEL_ID);
            let DrdynvcDataPdu::Data(data) = data_pdu else {
                panic!("expected unsplit DRDYNVC data");
            };
            data.data().to_vec()
        })
        .collect()
}
