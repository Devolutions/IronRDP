use ironrdp_browser::origin::{AllowedOrigin, OriginPolicy};

fn policy(origins: &[&str]) -> OriginPolicy {
    OriginPolicy::new(
        origins
            .iter()
            .map(|origin| origin.parse().expect("valid origin"))
            .collect(),
    )
}

#[test]
fn parses_origins_and_the_wildcard() {
    assert_eq!("*".parse(), Ok(AllowedOrigin::Any));
    for (input, origin) in [
        ("https://example.com", "https://example.com"),
        ("https://Example.COM/", "https://example.com"),
        ("HTTPS://example.com:443", "https://example.com"),
        ("http://localhost:80", "http://localhost"),
        ("http://localhost:8080", "http://localhost:8080"),
        ("http://127.0.0.1:1178/", "http://127.0.0.1:1178"),
        ("https://[::1]:8443", "https://[::1]:8443"),
        ("https://[::1]", "https://[::1]"),
    ] {
        assert_eq!(
            input.parse::<AllowedOrigin>(),
            Ok(AllowedOrigin::Origin(origin.to_owned())),
            "{input}"
        );
    }
}

#[test]
fn rejects_what_is_not_a_web_origin() {
    for input in [
        "",
        "example.com",
        "https://",
        "https://example.com/path",
        "https://example.com?query",
        "https://example.com#fragment",
        "https://user@example.com",
        "https://example.com:",
        "https://example.com:0",
        "https://example.com:65536",
        "https://example.com:port",
        "https://[::1",
        "https://[::1]x",
        "file:///C:/",
        "ftp://example.com",
        "about:blank",
        "https://exa mple.com",
    ] {
        assert!(input.parse::<AllowedOrigin>().is_err(), "{input}");
    }
}

// oracle: mutant matching hosts by suffix or ignoring the scheme or port.
#[test]
fn allows_only_listed_origins() {
    let allowed = policy(&["https://meet.example.com", "http://localhost:1178"]);
    assert!(allowed.is_enabled());
    assert!(allowed.allows("https://meet.example.com/"));
    assert!(allowed.allows("https://MEET.example.com:443/"));
    assert!(allowed.allows("http://localhost:1178/"));
    for origin in [
        "http://meet.example.com/",
        "https://meet.example.com:8443/",
        "https://evil-meet.example.com/",
        "https://meet.example.com.evil.test/",
        "https://example.com/",
        "http://localhost:1179/",
        "http://localhost/",
        "",
        "null",
    ] {
        assert!(!allowed.allows(origin), "{origin}");
    }
}

#[test]
fn empty_policy_denies_and_wildcard_allows_every_web_origin() {
    let denied = OriginPolicy::default();
    assert!(!denied.is_enabled());
    assert!(!denied.allows("https://example.com/"));

    let any = OriginPolicy::any();
    assert!(any.is_enabled());
    assert!(any.allows("https://example.com/"));
    assert!(any.allows("http://localhost:1178/"));
    // An opaque origin is not a website the user could have meant.
    assert!(!any.allows("null"));
}
