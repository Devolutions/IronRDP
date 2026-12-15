use std::sync::{Arc, Mutex};

use ironrdp_core::{ReadCursor, decode, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpexps::E_NOTIMPL;
use ironrdp_rdpexps::pdu::ticket::{
    BIND_PRINTER_REQ, BindPrinterReply, DEVMODE_TO_PRINT_TKT_REQ, DeviceNamespaceReply, DevmodeReply,
    GET_SUPPORTED_VERSIONS_REQ, PRINT_CAPS_FROM_PRINT_TKT_REQ, PRINT_CAPS_REQ, PRINT_TKT_TO_DEVMODE_REQ,
    QUERY_DEV_NS_REQ, SupportedVersionsReply, TicketCall, TicketReply, TicketRequest, TicketResponse,
    VALIDATE_PRINT_TKT_REQ, XmlReply,
};
use ironrdp_rdpexps::pdu::{MessageHeader, QueryInterfaceReply, RIMCALL_QUERYINTERFACE};
use ironrdp_rdpexps::ticket::{PrintTicketClient, PrintTicketHandler};
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, bytes, encoded};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    GetSupportedVersions(u32),
    BindPrinter(u32, u32),
    QueryDeviceNamespace,
    PrintTicketToDevmode(Vec<u8>, Vec<u8>),
    DevmodeToPrintTicket(Vec<u8>, Vec<u8>),
    PrintCapabilities(Option<Vec<u8>>),
    ValidatePrintTicket(Vec<u8>),
}

/// Answers like the client in the [MS-RDPEXPS] section 4 examples and records every call.
struct ExampleHandler(Arc<Mutex<Vec<Call>>>);

impl PrintTicketHandler for ExampleHandler {
    fn get_supported_versions(&mut self, client_printer_id: u32) -> SupportedVersionsReply {
        self.0
            .lock()
            .unwrap()
            .push(Call::GetSupportedVersions(client_printer_id));
        SupportedVersionsReply {
            versions: vec![1],
            result: 0,
        }
    }

    fn bind_printer(&mut self, client_printer_id: u32, version: u32) -> BindPrinterReply {
        self.0
            .lock()
            .unwrap()
            .push(Call::BindPrinter(client_printer_id, version));
        BindPrinterReply {
            options: 0,
            devmode_flags: 0x0380_F60F,
            namespaces: Vec::new(),
            result: 0,
        }
    }

    fn query_device_namespace(&mut self) -> DeviceNamespaceReply {
        self.0.lock().unwrap().push(Call::QueryDeviceNamespace);
        DeviceNamespaceReply {
            default_namespace: Some("http://www.hp.com/printschema/2005".to_owned()),
            result: 0,
        }
    }

    fn print_ticket_to_devmode(&mut self, print_ticket: Vec<u8>, devmode: Vec<u8>) -> DevmodeReply {
        self.0
            .lock()
            .unwrap()
            .push(Call::PrintTicketToDevmode(print_ticket, devmode.clone()));
        DevmodeReply { devmode, result: 0 }
    }

    fn devmode_to_print_ticket(&mut self, devmode: Vec<u8>, print_ticket: Vec<u8>) -> XmlReply {
        self.0
            .lock()
            .unwrap()
            .push(Call::DevmodeToPrintTicket(devmode, print_ticket.clone()));
        XmlReply {
            document: Some(print_ticket),
            result: 0,
        }
    }

    fn print_capabilities(&mut self, print_ticket: Option<Vec<u8>>) -> XmlReply {
        self.0.lock().unwrap().push(Call::PrintCapabilities(print_ticket));
        XmlReply {
            document: Some(b"<caps/>".to_vec()),
            result: 0,
        }
    }

    fn validate_print_ticket(&mut self, print_ticket: Vec<u8>) -> XmlReply {
        self.0.lock().unwrap().push(Call::ValidatePrintTicket(print_ticket));
        XmlReply {
            document: None,
            result: 0,
        }
    }
}

struct DefaultHandler;

impl PrintTicketHandler for DefaultHandler {}

fn started_client() -> (PrintTicketClient, Arc<Mutex<Vec<Call>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut client = PrintTicketClient::new(Box::new(ExampleHandler(Arc::clone(&calls))));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, calls)
}

fn replies(client: &mut PrintTicketClient, request: &[u8]) -> Vec<Vec<u8>> {
    encoded(&client.process(CHANNEL_ID, request).expect("process request"))
}

const HEADER: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, // InterfaceId
    0x00, 0x00, 0x00, 0x00, // MessageId
];

// oracle: spec MS-RDPEXPS §4 "Printing a document sequence" steps (3) to (8)
#[rstest]
#[case::get_supported_versions(
    bytes(&[HEADER, &[0x00, 0x01, 0x00, 0x00], &[0x0D, 0x00, 0x00, 0x00]]),
    Call::GetSupportedVersions(0x0D),
    bytes(&[HEADER, &[0x01, 0x00, 0x00, 0x00], &[0x01, 0x00, 0x00, 0x00], &[0x00, 0x00, 0x00, 0x00]]),
)]
#[case::bind_printer(
    bytes(&[HEADER, &[0x01, 0x01, 0x00, 0x00], &[0x0D, 0x00, 0x00, 0x00], &[0x01, 0x00, 0x00, 0x00]]),
    Call::BindPrinter(0x0D, 1),
    bytes(&[
        HEADER,
        &[0x00, 0x00, 0x00, 0x00], // Options
        &[0x0F, 0xF6, 0x80, 0x03], // DevModeFlags
        &[0x00, 0x00, 0x00, 0x00], // NumNamespaces
        &[0x00, 0x00, 0x00, 0x00], // Result
    ]),
)]
#[case::query_device_namespace(
    bytes(&[HEADER, &[0x02, 0x01, 0x00, 0x00]]),
    Call::QueryDeviceNamespace,
    bytes(&[
        HEADER,
        &[0x00], // is_null_flag
        &"http://www.hp.com/printschema/2005\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>(),
        &[0x00, 0x00, 0x00, 0x00], // Result
    ]),
)]
fn specification_examples_are_answered(#[case] request: Vec<u8>, #[case] call: Call, #[case] expected: Vec<u8>) {
    let (mut client, calls) = started_client();

    assert_eq!(replies(&mut client, &request), [expected]);
    assert_eq!(*calls.lock().unwrap(), [call]);
}

// oracle: spec MS-RDPEXPS §4 "Printing a document sequence" step (8), which is 83 bytes long
#[test]
fn device_namespace_response_has_the_example_length() {
    let (mut client, _) = started_client();

    let reply = replies(&mut client, &bytes(&[HEADER, &[0x02, 0x01, 0x00, 0x00]]));

    assert_eq!(reply[0].len(), 83);
}

// oracle: spec MS-RDPEXPS §2.2.3.2.3, §2.2.3.2.5, §2.2.3.2.7, §2.2.3.2.9, §2.2.3.2.11, and §2.2.5 (XML_DOCUMENT is a 32-bit size then the bytes)
#[rstest]
#[case::print_ticket_to_devmode(
    bytes(&[HEADER, &[0x03, 0x01, 0x00, 0x00], &[0x02, 0x00, 0x00, 0x00], b"<t", &[0x01, 0x00, 0x00, 0x00], &[0xDD]]),
    Call::PrintTicketToDevmode(b"<t".to_vec(), vec![0xDD]),
    bytes(&[HEADER, &[0x01, 0x00, 0x00, 0x00], &[0xDD], &[0x00, 0x00, 0x00, 0x00]]),
)]
#[case::devmode_to_print_ticket(
    bytes(&[HEADER, &[0x04, 0x01, 0x00, 0x00], &[0x01, 0x00, 0x00, 0x00], &[0xDD], &[0x02, 0x00, 0x00, 0x00], b"<t"]),
    Call::DevmodeToPrintTicket(vec![0xDD], b"<t".to_vec()),
    bytes(&[HEADER, &[0x00], &[0x02, 0x00, 0x00, 0x00], b"<t", &[0x00, 0x00, 0x00, 0x00]]),
)]
#[case::print_capabilities(
    bytes(&[HEADER, &[0x05, 0x01, 0x00, 0x00]]),
    Call::PrintCapabilities(None),
    bytes(&[HEADER, &[0x00], &[0x07, 0x00, 0x00, 0x00], b"<caps/>", &[0x00, 0x00, 0x00, 0x00]]),
)]
#[case::print_capabilities_from_print_ticket(
    bytes(&[HEADER, &[0x06, 0x01, 0x00, 0x00], &[0x02, 0x00, 0x00, 0x00], b"<t"]),
    Call::PrintCapabilities(Some(b"<t".to_vec())),
    bytes(&[HEADER, &[0x00], &[0x07, 0x00, 0x00, 0x00], b"<caps/>", &[0x00, 0x00, 0x00, 0x00]]),
)]
#[case::validate_print_ticket_without_output(
    bytes(&[HEADER, &[0x07, 0x01, 0x00, 0x00], &[0x02, 0x00, 0x00, 0x00], b"<t"]),
    Call::ValidatePrintTicket(b"<t".to_vec()),
    bytes(&[HEADER, &[0x01], &[0x00, 0x00, 0x00, 0x00]]),
)]
fn capability_requests_reach_the_handler(#[case] request: Vec<u8>, #[case] call: Call, #[case] expected: Vec<u8>) {
    let (mut client, calls) = started_client();

    assert_eq!(replies(&mut client, &request), [expected]);
    assert_eq!(*calls.lock().unwrap(), [call]);
}

// oracle: spec MS-RDPEXPS §3.1.5.1 (an unknown FunctionId gets a reply with the request's header and no payload)
#[test]
fn unknown_function_gets_a_header_only_reply() {
    let (mut client, calls) = started_client();
    let request = [
        0x00, 0x00, 0x00, 0x00, // InterfaceId
        0x05, 0x00, 0x00, 0x00, // MessageId
        0x08, 0x01, 0x00, 0x00, // FunctionId 0x108
        0xAA, 0xBB, // payload of a newer protocol version
    ];

    assert_eq!(replies(&mut client, &request), [vec![0, 0, 0, 0, 5, 0, 0, 0]]);
    assert!(calls.lock().unwrap().is_empty());
    assert!(!client.failed());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpexps/PROTOCOL.md §Interface manipulation
#[test]
fn interface_query_is_refused_with_an_empty_interface_and_e_nointerface() {
    let (mut client, _) = started_client();
    let request = bytes(&[
        &[0x00, 0x00, 0x00, 0x00], // InterfaceId
        &[0x09, 0x00, 0x00, 0x00], // MessageId
        &[0x02, 0x00, 0x00, 0x00], // RIMCALL_QUERYINTERFACE
        &[0x11; 16],               // NewInterfaceGUID
    ]);

    assert_eq!(
        replies(&mut client, &request),
        [vec![
            0x00, 0x00, 0x00, 0x00, // InterfaceId
            0x09, 0x00, 0x00, 0x00, // MessageId
            0x00, 0x00, 0x00, 0x00, // interface count
            0x02, 0x40, 0x00, 0x80, // E_NOINTERFACE
        ]]
    );
}

// oracle: spec MS-RDPEXPS §3.1.5.1 (an invalid InterfaceId or an unparsable payload drops the connection)
#[rstest]
#[case::unknown_interface(bytes(&[&[0x04, 0x00, 0x00, 0x00], &[0x00; 4], &[0x02, 0x01, 0x00, 0x00]]))]
#[case::truncated_header(vec![0x00, 0x00, 0x00, 0x00, 0x00])]
#[case::truncated_payload(bytes(&[HEADER, &[0x01, 0x01, 0x00, 0x00], &[0x0D, 0x00, 0x00, 0x00]]))]
#[case::xml_size_past_the_end(bytes(&[HEADER, &[0x07, 0x01, 0x00, 0x00], &[0x10, 0x00, 0x00, 0x00], b"<t"]))]
fn protocol_violations_fail_the_channel(#[case] request: Vec<u8>) {
    let (mut client, calls) = started_client();

    assert!(replies(&mut client, &request).is_empty());
    assert!(client.failed());
    assert!(replies(&mut client, &bytes(&[HEADER, &[0x02, 0x01, 0x00, 0x00]])).is_empty());
    assert!(calls.lock().unwrap().is_empty());
}

// oracle: spec MS-RDPEXPS §3.1.5.2.2.2 (a released interface is disabled, and the release has no reply)
#[test]
fn released_default_interface_answers_nothing_more() {
    let (mut client, calls) = started_client();

    assert!(replies(&mut client, &bytes(&[HEADER, &[0x01, 0x00, 0x00, 0x00]])).is_empty());
    assert!(replies(&mut client, &bytes(&[HEADER, &[0x02, 0x01, 0x00, 0x00]])).is_empty());
    assert!(!client.failed());
    assert!(calls.lock().unwrap().is_empty());
}

// oracle: property the default handler refuses every call with E_NOTIMPL in the layout of the call's response
#[rstest]
#[case::get_supported_versions(GET_SUPPORTED_VERSIONS_REQ, &[0x0D, 0x00, 0x00, 0x00], &[0x00, 0x00, 0x00, 0x00])]
#[case::bind_printer(BIND_PRINTER_REQ, &[0x0D, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00], &[0x00; 12])]
#[case::query_device_namespace(QUERY_DEV_NS_REQ, &[], &[0x01])]
#[case::print_ticket_to_devmode(PRINT_TKT_TO_DEVMODE_REQ, &[0x00; 8], &[0x00; 4])]
#[case::devmode_to_print_ticket(DEVMODE_TO_PRINT_TKT_REQ, &[0x00; 8], &[0x01])]
#[case::print_capabilities(PRINT_CAPS_REQ, &[], &[0x01])]
#[case::print_capabilities_from_print_ticket(PRINT_CAPS_FROM_PRINT_TKT_REQ, &[0x00; 4], &[0x01])]
#[case::validate_print_ticket(VALIDATE_PRINT_TKT_REQ, &[0x00; 4], &[0x01])]
fn default_handler_answers_e_notimpl(#[case] function_id: u32, #[case] payload: &[u8], #[case] reply_body: &[u8]) {
    let mut client = PrintTicketClient::new(Box::new(DefaultHandler));
    client.start(CHANNEL_ID).expect("start channel");

    let reply = replies(&mut client, &bytes(&[HEADER, &function_id.to_le_bytes(), payload]));

    assert_eq!(reply, [bytes(&[HEADER, reply_body, &E_NOTIMPL.to_le_bytes()])]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpexps/PROTOCOL.md §Marshaling (any nonzero is_null_flag means absent)
#[test]
fn nonzero_null_flag_decodes_as_absent_document() {
    let response = bytes(&[HEADER, &[0x7F], &[0x00, 0x00, 0x00, 0x00]]);

    let decoded =
        TicketResponse::decode_reply(PRINT_CAPS_REQ, &mut ReadCursor::new(&response)).expect("decode response");

    assert_eq!(
        decoded.reply,
        TicketReply::PrintCapabilities(XmlReply {
            document: None,
            result: 0
        })
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpexps/PROTOCOL.md §Marshaling (a wide string needs its NUL terminator)
#[test]
fn namespace_without_terminator_is_rejected() {
    let response = bytes(&[HEADER, &[0x00], &[0x41, 0x00, 0x42, 0x00]]);

    assert!(TicketResponse::decode_reply(QUERY_DEV_NS_REQ, &mut ReadCursor::new(&response)).is_err());
}

// oracle: spec MS-RDPEXPS §2.2.3.1.4 (each namespace is a NUL-terminated Unicode string)
#[test]
fn bind_printer_namespaces_are_terminated_strings() {
    let response = TicketResponse {
        header: MessageHeader::new(0, 1),
        reply: TicketReply::BindPrinter(BindPrinterReply {
            options: 0,
            devmode_flags: 0,
            namespaces: vec!["a".to_owned(), "bc".to_owned()],
            result: 0,
        }),
    };

    assert_eq!(
        encode_vec(&response).expect("encode response"),
        bytes(&[
            &[0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00], // header
            &[0x00; 8],                                        // Options, DevModeFlags
            &[0x02, 0x00, 0x00, 0x00],                         // NumNamespaces
            &[0x61, 0x00, 0x00, 0x00],                         // L"a"
            &[0x62, 0x00, 0x63, 0x00, 0x00, 0x00],             // L"bc"
            &[0x00, 0x00, 0x00, 0x00],                         // Result
        ])
    );
}

fn blob() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..16)
}

fn text() -> impl Strategy<Value = String> {
    "[a-z:/.0-9\u{e9}\u{1F5A8}]{0,12}"
}

fn header() -> impl Strategy<Value = MessageHeader> {
    (any::<u32>(), any::<u32>()).prop_map(|(interface_id, message_id)| MessageHeader::new(interface_id, message_id))
}

fn ticket_call() -> impl Strategy<Value = TicketCall> {
    prop_oneof![
        Just(TicketCall::Release),
        any::<[u8; 16]>().prop_map(|interface_guid| TicketCall::QueryInterface { interface_guid }),
        any::<u32>().prop_map(|client_printer_id| TicketCall::GetSupportedVersions { client_printer_id }),
        (any::<u32>(), any::<u32>()).prop_map(|(client_printer_id, version)| TicketCall::BindPrinter {
            client_printer_id,
            version
        }),
        Just(TicketCall::QueryDeviceNamespace),
        (blob(), blob()).prop_map(|(print_ticket, devmode)| TicketCall::PrintTicketToDevmode { print_ticket, devmode }),
        (blob(), blob()).prop_map(|(devmode, print_ticket)| TicketCall::DevmodeToPrintTicket { devmode, print_ticket }),
        Just(TicketCall::PrintCapabilities),
        blob().prop_map(|print_ticket| TicketCall::PrintCapabilitiesFromPrintTicket { print_ticket }),
        blob().prop_map(|print_ticket| TicketCall::ValidatePrintTicket { print_ticket }),
        (0x108u32..).prop_map(|function_id| TicketCall::Unsupported { function_id }),
    ]
}

fn xml_reply() -> impl Strategy<Value = XmlReply> {
    (proptest::option::of(blob()), any::<u32>()).prop_map(|(document, result)| XmlReply { document, result })
}

/// A reply with the FunctionId of the request it answers.
fn ticket_reply() -> impl Strategy<Value = (u32, TicketReply)> {
    prop_oneof![
        (proptest::option::of(any::<u32>()), any::<u32>()).prop_map(|(new_interface_id, result)| (
            RIMCALL_QUERYINTERFACE,
            TicketReply::QueryInterface(QueryInterfaceReply {
                new_interface_id,
                result
            })
        )),
        (proptest::collection::vec(any::<u32>(), 0..4), any::<u32>()).prop_map(|(versions, result)| (
            GET_SUPPORTED_VERSIONS_REQ,
            TicketReply::GetSupportedVersions(SupportedVersionsReply { versions, result })
        )),
        (
            any::<u32>(),
            any::<u32>(),
            proptest::collection::vec(text(), 0..3),
            any::<u32>()
        )
            .prop_map(|(options, devmode_flags, namespaces, result)| (
                BIND_PRINTER_REQ,
                TicketReply::BindPrinter(BindPrinterReply {
                    options,
                    devmode_flags,
                    namespaces,
                    result
                })
            )),
        (proptest::option::of(text()), any::<u32>()).prop_map(|(default_namespace, result)| (
            QUERY_DEV_NS_REQ,
            TicketReply::QueryDeviceNamespace(DeviceNamespaceReply {
                default_namespace,
                result
            })
        )),
        (blob(), any::<u32>()).prop_map(|(devmode, result)| (
            PRINT_TKT_TO_DEVMODE_REQ,
            TicketReply::PrintTicketToDevmode(DevmodeReply { devmode, result })
        )),
        xml_reply().prop_map(|reply| (DEVMODE_TO_PRINT_TKT_REQ, TicketReply::DevmodeToPrintTicket(reply))),
        xml_reply().prop_map(|reply| (PRINT_CAPS_REQ, TicketReply::PrintCapabilities(reply))),
        xml_reply().prop_map(|reply| (
            PRINT_CAPS_FROM_PRINT_TKT_REQ,
            TicketReply::PrintCapabilitiesFromPrintTicket(reply)
        )),
        xml_reply().prop_map(|reply| (VALIDATE_PRINT_TKT_REQ, TicketReply::ValidatePrintTicket(reply))),
        Just((0x0103_0000, TicketReply::NotSupported)),
    ]
}

// oracle: mutant a processor without a message size limit, which reassembles a message of any announced size
#[test]
fn ticket_channel_bounds_reassembled_messages() {
    let (client, _) = started_client();
    assert_eq!(client.max_message_size(), Some(16 * 1024 * 1024));
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn ticket_requests_round_trip(header in header(), call in ticket_call()) {
        let request = TicketRequest { header, call };

        let encoded = encode_vec(&request).expect("encode request");

        prop_assert_eq!(decode::<TicketRequest>(&encoded).expect("decode request"), request);
    }

    // oracle: property round-trip
    #[test]
    fn ticket_responses_round_trip(header in header(), (function_id, reply) in ticket_reply()) {
        let response = TicketResponse { header, reply };

        let encoded = encode_vec(&response).expect("encode response");
        let decoded = TicketResponse::decode_reply(function_id, &mut ReadCursor::new(&encoded)).expect("decode response");

        prop_assert_eq!(decoded, response);
    }

    // oracle: property decoding arbitrary bytes never panics
    #[test]
    fn arbitrary_messages_do_not_panic(payload in proptest::collection::vec(any::<u8>(), 0..64)) {
        let (mut client, _) = started_client();
        let _ = client.process(CHANNEL_ID, &payload);
    }
}
