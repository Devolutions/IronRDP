use ironrdp_directstream::ngc::{ConversationRequest, callback_name, find_sdp_answer};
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
