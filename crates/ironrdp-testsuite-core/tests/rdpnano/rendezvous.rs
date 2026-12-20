use ironrdp_rdpnano::rendezvous::{RendezvousGrant, RendezvousRequest, activity_hint, correlation_id};

const ACTIVITY_ID: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F,
];

fn header<'a>(headers: &'a [(&'static str, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
        .collect()
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rendezvous link
#[test]
fn activity_hint_prefixes_the_host_pool_id() {
    assert_eq!(activity_hint("pool-1"), "ms-wvd-hp:pool-1");
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rendezvous link
#[test]
fn correlation_id_is_the_base64_activity_id() {
    assert_eq!(correlation_id(&ACTIVITY_ID), "AAECAwQFBgcICQoLDA0ODw==");
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rendezvous link
#[test]
fn rendezvous_request_headers() {
    let headers = RendezvousRequest {
        token: "tok",
        activity_id: ACTIVITY_ID,
    }
    .headers();

    assert_eq!(header(&headers, "Authorization"), ["Bearer tok"]);
    assert_eq!(header(&headers, "X-MS-Rendezvous-Side"), ["client"]);
    assert_eq!(header(&headers, "X-MS-Correlation-Id"), ["AAECAwQFBgcICQoLDA0ODw=="]);
    assert_eq!(
        header(&headers, "X-MS-User-Agent"),
        ["rdpnanotransport.dll/1.2.3.4 (generic 0.0.0.0)"]
    );
    assert_eq!(header(&headers, "Connection"), ["keep-alive"]);
    assert_eq!(header(&headers, "Accept"), ["*/*"]);
    // A GET without a body carries no content headers.
    assert!(header(&headers, "Content-Type").is_empty());
    assert!(header(&headers, "Content-Length").is_empty());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rendezvous link
#[test]
fn websocket_upgrade_headers() {
    let grant = RendezvousGrant {
        gateway_location: "wss://gateway.example/ws".to_owned(),
        gateway_load_balancer_token: "lb".to_owned(),
        gateway_connection_token: "gct".to_owned(),
        connection_id: "cid".to_owned(),
    };
    let headers = grant.websocket_headers(&ACTIVITY_ID, &activity_hint("pool-1"));

    assert_eq!(header(&headers, "Cookie"), ["lb"]);
    assert_eq!(header(&headers, "RDG-Auth-Scheme"), ["CONNID"]);
    assert_eq!(header(&headers, "RDmiGatewayToken"), ["gct"]);
    assert_eq!(header(&headers, "RDG-Connection-Id"), ["cid"]);
    assert_eq!(header(&headers, "ms-wvd-activity-hint"), ["ms-wvd-hp:pool-1"]);
    assert_eq!(header(&headers, "X-MS-Rendezvous-Side"), ["client"]);
    assert_eq!(header(&headers, "X-MS-Correlation-Id"), ["AAECAwQFBgcICQoLDA0ODw=="]);
    assert!(header(&headers, "Authorization").is_empty());
}

// oracle: mutant a Debug implementation that prints the rendezvous or gateway tokens
#[test]
fn debug_output_redacts_tokens() {
    let request = RendezvousRequest {
        token: "secret-token",
        activity_id: ACTIVITY_ID,
    };
    assert!(!format!("{request:?}").contains("secret-token"));

    let grant = RendezvousGrant {
        gateway_location: "wss://gateway.example/ws".to_owned(),
        gateway_load_balancer_token: "secret-lb".to_owned(),
        gateway_connection_token: "secret-gct".to_owned(),
        connection_id: "cid".to_owned(),
    };
    let debug = format!("{grant:?}");
    assert!(!debug.contains("secret-lb"));
    assert!(!debug.contains("secret-gct"));
}
