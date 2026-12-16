use std::sync::{Arc, Mutex};

use ironrdp_dvc::DvcProcessor as _;
use ironrdp_teamsredir::webview::{ClientMessage, InitMessage, WebViewClient, WebViewHandler, is_allowed_url};
use rstest::rstest;

use super::{CHANNEL_ID, dvc_payloads};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Opened,
    Navigate(String),
    Page(String),
    Closed,
}

struct RecordingHandler(Arc<Mutex<Vec<Event>>>);

impl WebViewHandler for RecordingHandler {
    fn channel_opened(&mut self) {
        self.0.lock().unwrap().push(Event::Opened);
    }

    fn navigate(&mut self, url: &str) {
        self.0.lock().unwrap().push(Event::Navigate(url.to_owned()));
    }

    fn post_to_page(&mut self, message: &str) {
        self.0.lock().unwrap().push(Event::Page(message.to_owned()));
    }

    fn channel_closed(&mut self) {
        self.0.lock().unwrap().push(Event::Closed);
    }
}

const CONTROL: &str = r#"{"WebViewRemotingControlChannel":{"url":"https://teams.microsoft.com/acs/call"}}"#;

fn started_client() -> (WebViewClient, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = WebViewClient::new(Box::new(RecordingHandler(Arc::clone(&events))));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    events.lock().unwrap().clear();
    (client, events)
}

fn process(client: &mut WebViewClient, message: &str) {
    let replies = client.process(CHANNEL_ID, message.as_bytes()).expect("process message");
    assert!(replies.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[rstest]
#[case::exact_domain("https://microsoft.com/")]
#[case::subdomain("https://teams.microsoft.com/v2")]
#[case::upper_case("HTTPS://Teams.Microsoft.COM/v2")]
#[case::port("https://teams.microsoft.com:443/v2")]
#[case::query_only("https://x.office.net?a=b")]
#[case::multi_label_domain("https://eu.turn.azure.com/")]
#[case::static_domain("https://res.static.microsoft/")]
#[case::azure_website("https://acs-rp.azurewebsites.net/")]
#[case::skype("https://skype.com")]
#[case::office("https://www.office.com/")]
fn allowed_urls(#[case] url: &str) {
    assert!(is_allowed_url(url));
}

// oracle: mutant a host accepted only with a single label before an allowed domain, which would refuse pages such as
// statics.teams.cdn.office.net
#[rstest]
#[case::two_labels("https://statics.teams.cdn.office.net/")]
#[case::three_labels("https://a.b.c.teams.microsoft.com/v2")]
fn subdomains_of_any_depth_are_allowed(#[case] url: &str) {
    assert!(is_allowed_url(url));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[rstest]
#[case::http("http://teams.microsoft.com/")]
#[case::lookalike_prefix("https://evilmicrosoft.com/")]
#[case::allowed_name_as_subdomain("https://microsoft.com.example.net/")]
#[case::parent_of_allowed_domain("https://azure.com/")]
#[case::other_azure_website("https://other.azurewebsites.net/")]
#[case::empty("")]
#[case::not_a_url("teams.microsoft.com")]
fn rejected_urls(#[case] url: &str) {
    assert!(!is_allowed_url(url));
}

// oracle: spec WHATWG URL Standard §4.4 URL parsing: a backslash ends the authority of a special URL, so the browser
// loads attacker.example where the text after the backslash reads as an allowed host
#[rstest]
#[case::before_user_information("https://attacker.example\\@teams.microsoft.com/")]
#[case::before_an_allowed_suffix("https://attacker.example\\.microsoft.com/")]
fn a_backslash_ends_the_authority(#[case] url: &str) {
    assert!(!is_allowed_url(url));
}

// oracle: mutant the check reading a URL with whitespace, control characters, non-ASCII text or a percent-encoded
// authority, which a browser rewrites before it parses the host
#[rstest]
#[case::tab("https://te\tams.microsoft.com/")]
#[case::line_break("https://te\nams.microsoft.com/")]
#[case::space("https://te ams.microsoft.com/")]
#[case::delete("https://te\u{7F}ams.microsoft.com/")]
#[case::percent_encoded_authority("https://te%41ms.microsoft.com/")]
#[case::non_ascii("https://te\u{FF0E}ams.microsoft.com/")]
fn urls_a_browser_rewrites_are_rejected(#[case] url: &str) {
    assert!(!is_allowed_url(url));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[test]
fn first_allowed_url_is_loaded_and_offered_to_a_view_created_later() {
    let (mut client, events) = started_client();

    process(&mut client, CONTROL);

    assert_eq!(
        *events.lock().unwrap(),
        [Event::Navigate("https://teams.microsoft.com/acs/call".to_owned())]
    );
    assert_eq!(
        client.view_created().as_deref(),
        Some("https://teams.microsoft.com/acs/call")
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[test]
fn control_messages_go_to_a_page_loaded_on_view_creation() {
    let (mut client, events) = started_client();
    process(&mut client, CONTROL);
    client.view_created();
    events.lock().unwrap().clear();

    process(&mut client, CONTROL);

    assert_eq!(*events.lock().unwrap(), [Event::Page(CONTROL.to_owned())]);
}

/// A handler whose view does not exist yet: it loads the URL it is given once the view exists, and reports that once.
struct LoadingOnCreationHandler {
    events: Arc<Mutex<Vec<Event>>>,
    loaded: bool,
}

impl WebViewHandler for LoadingOnCreationHandler {
    fn navigate(&mut self, url: &str) {
        self.events.lock().unwrap().push(Event::Navigate(url.to_owned()));
        self.loaded = true;
    }

    fn post_to_page(&mut self, message: &str) {
        self.events.lock().unwrap().push(Event::Page(message.to_owned()));
    }

    fn take_loaded_on_creation(&mut self) -> bool {
        core::mem::take(&mut self.loaded)
    }
}

// oracle: mutant a control message reloading the page a handler loaded when its view was created
#[test]
fn control_messages_go_to_a_page_the_handler_loaded_on_creation() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = WebViewClient::new(Box::new(LoadingOnCreationHandler {
        events: Arc::clone(&events),
        loaded: false,
    }));
    client.start(CHANNEL_ID).expect("start channel");

    process(&mut client, CONTROL);
    process(&mut client, CONTROL);

    assert_eq!(
        *events.lock().unwrap(),
        [
            Event::Navigate("https://teams.microsoft.com/acs/call".to_owned()),
            Event::Page(CONTROL.to_owned())
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[test]
fn disallowed_url_is_dropped_and_clears_the_stored_url() {
    let (mut client, events) = started_client();
    process(&mut client, CONTROL);
    events.lock().unwrap().clear();

    process(
        &mut client,
        r#"{"WebViewRemotingControlChannel":{"url":"https://attacker.example/"}}"#,
    );

    assert!(events.lock().unwrap().is_empty());
    assert_eq!(client.view_created(), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Server messages
#[rstest]
#[case::json_without_control(r#"{"callId":"1","event":"start"}"#)]
#[case::not_json("start")]
fn other_messages_go_to_the_page_unchanged(#[case] message: &str) {
    let (mut client, events) = started_client();

    process(&mut client, message);

    assert_eq!(*events.lock().unwrap(), [Event::Page(message.to_owned())]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages
#[rstest]
#[case::success(
    InitMessage { status: 0, rdp_activity_id: Some("0f8fad5b-d9cb-469f-a165-70867728950e".to_owned()) },
    r#"{"WebViewRemotingControlChannel":{"initSuccessful":true,"initStatus":0,"rdpActivityId":"0f8fad5b-d9cb-469f-a165-70867728950e"}}"#,
)]
#[case::failed_load_without_activity(
    InitMessage { status: -2147467259, rdp_activity_id: None },
    r#"{"WebViewRemotingControlChannel":{"initSuccessful":false,"initStatus":-2147467259}}"#,
)]
fn init_message_reports_the_load_status(#[case] init: InitMessage, #[case] expected: &str) {
    let (client, _) = started_client();

    let payloads = dvc_payloads(&client.send(ClientMessage::Init(init)).expect("send init"));

    let mut expected = expected.as_bytes().to_vec();
    expected.push(0);
    assert_eq!(payloads, [expected]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-teamsredir/PROTOCOL.md §Client messages
#[test]
fn page_messages_are_sent_unchanged_except_log_lines() {
    let (client, _) = started_client();

    let log = client
        .send(ClientMessage::Page(
            r#"{"WebViewRemotingControlChannel":{"log":"log message"}}"#.to_owned(),
        ))
        .expect("send log");
    let state = client
        .send(ClientMessage::Page(r#"{"state":"started"}"#.to_owned()))
        .expect("send state");

    assert!(log.is_empty());
    assert_eq!(dvc_payloads(&state), [b"{\"state\":\"started\"}\0".to_vec()]);
}

// oracle: mutant the handler not told that the channel opened or closed
#[test]
fn channel_open_and_close_reach_the_handler() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = WebViewClient::new(Box::new(RecordingHandler(Arc::clone(&events))));

    client.start(CHANNEL_ID).expect("start channel");
    client.close(CHANNEL_ID);

    assert_eq!(*events.lock().unwrap(), [Event::Opened, Event::Closed]);
}
