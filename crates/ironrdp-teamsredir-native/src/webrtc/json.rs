//! Reading call arguments and writing results in the shapes the session uses.

use ironrdp_teamsredir::serde_json::{Map, Value, json};
use ironrdp_teamsredir::webrtc::RpcRequest;
use rtc::peer_connection::transport::RTCIceTcpCandidateType;
use webrtc::peer_connection::{
    RTCBundlePolicy, RTCConfiguration, RTCConfigurationBuilder, RTCIceCandidate, RTCIceCandidateInit, RTCIceServer,
    RTCIceTransportPolicy, RTCRtcpMuxPolicy,
};

/// The members of every object argument of a call, the first occurrence of a name winning.
///
/// The session passes named arguments in an object, usually the first one; merging them all accepts the variants
/// where they come later.
pub(crate) fn named_args(request: &RpcRequest) -> Map<String, Value> {
    let mut merged = Map::new();
    for arg in &request.args {
        if let Value::Object(object) = arg {
            for (key, value) in object {
                merged.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    merged
}

/// Reads an object ID, which the session writes as a JSON number.
pub(crate) fn id(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|id| id.fract() == 0.0 && 0.0 <= *id)
            .map(f64_to_u64)
    })
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the caller checked that the double holds a nonnegative integer"
)]
fn f64_to_u64(value: f64) -> u64 {
    value as u64
}

pub(crate) fn member_id(object: &Map<String, Value>, key: &str) -> Option<u64> {
    object.get(key).and_then(id).filter(|id| *id != 0)
}

pub(crate) fn member_str<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

pub(crate) fn member_bool(object: &Map<String, Value>, key: &str) -> Option<bool> {
    object.get(key).and_then(Value::as_bool)
}

pub(crate) fn member_u32(object: &Map<String, Value>, key: &str) -> Option<u32> {
    object.get(key).and_then(id).and_then(|value| u32::try_from(value).ok())
}

/// Converts an `RTCConfiguration` dictionary.
///
/// `sdpSemantics` is not applied: the stack speaks Unified Plan only, which the `sessioninfo` event announces.
/// `audioPortRange`, `videoPortRange`, and `disableProxy` are not applied either: the stack binds the addresses the
/// backend was configured with and connects directly.
pub(crate) fn rtc_configuration(config: &Map<String, Value>) -> RTCConfiguration {
    let ice_servers = config
        .get("iceServers")
        .and_then(Value::as_array)
        .map(|servers| servers.iter().filter_map(ice_server).collect())
        .unwrap_or_default();
    let mut builder = RTCConfigurationBuilder::new().with_ice_servers(ice_servers);
    match member_str(config, "bundlePolicy") {
        Some("max-bundle") => builder = builder.with_bundle_policy(RTCBundlePolicy::MaxBundle),
        Some("max-compat") => builder = builder.with_bundle_policy(RTCBundlePolicy::MaxCompat),
        Some("balanced") => builder = builder.with_bundle_policy(RTCBundlePolicy::Balanced),
        _ => {}
    }
    match member_str(config, "iceTransportPolicy") {
        Some("relay") => builder = builder.with_ice_transport_policy(RTCIceTransportPolicy::Relay),
        Some("all") => builder = builder.with_ice_transport_policy(RTCIceTransportPolicy::All),
        _ => {}
    }
    match member_str(config, "rtcpMuxPolicy") {
        Some("require") => builder = builder.with_rtcp_mux_policy(RTCRtcpMuxPolicy::Require),
        Some("negotiate") => builder = builder.with_rtcp_mux_policy(RTCRtcpMuxPolicy::Negotiate),
        _ => {}
    }
    builder.build()
}

fn ice_server(server: &Value) -> Option<RTCIceServer> {
    let server = server.as_object()?;
    let urls = match server.get("urls").or_else(|| server.get("url"))? {
        Value::String(url) => vec![url.clone()],
        Value::Array(urls) => urls.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => return None,
    };
    Some(RTCIceServer {
        urls,
        username: member_str(server, "username").unwrap_or_default().to_owned(),
        credential: member_str(server, "credential").unwrap_or_default().to_owned(),
    })
}

/// Reads an `RTCIceCandidateInit`, accepting the session's `sdp_mid` and `sdp_mlineindex` spellings and the W3C ones.
pub(crate) fn ice_candidate_init(candidate: &Map<String, Value>) -> RTCIceCandidateInit {
    let sdp_mid = member_str(candidate, "sdp_mid")
        .or_else(|| member_str(candidate, "sdpMid"))
        .map(str::to_owned);
    let sdp_mline_index = ["sdp_mlineindex", "sdp_mline_index", "sdpMLineIndex"]
        .iter()
        .find_map(|key| candidate.get(*key).and_then(id))
        .and_then(|index| u16::try_from(index).ok());
    RTCIceCandidateInit {
        candidate: member_str(candidate, "candidate").unwrap_or_default().to_owned(),
        sdp_mid,
        sdp_mline_index,
        username_fragment: member_str(candidate, "usernameFragment").map(str::to_owned),
        ..RTCIceCandidateInit::default()
    }
}

/// Writes the `candidate` member of the `icecandidate` event.
pub(crate) fn ice_candidate_event(candidate: &RTCIceCandidate) -> Value {
    let init = candidate.to_json().unwrap_or_default();
    let mut object = Map::new();
    object.insert("candidate".to_owned(), Value::String(init.candidate));
    object.insert("sdp_mid".to_owned(), init.sdp_mid.map_or(Value::Null, Value::String));
    object.insert(
        "sdp_mline_index".to_owned(),
        Value::from(init.sdp_mline_index.unwrap_or_default()),
    );
    object.insert("foundation".to_owned(), Value::String(candidate.foundation.clone()));
    object.insert(
        "component".to_owned(),
        Value::from(if candidate.component == 2 { "rtcp" } else { "rtp" }),
    );
    object.insert("protocol".to_owned(), Value::String(candidate.protocol.to_string()));
    let tcp_type = match candidate.tcp_type {
        RTCIceTcpCandidateType::Active => "active",
        RTCIceTcpCandidateType::Passive => "passive",
        RTCIceTcpCandidateType::SimultaneousOpen => "so",
        _ => "",
    };
    object.insert("tcpType".to_owned(), Value::from(tcp_type));
    object.insert("priority".to_owned(), Value::from(candidate.priority));
    object.insert("address".to_owned(), Value::String(candidate.address.clone()));
    object.insert("port".to_owned(), Value::from(candidate.port));
    object.insert("type".to_owned(), Value::String(candidate.typ.to_string()));
    object.insert(
        "relatedAddress".to_owned(),
        Value::String(candidate.related_address.clone()),
    );
    object.insert("relatedPort".to_owned(), Value::from(candidate.related_port));
    object.insert(
        "usernameFragment".to_owned(),
        init.username_fragment.map_or(Value::Null, Value::String),
    );
    Value::Object(object)
}

/// Wraps a value in an object under `key`.
pub(crate) fn object_with(key: &str, value: Value) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert(key.to_owned(), value);
    object
}

/// `{"state":"..."}`, the arguments of the state change events.
pub(crate) fn state_args(state: &str) -> Map<String, Value> {
    object_with("state", Value::from(state))
}

/// `{"rpcObjectId":N,"id":"..."}`, how events name the objects the client created.
pub(crate) fn object_name(object_id: u64, id: &str) -> Value {
    json!({ "rpcObjectId": object_id, "id": id })
}
