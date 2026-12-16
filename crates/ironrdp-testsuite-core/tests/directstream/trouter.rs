use ironrdp_directstream::trouter::{
    ConnectRequest, ConnectionInfo, Frame, FrameKind, SsrRegistration, TrouterAuth, TrouterError, TrouterRequest,
};
use serde_json::json;

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
#[test]
fn frames_follow_the_socket_io_layout() {
    assert_eq!(Frame::heartbeat().encode(), "2::");
    assert_eq!(Frame::close().encode(), "0::");

    let event = Frame::event(Some(7), "user.activity", &[json!({"state": "active"})]);
    assert_eq!(
        event.encode(),
        r#"5:7+::{"name":"user.activity","args":[{"state":"active"}]}"#
    );
    let bare = Frame::event(None, "ping", &[]);
    assert_eq!(bare.encode(), r#"5:::{"name":"ping"}"#);

    let parsed = Frame::parse(r#"5:3+::{"name":"trouter.connected","args":[{"id":"x"}]}"#).expect("frame");
    assert_eq!(parsed.kind, FrameKind::Event);
    assert_eq!(parsed.id, Some(3));
    assert!(parsed.ack_requested);
    let (name, args) = parsed.as_event().expect("event");
    assert_eq!(name, "trouter.connected");
    assert_eq!(args, [json!({"id": "x"})]);

    // The data part may itself hold colons.
    let message = Frame::parse(r#"3:::{"url":"https://a:3443/b"}"#).expect("message");
    assert_eq!(message.kind, FrameKind::Message);
    assert_eq!(message.data, r#"{"url":"https://a:3443/b"}"#);
    assert_eq!(message.encode(), r#"3:::{"url":"https://a:3443/b"}"#);

    assert_eq!(Frame::parse("x::"), Err(TrouterError::MalformedFrame));
    assert_eq!(Frame::parse("5:abc::"), Err(TrouterError::MalformedFrame));
    assert_eq!(Frame::parse("5:+::"), Err(TrouterError::MalformedFrame));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
#[test]
fn connection_info_requires_the_connection_properties() {
    let value = json!({
        "id": "conn-1",
        "surl": "https://trouter2-usce-1-a.trouter.teams.microsoft.com:3443/v4/f/conn-1/",
        "reconnectUrl": "https://go.trouter.teams.microsoft.com/v3/c?reconnect",
        "ccid": "cc-9",
        "ttl": 3600,
        "se": 1_700_000_000_000u64,
    });
    let info = ConnectionInfo::from_json(&value).expect("info");
    assert_eq!(info.ttl, 3600);
    assert_eq!(info.poll_interval, 40);
    assert_eq!(info.se, Some(1_700_000_000_000));
    assert_eq!(
        info.callback_url("/csa/outgoingCallLeg/c1/mediaAnswer"),
        "https://trouter2-usce-1-a.trouter.teams.microsoft.com:3443/v4/f/conn-1/csa/outgoingCallLeg/c1/mediaAnswer"
    );

    let mut missing = value;
    missing.as_object_mut().expect("object").remove("ccid");
    assert_eq!(
        ConnectionInfo::from_json(&missing),
        Err(TrouterError::MissingProperty("ccid"))
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
#[test]
fn requests_are_answered_with_their_id() {
    let request = TrouterRequest::from_json(
        r#"{"id":42,"method":"POST","url":"https://t/v4/f/c/csa/outgoingCallLeg/x/mediaAnswer","headers":{"Content-Type":"application/json"},"body":"{}"}"#,
    )
    .expect("request");
    assert_eq!(request.id, 42);
    assert_eq!(request.method, "POST");
    let reply = request.respond(200, "");
    assert_eq!(reply.kind, FrameKind::Message);
    let reply: serde_json::Value = serde_json::from_str(&reply.data).expect("json");
    assert_eq!(reply, json!({"id": 42, "status": 200, "headers": {}, "body": ""}));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel, less the `X-ClientTelemetryEnabled` and `X-MS-Migration` headers IronRDP does not send
#[test]
fn connect_request_headers_and_url() {
    let registration = SsrRegistration {
        registration_id: "r".to_owned(),
        pnh_app_id: "a".to_owned(),
        platform: "Windows".to_owned(),
        platform_ui_version: "1".to_owned(),
        pnh_template_key: "t".to_owned(),
        product_context: "p".to_owned(),
        context: String::new(),
        version: 2,
    };
    let request = ConnectRequest {
        url: "https://go.trouter.teams.microsoft.com/v3/c",
        auth: TrouterAuth::Bearer("token".to_owned()),
        user_agent: "ua",
        trouter_client: "client",
        correlation_id: "corr",
        attempt: 2,
        ccid: Some("cc"),
        registration: Some(&registration),
    };
    assert_eq!(
        request.websocket_url(),
        "wss://go.trouter.teams.microsoft.com/v3/c?ccid=cc"
    );
    let headers = request.headers().expect("headers");
    let names: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        [
            "Authorization",
            "User-Agent",
            "Trouter-Client",
            "X-ClientCorrelationId",
            "X-ConnectionAttempts",
            "X-Trouter-RegistrationInfo"
        ]
    );
    assert_eq!(headers[0].1, "Bearer token");
    assert_eq!(headers[4].1, "2");
    assert_eq!(
        headers[5].1,
        r#"{"RegistrationId":"r","PnhAppId":"a","Platform":"Windows","PlatformUiVersion":"1","PnhTemplateKey":"t","ProductContext":"p","Context":"","Version":2}"#
    );

    let skype = ConnectRequest {
        auth: TrouterAuth::SkypeToken("skype".to_owned()),
        registration: None,
        ccid: None,
        ..request
    };
    assert_eq!(
        skype.headers().expect("headers")[0],
        ("X-Skypetoken", "skype".to_owned())
    );
    assert_eq!(skype.websocket_url(), "wss://go.trouter.teams.microsoft.com/v3/c");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
#[test]
fn registration_limits_are_enforced() {
    let mut registration = SsrRegistration {
        registration_id: String::new(),
        pnh_app_id: "a".to_owned(),
        platform: "w".to_owned(),
        platform_ui_version: "1".to_owned(),
        pnh_template_key: "t".to_owned(),
        product_context: "p".to_owned(),
        context: String::new(),
        version: 1,
    };
    assert!(registration.to_json().is_err());
    registration.registration_id = "r".to_owned();
    registration.context = "   ".to_owned();
    assert!(registration.to_json().is_err());
    registration.context = "x".repeat(1500);
    assert!(registration.to_json().is_err());
}
