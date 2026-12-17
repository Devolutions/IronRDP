//! Questions a page asks the user: JavaScript dialogs, permission requests and HTTP sign-in.
//!
//! The browser hands each one to a client that draws them itself over the NOW-BROWSER channel, or else shows it in
//! the bottom bar of the remote desktop. HTTP sign-in needs a user name and password the bar has no field for, so
//! only a client takes it; without one the browser refuses the sign-in, as it always did.

/// A question a page asks, which the browser holds open until it is answered or withdrawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Unique for the browser's lifetime.
    pub id: u64,
    /// The asking page's tab.
    pub tab: i32,
    /// The asking page's origin, such as `https://example.com`.
    pub origin: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// `window.alert()`, which only takes note.
    Alert { message: String },
    /// `window.confirm()`.
    Confirm { message: String },
    /// `window.prompt()`, which returns text.
    Prompt { message: String, default: String },
    /// A page asks to confirm leaving or reloading it; browsers show no page text for this.
    LeavePage { reload: bool },
    /// A page asks for these permissions at once.
    Permission { permissions: Vec<Permission> },
    /// A website or proxy asks for a user name and password; `origin` names it.
    HttpAuth {
        /// The website's description of what it protects. Untrusted.
        realm: String,
        /// Such as `Basic` or `Digest`.
        scheme: String,
        proxy: bool,
        /// The last user name and password for the same website and realm were refused.
        failed: bool,
        /// Over HTTP, which sends them in the clear.
        insecure: bool,
    },
}

/// A permission a page may be granted after asking the user.
///
/// Only permissions that expose nothing of the host qualify: the browser denies the others without asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// The client's location, redirected over MS-RDPEL.
    Location,
    Notifications,
    /// Downloading several files in a row.
    AutomaticDownloads,
    /// Cookies in a third-party context.
    StorageAccess,
}

impl Permission {
    /// What a page granted this permission may do, completing "wants to …".
    pub fn label(self) -> &'static str {
        match self {
            Self::Location => "know your location",
            Self::Notifications => "show notifications",
            Self::AutomaticDownloads => "download multiple files",
            Self::StorageAccess => "use cookies and site data",
        }
    }
}

/// How the user answered.
#[derive(Clone, PartialEq, Eq)]
pub enum Answer {
    /// OK, Leave, or Allow; the text a JavaScript prompt returns, or its default text when `None`.
    Allow(Option<String>),
    /// Sign in with these.
    Credentials { username: String, password: String },
    /// Cancel, Stay, or Block.
    Deny,
    /// Closed without choosing, which leaves a permission to be asked again.
    Dismiss,
}

impl core::fmt::Debug for Answer {
    // Answers are logged, but never a password.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Allow(text) => f.debug_tuple("Allow").field(text).finish(),
            Self::Credentials { username, .. } => f
                .debug_struct("Credentials")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
            Self::Deny => f.write_str("Deny"),
            Self::Dismiss => f.write_str("Dismiss"),
        }
    }
}

/// A question as the bottom bar shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptChoice {
    pub text: String,
    /// The button that allows.
    pub allow: &'static str,
    /// The button that denies, if the question has one.
    pub deny: Option<&'static str>,
}

impl Request {
    /// The question as the bottom bar shows it.
    ///
    /// A JavaScript prompt shows no text field there: OK returns its default text.
    pub fn choice(&self) -> PromptChoice {
        let site = display_origin(&self.origin);
        match &self.kind {
            Kind::Alert { message } => PromptChoice {
                text: format!("{site} says: {}", one_line(message)),
                allow: "OK",
                deny: None,
            },
            Kind::Confirm { message } => PromptChoice {
                text: format!("{site} says: {}", one_line(message)),
                allow: "OK",
                deny: Some("Cancel"),
            },
            Kind::Prompt { message, default } => PromptChoice {
                text: if default.is_empty() {
                    format!("{site} asks: {}", one_line(message))
                } else {
                    format!(
                        "{site} asks: {} (answer: \u{201c}{}\u{201d})",
                        one_line(message),
                        one_line(default)
                    )
                },
                allow: "OK",
                deny: Some("Cancel"),
            },
            Kind::LeavePage { reload } => PromptChoice {
                text: format!(
                    "{} this site? Changes you made may not be saved.",
                    if *reload { "Reload" } else { "Leave" }
                ),
                allow: if *reload { "Reload" } else { "Leave" },
                deny: Some(if *reload { "Cancel" } else { "Stay" }),
            },
            Kind::Permission { permissions } => {
                let wants: Vec<&str> = permissions.iter().map(|permission| permission.label()).collect();
                PromptChoice {
                    text: format!("{site} wants to {}", wants.join(" and ")),
                    allow: "Allow",
                    deny: Some("Block"),
                }
            }
            Kind::HttpAuth { proxy, .. } => PromptChoice {
                text: if *proxy {
                    format!("The proxy {site} requires a user name and password")
                } else {
                    format!("{site} requires a user name and password")
                },
                allow: "Sign in",
                deny: Some("Cancel"),
            },
        }
    }
}

/// `origin` without its scheme, as browsers name the site in a prompt.
pub fn display_origin(origin: &str) -> &str {
    let host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = host.trim_end_matches('/');
    if host.is_empty() { "This page" } else { host }
}

/// `text` on one line, as the bar has room for no more.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(kind: Kind) -> Request {
        Request {
            id: 1,
            tab: 1,
            origin: "http://127.0.0.1:8080".to_owned(),
            kind,
        }
    }

    // oracle: Chromium's JavaScript dialogs, which name the site by its host and port and offer OK and Cancel
    // mutant: an alert offering Cancel, or a confirm without it
    #[test]
    fn javascript_dialogs_name_the_site_and_their_buttons() {
        let alert = request(Kind::Alert {
            message: "Saved\n  twice".to_owned(),
        })
        .choice();
        assert_eq!(alert.text, "127.0.0.1:8080 says: Saved twice");
        assert_eq!((alert.allow, alert.deny), ("OK", None));

        let confirm = request(Kind::Confirm {
            message: "Delete?".to_owned(),
        })
        .choice();
        assert_eq!((confirm.allow, confirm.deny), ("OK", Some("Cancel")));

        let prompt = request(Kind::Prompt {
            message: "Name?".to_owned(),
            default: "Ada".to_owned(),
        })
        .choice();
        assert_eq!(prompt.text, "127.0.0.1:8080 asks: Name? (answer: \u{201c}Ada\u{201d})");
    }

    // oracle: Chromium's permission prompt, "<site> wants to <capability>" with Allow and Block
    // mutant: listing only the first permission
    #[test]
    fn permission_prompts_list_every_permission() {
        let choice = request(Kind::Permission {
            permissions: vec![Permission::Notifications, Permission::Location],
        })
        .choice();
        assert_eq!(
            choice.text,
            "127.0.0.1:8080 wants to show notifications and know your location"
        );
        assert_eq!((choice.allow, choice.deny), ("Allow", Some("Block")));
    }

    // oracle: Chromium's sign-in dialog, which names the website or proxy, not the realm the website wrote, with
    // Sign in and Cancel; credentials never reach a log
    // mutant: the realm shown as the browser's own words, or the password in an answer's debug text
    #[test]
    fn sign_in_names_the_website_and_never_logs_the_password() {
        let choice = request(Kind::HttpAuth {
            realm: "Trust me".to_owned(),
            scheme: "Basic".to_owned(),
            proxy: false,
            failed: false,
            insecure: true,
        })
        .choice();
        assert_eq!(choice.text, "127.0.0.1:8080 requires a user name and password");
        assert_eq!((choice.allow, choice.deny), ("Sign in", Some("Cancel")));
        let answer = Answer::Credentials {
            username: "ada".to_owned(),
            password: "hunter2".to_owned(),
        };
        let logged = format!("{answer:?}");
        assert!(logged.contains("ada") && !logged.contains("hunter2"), "{logged}");
    }

    // oracle: HTML's beforeunload dialog shows no page text, only the browser's own
    // mutant: Leave and Reload mixed up
    #[test]
    fn leave_page_prompts_follow_the_navigation() {
        let leave = request(Kind::LeavePage { reload: false }).choice();
        assert_eq!((leave.allow, leave.deny), ("Leave", Some("Stay")));
        let reload = request(Kind::LeavePage { reload: true }).choice();
        assert_eq!(reload.allow, "Reload");
    }
}
