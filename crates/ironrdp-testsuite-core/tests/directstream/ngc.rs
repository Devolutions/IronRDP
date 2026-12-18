use ironrdp_directstream::ngc::{
    CallEnd, ConversationRequest, UNMAPPED_CALL_END_RESULT, callback_name, find_sdp_answer,
};
use ironrdp_directstream::session::disconnect_reason;
use serde_json::json;

fn request() -> ConversationRequest<'static> {
    ConversationRequest {
        from_id: "8:acs:client",
        endpoint_id: "endpoint",
        to_id: "8:acs:host",
        call_id: "call-1",
        offer: "v=0\r\n",
        surl: "https://trouter.example/v4/f/conn",
        avd_properties: Some(r#"{"hostPool":"pool"}"#),
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Conversation request
#[test]
fn conversation_request_carries_the_offer_participants_and_links() {
    let body = request().to_json();
    assert_eq!(
        body["callInvitation"]["mediaContent"],
        json!({"blob": "v=0\r\n", "contentType": "application/sdp"})
    );
    assert_eq!(
        body["callInvitation"]["links"]["mediaAnswer"],
        "https://trouter.example/v4/f/conn/csa/outgoingCallLeg/call-1/mediaAnswer"
    );
    assert_eq!(
        body["conversationRequest"]["links"]["conversationEnd"],
        "https://trouter.example/v4/f/conn/csa/outgoingConversation/call-1/conversationEnd"
    );
    assert_eq!(body["conversationRequest"]["roster"]["type"], "MultiParty");
    assert_eq!(body["conversationRequest"]["suppressDialout"], true);
    assert_eq!(
        body["conversationRequest"]["avdProperties"],
        json!({"hostPool": "pool"})
    );
    assert_eq!(
        body["participants"],
        json!({
            "from": {"endpointId": "endpoint", "id": "8:acs:client", "languageId": "en"},
            "to": [{"id": "8:acs:host"}],
        })
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Conversation request
#[test]
fn sdp_answer_is_found_at_any_depth() {
    let body = json!({
        "callAcceptance": {"acceptedBy": {"id": "8:acs:host"}},
        "mediaAnswer": {"mediaContent": {"contentType": "application/sdp-ngc-1.0", "blob": "v=0 answer"}},
    });
    assert_eq!(find_sdp_answer(&body), Some("v=0 answer"));
    assert_eq!(
        find_sdp_answer(&json!({"mediaContent": {"contentType": "text/plain", "blob": "x"}})),
        None
    );
}

// oracle: mutant callbacks matched without their call ID
#[test]
fn callback_names_are_matched_by_call() {
    let url = "https://trouter.example/v4/f/conn/csa/outgoingCallLeg/call-1/mediaAnswer?i=2";
    assert_eq!(callback_name(url, "call-1"), Some("mediaAnswer"));
    assert_eq!(callback_name(url, "call-2"), None);
}

fn call_end(code: u32, sub_code: u32) -> CallEnd {
    CallEnd {
        code,
        sub_code,
        phrase: None,
    }
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll (results and names) and 2.0.1747.0 rdclientax.dll (disconnect reasons) as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant code and subcode 0 reported as an unmapped end
#[test]
fn call_ends_map_to_windows_app_results_and_disconnect_reasons() {
    let table = [
        (403, 0, 0x8453_0002),
        (403, 10011, 0x8453_0003),
        (408, 0, 0x8453_0018),
        (408, 3104, 0x8453_000C),
        (408, 10057, 0x8453_0004),
        (408, 10325, 0x8453_0004),
        (410, 0, 0x8453_0005),
        (410, 3113, 0x8453_000D),
        (410, 3806, 0x8453_0006),
        (410, 3808, 0x8453_0007),
        (429, 10110, 0x8453_0008),
        (430, 10065, 0x8453_000E),
        (430, 10112, 0x8453_0017),
        (430, 10315, 0x8453_000F),
        (430, 10317, 0x8453_0010),
        (480, 10037, 0x8453_0011),
        (480, 10076, 0x8453_0012),
        (487, 0, 0x8453_0013),
        (487, 10004, 0x8453_0014),
        (496, 4026, 0x8453_0016),
        (500, 70084, 0x8453_0015),
    ];
    for (code, sub_code, result) in table {
        assert_eq!(call_end(code, sub_code).result_code(), result, "{code}/{sub_code}");
    }

    assert_eq!(call_end(0, 0).result_code(), 0);
    assert_eq!(call_end(403, 1).result_code(), UNMAPPED_CALL_END_RESULT);
    assert_eq!(CallEnd::without_body().result_code(), UNMAPPED_CALL_END_RESULT);
    assert_eq!(UNMAPPED_CALL_END_RESULT, 0x8453_0001);

    assert_eq!(call_end(429, 10110).name(), Some("DirectStreamExceededMaxCallLifetime"));
    assert_eq!(call_end(603, 0).name(), None);

    // The disconnect reasons Windows App reports for them.
    assert_eq!(disconnect_reason(call_end(429, 10110).result_code()), 0x80F);
    assert_eq!(disconnect_reason(call_end(0, 0).result_code()), 1);
    assert_eq!(disconnect_reason(CallEnd::without_body().result_code()), 0x10F);
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant code and subcode read from the top of the body instead of its callEnd object
#[test]
fn call_end_is_read_from_the_end_callback_body() {
    let body = json!({
        "callEnd": {"reason": "x", "code": 487, "subCode": 10004, "phrase": "RequestTerminatedOnTimeout"},
        "code": 500,
        "subCode": 70084,
    })
    .to_string();
    assert_eq!(
        CallEnd::from_body(&body),
        CallEnd {
            code: 487,
            sub_code: 10004,
            phrase: Some("RequestTerminatedOnTimeout".to_owned()),
        }
    );

    // Missing members and numbers that do not fit read as 0.
    assert_eq!(
        CallEnd::from_body(r#"{"callEnd": {"code": 4294967296, "subCode": "1"}}"#),
        call_end(0, 0)
    );
    assert_eq!(CallEnd::from_body("{}"), call_end(0, 0));
    // A missing body is the end the media stack assumes for one.
    assert_eq!(CallEnd::from_body(""), CallEnd::without_body());
    assert_eq!(
        CallEnd::without_body(),
        CallEnd {
            code: 603,
            sub_code: 0,
            phrase: Some("RemoteUserInitiated".to_owned()),
        }
    );
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant end taken from any callback named end, including the conversation's and another call's
#[test]
fn call_end_comes_from_the_call_leg_end_callback_of_the_call() {
    let body = r#"{"callEnd": {"code": 410, "subCode": 3806}}"#;
    let base = "https://trouter.example/v4/f/conn/csa";

    assert_eq!(
        CallEnd::from_callback(&format!("{base}/outgoingCallLeg/call-1/end?i=3"), "call-1", body),
        Some(call_end(410, 3806))
    );
    assert_eq!(
        CallEnd::from_callback(&format!("{base}/outgoingCallLeg/call-2/end"), "call-1", body),
        None
    );
    assert_eq!(
        CallEnd::from_callback(&format!("{base}/outgoingConversation/call-1/end"), "call-1", body),
        None
    );
    assert_eq!(
        CallEnd::from_callback(&format!("{base}/outgoingCallLeg/call-1/mediaAnswer"), "call-1", body),
        None
    );
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant conversationEnd callback not taken for an end; conversationEnd body read through a callEnd object
#[test]
fn call_end_comes_from_the_top_of_the_conversation_end_callback_body() {
    let base = "https://trouter.example/v4/f/conn/csa";
    let conversation_end = format!("{base}/outgoingConversation/call-1/conversationEnd?i=4");

    assert_eq!(
        CallEnd::from_callback(
            &conversation_end,
            "call-1",
            r#"{"code": 410, "subCode": 3806, "phrase": "MediaError", "conversationUrl": "https://conv.example/c"}"#
        ),
        Some(CallEnd {
            code: 410,
            sub_code: 3806,
            phrase: Some("MediaError".to_owned()),
        })
    );
    // The conversation's end has no `callEnd` object, and a missing body leaves code and subcode 0.
    assert_eq!(
        CallEnd::from_callback(
            &conversation_end,
            "call-1",
            r#"{"callEnd": {"code": 410, "subCode": 3806}}"#
        ),
        Some(call_end(0, 0))
    );
    assert_eq!(CallEnd::from_conversation_end_body(""), call_end(0, 0));
    assert_eq!(CallEnd::from_conversation_end_body("[1]"), call_end(0, 0));
    assert_eq!(disconnect_reason(call_end(0, 0).result_code()), 1);

    let body = r#"{"code": 410, "subCode": 3806}"#;
    assert_eq!(
        CallEnd::from_callback(
            &format!("{base}/outgoingConversation/call-2/conversationEnd"),
            "call-1",
            body
        ),
        None
    );
    assert_eq!(
        CallEnd::from_callback(
            &format!("{base}/outgoingConversation/call-1/conversationUpdate"),
            "call-1",
            body
        ),
        None
    );
    assert_eq!(
        CallEnd::from_callback(
            &format!("{base}/outgoingCallLeg/call-1/conversationEnd"),
            "call-1",
            body
        ),
        None
    );
}
