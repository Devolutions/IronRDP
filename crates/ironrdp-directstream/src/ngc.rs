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
