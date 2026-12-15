//! The allow-list that decides which redirected URIs the client opens.

use tracing::debug;

/// Longest rule, and longest URI prepared for launch, in UTF-16 code units, that Windows App accepts.
pub const MAX_URI_LENGTH: usize = 0x7FFF;

/// The URIs a session host may open on the client through ShellExecute redirection.
///
/// Windows App reads its rules from the `UriAllowList` setting, separated by `|`, when `UriAllowListState` is 1, and
/// from the broker's `shellExecuteRedirectionClientSettings.uriAllowList` JSON array when it is 2.
/// An empty allow-list turns the channel off.
///
/// Each rule names a scheme, and for a URI with an authority a host and a port, then a path:
///
/// - `*` alone covers every URI.
/// - The scheme and host compare without case.
///   A host label `*` matches any one label, and a leading `*` label matches one or more labels, so
///   `https://*.contoso.com` covers `https://a.b.contoso.com` but not `https://contoso.com`.
/// - A rule without a port covers only the scheme's default port; a port `*` covers any port.
/// - A rule without a path covers every path; a path ending with `*` matches as a prefix; any other path must
///   match exactly, with case.
///   An exact path also fixes the query and fragment: `https://host/a` covers `https://host/a` but not
///   `https://host/a?x=1`, and `https://host/a?x=1` covers that query alone. A rule without a path or with a prefix
///   leaves them to the server.
///   A URI without an authority, such as `mailto:`, has only a path, so `mailto:*` covers every `mailto` URI.
///
/// Windows App's exact matching and URI preparation were not reproduced (see `PROTOCOL.md` in `ironrdp-rdsext`),
/// so the rules above are IronRDP's reading of its documented behavior: the scheme, a host widened with `*` labels,
/// the port, and a path that ends with `*` to match as a prefix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UriAllowList {
    rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rule {
    Any,
    Pattern(Pattern),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    /// INVARIANT: lowercase.
    scheme: String,
    authority: Option<AuthorityPattern>,
    path: PathPattern,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthorityPattern {
    /// INVARIANT: lowercase, not empty.
    host_labels: Vec<String>,
    port: PortPattern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortPattern {
    Default,
    Any,
    Exact(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathPattern {
    Any,
    /// The path, and the query and fragment that must follow it.
    Exact {
        path: String,
        suffix: String,
    },
    Prefix(String),
}

impl UriAllowList {
    /// Creates an allow-list from rules separated by `|`, the format of Windows App's `UriAllowList` setting.
    ///
    /// Empty and malformed rules are skipped.
    pub fn from_pipe_separated(list: &str) -> Self {
        let mut allow_list = Self::default();
        for rule in list.split('|') {
            allow_list.push(rule);
        }
        allow_list
    }

    /// Adds a rule, and returns whether it was valid.
    ///
    /// Like Windows App, a rule longer than [`MAX_URI_LENGTH`] UTF-16 code units is skipped.
    pub fn push(&mut self, rule: &str) -> bool {
        let rule = rule.trim();
        if rule.is_empty() {
            return false;
        }
        if MAX_URI_LENGTH < rule.encode_utf16().count() {
            debug!("Skipping a URI allow-list rule that is too long");
            return false;
        }
        let parsed = if rule == "*" {
            Some(Rule::Any)
        } else {
            parse_rule(rule).map(Rule::Pattern)
        };
        match parsed {
            Some(parsed) => {
                self.rules.push(parsed);
                true
            }
            None => {
                debug!(rule, "Skipping a malformed URI allow-list rule");
                false
            }
        }
    }

    /// Returns whether the allow-list holds no rule, in which case Windows App declines the channel.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Returns the number of rules.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Returns whether a rule covers `uri`.
    ///
    /// A URI that is not an absolute URI, or that contains whitespace or control characters, is never covered.
    /// Nor is one that the opener could read as another URI than the rules see: a URI with a backslash, which a
    /// browser reads as `/`, a percent-encoded host, or a `.` or `..` path segment, written as is or percent-encoded,
    /// which a browser removes along with what it follows.
    /// The URI the client opens is then the URI the rules saw.
    pub fn covers(&self, uri: &str) -> bool {
        let Some(uri) = parse_uri(uri) else {
            return false;
        };
        self.rules.iter().any(|rule| match rule {
            Rule::Any => true,
            Rule::Pattern(pattern) => pattern.matches(&uri),
        })
    }
}

/// The parts of a URI the allow-list compares.
struct UriParts<'a> {
    /// INVARIANT: lowercase.
    scheme: String,
    authority: Option<UriAuthority<'a>>,
    path: &'a str,
    /// The query and fragment: everything from the `?` or `#` that ends the path, or nothing.
    suffix: &'a str,
}

struct UriAuthority<'a> {
    /// INVARIANT: lowercase, without a trailing dot.
    host: String,
    port: Option<&'a str>,
}

impl Pattern {
    fn matches(&self, uri: &UriParts<'_>) -> bool {
        if self.scheme != uri.scheme {
            return false;
        }
        let authority_matches = match (&self.authority, &uri.authority) {
            (None, None) => true,
            (Some(pattern), Some(authority)) => pattern.matches(&self.scheme, authority),
            (None, Some(_)) | (Some(_), None) => false,
        };
        if !authority_matches {
            return false;
        }
        // A URI with an authority and no path names the root.
        let path = if uri.authority.is_some() && uri.path.is_empty() {
            "/"
        } else {
            uri.path
        };
        match &self.path {
            PathPattern::Any => true,
            PathPattern::Exact { path: expected, suffix } => path == expected && uri.suffix == suffix,
            PathPattern::Prefix(prefix) => path.starts_with(prefix.as_str()),
        }
    }
}

impl AuthorityPattern {
    fn matches(&self, scheme: &str, authority: &UriAuthority<'_>) -> bool {
        let labels: Vec<&str> = authority.host.split('.').collect();
        let host_matches = match self.host_labels.split_first() {
            Some((first, rest)) if first == "*" => {
                rest.len() < labels.len() && labels_match(rest, &labels[labels.len() - rest.len()..])
            }
            _ => self.host_labels.len() == labels.len() && labels_match(&self.host_labels, &labels),
        };
        if !host_matches {
            return false;
        }

        let port = match authority.port {
            None => default_port(scheme),
            Some(port) => match port.parse::<u16>() {
                Ok(port) => Some(port),
                Err(_) => return false,
            },
        };
        match self.port {
            PortPattern::Any => true,
            PortPattern::Default => port == default_port(scheme),
            PortPattern::Exact(expected) => port == Some(expected),
        }
    }
}

fn labels_match(patterns: &[String], labels: &[&str]) -> bool {
    patterns
        .iter()
        .zip(labels)
        .all(|(pattern, label)| pattern == "*" || pattern == label)
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        "ftp" => Some(21),
        _ => None,
    }
}

/// Splits a rule or a URI into its scheme, authority, path, and query and fragment, which both are read alike: the
/// scheme and host lowercased, and the host without a trailing dot.
fn split(value: &str) -> Option<UriParts<'_>> {
    let (scheme, rest) = split_scheme(value)?;
    let (authority, rest) = match rest.strip_prefix("//") {
        Some(rest) => {
            let (authority, rest) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
            let (host, port) = split_host_port(strip_user_info(authority))?;
            let host = host.trim_end_matches('.').to_lowercase();
            (Some(UriAuthority { host, port }), rest)
        }
        None => (None, rest),
    };
    let (path, suffix) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
    Some(UriParts {
        scheme,
        authority,
        path,
        suffix,
    })
}

fn parse_rule(rule: &str) -> Option<Pattern> {
    let UriParts {
        scheme,
        authority,
        path,
        suffix,
    } = split(rule)?;
    let path = match path.strip_suffix('*') {
        _ if path.is_empty() && suffix.is_empty() => PathPattern::Any,
        Some(prefix) if suffix.is_empty() => PathPattern::Prefix(prefix.to_owned()),
        // A rule with an authority and no path names the root, as a URI does.
        _ if path.is_empty() && authority.is_some() => PathPattern::Exact {
            path: "/".to_owned(),
            suffix: suffix.to_owned(),
        },
        _ => PathPattern::Exact {
            path: path.to_owned(),
            suffix: suffix.to_owned(),
        },
    };
    let authority = match authority {
        Some(UriAuthority { host, port }) => {
            let host_labels: Vec<String> = host.split('.').map(str::to_owned).collect();
            if host_labels.iter().any(String::is_empty) {
                return None;
            }
            let port = match port {
                None => PortPattern::Default,
                Some("*") => PortPattern::Any,
                Some(port) => PortPattern::Exact(port.parse().ok()?),
            };
            Some(AuthorityPattern { host_labels, port })
        }
        None => None,
    };
    Some(Pattern {
        scheme,
        authority,
        path,
    })
}

fn parse_uri(uri: &str) -> Option<UriParts<'_>> {
    if uri.chars().any(|c| c <= ' ' || c == '\u{7F}' || c == '\\') {
        return None;
    }
    let parts = split(uri)?;
    if parts
        .authority
        .as_ref()
        .is_some_and(|authority| authority.host.is_empty() || authority.host.contains(['*', '%']))
        || has_dot_segment(parts.path)
    {
        return None;
    }
    Some(parts)
}

/// Returns whether `path` has a `.` or `..` segment, written as is or with `%2E` for a dot.
fn has_dot_segment(path: &str) -> bool {
    path.split('/').any(|segment| {
        let segment = segment.to_ascii_lowercase().replace("%2e", ".");
        segment == "." || segment == ".."
    })
}

/// Splits `scheme:rest`, lowercasing a scheme made of a letter followed by letters, digits, `+`, `-` and `.`.
fn split_scheme(value: &str) -> Option<(String, &str)> {
    let (scheme, rest) = value.split_once(':')?;
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then(|| (scheme.to_ascii_lowercase(), rest))
}

fn strip_user_info(authority: &str) -> &str {
    authority.rsplit_once('@').map_or(authority, |(_, host)| host)
}

/// Splits `host[:port]`, keeping the brackets of an IPv6 literal in the host.
fn split_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']')?;
        let (host, rest) = authority.split_at(end + 1);
        match rest {
            "" => (host, None),
            rest => (host, Some(rest.strip_prefix(':')?)),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    // An empty port means the default one.
    Some((host, port.filter(|port| !port.is_empty())))
}
