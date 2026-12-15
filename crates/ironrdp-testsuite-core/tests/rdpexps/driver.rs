use std::sync::{Arc, Mutex};

use ironrdp_core::{ReadCursor, decode, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpexps::driver::{PrinterDriverClient, PrinterDriverHandler};
use ironrdp_rdpexps::pdu::driver::{
    ASYNC_DOC_PROPS_REQ, AllDeviceCapabilitiesReply, CONVERT_DEVMODE_REQ, CallbackResponse, ConvertDevmodeReply,
    ConvertDevmodeRequest, DOC_PROPERTIES_REQ, DeviceCapabilityReply, DeviceCapabilityRequest, DocumentPropertiesReply,
    DocumentPropertiesRequest, DriverCall, DriverReply, DriverRequest, DriverResponse, GET_ALL_DEV_CAPS_REQ,
    GET_DEVICE_CAP_REQ, INIT_PRINTER_REQ, MXDC_GETPDEV_ADJUSTMENT_REQ, PRINTER_PROPS_REQ, PdevAdjustmentReply,
    PdevAdjustmentRequest, PrinterPropertiesReply, UNDOCUMENTED_0X103_REQ, Undocumented0x103Reply,
};
use ironrdp_rdpexps::pdu::{
    DeviceCapability, InterfaceRelease, MessageHeader, PrinterProperty, QueryInterfaceReply, RIMCALL_QUERYINTERFACE,
};
use ironrdp_rdpexps::{E_FAIL, E_NOTIMPL, S_OK};
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, bytes, dvc_payloads, encoded};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    InitializePrinter(u32),
    AllDeviceCapabilities,
    ConvertDevmode(ConvertDevmodeRequest),
    DeviceCapability(DeviceCapabilityRequest),
    DocumentProperties(DocumentPropertiesRequest),
    StartDocumentProperties(u32, DocumentPropertiesRequest),
    StartPrinterProperties(u32, u32, u64),
    PrinterProperties(u32, u64),
    CancelDocumentProperties,
    CancelPrinterProperties,
    MoveDocumentProperties(u32, u32),
    PdevAdjustment(PdevAdjustmentRequest),
    ChannelClosed,
}

/// Answers like the client in the [MS-RDPEXPS] section 4 examples and records every call.
struct ExampleHandler {
    calls: Arc<Mutex<Vec<Call>>>,
    initialize_result: u32,
    start_result: u32,
}

impl PrinterDriverHandler for ExampleHandler {
    fn initialize_printer(&mut self, client_printer_id: u32) -> u32 {
        self.record(Call::InitializePrinter(client_printer_id));
        self.initialize_result
    }

    fn all_device_capabilities(&mut self) -> AllDeviceCapabilitiesReply {
        self.record(Call::AllDeviceCapabilities);
        AllDeviceCapabilitiesReply {
            capabilities: vec![DeviceCapability {
                return_value: 0xFFFF_FFFF,
                error_code: 0,
                data: Vec::new(),
            }],
            result: S_OK,
        }
    }

    fn convert_devmode(&mut self, request: ConvertDevmodeRequest) -> ConvertDevmodeReply {
        self.record(Call::ConvertDevmode(request));
        ConvertDevmodeReply {
            output: Vec::new(),
            needed: 0x1F48,
            return_value: 0,
            error_code: 0x7A,
            result: S_OK,
        }
    }

    fn device_capability(&mut self, request: DeviceCapabilityRequest) -> DeviceCapabilityReply {
        self.record(Call::DeviceCapability(request));
        DeviceCapabilityReply {
            return_value: 0x600,
            output: Vec::new(),
            result: S_OK,
        }
    }

    fn document_properties(&mut self, request: DocumentPropertiesRequest) -> DocumentPropertiesReply {
        self.record(Call::DocumentProperties(request));
        DocumentPropertiesReply {
            return_value: 0x1F48,
            error_code: 0,
            devmode: Vec::new(),
            result: S_OK,
        }
    }

    fn start_document_properties(&mut self, channel_id: u32, request: DocumentPropertiesRequest) -> u32 {
        self.record(Call::StartDocumentProperties(channel_id, request));
        self.start_result
    }

    fn start_printer_properties(&mut self, channel_id: u32, flags: u32, server_window: u64) -> u32 {
        self.record(Call::StartPrinterProperties(channel_id, flags, server_window));
        self.start_result
    }

    fn printer_properties(&mut self, flags: u32, server_window: u64) -> PrinterPropertiesReply {
        self.record(Call::PrinterProperties(flags, server_window));
        PrinterPropertiesReply {
            return_value: 1,
            error_code: 0,
            result: S_OK,
        }
    }

    fn cancel_document_properties(&mut self) -> u32 {
        self.record(Call::CancelDocumentProperties);
        S_OK
    }

    fn cancel_printer_properties(&mut self) -> u32 {
        self.record(Call::CancelPrinterProperties);
        S_OK
    }

    fn move_document_properties(&mut self, x: u32, y: u32) -> u32 {
        self.record(Call::MoveDocumentProperties(x, y));
        S_OK
    }

    fn pdev_adjustment(&mut self, request: PdevAdjustmentRequest) -> PdevAdjustmentReply {
        let properties = request.properties.clone();
        self.record(Call::PdevAdjustment(request));
        PdevAdjustmentReply {
            properties,
            result: S_OK,
        }
    }

    fn channel_closed(&mut self) {
        self.record(Call::ChannelClosed);
    }
}

impl ExampleHandler {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

struct DefaultHandler;

impl PrinterDriverHandler for DefaultHandler {
    fn initialize_printer(&mut self, _client_printer_id: u32) -> u32 {
        S_OK
    }
}

const HEADER: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, // InterfaceId
    0x00, 0x00, 0x00, 0x00, // MessageId
];

/// INIT_PRINTER_REQ for printer 0x0D, from the [MS-RDPEXPS] section 4 examples.
const INIT_PRINTER: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, // InterfaceId
    0x00, 0x00, 0x00, 0x00, // MessageId
    0x00, 0x01, 0x00, 0x00, // INIT_PRINTER_REQ
    0x0D, 0x00, 0x00, 0x00, // ClientPrinterId
];

/// ASYNC_PRINTER_PROPS_REQ, from the [MS-RDPEXPS] section 4 "Printer Properties User Interface sequence".
const ASYNC_PRINTER_PROPS: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, // InterfaceId
    0x00, 0x00, 0x00, 0x00, // MessageId
    0x07, 0x01, 0x00, 0x00, // ASYNC_PRINTER_PROPS_REQ
    0x01, 0x00, 0x00, 0x00, // Flags = XPSREDIR_PRINTER_PROPERTIES_FLAGS_NO_PERMISSION
    0x16, 0x01, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, // hServerWindow
    0x01, 0x00, 0x00, 0x00, // NumCallbacks
    0x01, 0x00, 0x00, 0x00, // Callback
];

/// ASYNC_DOC_PROPS_REQ shaped like the [MS-RDPEXPS] section 4 example, with a 2-byte DEVMODE.
const ASYNC_DOC_PROPS: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, // InterfaceId
    0x00, 0x00, 0x00, 0x00, // MessageId
    0x06, 0x01, 0x00, 0x00, // ASYNC_DOC_PROPS_REQ
    0x4E, 0x00, 0x00, 0x00, // fMode
    0x2C, 0x02, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, // hServerWindow
    0x02, 0x00, 0x00, 0x00, // cbDevmodeIn
    0xD1, 0xD2, // DevmodeIn
    0x00, 0x00, 0x01, 0x00, // OutputDevModeSize
    0x01, 0x00, 0x00, 0x00, // NumCallbacks
    0x02, 0x00, 0x00, 0x00, // Callback
];

/// A status-only response with an S_OK result on the default interface.
const STATUS_OK: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, // InterfaceId
    0x00, 0x00, 0x00, 0x00, // MessageId
    0x00, 0x00, 0x00, 0x00, // Result = S_OK
];

/// IFACE_RELEASE of callback interface 1, from the [MS-RDPEXPS] section 4 examples.
const RELEASE_CALLBACK_1: &[u8] = &[
    0x01, 0x00, 0x00, 0x00, // InterfaceId
    0x00, 0x00, 0x00, 0x00, // MessageId
    0x01, 0x00, 0x00, 0x00, // RIMCALL_RELEASE
];

/// Callback response on interface `callback`, from the [MS-RDPEXPS] section 4 examples.
fn callback_response(callback: u8) -> Vec<u8> {
    vec![
        callback, 0x00, 0x00, 0x00, // InterfaceId
        0x00, 0x00, 0x00, 0x00, // MessageId
        0x00, 0x00, 0x00, 0x00, // Result
    ]
}

fn client_with(start_result: u32) -> (PrinterDriverClient, Arc<Mutex<Vec<Call>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut client = PrinterDriverClient::new(Box::new(ExampleHandler {
        calls: Arc::clone(&calls),
        initialize_result: S_OK,
        start_result,
    }));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, calls)
}

/// A client whose printer was initialized, with the handler calls cleared.
fn initialized_client() -> (PrinterDriverClient, Arc<Mutex<Vec<Call>>>) {
    let (mut client, calls) = client_with(S_OK);
    assert_eq!(replies(&mut client, INIT_PRINTER), [STATUS_OK]);
    calls.lock().unwrap().clear();
    (client, calls)
}

fn replies(client: &mut PrinterDriverClient, request: &[u8]) -> Vec<Vec<u8>> {
    encoded(&client.process(CHANNEL_ID, request).expect("process request"))
}

// oracle: spec MS-RDPEXPS §4 "Printer setup sequence" steps (1) and (2)
#[test]
fn initialize_printer_is_answered_with_the_handler_result() {
    let (mut client, calls) = client_with(S_OK);

    assert_eq!(replies(&mut client, INIT_PRINTER), [STATUS_OK]);
    assert_eq!(*calls.lock().unwrap(), [Call::InitializePrinter(0x0D)]);
}

// oracle: spec MS-RDPEXPS §4 "Printer setup sequence", "Document Properties User Interface sequence", and "Printing a document sequence"
#[rstest]
#[case::get_all_device_capabilities(
    bytes(&[HEADER, &[0x01, 0x01, 0x00, 0x00]]),
    Call::AllDeviceCapabilities,
    bytes(&[
        HEADER,
        &[0x01, 0x00, 0x00, 0x00], // numCaps
        &[0xFF, 0xFF, 0xFF, 0xFF], // ReturnValue
        &[0x00, 0x00, 0x00, 0x00], // ErrorCode
        &[0x00, 0x00],             // numBytes
        &[0x00, 0x00],             // numBytes2
        &[0x00, 0x00, 0x00, 0x00], // Result
    ]),
)]
#[case::convert_devmode(
    bytes(&[
        HEADER,
        &[0x02, 0x01, 0x00, 0x00], // CONVERT_DEVMODE_REQ
        &[0x04, 0x00, 0x00, 0x00], // CDM_DRIVER_DEFAULT
        &[0x00, 0x00, 0x00, 0x00], // cbDevmodeIn
        &[0x00, 0x00, 0x00, 0x00], // cbDevmodeOut
        &[0x00, 0x00, 0x00, 0x00], // cbProvided
    ]),
    Call::ConvertDevmode(ConvertDevmodeRequest { mode: 4, devmode_in: Vec::new(), devmode_out: Vec::new(), output_size: 0 }),
    bytes(&[
        HEADER,
        &[0x00, 0x00, 0x00, 0x00], // cbOutputBufferSize
        &[0x48, 0x1F, 0x00, 0x00], // cbNeeded
        &[0x00, 0x00, 0x00, 0x00], // ReturnValue
        &[0x7A, 0x00, 0x00, 0x00], // ErrorCode = ERROR_INSUFFICIENT_BUFFER
        &[0x00, 0x00, 0x00, 0x00], // Result
    ]),
)]
#[case::document_properties(
    bytes(&[
        HEADER,
        &[0x05, 0x01, 0x00, 0x00], // DOC_PROPERTIES_REQ
        &[0x00, 0x00, 0x00, 0x00], // fMode
        &[0x00; 8],                // hServerWindow
        &[0x00, 0x00, 0x00, 0x00], // cbDevmodeIn
        &[0x00, 0x00, 0x00, 0x00], // OutputDevModeSizeProvided
    ]),
    Call::DocumentProperties(DocumentPropertiesRequest { mode: 0, server_window: 0, devmode: Vec::new(), output_size: 0 }),
    bytes(&[
        HEADER,
        &[0x48, 0x1F, 0x00, 0x00], // ReturnValue
        &[0x00, 0x00, 0x00, 0x00], // ErrorCode
        &[0x00, 0x00, 0x00, 0x00], // cbOutDevModeSize
        &[0x00, 0x00, 0x00, 0x00], // Result
    ]),
)]
#[case::get_device_capability(
    bytes(&[
        HEADER,
        &[0x04, 0x01, 0x00, 0x00], // GET_DEVICE_CAP_REQ
        &[0x00, 0x00, 0x00, 0x00], // cbDevmodeIn
        &[0x0B, 0x00],             // DeviceCap
        &[0x00, 0x00, 0x00, 0x00], // InputBufferSize
    ]),
    Call::DeviceCapability(DeviceCapabilityRequest { devmode: Vec::new(), capability: 0x0B, output_size: 0 }),
    bytes(&[
        HEADER,
        &[0x00, 0x06, 0x00, 0x00], // ReturnValue
        &[0x00, 0x00, 0x00, 0x00], // cbOutputBufferSize
        &[0x00, 0x00, 0x00, 0x00], // Result
    ]),
)]
fn specification_examples_are_answered(#[case] request: Vec<u8>, #[case] call: Call, #[case] expected: Vec<u8>) {
    let (mut client, calls) = initialized_client();

    assert_eq!(replies(&mut client, &request), [expected]);
    assert_eq!(*calls.lock().unwrap(), [call]);
}

// oracle: spec MS-RDPEXPS §4 "Printer setup sequence" step (4), whose third capability carries 0x32 bytes
#[test]
fn device_capabilities_decode_with_their_data() {
    let mut response = bytes(&[
        HEADER,
        &[0x01, 0x00, 0x00, 0x00], // numCaps
        &[0x19, 0x00, 0x00, 0x00], // ReturnValue
        &[0x00, 0x00, 0x00, 0x00], // ErrorCode
        &[0x32, 0x00],             // numBytes
    ]);
    response.extend(0..0x32u8);
    response.extend([0x32, 0x00, 0x00, 0x00, 0x00, 0x00]); // numBytes2, Result

    let decoded =
        DriverResponse::decode_reply(GET_ALL_DEV_CAPS_REQ, &mut ReadCursor::new(&response)).expect("decode response");

    assert_eq!(
        decoded.reply,
        DriverReply::AllDeviceCapabilities(AllDeviceCapabilitiesReply {
            capabilities: vec![DeviceCapability {
                return_value: 0x19,
                error_code: 0,
                data: (0..0x32).collect(),
            }],
            result: S_OK,
        })
    );
}

// oracle: spec MS-RDPEXPS §2.2.6 (numBytes2 MUST equal numBytes)
#[test]
fn device_capability_with_mismatched_sizes_is_rejected() {
    let response = bytes(&[
        HEADER,
        &[0x01, 0x00, 0x00, 0x00], // numCaps
        &[0x00; 8],                // ReturnValue, ErrorCode
        &[0x01, 0x00, 0xAA],       // numBytes, Data
        &[0x02, 0x00],             // numBytes2
        &[0x00; 4],                // Result
    ]);

    assert!(DriverResponse::decode_reply(GET_ALL_DEV_CAPS_REQ, &mut ReadCursor::new(&response)).is_err());
}

// oracle: spec MS-RDPEXPS §4 "Printer Properties User Interface sequence" steps (1) to (5)
#[test]
fn async_printer_properties_call_back_and_release_the_callback() {
    let (mut client, calls) = initialized_client();

    assert_eq!(replies(&mut client, ASYNC_PRINTER_PROPS), [STATUS_OK]);
    assert!(client.printer_properties_pending());
    assert_eq!(
        *calls.lock().unwrap(),
        [Call::StartPrinterProperties(CHANNEL_ID, 1, 0x0021_0116)]
    );

    let callback = dvc_payloads(&client.complete_printer_properties(1, 0).expect("complete dialog"));
    assert_eq!(
        callback,
        [vec![
            0x01, 0x00, 0x00, 0x00, // InterfaceId (id of Callback)
            0x00, 0x00, 0x00, 0x00, // MessageId
            0x00, 0x01, 0x00, 0x00, // PRINTER_PROPS_CALLBACK_REQ
            0x01, 0x00, 0x00, 0x00, // ReturnValue
            0x00, 0x00, 0x00, 0x00, // ErrorCode
        ]]
    );
    assert!(!client.printer_properties_pending());

    assert_eq!(replies(&mut client, &callback_response(1)), [RELEASE_CALLBACK_1]);
    assert!(!client.failed());
}

// oracle: spec MS-RDPEXPS §4 "Document Properties User Interface sequence (canceled)" steps (1) to (7)
#[test]
fn canceled_document_properties_still_call_back() {
    let (mut client, calls) = initialized_client();

    assert_eq!(replies(&mut client, ASYNC_DOC_PROPS), [STATUS_OK]);
    assert_eq!(
        replies(&mut client, &bytes(&[HEADER, &[0x09, 0x01, 0x00, 0x00]])),
        [STATUS_OK]
    );
    let callback = dvc_payloads(
        &client
            .complete_document_properties(2, 0, vec![0xD1, 0xD2])
            .expect("complete dialog"),
    );
    assert_eq!(
        callback,
        [vec![
            0x02, 0x00, 0x00, 0x00, // InterfaceId (id of Callback)
            0x00, 0x00, 0x00, 0x00, // MessageId
            0x00, 0x01, 0x00, 0x00, // DOC_PROPS_CALLBACK_REQ
            0x02, 0x00, 0x00, 0x00, // ReturnValue
            0x00, 0x00, 0x00, 0x00, // ErrorCode
            0x02, 0x00, 0x00, 0x00, // cbDevmode
            0xD1, 0xD2, // Devmode
        ]]
    );
    assert_eq!(
        replies(&mut client, &callback_response(2)),
        [vec![
            0x02, 0x00, 0x00, 0x00, // InterfaceId
            0x00, 0x00, 0x00, 0x00, // MessageId
            0x01, 0x00, 0x00, 0x00, // RIMCALL_RELEASE
        ]]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [
            Call::StartDocumentProperties(
                CHANNEL_ID,
                DocumentPropertiesRequest {
                    mode: 0x4E,
                    server_window: 0x0006_022C,
                    devmode: vec![0xD1, 0xD2],
                    output_size: 0x0001_0000,
                }
            ),
            Call::CancelDocumentProperties,
        ]
    );
}

// oracle: spec MS-RDPEXPS §4 "Printer Properties User Interface sequence (canceled)" steps (1) to (3)
#[test]
fn cancel_printer_properties_reaches_the_handler() {
    let (mut client, calls) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);

    assert_eq!(
        replies(&mut client, &bytes(&[HEADER, &[0x0A, 0x01, 0x00, 0x00]])),
        [STATUS_OK]
    );
    assert_eq!(calls.lock().unwrap().last(), Some(&Call::CancelPrinterProperties));
    assert!(client.printer_properties_pending());
}

// oracle: spec MS-RDPEXPS §2.2.4.3.2.7 and §2.2.4.3.2.8
#[test]
fn move_document_properties_reaches_the_handler() {
    let (mut client, calls) = initialized_client();
    let request = bytes(&[
        HEADER,
        &[0x0B, 0x01, 0x00, 0x00], // MOVE_DOC_PROPERTIES_REQ
        &[0x10, 0x00, 0x00, 0x00], // xPos
        &[0x20, 0x00, 0x00, 0x00], // yPos
    ]);

    assert_eq!(replies(&mut client, &request), [STATUS_OK]);
    assert_eq!(*calls.lock().unwrap(), [Call::MoveDocumentProperties(0x10, 0x20)]);
}

#[rstest]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpexps/PROTOCOL.md §Asynchronous properties dialogs (a NULL callback gets E_INVALIDARG)
#[case::printer_without_callback(bytes(&[&ASYNC_PRINTER_PROPS[..24], &[0x00, 0x00, 0x00, 0x00]]))]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpexps/PROTOCOL.md §Asynchronous properties dialogs (a NULL callback gets E_INVALIDARG)
#[case::document_without_callback(bytes(&[&ASYNC_DOC_PROPS[..34], &[0x00, 0x00, 0x00, 0x00]]))]
// oracle: mutant a processor that calls back on the default interface, which a callback could not be told apart from
#[case::printer_with_default_interface(bytes(&[&ASYNC_PRINTER_PROPS[..24], &[0x01, 0x00, 0x00, 0x00], &[0x00; 4]]))]
fn async_request_without_usable_callback_is_refused(#[case] request: Vec<u8>) {
    let (mut client, calls) = initialized_client();

    assert_eq!(
        replies(&mut client, &request),
        [bytes(&[HEADER, &[0x57, 0x00, 0x07, 0x80]])]
    );
    assert!(calls.lock().unwrap().is_empty());
    assert!(!client.printer_properties_pending());
    assert!(!client.document_properties_pending());
}

// oracle: mutant a processor that keeps the callback of a dialog that did not start, or never releases it
#[test]
fn failed_dialog_start_releases_the_callback() {
    let (mut client, _) = client_with(E_FAIL);
    replies(&mut client, INIT_PRINTER);

    assert_eq!(
        replies(&mut client, ASYNC_PRINTER_PROPS),
        [bytes(&[HEADER, &E_FAIL.to_le_bytes()]), RELEASE_CALLBACK_1.to_vec()]
    );
    assert!(!client.printer_properties_pending());
    assert!(client.complete_printer_properties(1, 0).is_err());
}

// oracle: mutant a processor that opens a second dialog of a kind, or loses the first one's callback, while one is open
#[test]
fn second_dialog_of_a_kind_is_refused_while_one_is_open() {
    let (mut client, calls) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);
    let mut second = ASYNC_PRINTER_PROPS.to_vec();
    second[4] = 0x01; // MessageId
    second[28] = 0x03; // Callback

    assert_eq!(
        replies(&mut client, &second),
        [
            vec![0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xAA, 0x00, 0x07, 0x80],
            vec![0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
        ]
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(client.printer_properties_pending());
}

// oracle: spec MS-RDPEXPS §3.1.2 (a timer runs for every request until its reply arrives)
#[test]
fn callback_requests_are_awaited_until_answered() {
    let (mut client, _) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);
    replies(&mut client, ASYNC_DOC_PROPS);
    assert_eq!(client.callbacks_awaited().count(), 0);

    client
        .complete_printer_properties(1, 0)
        .expect("complete printer dialog");
    client
        .complete_document_properties(1, 0, Vec::new())
        .expect("complete document dialog");
    assert_eq!(client.callbacks_awaited().collect::<Vec<_>>(), [1, 2]);

    replies(&mut client, &callback_response(2));
    assert_eq!(client.callbacks_awaited().collect::<Vec<_>>(), [1]);
}

// oracle: mutant a processor that tracks one dialog for both kinds
#[test]
fn printer_and_document_dialogs_are_independent() {
    let (mut client, _) = initialized_client();

    assert_eq!(replies(&mut client, ASYNC_PRINTER_PROPS), [STATUS_OK]);
    assert_eq!(replies(&mut client, ASYNC_DOC_PROPS), [STATUS_OK]);
    assert!(client.printer_properties_pending());
    assert!(client.document_properties_pending());

    client
        .complete_document_properties(1, 0, Vec::new())
        .expect("complete document dialog");
    assert_eq!(replies(&mut client, &callback_response(2))[0][0], 0x02);
    assert!(client.printer_properties_pending());
}

// oracle: spec MS-RDPEXPS §3.1.5.1 (a callback id still in use cannot be issued again, so the request is invalid)
#[test]
fn callback_id_in_use_fails_the_channel() {
    let (mut client, _) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);
    let mut document = ASYNC_DOC_PROPS.to_vec();
    document[38] = 0x01; // Callback, the printer dialog's

    assert!(replies(&mut client, &document).is_empty());
    assert!(client.failed());
}

// oracle: spec MS-RDPEXPS §3.2.5.3.1 (capability or UI requests before initialization are ignored and the channel closed)
#[rstest]
#[case::get_all_device_capabilities(bytes(&[HEADER, &GET_ALL_DEV_CAPS_REQ.to_le_bytes()]))]
#[case::async_printer_properties(ASYNC_PRINTER_PROPS.to_vec())]
#[case::cancel_document_properties(bytes(&[HEADER, &[0x09, 0x01, 0x00, 0x00]]))]
fn requests_before_initialization_fail_the_channel(#[case] request: Vec<u8>) {
    let (mut client, calls) = client_with(S_OK);

    assert!(replies(&mut client, &request).is_empty());
    assert!(client.failed());
    assert!(replies(&mut client, INIT_PRINTER).is_empty());
    assert!(calls.lock().unwrap().is_empty());
}

// oracle: spec MS-RDPEXPS §3.2.5.3.1.2 (INIT_PRINTER_RSP carries the failure, so the printer stays uninitialized)
#[test]
fn failed_initialization_keeps_capability_requests_out() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut client = PrinterDriverClient::new(Box::new(ExampleHandler {
        calls: Arc::clone(&calls),
        initialize_result: E_FAIL,
        start_result: S_OK,
    }));
    client.start(CHANNEL_ID).expect("start channel");

    assert_eq!(
        replies(&mut client, INIT_PRINTER),
        [bytes(&[HEADER, &E_FAIL.to_le_bytes()])]
    );
    assert!(replies(&mut client, &bytes(&[HEADER, &GET_ALL_DEV_CAPS_REQ.to_le_bytes()])).is_empty());
    assert!(client.failed());
}

// oracle: spec MS-RDPEXPS §3.1.5.1 (an invalid InterfaceId or an unparsable payload drops the connection)
#[rstest]
#[case::unknown_interface(callback_response(5))]
#[case::callback_response_before_the_callback_request(callback_response(1))]
#[case::truncated_header(vec![0x00, 0x00, 0x00])]
#[case::devmode_size_past_the_end(bytes(&[HEADER, &[0x05, 0x01, 0x00, 0x00], &[0x00; 12], &[0xFF, 0x00, 0x00, 0x00]]))]
fn protocol_violations_fail_the_channel(#[case] request: Vec<u8>) {
    let (mut client, _) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);

    assert!(replies(&mut client, &request).is_empty());
    assert!(client.failed());
    assert!(client.complete_printer_properties(1, 0).is_err());
}

// oracle: spec MS-RDPEXPS §3.1.5.1 (MessageId of a reply must match a request), with the callback request's MessageId 0 from crates/ironrdp-rdpexps/PROTOCOL.md
#[test]
fn callback_response_with_another_message_id_fails_the_channel() {
    let (mut client, _) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);
    client.complete_printer_properties(1, 0).expect("complete dialog");
    let mut response = callback_response(1);
    response[4] = 0x01;

    assert!(replies(&mut client, &response).is_empty());
    assert!(client.failed());
}

// oracle: spec MS-RDPEXPS §3.1.5.2.2.2 (a released interface is disabled, the release has no reply, and a later packet on it fails the connection)
#[test]
fn released_default_interface_fails_the_channel_on_its_next_message() {
    let (mut client, calls) = initialized_client();

    assert!(replies(&mut client, &bytes(&[HEADER, &[0x01, 0x00, 0x00, 0x00]])).is_empty());
    assert!(!client.failed());
    assert!(replies(&mut client, &bytes(&[HEADER, &GET_ALL_DEV_CAPS_REQ.to_le_bytes()])).is_empty());
    assert!(client.failed());
    assert!(calls.lock().unwrap().is_empty());
}

// oracle: spec MS-RDPEXPS §3.1.5.2.2.2 (only the released InterfaceId is disabled), with the callback release of crates/ironrdp-rdpexps/PROTOCOL.md §Asynchronous properties dialogs
#[test]
fn callback_response_after_the_default_interface_release_is_still_taken() {
    let (mut client, _) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);
    replies(&mut client, &bytes(&[HEADER, &[0x01, 0x00, 0x00, 0x00]]));
    client
        .complete_printer_properties(1, 0)
        .expect("complete printer dialog");

    assert_eq!(
        replies(&mut client, &callback_response(1)),
        [RELEASE_CALLBACK_1.to_vec()]
    );
    assert!(!client.failed());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpexps/PROTOCOL.md §FunctionIds the specification does not list
#[test]
fn undocumented_0x103_answers_e_notimpl_without_data() {
    let (mut client, calls) = initialized_client();

    assert_eq!(
        replies(&mut client, &bytes(&[HEADER, &[0x03, 0x01, 0x00, 0x00]])),
        [bytes(&[HEADER, &[0x00, 0x00, 0x00, 0x00], &[0x01, 0x40, 0x00, 0x80]])]
    );
    assert!(calls.lock().unwrap().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpexps/PROTOCOL.md §FunctionIds the specification does not list
#[test]
fn synchronous_printer_properties_reach_the_handler() {
    let (mut client, calls) = initialized_client();
    let request = bytes(&[
        HEADER,
        &[0x08, 0x01, 0x00, 0x00],                         // FunctionId 0x108
        &[0x00, 0x00, 0x00, 0x00],                         // Flags
        &[0x16, 0x01, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00], // hServerWindow
    ]);

    assert_eq!(
        replies(&mut client, &request),
        [bytes(&[
            HEADER,
            &[0x01, 0x00, 0x00, 0x00], // ReturnValue
            &[0x00, 0x00, 0x00, 0x00], // ErrorCode
            &[0x00, 0x00, 0x00, 0x00], // Result
        ])]
    );
    assert_eq!(*calls.lock().unwrap(), [Call::PrinterProperties(0, 0x0021_0116)]);
}

// oracle: spec MS-RDPEXPS §2.2.4.2.9, §2.2.4.2.10, and §2.2.7 (property name in UTF-16 without terminator, both sizes in bytes)
#[test]
fn pdev_adjustment_carries_printer_properties() {
    let (mut client, calls) = initialized_client();
    let property = bytes(&[
        &[0x02, 0x00, 0x00, 0x00], // PropertyType
        &[0x04, 0x00, 0x00, 0x00], // cbPropertyName
        &[0x4E, 0x00, 0x75, 0x00], // L"Nu"
        &[0x04, 0x00, 0x00, 0x00], // cbPropertyValue
        &[0x2A, 0x00, 0x00, 0x00], // PropertyValue
    ]);
    let request = bytes(&[
        HEADER,
        &[0x0C, 0x01, 0x00, 0x00], // MXDC_GETPDEV_ADJUSTMENT_REQ
        &[0x00, 0x00, 0x00, 0x00], // cbDevModeIn
        &[0x01, 0x00, 0x00, 0x00], // cbInBuffer
        &[0xEE],                   // InBuffer
        &[0x01, 0x00, 0x00, 0x00], // numInProps
        &property,
    ]);

    assert_eq!(
        replies(&mut client, &request),
        [bytes(&[HEADER, &[0x01, 0x00, 0x00, 0x00], &property, &[0x00; 4]])]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [Call::PdevAdjustment(PdevAdjustmentRequest {
            devmode: Vec::new(),
            input: vec![0xEE],
            properties: vec![PrinterProperty {
                property_type: 2,
                name: "Nu".to_owned(),
                value: vec![0x2A, 0x00, 0x00, 0x00],
            }],
        })]
    );
}

// oracle: spec MS-RDPEXPS §3.1.5.1 (an unknown FunctionId gets a reply with the request's header and no payload)
#[test]
fn unknown_function_gets_a_header_only_reply() {
    let (mut client, _) = initialized_client();

    assert_eq!(
        replies(
            &mut client,
            &bytes(&[&[0x00; 4], &[0x03, 0x00, 0x00, 0x00], &[0x0D, 0x01, 0x00, 0x00]])
        ),
        [vec![0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00]]
    );
    assert!(!client.failed());
}

// oracle: mutant a default handler that answers a driver call with success or in another call's layout, or refuses cancel or move
#[rstest]
#[case::all_device_capabilities(GET_ALL_DEV_CAPS_REQ, vec![], vec![0x00; 4], E_NOTIMPL)]
#[case::convert_devmode(CONVERT_DEVMODE_REQ, vec![0x00; 16], vec![0x00; 16], E_NOTIMPL)]
#[case::document_properties(DOC_PROPERTIES_REQ, vec![0x00; 20], vec![0x00; 12], E_NOTIMPL)]
#[case::async_document_properties(ASYNC_DOC_PROPS_REQ, ASYNC_DOC_PROPS[12..].to_vec(), vec![], E_NOTIMPL)]
#[case::printer_properties(PRINTER_PROPS_REQ, vec![0x00; 12], vec![0x00; 8], E_NOTIMPL)]
#[case::get_device_capability(GET_DEVICE_CAP_REQ, vec![0x00; 10], vec![0x00; 8], E_NOTIMPL)]
#[case::pdev_adjustment(MXDC_GETPDEV_ADJUSTMENT_REQ, vec![0x00; 12], vec![0x00; 4], E_NOTIMPL)]
#[case::cancel_printer_properties(0x10A, vec![], vec![], S_OK)]
#[case::move_document_properties(0x10B, vec![0x00; 8], vec![], S_OK)]
fn default_handler_answers(
    #[case] function_id: u32,
    #[case] payload: Vec<u8>,
    #[case] reply_body: Vec<u8>,
    #[case] result: u32,
) {
    let mut client = PrinterDriverClient::new(Box::new(DefaultHandler));
    client.start(CHANNEL_ID).expect("start channel");
    replies(&mut client, INIT_PRINTER);

    let reply = replies(&mut client, &bytes(&[HEADER, &function_id.to_le_bytes(), &payload]));

    assert_eq!(reply[0], bytes(&[HEADER, &reply_body, &result.to_le_bytes()]));
}

// oracle: mutant a processor that does not tell the handler of the close, or reports a dialog after it
#[test]
fn closing_the_channel_drops_open_dialogs() {
    let (mut client, calls) = initialized_client();
    replies(&mut client, ASYNC_PRINTER_PROPS);

    client.close(CHANNEL_ID);

    assert_eq!(calls.lock().unwrap().last(), Some(&Call::ChannelClosed));
    assert!(client.complete_printer_properties(1, 0).is_err());
}

fn blob() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..16)
}

fn header() -> impl Strategy<Value = MessageHeader> {
    (any::<u32>(), any::<u32>()).prop_map(|(interface_id, message_id)| MessageHeader::new(interface_id, message_id))
}

fn property() -> impl Strategy<Value = PrinterProperty> {
    (any::<u32>(), "[A-Za-z\u{e9}\u{1F5A8}]{0,8}", blob()).prop_map(|(property_type, name, value)| PrinterProperty {
        property_type,
        name,
        value,
    })
}

fn document_properties_request() -> impl Strategy<Value = DocumentPropertiesRequest> {
    (any::<u32>(), any::<u64>(), blob(), any::<u32>()).prop_map(|(mode, server_window, devmode, output_size)| {
        DocumentPropertiesRequest {
            mode,
            server_window,
            devmode,
            output_size,
        }
    })
}

fn driver_call() -> impl Strategy<Value = DriverCall> {
    prop_oneof![
        Just(DriverCall::Release),
        any::<[u8; 16]>().prop_map(|interface_guid| DriverCall::QueryInterface { interface_guid }),
        any::<u32>().prop_map(|client_printer_id| DriverCall::InitializePrinter { client_printer_id }),
        Just(DriverCall::GetAllDeviceCapabilities),
        (any::<u32>(), blob(), blob(), any::<u32>()).prop_map(|(mode, devmode_in, devmode_out, output_size)| {
            DriverCall::ConvertDevmode(ConvertDevmodeRequest {
                mode,
                devmode_in,
                devmode_out,
                output_size,
            })
        }),
        Just(DriverCall::Undocumented0x103),
        (blob(), any::<u16>(), any::<u32>()).prop_map(|(devmode, capability, output_size)| {
            DriverCall::GetDeviceCapability(DeviceCapabilityRequest {
                devmode,
                capability,
                output_size,
            })
        }),
        document_properties_request().prop_map(DriverCall::DocumentProperties),
        (document_properties_request(), proptest::option::of(any::<u32>()))
            .prop_map(|(request, callback)| DriverCall::AsyncDocumentProperties { request, callback }),
        (any::<u32>(), any::<u64>(), proptest::option::of(any::<u32>())).prop_map(
            |(flags, server_window, callback)| DriverCall::AsyncPrinterProperties {
                flags,
                server_window,
                callback
            }
        ),
        (any::<u32>(), any::<u64>())
            .prop_map(|(flags, server_window)| DriverCall::PrinterProperties { flags, server_window }),
        Just(DriverCall::CancelAsyncDocumentProperties),
        Just(DriverCall::CancelAsyncPrinterProperties),
        (any::<u32>(), any::<u32>()).prop_map(|(x, y)| DriverCall::MoveDocumentProperties { x, y }),
        (blob(), blob(), proptest::collection::vec(property(), 0..3)).prop_map(|(devmode, input, properties)| {
            DriverCall::GetPdevAdjustment(PdevAdjustmentRequest {
                devmode,
                input,
                properties,
            })
        }),
        (0x10Du32..).prop_map(|function_id| DriverCall::Unsupported { function_id }),
    ]
}

/// A reply with the FunctionId of the request it answers.
fn driver_reply() -> impl Strategy<Value = (u32, DriverReply)> {
    let capability =
        (any::<u32>(), any::<u32>(), blob()).prop_map(|(return_value, error_code, data)| DeviceCapability {
            return_value,
            error_code,
            data,
        });
    prop_oneof![
        (proptest::option::of(any::<u32>()), any::<u32>()).prop_map(|(new_interface_id, result)| (
            RIMCALL_QUERYINTERFACE,
            DriverReply::QueryInterface(QueryInterfaceReply {
                new_interface_id,
                result
            })
        )),
        (
            prop_oneof![
                Just(INIT_PRINTER_REQ),
                Just(ASYNC_DOC_PROPS_REQ),
                Just(0x107),
                Just(0x109),
                Just(0x10A),
                Just(0x10B)
            ],
            any::<u32>()
        )
            .prop_map(|(function_id, result)| (function_id, DriverReply::Status { result })),
        (proptest::collection::vec(capability, 0..3), any::<u32>()).prop_map(|(capabilities, result)| (
            GET_ALL_DEV_CAPS_REQ,
            DriverReply::AllDeviceCapabilities(AllDeviceCapabilitiesReply { capabilities, result })
        )),
        (blob(), any::<u32>(), any::<u32>(), any::<u32>(), any::<u32>()).prop_map(
            |(output, needed, return_value, error_code, result)| (
                CONVERT_DEVMODE_REQ,
                DriverReply::ConvertDevmode(ConvertDevmodeReply {
                    output,
                    needed,
                    return_value,
                    error_code,
                    result
                })
            )
        ),
        (blob(), any::<u32>()).prop_map(|(data, result)| (
            UNDOCUMENTED_0X103_REQ,
            DriverReply::Undocumented0x103(Undocumented0x103Reply { data, result })
        )),
        (any::<u32>(), blob(), any::<u32>()).prop_map(|(return_value, output, result)| (
            GET_DEVICE_CAP_REQ,
            DriverReply::DeviceCapability(DeviceCapabilityReply {
                return_value,
                output,
                result
            })
        )),
        (any::<u32>(), any::<u32>(), blob(), any::<u32>()).prop_map(|(return_value, error_code, devmode, result)| (
            DOC_PROPERTIES_REQ,
            DriverReply::DocumentProperties(DocumentPropertiesReply {
                return_value,
                error_code,
                devmode,
                result
            })
        )),
        (any::<u32>(), any::<u32>(), any::<u32>()).prop_map(|(return_value, error_code, result)| (
            PRINTER_PROPS_REQ,
            DriverReply::PrinterProperties(PrinterPropertiesReply {
                return_value,
                error_code,
                result
            })
        )),
        (proptest::collection::vec(property(), 0..3), any::<u32>()).prop_map(|(properties, result)| (
            MXDC_GETPDEV_ADJUSTMENT_REQ,
            DriverReply::PdevAdjustment(PdevAdjustmentReply { properties, result })
        )),
        Just((0x0200, DriverReply::NotSupported)),
    ]
}

// oracle: mutant a processor without a message size limit, which reassembles a message of any announced size
#[test]
fn driver_channel_bounds_reassembled_messages() {
    let (client, _) = client_with(S_OK);
    assert_eq!(client.max_message_size(), Some(16 * 1024 * 1024));
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn driver_requests_round_trip(header in header(), call in driver_call()) {
        let request = DriverRequest { header, call };

        let encoded = encode_vec(&request).expect("encode request");

        prop_assert_eq!(decode::<DriverRequest>(&encoded).expect("decode request"), request);
    }

    // oracle: property round-trip
    #[test]
    fn driver_responses_round_trip(header in header(), (function_id, reply) in driver_reply()) {
        let response = DriverResponse { header, reply };

        let encoded = encode_vec(&response).expect("encode response");
        let decoded = DriverResponse::decode_reply(function_id, &mut ReadCursor::new(&encoded)).expect("decode response");

        prop_assert_eq!(decoded, response);
    }

    // oracle: property round-trip
    #[test]
    fn callback_responses_round_trip(header in header(), result in any::<u32>()) {
        let response = CallbackResponse { header, result };

        let encoded = encode_vec(&response).expect("encode response");

        prop_assert_eq!(decode::<CallbackResponse>(&encoded).expect("decode response"), response);
    }

    // oracle: property round-trip
    #[test]
    fn interface_releases_round_trip(header in header()) {
        let release = InterfaceRelease { header };

        let encoded = encode_vec(&release).expect("encode release");

        prop_assert_eq!(decode::<InterfaceRelease>(&encoded).expect("decode release"), release);
    }
}
