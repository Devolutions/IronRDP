use core::time::Duration;
use std::sync::mpsc;

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdsext::shell_execute::{
    ShellExecuteClient, ShellExecuteHandler as _, ShellExecutePdu, UriDecision, UriRequest,
};
use ironrdp_rdsext_native::shell_execute::{
    MAX_URI_LENGTH, ShellExecuteBackend, UriAllowList, UriLaunchRequest, UriLaunchState, UriLauncher,
};
use rstest::rstest;

const CHANNEL_ID: u32 = 7;

/// A launcher whose opener reports each URI instead of opening it.
fn recording_launcher() -> (UriLauncher, mpsc::Receiver<String>) {
    let (sender, receiver) = mpsc::channel();
    let sender = std::sync::Mutex::new(sender);
    let launcher = UriLauncher::with_opener(Box::new(move |uri| {
        let _ = sender.lock().unwrap().send(uri.to_owned());
        Ok(())
    }));
    (launcher, receiver)
}

/// A launcher whose opener does nothing; its tests only reserve room.
fn idle_launcher() -> UriLauncher {
    UriLauncher::with_opener(Box::new(|_| Ok(())))
}

fn backend(
    rules: &str,
    confirm: bool,
    launcher: UriLauncher,
) -> (ShellExecuteBackend, mpsc::Receiver<UriLaunchRequest>) {
    let (sender, receiver) = mpsc::channel();
    let backend = ShellExecuteBackend::new(
        UriAllowList::from_pipe_separated(rules),
        launcher,
        confirm,
        Box::new(move |request| {
            let _ = sender.send(request);
        }),
    );
    (backend, receiver)
}

// oracle: mutant the scheme, host or port left uncompared, a `*` label not widening the host, a prefix path compared exactly, or an exact path matched as a prefix
#[rstest]
#[case::star_alone_covers_everything("*", "ms-settings:display", true)]
#[case::scheme_must_match("https://contoso.com", "http://contoso.com/", false)]
#[case::host_must_match("https://contoso.com", "https://fabrikam.com/", false)]
#[case::star_label_widens_the_host("https://*.contoso.com", "https://www.contoso.com/a", true)]
#[case::port_must_match("https://contoso.com:8443", "https://contoso.com:9443/", false)]
#[case::explicit_port_matches("https://contoso.com:8443", "https://contoso.com:8443/", true)]
#[case::path_prefix("https://contoso.com/docs/*", "https://contoso.com/docs/a/b", true)]
#[case::path_outside_the_prefix("https://contoso.com/docs/*", "https://contoso.com/other", false)]
#[case::exact_path("https://contoso.com/a", "https://contoso.com/a", true)]
#[case::exact_path_does_not_cover_a_longer_one("https://contoso.com/a", "https://contoso.com/ab", false)]
fn allow_list_matches_scheme_host_port_and_path(#[case] rule: &str, #[case] uri: &str, #[case] covered: bool) {
    assert_eq!(UriAllowList::from_pipe_separated(rule).covers(uri), covered);
}

// oracle: mutant an exact rule covering another query or fragment, or a prefix or path-less rule constraining them
#[rstest]
#[case::exact_path_without_query("https://contoso.com/a", "https://contoso.com/a?x=1", false)]
#[case::exact_path_without_fragment("https://contoso.com/a", "https://contoso.com/a#top", false)]
#[case::same_query("https://contoso.com/a?x=1", "https://contoso.com/a?x=1", true)]
#[case::other_query("https://contoso.com/a?x=1", "https://contoso.com/a?x=2", false)]
#[case::root_with_query("https://contoso.com?x=1", "https://contoso.com/?x=1", true)]
#[case::prefix_leaves_the_query("https://contoso.com/docs/*", "https://contoso.com/docs/a?x=1", true)]
#[case::no_path_leaves_the_query("https://contoso.com", "https://contoso.com/a?x=1#top", true)]
fn exact_rules_fix_the_query_and_fragment(#[case] rule: &str, #[case] uri: &str, #[case] covered: bool) {
    assert_eq!(UriAllowList::from_pipe_separated(rule).covers(uri), covered);
}

// oracle: mutant scheme or host compared with case, a leading `*` label limited to one label, a missing port not read as the default one, or a URI without an authority not matched by its path
#[rstest]
#[case::scheme_and_host_ignore_case("https://Contoso.COM", "HTTPS://contoso.com/", true)]
#[case::leading_star_spans_labels("https://*.contoso.com", "https://a.b.contoso.com/", true)]
#[case::leading_star_needs_a_label("https://*.contoso.com", "https://contoso.com/", false)]
#[case::default_port_is_implied("https://contoso.com", "https://contoso.com:443/", true)]
#[case::star_port("https://contoso.com:*", "https://contoso.com:8443/", true)]
#[case::uri_without_authority("mailto:*", "mailto:someone@contoso.com", true)]
#[case::rule_with_authority_needs_one("https://contoso.com", "https:contoso.com", false)]
#[case::whitespace_is_never_covered("*", "https://contoso.com/a b", false)]
#[case::relative_uri_is_never_covered("*", "//contoso.com/", false)]
fn allow_list_rules_read_as_documented(#[case] rule: &str, #[case] uri: &str, #[case] covered: bool) {
    assert_eq!(UriAllowList::from_pipe_separated(rule).covers(uri), covered);
}

// oracle: spec WHATWG URL Standard §4.4 URL parsing, where a special URL reads `\` as `/`, percent-decodes its host, and removes `.` and `..` path segments, `%2e` forms included, so the URI a browser opens can differ from its text
#[rstest]
#[case::backslash_moves_the_host("https://contoso.com", "https://evil.example\\@contoso.com/", false)]
#[case::parent_segment_leaves_the_prefix("https://contoso.com/docs/*", "https://contoso.com/docs/../admin", false)]
#[case::encoded_parent_segment("https://contoso.com/docs/*", "https://contoso.com/docs/%2E%2e/admin", false)]
#[case::current_segment("https://contoso.com/a", "https://contoso.com/./a", false)]
#[case::encoded_host("https://contoso.com", "https://contoso%2Ecom/", false)]
#[case::dots_inside_a_segment("https://contoso.com/docs/*", "https://contoso.com/docs/a..b/.c", true)]
fn allow_list_covers_no_uri_a_browser_reads_otherwise(#[case] rule: &str, #[case] uri: &str, #[case] covered: bool) {
    assert_eq!(UriAllowList::from_pipe_separated(rule).covers(uri), covered);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, Allow-list, where `UriAllowList` separates rules with `|`
#[test]
fn pipe_separated_rules_each_apply() {
    let allow_list = UriAllowList::from_pipe_separated("https://contoso.com|mailto:*");

    assert_eq!(allow_list.len(), 2);
    assert!(allow_list.covers("https://contoso.com/"));
    assert!(allow_list.covers("mailto:a@b.c"));
    assert!(!allow_list.covers("https://fabrikam.com/"));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, Allow-list, which skips a rule longer than 0x7FFF characters
#[test]
fn overlong_rule_is_skipped() {
    let rule = format!("https://contoso.com/{}", "a".repeat(MAX_URI_LENGTH));
    let mut allow_list = UriAllowList::default();

    assert!(!allow_list.push(&rule));
    assert!(allow_list.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI response, which refuses with reason 4 once 16 launches are outstanding
#[test]
fn seventeenth_outstanding_launch_is_refused() {
    let launcher = idle_launcher();
    let _slots: Vec<_> = core::iter::repeat_with(|| launcher.reserve("https://a/").expect("room for a launch"))
        .take(16)
        .collect();

    assert!(launcher.reserve("https://a/").is_none());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI response, which refuses with reason 4 once the queued launches would take more than 256 KiB
#[test]
fn launches_past_256_kib_are_refused() {
    let launcher = idle_launcher();
    // 0x7FFF UTF-16 code units take 65,534 bytes, so four fit in 256 KiB and a fifth does not.
    let uri = format!("https://{}", "a".repeat(MAX_URI_LENGTH - 8));
    let slots: Vec<_> = core::iter::repeat_with(|| launcher.reserve(&uri).expect("room for a launch"))
        .take(4)
        .collect();

    assert!(launcher.reserve(&uri).is_none());
    drop(slots);
    assert!(launcher.reserve(&uri).is_some());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI response, which opens the URI once queued
#[test]
fn allowed_uri_is_opened_and_reported() {
    let (launcher, opened) = recording_launcher();
    let (mut backend, reports) = backend("https://contoso.com/*", false, launcher);

    let decision = backend.uri_requested(1, "https://contoso.com/page");

    assert_eq!(decision, UriDecision::Launch);
    assert_eq!(
        opened.recv_timeout(Duration::from_secs(10)).unwrap(),
        "https://contoso.com/page"
    );
    let report = reports.try_recv().unwrap();
    assert_eq!(
        (report.request_id(), report.uri(), report.state()),
        (1, "https://contoso.com/page", UriLaunchState::Launched)
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI response, reason 2 for a URI no rule covers
#[test]
fn uncovered_uri_is_refused_and_reported() {
    let (launcher, opened) = recording_launcher();
    let (mut backend, reports) = backend("https://contoso.com/*", false, launcher);

    let decision = backend.uri_requested(2, "https://fabrikam.com/");

    assert_eq!(decision, UriDecision::NotAllowed);
    assert_eq!(
        reports.try_recv().unwrap().state(),
        UriLaunchState::Refused(UriDecision::NotAllowed)
    );
    assert!(opened.recv_timeout(Duration::from_millis(100)).is_err());
}

// oracle: mutant a URI awaiting confirmation opened before the front end launches it, or not opened when it does
#[test]
fn confirmed_uri_opens_only_when_launched() {
    let (launcher, opened) = recording_launcher();
    let (mut backend, reports) = backend("*", true, launcher);

    assert_eq!(backend.uri_requested(3, "https://contoso.com/"), UriDecision::Launch);
    let request = reports.try_recv().unwrap();
    assert_eq!(request.state(), UriLaunchState::AwaitingConfirmation);
    assert!(opened.recv_timeout(Duration::from_millis(100)).is_err());

    assert!(request.launch());
    assert_eq!(
        opened.recv_timeout(Duration::from_secs(10)).unwrap(),
        "https://contoso.com/"
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, URI response, where an allowed request is answered with status 0
#[test]
fn channel_answers_an_allowed_request_with_status_accepted() {
    let (launcher, _opened) = recording_launcher();
    let (backend, _reports) = backend("https://contoso.com", false, launcher);
    let mut client = ShellExecuteClient::new(Box::new(backend));
    client.start(CHANNEL_ID).unwrap();
    let ready = encode_vec(&ShellExecutePdu::ServerReady {
        version: 0x0001_0000,
        flags: 0,
    })
    .unwrap();
    client.process(CHANNEL_ID, &ready).unwrap();
    let request = encode_vec(&ShellExecutePdu::UriRequest(UriRequest {
        request_id: 9,
        uri: "https://contoso.com/".to_owned(),
    }))
    .unwrap();

    let replies = client.process(CHANNEL_ID, &request).unwrap();

    let replies: Vec<Vec<u8>> = replies
        .iter()
        .map(|reply| encode_vec(reply.as_ref()).unwrap())
        .collect();
    assert_eq!(
        replies,
        [vec![
            0x04, 0x00, // URI response
            0x00, 0x00, // reserved
            0x10, 0x00, 0x00, 0x00, // pduLength
            0x09, 0x00, 0x00, 0x00, // requestId
            0x00, 0x00, // status: accepted
            0x00, 0x00, // reason
        ]]
    );
}
