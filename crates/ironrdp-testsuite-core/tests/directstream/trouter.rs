use core::time::Duration;

use ironrdp_directstream::trouter::{
    ConnectRequest, ConnectionInfo, Frame, FrameKind, Reconnect, ReconnectTarget, SsrRegistration, TrouterAuth,
    TrouterError, TrouterRequest,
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

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant backoff not capped at seven failures; failures kept after a lasting connection
#[test]
fn reconnect_delays_double_from_one_second_to_two_minutes() {
    let mut reconnect = Reconnect::default();
    // 512 leaves the delay unmoved.
    let delays: Vec<u64> = core::iter::repeat_with(|| {
        let delay = reconnect.next_delay(Duration::ZERO, 512);
        u64::try_from(delay.as_millis()).expect("milliseconds")
    })
    .take(9)
    .collect();
    assert_eq!(
        delays,
        [1000, 2000, 4000, 8000, 16_000, 32_000, 64_000, 120_000, 120_000]
    );
    assert_eq!(reconnect.failures(), 9);

    // A connection that lasted two minutes starts again at once, and clears the failures.
    assert_eq!(reconnect.next_delay(Reconnect::QUICK_FAILURE, 512), Duration::ZERO);
    assert_eq!(reconnect.failures(), 0);
    let quick = Reconnect::QUICK_FAILURE - Duration::from_millis(1);
    assert_eq!(reconnect.clone().next_delay(quick, 512), Duration::from_secs(1));

    // The low ten bits move the delay from half of it to just under one and a half times it.
    assert_eq!(
        reconnect.clone().next_delay(Duration::ZERO, 0),
        Duration::from_millis(500)
    );
    assert_eq!(
        reconnect.clone().next_delay(Duration::ZERO, 0x3FF),
        Duration::from_millis(1499)
    );
    assert_eq!(
        reconnect.clone().next_delay(Duration::ZERO, 0xFE00),
        Duration::from_secs(1)
    );
    let mut capped = Reconnect::default();
    for _ in 0..7 {
        capped.next_delay(Duration::ZERO, 512);
    }
    assert_eq!(capped.next_delay(Duration::ZERO, 0x3FF), Duration::from_millis(179_882));
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant reconnect URL used however soon the connection expires; query kept after three failures; ccid added twice
#[test]
fn reconnect_returns_to_the_reconnect_url_while_the_service_keeps_the_connection() {
    const NOW: u64 = 1_700_000_000_000;
    const CONNECT_URL: &str = "https://go.trouter.example/v3/c";
    let info = |se: Option<u64>, ttl: Option<i64>| {
        let mut value = json!({
            "id": "conn",
            "surl": "https://t.example/v4/f/conn",
            "reconnectUrl": "https://t.example/v4/c?ccid=old&tc=1",
            "ccid": "cc",
        });
        if let Some(se) = se {
            value["se"] = json!(se);
        }
        if let Some(ttl) = ttl {
            value["ttl"] = json!(ttl);
        }
        ConnectionInfo::from_json(&value).expect("connection info")
    };
    let reconnect = Reconnect::default();
    let hour = Reconnect::REUSE_MARGIN_MS;

    let kept = info(Some(NOW + hour + 1000), None);
    assert_eq!(
        reconnect.url(CONNECT_URL, &kept, NOW),
        "https://t.example/v4/c?ccid=old&tc=1"
    );
    // The client compares whole seconds of `se`, and wants more than an hour.
    assert_eq!(
        reconnect.url(CONNECT_URL, &info(Some(NOW + hour + 999), None), NOW),
        CONNECT_URL
    );
    assert_eq!(reconnect.url(CONNECT_URL, &info(None, None), NOW), CONNECT_URL);
    assert_eq!(
        reconnect.url(CONNECT_URL, &info(Some(NOW + 2 * hour), Some(3599)), NOW),
        CONNECT_URL
    );
    assert_eq!(
        reconnect.url(CONNECT_URL, &info(Some(NOW + 2 * hour), Some(3600)), NOW),
        "https://t.example/v4/c?ccid=old&tc=1"
    );

    // The third failure in a row drops the query.
    let mut failing = Reconnect::default();
    failing.next_delay(Duration::ZERO, 512);
    failing.next_delay(Duration::ZERO, 512);
    assert_eq!(
        failing.url(CONNECT_URL, &kept, NOW),
        "https://t.example/v4/c?ccid=old&tc=1"
    );
    failing.next_delay(Duration::ZERO, 512);
    assert_eq!(failing.url(CONNECT_URL, &kept, NOW), "https://t.example/v4/c");

    // A URL that names a `ccid` keeps its own.
    let request = ConnectRequest {
        url: reconnect.url(CONNECT_URL, &kept, NOW),
        auth: TrouterAuth::Bearer("token".to_owned()),
        user_agent: "ua",
        trouter_client: "client",
        correlation_id: "corr",
        attempt: 2,
        ccid: Some(&kept.ccid),
        registration: None,
    };
    assert_eq!(request.websocket_url(), "wss://t.example/v4/c?ccid=old&tc=1");
    let stripped = ConnectRequest {
        url: failing.url(CONNECT_URL, &kept, NOW),
        ..request
    };
    assert_eq!(stripped.websocket_url(), "wss://t.example/v4/c?ccid=cc");
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant first refused attempt backed off; refused attempts never backed off; refusal kept after another failure
#[test]
fn a_refused_token_is_retried_at_once_only_the_first_time_in_a_row() {
    let mut reconnect = Reconnect::default();
    assert_eq!(reconnect.next_delay(Duration::ZERO, 512), Duration::from_secs(1));
    assert_eq!(reconnect.failures(), 1);

    // The first refusal clears the failures and does not wait.
    assert_eq!(reconnect.next_delay_unauthorized(Duration::ZERO, 512), Duration::ZERO);
    assert_eq!(reconnect.failures(), 0);
    // A refusal after a refusal counts as a failure.
    assert_eq!(
        reconnect.next_delay_unauthorized(Duration::ZERO, 512),
        Duration::from_secs(1)
    );
    assert_eq!(
        reconnect.next_delay_unauthorized(Duration::ZERO, 512),
        Duration::from_secs(2)
    );
    assert_eq!(reconnect.failures(), 2);
    // Another end in between makes the next refusal a first one again.
    assert_eq!(reconnect.next_delay(Duration::ZERO, 512), Duration::from_secs(4));
    assert_eq!(reconnect.next_delay_unauthorized(Duration::ZERO, 512), Duration::ZERO);

    // Token requests are spaced as the attempts are.
    assert_eq!(Reconnect::backoff(0, 512), Duration::from_secs(1));
    assert_eq!(Reconnect::backoff(6, 0), Duration::from_secs(32));
    assert_eq!(Reconnect::backoff(7, 512), Duration::from_secs(120));
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant target read from the wrong property; host URL ignored; several arguments accepted
#[test]
fn a_reconnect_event_names_the_url_of_the_next_connection() {
    assert_eq!(
        ReconnectTarget::from_event_args(&[json!({"target": "self"})]),
        Ok(Some(ReconnectTarget::Current))
    );
    assert_eq!(
        ReconnectTarget::from_event_args(&[json!({"target": "global", "url": "https://ignored.test/"})]),
        Ok(Some(ReconnectTarget::Configured))
    );
    assert_eq!(
        ReconnectTarget::from_event_args(&[json!({"target": "host", "url": "https://t.example/v4/c"})]),
        Ok(Some(ReconnectTarget::Url("https://t.example/v4/c".to_owned())))
    );

    // Other targets, a host without a URL, and an argument that is not an object ask for nothing.
    for args in [
        json!({"target": "other", "url": "https://t.example/"}),
        json!({"target": "host"}),
        json!({"url": "https://t.example/"}),
        json!("self"),
    ] {
        assert_eq!(ReconnectTarget::from_event_args(&[args]), Ok(None));
    }

    // Anything but one argument drops the connection.
    assert_eq!(
        ReconnectTarget::from_event_args(&[]),
        Err(TrouterError::MissingProperty("args"))
    );
    assert_eq!(
        ReconnectTarget::from_event_args(&[json!({"target": "self"}), json!({})]),
        Err(TrouterError::MissingProperty("args"))
    );
}
