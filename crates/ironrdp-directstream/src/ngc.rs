//! Conversation requests of the calling service's call controller ("NGC").
//!
//! The client posts a conversation request whose call invitation carries its SDP offer and callback URLs under its
//! Trouter `surl`; the controller later posts the session host's answer to one of those URLs.
//! The property names and nesting follow the JSON templates and serializers of the Windows App client's call
//! signalling agent; see `PROTOCOL.md`.

use serde_json::{Value, json};

/// Conversation endpoint the Windows App client posts to through the flight proxy.
pub const DEFAULT_CONVERSATION_URL: &str = "https://api.flightproxy.teams.microsoft.com/api/v2/epconv/";

/// `contentType` of an SDP blob.
pub const SDP_CONTENT_TYPE: &str = "application/sdp";

/// Callback names of the outgoing call leg, in the invitation's `links`.
pub const CALL_LINKS: [&str; 4] = ["acceptance", "end", "mediaAnswer", "p2pForkNotification"];

/// Callback names of the outgoing conversation, in the conversation request's `links`.
pub const CONVERSATION_LINKS: [&str; 5] = [
    "addParticipantFailure",
    "addParticipantSuccess",
    "conversationEnd",
    "conversationUpdate",
    "localParticipantUpdate",
];

/// Path under the Trouter `surl` of a call leg callback.
pub fn call_link_path(call_id: &str, name: &str) -> String {
    format!("csa/outgoingCallLeg/{call_id}/{name}")
}

/// Path under the Trouter `surl` of a conversation callback.
pub fn conversation_link_path(call_id: &str, name: &str) -> String {
    format!("csa/outgoingConversation/{call_id}/{name}")
}

/// A request that starts a conversation with the session host.
#[derive(Debug, Clone)]
pub struct ConversationRequest<'a> {
    /// The client's MRI (`DirectStreamClientMRI`).
    pub from_id: &'a str,
    /// The client endpoint ID.
    pub endpoint_id: &'a str,
    /// The session host's MRI (`DirectStreamTargetId`).
    pub to_id: &'a str,
    /// Correlation ID of the call.
    pub call_id: &'a str,
    /// The SDP offer.
    pub offer: &'a str,
    /// Callback URL base: the Trouter `surl`.
    pub surl: &'a str,
    /// Opaque properties from orchestration (`DirectStreamAvdProperties`).
    pub avd_properties: Option<&'a str>,
}

impl ConversationRequest<'_> {
    fn link(&self, path: String) -> Value {
        let mut url = self.surl.to_owned();
        if !url.ends_with('/') {
            url.push('/');
        }
        url.push_str(&path);
        Value::String(url)
    }

    /// The request body.
    // UNTESTED: the call modalities and conversation type the calling service expects for a DirectStream session; the
    // body leaves them out.
    pub fn to_json(&self) -> Value {
        let call_links: serde_json::Map<String, Value> = CALL_LINKS
            .iter()
            .map(|name| ((*name).to_owned(), self.link(call_link_path(self.call_id, name))))
            .collect();
        let conversation_links: serde_json::Map<String, Value> = CONVERSATION_LINKS
            .iter()
            .map(|name| {
                (
                    (*name).to_owned(),
                    self.link(conversation_link_path(self.call_id, name)),
                )
            })
            .collect();
        let mut conversation_request = json!({
            "links": conversation_links,
            "roster": {
                "rosterUpdate": self.link(conversation_link_path(self.call_id, "rosterUpdate")),
                "type": "MultiParty",
            },
            "subject": "",
            "suppressDialout": true,
        });
        if let (Some(properties), Some(object)) = (self.avd_properties, conversation_request.as_object_mut()) {
            // Orchestration hands the properties over as JSON text; anything else is forwarded as a string.
            let value = serde_json::from_str(properties).unwrap_or_else(|_| Value::String(properties.to_owned()));
            object.insert("avdProperties".to_owned(), value);
        }
        json!({
            "callInvitation": {
                "links": call_links,
                "mediaContent": {
                    "blob": self.offer,
                    "contentType": SDP_CONTENT_TYPE,
                },
            },
            "conversationRequest": conversation_request,
            "debugContent": {
                "callId": self.call_id,
                "endpointId": self.endpoint_id,
            },
            "participants": {
                "from": {
                    "endpointId": self.endpoint_id,
                    "id": self.from_id,
                    "languageId": "en",
                },
                "to": [{ "id": self.to_id }],
            },
        })
    }
}

/// Finds the SDP answer in a callback body.
///
/// Answers arrive as a `mediaContent` (or `mediaAnswer`) object whose `contentType` starts with `application/sdp` and
/// whose `blob` holds the description; the object is searched for at any depth.
pub fn find_sdp_answer(body: &Value) -> Option<&str> {
    match body {
        Value::Object(object) => {
            let content_type = object.get("contentType").and_then(Value::as_str);
            if let (Some(content_type), Some(blob)) = (content_type, object.get("blob").and_then(Value::as_str))
                && content_type.starts_with(SDP_CONTENT_TYPE)
            {
                return Some(blob);
            }
            object.values().find_map(find_sdp_answer)
        }
        Value::Array(values) => values.iter().find_map(find_sdp_answer),
        _ => None,
    }
}

/// The callback name a Trouter request targets, when its URL is one of the call leg or conversation callbacks.
pub fn callback_name<'a>(url: &'a str, call_id: &str) -> Option<&'a str> {
    let call_leg = format!("csa/outgoingCallLeg/{call_id}/");
    let conversation = format!("csa/outgoingConversation/{call_id}/");
    let path = url.split('?').next().unwrap_or(url);
    [call_leg, conversation].iter().find_map(|prefix| {
        let start = path.find(prefix.as_str())? + prefix.len();
        path.get(start..)
    })
}

/// Name of the call leg callback the call controller posts the end of the call to.
pub const END_CALLBACK: &str = "end";

/// Name of the conversation callback the conversation service posts the end of the conversation to.
pub const CONVERSATION_END_CALLBACK: &str = "conversationEnd";

/// `HRESULT` Windows App gives a call end whose code and subcode are not in its table.
pub const UNMAPPED_CALL_END_RESULT: u32 = 0x8453_0001;

/// Windows App's `HRESULT` for each call end code and subcode, with the name its error message gives it.
const CALL_END_RESULTS: [(u32, u32, u32, &str); 21] = [
    (403, 0, 0x8453_0002, "DirectStreamConnectionCanceledOnTimeout"),
    (403, 10011, 0x8453_0003, "DirectStreamConnectionTimeoutAfterAttach"),
    (408, 0, 0x8453_0018, "DirectStreamConversationEstablishmentFailed"),
    (408, 3104, 0x8453_000C, "DirectStreamMediaOfferTimeout"),
    (408, 10057, 0x8453_0004, "DirectStreamConnectionTimeout"),
    (408, 10325, 0x8453_0004, "DirectStreamConnectionTimeout"),
    (410, 0, 0x8453_0005, "DirectStreamGeneralMediaError"),
    (410, 3113, 0x8453_000D, "DirectStreamMediaConferenceCreationFailed"),
    (410, 3806, 0x8453_0006, "DirectStreamConnectionMediaError"),
    (410, 3808, 0x8453_0007, "DirectStreamMediaError"),
    (429, 10110, 0x8453_0008, "DirectStreamExceededMaxCallLifetime"),
    (430, 10065, 0x8453_000E, "DirectStreamSignalingGatewayTimeout"),
    (430, 10112, 0x8453_0017, "DirectStreamSignalingSendFailed"),
    (430, 10315, 0x8453_000F, "DirectStreamSignalingLocalError"),
    (430, 10317, 0x8453_0010, "DirectStreamSignalingNotFound"),
    (480, 10037, 0x8453_0011, "DirectStreamNoEndpointsRegistered"),
    (480, 10076, 0x8453_0012, "DirectStreamEndpointDeliveryFailed"),
    (487, 0, 0x8453_0013, "DirectStreamLocalUserInitiated"),
    (487, 10004, 0x8453_0014, "DirectStreamRequestTerminatedOnTimeout"),
    (496, 4026, 0x8453_0016, "DirectStreamDnsResolveFailure"),
    (500, 70084, 0x8453_0015, "DirectStreamServiceError"),
];

/// How the calling service ended a call, as the body of the call leg's `end` callback or of the conversation's
/// `conversationEnd` callback says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallEnd {
    /// The SIP-like status code, such as 487 for a call the user ended.
    pub code: u32,
    /// The service's subcode that refines `code`.
    pub sub_code: u32,
    /// The service's phrase, when it gave one.
    pub phrase: Option<String>,
}

impl CallEnd {
    /// The end the media stack assumes for an `end` callback without a body: code 603 and subcode 0, with the phrase
    /// `RemoteUserInitiated`.
    ///
    /// In call states 7 and 9 to 11 it assumes code 0 instead; [When the connection fails] gives what is known of those
    /// states.
    ///
    /// [When the connection fails]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#when-the-connection-fails
    pub fn without_body() -> Self {
        Self {
            code: 603,
            sub_code: 0,
            phrase: Some("RemoteUserInitiated".to_owned()),
        }
    }

    /// Reads the call end from the body of an `end` callback.
    ///
    /// The body carries a `callEnd` object with `code`, `subCode` and `phrase`.
    /// Members that are missing or are not 32-bit unsigned numbers read as 0, as the media stack's readers leave them.
    /// A body that is empty or not JSON reads as [`Self::without_body`].
    pub fn from_body(body: &str) -> Self {
        let Ok(body) = serde_json::from_str::<Value>(body) else {
            return Self::without_body();
        };
        Self::from_object(&body["callEnd"])
    }

    /// Reads the call end from the body of a `conversationEnd` callback.
    ///
    /// The body itself carries `code`, `subCode` and `phrase`.
    /// Members that are missing or are not 32-bit unsigned numbers read as 0, and so does a body that is empty or not
    /// JSON.
    pub fn from_conversation_end_body(body: &str) -> Self {
        let body = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
        Self::from_object(&body)
    }

    fn from_object(object: &Value) -> Self {
        let number = |name: &str| {
            object[name]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(0)
        };
        Self {
            code: number("code"),
            sub_code: number("subCode"),
            phrase: object["phrase"].as_str().map(str::to_owned),
        }
    }

    /// The call end a Trouter request reports, when it is the `end` callback of the call leg of `call_id` or the
    /// `conversationEnd` callback of its conversation.
    pub fn from_callback(url: &str, call_id: &str, body: &str) -> Option<Self> {
        let path = url.split('?').next().unwrap_or(url);
        if path.ends_with(&call_link_path(call_id, END_CALLBACK)) {
            return Some(Self::from_body(body));
        }
        path.ends_with(&conversation_link_path(call_id, CONVERSATION_END_CALLBACK))
            .then(|| Self::from_conversation_end_body(body))
    }

    /// The `HRESULT` Windows App reports for this end.
    ///
    /// Code and subcode 0 give 0, a pair in Windows App's table gives its value, and any other pair gives
    /// [`UNMAPPED_CALL_END_RESULT`].
    pub fn result_code(&self) -> u32 {
        if self.code == 0 && self.sub_code == 0 {
            return 0;
        }
        self.entry()
            .map_or(UNMAPPED_CALL_END_RESULT, |(_, _, result, _)| *result)
    }

    /// The name Windows App's error message gives this end, when its code and subcode are in the table.
    pub fn name(&self) -> Option<&'static str> {
        self.entry().map(|(_, _, _, name)| *name)
    }

    fn entry(&self) -> Option<&'static (u32, u32, u32, &'static str)> {
        CALL_END_RESULTS
            .iter()
            .find(|(code, sub_code, _, _)| *code == self.code && *sub_code == self.sub_code)
    }
}
