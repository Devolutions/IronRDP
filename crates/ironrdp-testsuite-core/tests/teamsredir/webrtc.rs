use std::sync::{Arc, Mutex};

use ironrdp_core::{decode, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_teamsredir::serde_json::{Map, Value, json};
use ironrdp_teamsredir::webrtc::{
    ObjectRef, RpcEvent, RpcOutcome, RpcRequest, RpcResponse, SessionInfo, VisibilityChange, WebRtcClient,
    WebRtcHandler, method, object_type,
};
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, dvc_payloads, encoded, nul_terminated_json};

#[derive(Default)]
struct Recorded {
    calls: Vec<RpcRequest>,
    version_requests: Vec<RpcRequest>,
    outcome: Option<RpcOutcome>,
    events: Vec<RpcEvent>,
}

struct RecordingHandler(Arc<Mutex<Recorded>>);

impl WebRtcHandler for RecordingHandler {
    fn session_info(&mut self, request: &RpcRequest) -> SessionInfo {
        self.0.lock().unwrap().version_requests.push(request.clone());
        let remote_app = request.other["session"]["remoteApp"].as_bool() == Some(true);
        SessionInfo {
            display_width: 2560,
            display_height: 1440,
            version: as_object(json!({"webRTCRedirector": "1.0"})),
            vdi_mode: u32::from(remote_app),
            endpoint_id: "endpoint".to_owned(),
            activity_id: "{00000000-0000-0000-0000-000000000001}".to_owned(),
            features: as_object(json!({"screenshare": "enabled"})),
        }
    }

    fn call(&mut self, request: &RpcRequest) -> RpcOutcome {
        let mut recorded = self.0.lock().unwrap();
        recorded.calls.push(request.clone());
        recorded
            .outcome
            .clone()
            .unwrap_or_else(|| RpcOutcome::Success(Map::new()))
    }

    fn take_events(&mut self) -> Vec<RpcEvent> {
        core::mem::take(&mut self.0.lock().unwrap().events)
    }
}

fn as_object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        _ => panic!("expected a JSON object"),
    }
}

fn started_client() -> (WebRtcClient, Arc<Mutex<Recorded>>) {
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let mut client = WebRtcClient::new(Box::new(RecordingHandler(Arc::clone(&recorded))));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, recorded)
}

/// Feeds one server message and returns the replies as parsed JSON, checking each NUL terminator.
fn replies_to(client: &mut WebRtcClient, message: &[u8]) -> Vec<Value> {
    let replies = client.process(CHANNEL_ID, message).expect("process message");
    encoded(&replies)
        .iter()
        .map(|reply| nul_terminated_json(reply))
        .collect()
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Handshake
#[test]
fn set_version_info_is_answered_by_the_sessioninfo_event_and_no_response() {
    let (mut client, recorded) = started_client();

    let replies = replies_to(
        &mut client,
        br#"{"rpcCallId":1,"rpcObjectType":"RDWebRTCRedirector","rpcObjectId":0,"rpcName":"setVersionInfo","rpcArgs":[],"session":{"remoteApp":true}}"#,
    );

    assert_eq!(
        replies,
        [json!({
            "rpcEventTarget": {"rpcObjectType": "RDWebRTCRedirector"},
            "rpcEventName": "sessioninfo",
            "hr": 0,
            "rpcEventArgs": {
                "display": {"width": 2560, "height": 1440},
                "version": {"webRTCRedirector": "1.0"},
                "session": {
                    "vdiMode": 1,
                    "endpointId": "endpoint",
                    "activityId": "{00000000-0000-0000-0000-000000000001}",
                },
                "features": {"screenshare": "enabled"},
            },
        })]
    );
    let recorded = recorded.lock().unwrap();
    assert!(recorded.calls.is_empty());
    assert_eq!(recorded.version_requests.len(), 1);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Response (client to server)
#[test]
fn successful_call_response_echoes_the_request_envelope() {
    let (mut client, recorded) = started_client();
    recorded.lock().unwrap().outcome = Some(RpcOutcome::Success(as_object(
        json!({"desc": {"type": "offer", "sdp": "v=0"}}),
    )));

    let replies = replies_to(
        &mut client,
        br#"{"rpcCallId":7,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"createOffer","rpcArgs":[{"offerToReceiveAudio":true}]}"#,
    );

    assert_eq!(
        replies,
        [json!({
            "rpcObjectType": "RTCPeerConnection",
            "rpcObjectId": 3,
            "rpcName": "createOffer",
            "rpcCallId": 7,
            "hr": 0,
            "result": {"desc": {"type": "offer", "sdp": "v=0"}},
        })]
    );
    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.calls[0].args, [json!({"offerToReceiveAudio": true})]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Response (client to server)
#[test]
fn response_omits_a_zero_object_id() {
    let (mut client, _) = started_client();

    let replies = replies_to(
        &mut client,
        br#"{"rpcCallId":2,"rpcObjectType":"RTCPeerConnection","rpcObjectId":0,"rpcName":"createPeerConnection","rpcArgs":[{}]}"#,
    );

    assert_eq!(
        replies,
        [json!({
            "rpcObjectType": "RTCPeerConnection",
            "rpcName": "createPeerConnection",
            "rpcCallId": 2,
            "hr": 0,
            "result": {},
        })]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Response (client to server)
#[test]
fn failed_call_reports_the_hresult_and_error_details() {
    let (mut client, recorded) = started_client();
    recorded.lock().unwrap().outcome = Some(RpcOutcome::Failure {
        hr: -2147467259,
        error_details: Some("no such track".to_owned()),
    });

    let replies = replies_to(
        &mut client,
        br#"{"rpcCallId":9,"rpcObjectType":"RTCRtpSender","rpcObjectId":4,"rpcName":"replaceTrack","rpcArgs":[]}"#,
    );

    assert_eq!(
        replies,
        [json!({
            "rpcObjectType": "RTCRtpSender",
            "rpcObjectId": 4,
            "rpcName": "replaceTrack",
            "rpcCallId": 9,
            "hr": -2147467259,
            "errorDetails": "no such track",
        })]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Request (server to client)
#[test]
fn unknown_object_type_fails_with_not_supported_without_reaching_the_handler() {
    let (mut client, recorded) = started_client();

    let replies = replies_to(
        &mut client,
        br#"{"rpcCallId":3,"rpcObjectType":"WebSocket","rpcObjectId":1,"rpcName":"send","rpcArgs":[]}"#,
    );

    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["hr"], json!(-2147024846));
    assert!(recorded.lock().unwrap().calls.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Response (client to server)
#[test]
fn request_without_call_id_gets_no_response() {
    let (mut client, recorded) = started_client();

    let replies = replies_to(
        &mut client,
        br#"{"rpcObjectType":"MediaElement","rpcObjectId":6,"rpcName":"play","rpcArgs":[]}"#,
    );

    assert!(replies.is_empty());
    assert_eq!(recorded.lock().unwrap().calls.len(), 1);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Framing
#[rstest]
#[case::without_terminator(&br#"{"rpcCallId":4,"rpcObjectType":"MediaStreamTrack","rpcObjectId":2,"rpcName":"stop"}"#[..])]
#[case::with_terminator(&b"{\"rpcCallId\":4,\"rpcObjectType\":\"MediaStreamTrack\",\"rpcObjectId\":2,\"rpcName\":\"stop\"}\0"[..])]
fn requests_decode_with_or_without_a_nul_terminator(#[case] message: &[u8]) {
    let request: RpcRequest = decode(message).expect("decode request");

    assert_eq!(request.call_id, 4);
    assert_eq!(request.target, ObjectRef::new("MediaStreamTrack", 2));
    assert_eq!(request.name, "stop");
    assert!(request.args.is_empty());
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Framing (null, an array or an object reads as the default of a number, and any member that is not a string as an empty string)
#[test]
fn envelope_members_the_reader_does_not_convert_read_as_their_defaults() {
    let request: RpcRequest =
        decode(&br#"{"rpcCallId":null,"rpcObjectType":3,"rpcObjectId":[2],"rpcName":true,"rpcArgs":{"a":1}}"#[..])
            .expect("decode request");

    assert_eq!(request.call_id, 0);
    assert_eq!(request.target, ObjectRef::new("", 0));
    assert_eq!(request.name, "");
    assert!(request.args.is_empty());
}

/// The `rpcCallId` of a request whose `rpcCallId` member is written as `call_id`.
fn call_id(call_id: &str) -> u64 {
    let message =
        format!(r#"{{"rpcCallId":{call_id},"rpcObjectType":"MediaStreamTrack","rpcObjectId":2,"rpcName":"stop"}}"#);
    decode::<RpcRequest>(message.as_bytes())
        .expect("decode request")
        .call_id
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Framing (GetNumberValueAsInteger)
#[rstest]
#[case::fraction_truncates("7.9", 7)]
#[case::negative_fraction_truncates_to_zero("-0.5", 0)]
#[case::negative_integer_wraps("-1", u64::MAX)]
#[case::negative_fraction_truncates_then_wraps("-1.5", u64::MAX)]
#[case::lowest_in_range("-9223372036854775808", 0x8000_0000_0000_0000)]
#[case::above_two_pow_63("1e19", 10_000_000_000_000_000_000)]
#[case::two_pow_64("18446744073709551616", 0x8000_0000_0000_0000)]
#[case::minus_two_pow_64("-18446744073709551616", 0x8000_0000_0000_0000)]
#[case::true_reads_as_one("true", 1)]
#[case::false_reads_as_zero("false", 0)]
#[case::string_of_digits(r#""12""#, 12)]
#[case::string_starting_with_digits(r#""12abc""#, 12)]
#[case::string_without_digits(r#""abc""#, 0)]
#[case::empty_string(r#""""#, 0)]
#[case::null("null", 0)]
#[case::object(r#"{"a":7}"#, 0)]
#[case::array("[7]", 0)]
fn ids_convert_as_windows_app_reads_them(#[case] written: &str, #[case] expected: u64) {
    assert_eq!(call_id(written), expected);
}

// oracle: contract crates/ironrdp-teamsredir/PROTOCOL.md §Not recovered (IronRDP reads an ID string with leading white space, a sign, or more digits than 64 bits hold as 0, since how the plugin's swscanf reads them was not traced)
#[rstest]
#[case::minus_sign(r#""-1""#)]
#[case::plus_sign(r#""+7""#)]
#[case::leading_white_space(r#"" 12""#)]
#[case::digits_beyond_64_bits(r#""18446744073709551616""#)]
fn id_strings_whose_reading_was_not_traced_read_as_zero(#[case] written: &str) {
    assert_eq!(call_id(written), 0);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Framing (numbers are read as doubles)
#[test]
fn whole_numbers_written_with_a_fraction_read_as_integers() {
    let request: RpcRequest =
        decode(&br#"{"rpcCallId":7.0,"rpcObjectType":"MediaStreamTrack","rpcObjectId":2.0,"rpcName":"stop"}"#[..])
            .expect("decode request");

    assert_eq!(request.call_id, 7);
    assert_eq!(request.target, ObjectRef::new("MediaStreamTrack", 2));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Request (server to client) (asynchronous methods respond when the operation completes)
#[test]
fn pending_call_is_answered_later_through_the_client() {
    let (mut client, recorded) = started_client();
    recorded.lock().unwrap().outcome = Some(RpcOutcome::Pending);
    let request: RpcRequest = decode(
        &br#"{"rpcCallId":11,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"createAnswer","rpcArgs":[]}"#[..],
    )
    .expect("decode request");

    let immediate = client
        .process(CHANNEL_ID, &encode_vec(&request).expect("encode request"))
        .expect("process request");
    let later = client
        .send_response(RpcResponse::success(&request, Map::new()))
        .expect("send response");

    assert!(immediate.is_empty());
    let payloads = dvc_payloads(&later);
    assert_eq!(payloads.len(), 1);
    assert_eq!(nul_terminated_json(&payloads[0])["rpcCallId"], json!(11));
}

// oracle: mutant events the handler raised while answering a call sent before its response
#[test]
fn handler_events_follow_the_response() {
    let (mut client, recorded) = started_client();
    recorded.lock().unwrap().events.push(RpcEvent::new(
        ObjectRef::new("RTCPeerConnection", 3),
        "negotiationneeded",
        Map::new(),
    ));

    let replies = replies_to(
        &mut client,
        br#"{"rpcCallId":5,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"addTrack","rpcArgs":[]}"#,
    );

    let kinds: Vec<_> = replies
        .iter()
        .map(|reply| reply.get("rpcEventName").cloned().unwrap_or_else(|| json!("response")))
        .collect();
    assert_eq!(kinds, [json!("response"), json!("negotiationneeded")]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Event (client to server)
#[test]
fn event_is_nul_terminated_and_omits_a_zero_target_id() {
    let event = RpcEvent::new(ObjectRef::new("MediaDevices", 0), "devicechange", Map::new());

    let bytes = encode_vec(&event).expect("encode event");

    assert_eq!(
        bytes,
        b"{\"rpcEventTarget\":{\"rpcObjectType\":\"MediaDevices\"},\"rpcEventName\":\"devicechange\",\"hr\":0,\"rpcEventArgs\":{}}\0"
    );
}

// oracle: mutant a malformed request failing the channel instead of being dropped
#[test]
fn malformed_request_is_ignored() {
    let (mut client, recorded) = started_client();

    let replies = client.process(CHANNEL_ID, b"not json").expect("process message");

    assert!(replies.is_empty());
    assert!(recorded.lock().unwrap().calls.is_empty());
}

// oracle: mutant a message sent before the channel opens addressed to channel 0
#[test]
fn sending_before_the_channel_opens_fails() {
    let client = WebRtcClient::new(Box::new(RecordingHandler(Arc::default())));

    let result = client.send_event(RpcEvent::new(
        ObjectRef::new("MediaDevices", 0),
        "devicechange",
        Map::new(),
    ));

    assert!(result.is_err());
}

/// Decodes a `notifyVisibilityChanged` request from its wire text and reads its arguments.
fn visibility_change(message: &str) -> VisibilityChange {
    let request: RpcRequest = decode(message.as_bytes()).expect("decode request");
    assert_eq!(request.target.object_type, object_type::MEDIA_ELEMENT);
    assert_eq!(request.name, method::NOTIFY_VISIBILITY_CHANGED);
    VisibilityChange::from_args(&request.args)
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Video element placement (GetBoolValue with a default of false for the flag, and wcstoull for the mapping ID) and §Framing (GetBoolValue's conversion of strings and numbers)
#[rstest]
#[case::shown_with_a_mapping(r#"[true,"4096"]"#, Some(true), Some(4096))]
#[case::hidden_with_a_mapping(r#"[false,"7"]"#, Some(false), Some(7))]
#[case::id_beyond_double_precision(r#"[true,"18446744073709551615"]"#, Some(true), Some(u64::MAX))]
#[case::without_a_mapping("[true]", Some(true), None)]
#[case::zero_means_no_mapping(r#"[true,"0"]"#, Some(true), None)]
#[case::text_without_digits_converts_to_zero(r#"[true,"none"]"#, Some(true), None)]
#[case::string_true_in_any_case(r#"["TRUE","7"]"#, Some(true), Some(7))]
#[case::string_one(r#"["1","7"]"#, Some(true), Some(7))]
#[case::other_string(r#"["yes","7"]"#, Some(false), Some(7))]
#[case::nonzero_number(r#"[0.5,"7"]"#, Some(true), Some(7))]
#[case::zero_number(r#"[0,"7"]"#, Some(false), Some(7))]
#[case::null_reads_as_the_default(r#"[null,"7"]"#, None, Some(7))]
#[case::missing_flag_reads_as_the_default("[]", None, None)]
fn visibility_change_carries_the_render_hint_of_the_geometry_mapping(
    #[case] args: &str,
    #[case] visible: Option<bool>,
    #[case] render_hint_id: Option<u64>,
) {
    let message = format!(
        r#"{{"rpcCallId":9,"rpcObjectType":"MediaElement","rpcObjectId":4,"rpcName":"notifyVisibilityChanged","rpcArgs":{args}}}"#
    );

    let change = visibility_change(&message);

    assert_eq!(
        change,
        VisibilityChange {
            visible,
            render_hint_id
        }
    );
}

fn json_leaf() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        ".*".prop_map(Value::String),
    ]
}

fn json_value() -> impl Strategy<Value = Value> {
    json_leaf().prop_recursive(3, 16, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map(".*", inner, 0..4)
                .prop_map(|members| Value::Object(members.into_iter().collect())),
        ]
    })
}

fn json_object() -> impl Strategy<Value = Map<String, Value>> {
    prop::collection::btree_map("[a-z]{1,8}", json_value(), 0..4).prop_map(|members| members.into_iter().collect())
}

// oracle: reference MsRdcWebRTCAddIn.dll 3.1.2609.30001 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Framing (GetNumberValueAsInteger)
#[test]
fn ids_in_the_signed_range_truncate_toward_zero_and_wrap() {
    // This is 2^63, whose bits are a zero mantissa under the biased exponent 1023 + 63.
    const TWO_POW_63: f64 = f64::from_bits(1086 << 52);

    proptest!(|(number in -TWO_POW_63..TWO_POW_63)| {
        // From -2^63 up to 2^63 the MSVC conversion truncates toward zero and keeps the two's complement.
        // The JSON parser may round the written text to a neighboring double, so the expected value starts from the
        // double it reads.
        let written = json!(number).to_string();
        let read = written.parse::<Value>().expect("parse number").as_f64().expect("number");
        prop_assume!(read < TWO_POW_63);
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            reason = "the number is in the signed range, where the cast truncates toward zero"
        )]
        let truncated = read as i64;

        prop_assert_eq!(call_id(&written), truncated.cast_unsigned());
    });
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn requests_round_trip(
        call_id in any::<u64>(),
        object_type in ".*",
        object_id in any::<u64>(),
        name in ".*",
        args in prop::collection::vec(json_value(), 0..4),
        other in json_object().prop_map(|mut other| {
            for envelope in ["rpcCallId", "rpcObjectType", "rpcObjectId", "rpcName", "rpcArgs"] {
                other.remove(envelope);
            }
            other
        }),
    ) {
        let request = RpcRequest { call_id, target: ObjectRef { object_type, object_id }, name, args, other };

        let decoded: RpcRequest = decode(&encode_vec(&request).expect("encode request")).expect("decode request");

        prop_assert_eq!(decoded, request);
    }

    // oracle: property round-trip
    #[test]
    fn responses_round_trip(
        call_id in 1..=u64::MAX,
        object_type in ".*",
        object_id in any::<u64>(),
        name in ".*",
        hr in any::<i32>(),
        result in prop::option::of(json_object()),
        error_details in prop::option::of(".*"),
    ) {
        let response = RpcResponse { call_id, target: ObjectRef { object_type, object_id }, name, hr, result, error_details };

        let decoded: RpcResponse = decode(&encode_vec(&response).expect("encode response")).expect("decode response");

        prop_assert_eq!(decoded, response);
    }

    // oracle: property round-trip
    #[test]
    fn events_round_trip(
        object_type in ".*",
        object_id in any::<u64>(),
        name in ".*",
        hr in any::<i32>(),
        args in json_object(),
    ) {
        let event = RpcEvent { target: ObjectRef { object_type, object_id }, name, hr, args };

        let decoded: RpcEvent = decode(&encode_vec(&event).expect("encode event")).expect("decode event");

        prop_assert_eq!(decoded, event);
    }

    // oracle: property round-trip
    #[test]
    fn visibility_changes_round_trip(
        visible in prop::option::of(any::<bool>()),
        render_hint_id in prop::option::of(1..=u64::MAX),
    ) {
        let change = VisibilityChange { visible, render_hint_id };

        prop_assert_eq!(VisibilityChange::from_args(&change.to_args()), change);
    }
}
