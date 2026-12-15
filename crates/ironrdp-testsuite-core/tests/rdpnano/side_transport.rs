use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::signaling::{ListenerOpenRequest, RendezvousOpen};
use ironrdp_rdpnano::smiles::{FLAG_DATA, OperationInfo, SmilesExtension, SmilesHeader, SwitchInfo, SyncInfo};
use ironrdp_rdpnano_tokio::ice::{
    CandidateType, IceCandidate, IceSessionDescription, SessionDescriptionError, address_type, parse_ice_servers,
};
use rstest::rstest;

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 header
#[test]
fn smiles_header_without_extension_is_five_bytes() {
    let bytes = [0x01, 0x34, 0x12, 0x78, 0x56];
    let header = SmilesHeader {
        flags: FLAG_DATA,
        counter: 0x1234,
        coded_send_time: 0x5678,
        extension: None,
    };
    assert_eq!(decode::<SmilesHeader>(&bytes).unwrap(), header);
    assert_eq!(encode_vec(&header).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 header
#[test]
fn smiles_extension_blocks_follow_the_client_order() {
    let bytes = [
        0x89, 0x02, 0x00, 0x10, 0x00, // flags (data, sync, extension), counter, send time
        0x14, // extLen
        0x3F, 0x00, // extension flags: every block
        0x05, 0x00, // clock offset
        0x01, 0x00, 0x02, 0x00, 0x03, 0x00, // sync
        0x07, 0x01, 0x09, 0x00, // switch info: reason 7, one context
        0x02, 0x0B, 0x00, // operation
        0x0C, 0x00, // primary link ID
        0x01, // primary epoch
    ];
    let header = SmilesHeader {
        flags: 0x89,
        counter: 2,
        coded_send_time: 0x10,
        extension: Some(SmilesExtension {
            clock_offset_ms: Some(5),
            sync: Some(SyncInfo {
                sends_in_last_interval: 1,
                delay: 2,
                peer_link_id: 3,
            }),
            switch_info: Some(SwitchInfo {
                reason: 7,
                contexts: vec![9],
            }),
            operation: Some(OperationInfo { mode: 2, id: 11 }),
            primary_link_id: Some(12),
            primary_epoch: Some(1),
            ..SmilesExtension::default()
        }),
    };
    assert_eq!(decode::<SmilesHeader>(&bytes).unwrap(), header);
    assert_eq!(encode_vec(&header).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 header
#[test]
fn smiles_rejects_blocks_running_past_the_extension_length() {
    // The extension announces a sync block but holds only two bytes after its flags.
    let bytes = [0x81, 0x00, 0x00, 0x00, 0x00, 0x04, 0x01, 0x00, 0x01, 0x00];
    assert!(decode::<SmilesHeader>(&bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Side transport signaling (listener link)
#[test]
fn listener_open_request_carries_the_cookie_hash() {
    let request = ListenerOpenRequest {
        security_cookie_hash: [0x5A; 32],
    };
    let bytes = encode_vec(&request).unwrap();
    assert_eq!(bytes.len(), 38);
    assert_eq!(bytes[..6], [0xFA, 0x67, 0xA8, 0x34, 0x01, 0x00]);
    assert_eq!(decode::<ListenerOpenRequest>(&bytes).unwrap(), request);

    let mut response = encode_vec(&RendezvousOpen::ServerResponse).unwrap();
    response.resize(38, 0);
    assert!(decode::<ListenerOpenRequest>(&response).is_err());
}

fn host_candidate() -> IceCandidate {
    IceCandidate {
        transport_address: "192.168.1.5:50000".to_owned(),
        base_address: "192.168.1.5:50000".to_owned(),
        nat_address: None,
        server_address: String::new(),
        ipv6: false,
        kind: CandidateType::Host,
        address_type: address_type::PRIVATE,
        priority: 2_130_706_431,
        foundation: 1,
        transport: "udp".to_owned(),
        tunnel_transport: None,
        relay_standard: None,
    }
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §ICE session description
#[test]
fn session_description_writes_every_value_as_a_string() {
    let description = IceSessionDescription {
        username: "ufrag".to_owned(),
        password: "secret".to_owned(),
        pacing_ms: Some(50),
        stun_timeout_ms: None,
        stun_retry_count: None,
        candidates: vec![host_candidate()],
    };
    let json: serde_json::Value = serde_json::from_slice(&description.to_json()).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "Version": "1",
            "Username": "ufrag",
            "Password": "secret",
            "PacingMs": "50",
            "Candidates": {
                "count": "1",
                "0": {
                    "transportAddress": "192.168.1.5:50000",
                    "baseAddress": "192.168.1.5:50000",
                    "serverAddress": "",
                    "ipv6": "0",
                    "type": "0",
                    "addressType": "3",
                    "priority": "2130706431",
                    "foundation": "1",
                    "transport": "udp"
                }
            }
        })
    );
    assert_eq!(
        IceSessionDescription::from_json(&description.to_json()).unwrap(),
        description
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §ICE session description
#[test]
fn session_description_accepts_numbers_and_translates_to_sdp() {
    let json = br#"{"Version":1,"Username":"u","Password":"p","Candidates":{"count":2,
        "0":{"transportAddress":"203.0.113.5:50000","baseAddress":"10.0.0.2:40000","type":1,"priority":1694498815,"foundation":2},
        "1":{"transportAddress":"[2001:db8::1]:3478","baseAddress":"[2001:db8::1]:3478","type":"0","ipv6":"1","priority":"5","foundation":"3"}}}"#;
    let description = IceSessionDescription::from_json(json).unwrap();
    assert_eq!(
        description.to_sdp_candidates(),
        [
            "candidate:2 1 udp 1694498815 203.0.113.5 50000 typ srflx raddr 10.0.0.2 rport 40000",
            "candidate:3 1 udp 5 2001:db8::1 3478 typ host",
        ]
    );
    assert!(description.candidates[1].ipv6);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §ICE session description
#[rstest]
#[case::version_2(br#"{"Version":"2","Username":"u","Password":"p","Candidates":{"count":"0"}}"#.as_slice())]
#[case::empty_password(br#"{"Version":"1","Username":"u","Password":"","Candidates":{"count":"0"}}"#.as_slice())]
#[case::no_candidates(br#"{"Version":"1","Username":"u","Password":"p","Candidates":{"count":"0"}}"#.as_slice())]
#[case::missing_candidate(br#"{"Version":"1","Username":"u","Password":"p","Candidates":{"count":"1"}}"#.as_slice())]
fn session_description_rejects_what_the_client_rejects(#[case] json: &[u8]) {
    let error = IceSessionDescription::from_json(json).unwrap_err();
    assert!(!matches!(error, SessionDescriptionError::Json(_)));
}

// oracle: property round-trip (an SDP candidate survives translation to the client's form and back)
#[test]
fn sdp_candidate_round_trips_through_the_client_form() {
    let sdp = "candidate:7 1 udp 100 198.51.100.7 61000 typ relay raddr 192.0.2.1 rport 5000";
    let candidate = IceCandidate::from_sdp(sdp).unwrap();
    assert_eq!(candidate.kind, CandidateType::Relayed);
    assert_eq!(candidate.base_address, "192.0.2.1:5000");
    assert_eq!(candidate.to_sdp().unwrap(), sdp);
    assert!(IceCandidate::from_sdp("candidate:7 2 udp 100 198.51.100.7 61000 typ host").is_none());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §ICE session description (iceServersConfig)
#[test]
fn ice_servers_drop_a_turn_server_without_credentials() {
    let config = serde_json::json!({
        "turnServers": [
            {"url": {"host": "turn.example.net", "port": 3478}, "username": "u", "password": "p", "realm": "r"},
            {"url": {"host": "anonymous.example.net", "port": 3478}, "username": "", "password": "p"}
        ],
        "stunServers": [{"url": {"host": "stun.example.net", "port": "3478"}}]
    });
    let servers = parse_ice_servers(&config);
    let urls: Vec<_> = servers.iter().map(|server| server.url()).collect();
    assert_eq!(
        urls,
        ["turn:turn.example.net:3478?transport=udp", "stun:stun.example.net:3478"]
    );
}
