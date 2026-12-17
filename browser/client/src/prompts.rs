//! Questions pages ask, which the server hands over NOW-BROWSER's prompt class: the window shows the active tab's
//! first question in a card over the page and sends back the answer.
//!
//! JavaScript dialogs are tab-modal, as in a desktop browser: a question waits while another tab is active, and shows
//! when its tab is. A question for a tab the window does not know, or asked before any tab state arrived, shows at
//! once rather than waiting for a tab that may never be named.

use std::rc::Rc;

use now_browser_pdu::{
    NowBrowserDecision, NowBrowserJsDialog, NowBrowserPromptAnswer, NowBrowserPromptPayload, NowBrowserPromptReqMsg,
    NowBrowserScope,
};
use rustolonia::{
    AppScope, Border, Button, Color, CornerRadius, FontWeight, HorizontalAlignment, Key, KeyModifiers,
    NavigationMethod, Orientation, Paint, StackPanel, TextBlock, TextBox, TextWrapping, ThemeVariantScope, Thickness,
    VerticalAlignment,
};

/// The questions handed to the window, oldest first.
#[derive(Debug, Default)]
pub struct Prompts {
    queue: Vec<NowBrowserPromptReqMsg>,
}

impl Prompts {
    pub fn add(&mut self, request: NowBrowserPromptReqMsg) {
        // A repeated identifier replaces the question it names: the server reuses none, so it is the same one.
        self.queue.retain(|asked| asked.request_id != request.request_id);
        self.queue.push(request);
    }

    /// Takes the question with this request identifier out, if it is still asked.
    pub fn take(&mut self, request_id: u32) -> Option<NowBrowserPromptReqMsg> {
        let index = self.queue.iter().position(|asked| asked.request_id == request_id)?;
        Some(self.queue.remove(index))
    }

    /// Forgets every question, as the server takes them back when the channel closes.
    pub fn clear(&mut self) {
        self.queue.clear();
    }

    /// The question to show while tab `active` is active among the tabs `known`: the oldest one for that tab, or the
    /// oldest one for a tab that is not known.
    pub fn current(&self, active: Option<u32>, known: impl Fn(u32) -> bool) -> Option<&NowBrowserPromptReqMsg> {
        self.queue.iter().find(|asked| {
            let tab = asked.context.tab_id;
            active.is_none() || Some(tab) == active || !known(tab)
        })
    }
}

/// What a button, Enter or Escape answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// OK, Leave, or Allow, with the scope a permission is granted for.
    Allow(NowBrowserScope),
    /// Cancel, Stay, or Block.
    Deny,
    /// Closed without choosing, which leaves a permission to be asked again.
    Dismiss,
}

/// A question as the card shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub title: String,
    pub message: String,
    /// The text field a JavaScript prompt shows, with its default text.
    pub input: Option<String>,
    /// Sign-in shows user name and password fields.
    pub sign_in: bool,
    /// The buttons from left to right; the last one is the primary one, which Enter presses.
    pub buttons: Vec<(&'static str, Choice)>,
    /// What Escape answers.
    pub escape: Choice,
}

/// How the card shows `request`.
pub fn view(request: &NowBrowserPromptReqMsg) -> View {
    let site = &request.origin.display;
    let ok = Choice::Allow(NowBrowserScope::ONCE);
    match &request.payload {
        NowBrowserPromptPayload::JsDialog {
            dialog,
            message,
            default_value,
        } => match dialog {
            NowBrowserJsDialog::Alert => View {
                title: format!("{site} says"),
                message: message.clone(),
                input: None,
                sign_in: false,
                buttons: vec![("OK", ok)],
                escape: ok,
            },
            NowBrowserJsDialog::Confirm => View {
                title: format!("{site} says"),
                message: message.clone(),
                input: None,
                sign_in: false,
                buttons: vec![("Cancel", Choice::Deny), ("OK", ok)],
                escape: Choice::Deny,
            },
            NowBrowserJsDialog::Prompt => View {
                title: format!("{site} says"),
                message: message.clone(),
                input: Some(default_value.clone()),
                sign_in: false,
                buttons: vec![("Cancel", Choice::Deny), ("OK", ok)],
                escape: Choice::Deny,
            },
            NowBrowserJsDialog::LeavePage => {
                // The server's title names the action; the payload carries no text for it.
                let reload = request.title.starts_with("Reload");
                View {
                    title: if reload { "Reload site?" } else { "Leave site?" }.to_owned(),
                    message: "Changes you made may not be saved.".to_owned(),
                    input: None,
                    sign_in: false,
                    buttons: vec![
                        (if reload { "Cancel" } else { "Stay" }, Choice::Deny),
                        (if reload { "Reload" } else { "Leave" }, ok),
                    ],
                    escape: Choice::Deny,
                }
            }
        },
        NowBrowserPromptPayload::Permission { scopes, permissions } => {
            let mut buttons = vec![("Block", Choice::Deny)];
            let offered = [
                (NowBrowserScope::ONCE, "Allow this time"),
                (NowBrowserScope::SESSION, "Allow while visiting"),
                (NowBrowserScope::PERSISTENT, "Allow on every visit"),
            ]
            .into_iter()
            .filter(|(scope, _)| scopes.contains(*scope))
            .collect::<Vec<_>>();
            match offered.as_slice() {
                // A server that keeps no grant offers no choice of how long.
                [] | [(_, _)] => buttons.push((
                    "Allow",
                    Choice::Allow(offered.first().map_or(NowBrowserScope::ONCE, |(scope, _)| *scope)),
                )),
                _ => buttons.extend(offered.iter().map(|(scope, label)| (*label, Choice::Allow(*scope)))),
            }
            View {
                title: format!("{site} wants to"),
                message: permissions
                    .iter()
                    .map(|permission| format!("\u{2022} {}", capitalized(&permission.label)))
                    .collect::<Vec<_>>()
                    .join("\n"),
                input: None,
                sign_in: false,
                buttons,
                escape: Choice::Dismiss,
            }
        }
        NowBrowserPromptPayload::HttpAuth { flags, .. } => {
            // The realm is the website's own text, so the card shows the browser's words only, as Chrome does.
            let mut notes = Vec::new();
            if flags & HTTP_AUTH_FAILED != 0 {
                notes.push("The user name or password was not accepted.");
            }
            if flags & HTTP_AUTH_INSECURE != 0 {
                notes.push("Your connection to this site is not private.");
            }
            View {
                title: if flags & HTTP_AUTH_PROXY != 0 {
                    format!("Sign in to the proxy {site}")
                } else {
                    format!("Sign in to {site}")
                },
                message: notes.join("\n"),
                input: None,
                sign_in: true,
                buttons: vec![("Cancel", Choice::Deny), ("Sign in", ok)],
                escape: Choice::Deny,
            }
        }
        // Kinds this window does not ask for: shown as the server words them, closed without an answer.
        _ => View {
            title: site.clone(),
            message: request.title.clone(),
            input: None,
            sign_in: false,
            buttons: vec![("Close", Choice::Dismiss)],
            escape: Choice::Dismiss,
        },
    }
}

/// HTTP sign-in flags: a proxy asks, the last attempt failed, the connection is not secure.
const HTTP_AUTH_PROXY: u8 = 0x01;
const HTTP_AUTH_FAILED: u8 = 0x02;
const HTTP_AUTH_INSECURE: u8 = 0x04;

/// What the user typed into the card.
#[derive(Clone, PartialEq, Eq, Default)]
pub enum Typed {
    #[default]
    Nothing,
    /// A JavaScript prompt's text.
    Text(String),
    Credentials {
        username: String,
        password: String,
    },
}

impl core::fmt::Debug for Typed {
    // Never a password in a log.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Nothing => f.write_str("Nothing"),
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::Credentials { username, .. } => f
                .debug_struct("Credentials")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
        }
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The decision and answer `choice` gives `request`, with what the user `typed`.
pub fn answer(
    request: &NowBrowserPromptReqMsg,
    choice: Choice,
    typed: Typed,
) -> (NowBrowserDecision, NowBrowserPromptAnswer) {
    let decision = match choice {
        Choice::Allow(_) => NowBrowserDecision::Allow,
        Choice::Deny => NowBrowserDecision::Deny,
        Choice::Dismiss => NowBrowserDecision::Dismiss,
    };
    let answer = match &request.payload {
        NowBrowserPromptPayload::Permission { scopes, permissions } => NowBrowserPromptAnswer::Permission {
            scope: match choice {
                Choice::Allow(scope) => scope,
                // A refusal names the narrowest scope offered, which the server checks like any other.
                Choice::Deny | Choice::Dismiss => [
                    NowBrowserScope::ONCE,
                    NowBrowserScope::SESSION,
                    NowBrowserScope::PERSISTENT,
                ]
                .into_iter()
                .find(|scope| scopes.contains(*scope))
                .unwrap_or(NowBrowserScope::ONCE),
            },
            answers: vec![decision; permissions.len()],
        },
        NowBrowserPromptPayload::JsDialog {
            dialog: NowBrowserJsDialog::Prompt,
            default_value,
            ..
        } if decision == NowBrowserDecision::Allow => NowBrowserPromptAnswer::Text(match typed {
            Typed::Text(text) => text,
            _ => default_value.clone(),
        }),
        NowBrowserPromptPayload::HttpAuth { .. } if decision == NowBrowserDecision::Allow => match typed {
            Typed::Credentials { username, password } => NowBrowserPromptAnswer::Credentials { username, password },
            // Signing in without credentials cancels.
            _ => return (NowBrowserDecision::Deny, NowBrowserPromptAnswer::None),
        },
        _ => NowBrowserPromptAnswer::None,
    };
    (decision, answer)
}

/// What the user did with the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// The button at this position, from the left.
    Button(usize),
    /// Enter in the text field, which presses the primary button.
    Enter,
    Escape,
}

/// The most buttons a question shows: Block and three scopes.
const BUTTONS: usize = 4;

/// The card a question shows in, floating over the page below the chrome.
pub struct Card {
    root: Border,
    title: TextBlock,
    message: TextBlock,
    input: TextBox,
    username: TextBox,
    password: TextBox,
    buttons: Vec<Button>,
    /// The question shown, and the view it shows in.
    shown: Option<(u32, View)>,
}

impl Card {
    /// Builds the card, hidden; what the user does with it goes to `picked`.
    pub fn new(scope: &AppScope, picked: Rc<dyn Fn(Pick)>) -> rustolonia::Result<Self> {
        let title = TextBlock::new()?;
        title.set_font_size(16.0)?;
        title.set_font_weight(FontWeight::DemiBold)?;
        title.set_text_wrapping(TextWrapping::Wrap)?;
        let message = TextBlock::new()?;
        message.set_text_wrapping(TextWrapping::Wrap)?;
        let input = TextBox::new()?;
        let username = TextBox::new()?;
        username.set_placeholder_text("Username")?;
        let password = TextBox::new()?;
        password.set_placeholder_text("Password")?;
        password.set_password_char(u16::from(b'*'))?;
        for field in [&input, &username, &password] {
            let picked = Rc::clone(&picked);
            field.on_key_down(scope, move |key| {
                if key.key == Key::Return {
                    key.handled = true;
                    picked(Pick::Enter);
                }
            })?;
        }
        let row = StackPanel::new()?;
        row.set_orientation(Orientation::Horizontal)?;
        row.set_spacing(8.0)?;
        row.set_horizontal_alignment(HorizontalAlignment::Right)?;
        let mut buttons = Vec::with_capacity(BUTTONS);
        for index in 0..BUTTONS {
            let button = Button::new()?;
            button.set_min_width(80.0)?;
            let picked = Rc::clone(&picked);
            button.on_click(scope, move |()| picked(Pick::Button(index)))?;
            row.children()?.add(button.clone())?;
            buttons.push(button);
        }
        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(12.0)?;
        column.children()?.add(title.clone())?;
        column.children()?.add(message.clone())?;
        column.children()?.add(input.clone())?;
        column.children()?.add(username.clone())?;
        column.children()?.add(password.clone())?;
        column.children()?.add(row)?;
        // The card is light like the toolbar above it, whatever theme the window follows.
        let light = ThemeVariantScope::new()?;
        light.set_requested_theme_variant("Light")?;
        light.set_child(&column)?;
        let root = Border::new()?;
        root.set_child(&light)?;
        root.set_padding(Thickness::uniform(20.0))?;
        root.set_corner_radius(CornerRadius::uniform(8.0))?;
        root.set_background(Some(Paint::from(Color::rgb(0xFF, 0xFF, 0xFF))))?;
        root.set_border_brush(Some(Paint::from(Color::rgb(0xD0, 0xD0, 0xD0))))?;
        root.set_border_thickness(Thickness::uniform(1.0))?;
        root.set_box_shadow("0 4 16 0 #40000000")?;
        root.set_max_width(460.0)?;
        root.set_min_width(320.0)?;
        root.set_horizontal_alignment(HorizontalAlignment::Center)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;
        root.set_visible(false)?;
        // Escape anywhere on the card answers as its view says.
        root.on_key_down(scope, move |key| {
            if key.key == Key::Escape {
                key.handled = true;
                picked(Pick::Escape);
            }
        })?;
        Ok(Self {
            root,
            title,
            message,
            input,
            username,
            password,
            buttons,
            shown: None,
        })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    /// The request identifier of the question shown.
    pub fn shown(&self) -> Option<u32> {
        self.shown.as_ref().map(|(id, _)| *id)
    }

    /// Shows `request`, `top` device-independent pixels from the window's top, or hides the card for `None`.
    /// Returns whether the card changed to another question or away.
    pub fn show(&mut self, request: Option<&NowBrowserPromptReqMsg>, top: f64) -> rustolonia::Result<bool> {
        self.root.set_margin(Thickness::new(16.0, top + 8.0, 16.0, 16.0))?;
        let Some(request) = request else {
            let changed = self.shown.take().is_some();
            self.root.set_visible(false)?;
            return Ok(changed);
        };
        if self.shown() == Some(request.request_id) {
            return Ok(false);
        }
        let view = view(request);
        self.title.set_text(&view.title)?;
        self.message.set_text(&view.message)?;
        self.message.set_visible(!view.message.is_empty())?;
        self.input.set_visible(view.input.is_some())?;
        self.input.set_text(view.input.as_deref().unwrap_or_default())?;
        for field in [&self.username, &self.password] {
            field.set_visible(view.sign_in)?;
            field.set_text("")?;
        }
        for (index, button) in self.buttons.iter().enumerate() {
            match view.buttons.get(index) {
                Some((label, _)) => {
                    button.set_content_text(label)?;
                    let primary = index + 1 == view.buttons.len();
                    let classes = button.classes()?;
                    if primary && !classes.contains("accent")? {
                        classes.add("accent")?;
                    } else if !primary {
                        classes.remove_value("accent")?;
                    }
                    button.set_visible(true)?;
                }
                None => button.set_visible(false)?,
            }
        }
        self.root.set_visible(true)?;
        // The keyboard goes to the card while it asks: the text field, else the primary button.
        if view.input.is_some() {
            self.input
                .focus_with_navigation_method_and_key_modifiers(NavigationMethod::Pointer, KeyModifiers::NONE)?;
            self.input.select_all()?;
        } else if view.sign_in {
            self.username
                .focus_with_navigation_method_and_key_modifiers(NavigationMethod::Pointer, KeyModifiers::NONE)?;
        } else if let Some(primary) = view
            .buttons
            .len()
            .checked_sub(1)
            .and_then(|index| self.buttons.get(index))
        {
            primary.focus_with_navigation_method_and_key_modifiers(NavigationMethod::Tab, KeyModifiers::NONE)?;
        }
        self.shown = Some((request.request_id, view));
        Ok(true)
    }

    /// The question `pick` answers, with its choice and the text field's text.
    pub fn picked(&self, pick: Pick) -> rustolonia::Result<Option<(u32, Choice, Typed)>> {
        let Some((id, view)) = &self.shown else {
            return Ok(None);
        };
        let choice = match pick {
            Pick::Button(index) => view.buttons.get(index).map(|(_, choice)| *choice),
            Pick::Enter => view.buttons.last().map(|(_, choice)| *choice),
            Pick::Escape => Some(view.escape),
        };
        let typed = if view.input.is_some() {
            Typed::Text(self.input.text()?.unwrap_or_default())
        } else if view.sign_in {
            Typed::Credentials {
                username: self.username.text()?.unwrap_or_default(),
                password: self.password.text()?.unwrap_or_default(),
            }
        } else {
            Typed::Nothing
        };
        Ok(choice.map(|choice| (*id, choice, typed)))
    }
}

#[cfg(test)]
mod tests {
    use now_browser_pdu::{NowBrowserContext, NowBrowserOrigin, NowBrowserPermission, NowBrowserPermissionRequest};

    use super::*;

    fn request(id: u32, tab: u32, payload: NowBrowserPromptPayload) -> NowBrowserPromptReqMsg {
        NowBrowserPromptReqMsg::new(
            id,
            NowBrowserContext {
                tab_id: tab,
                document_id: 0,
            },
            NowBrowserOrigin::new("https://example.com".to_owned(), "example.com".to_owned()),
            "example.com asks",
            payload,
        )
    }

    fn js(dialog: NowBrowserJsDialog, message: &str, default: &str) -> NowBrowserPromptPayload {
        NowBrowserPromptPayload::JsDialog {
            dialog,
            message: message.to_owned(),
            default_value: default.to_owned(),
        }
    }

    fn location(scopes: NowBrowserScope) -> NowBrowserPromptPayload {
        NowBrowserPromptPayload::Permission {
            scopes,
            permissions: vec![NowBrowserPermissionRequest {
                permission: NowBrowserPermission::LOCATION,
                optional: false,
                label: "know your location".to_owned(),
                detail: String::new(),
            }],
        }
    }

    // oracle: JavaScript dialogs are tab-modal (HTML "simple dialogs" pause the page that opened them, and browsers show
    // them over that tab only); NOW_BROWSER_PROMPT_CANCEL_MSG withdraws a question
    // mutant: another tab's question shown over the active tab, or one for an unknown tab held back forever
    #[test]
    fn the_active_tab_shows_its_oldest_question() {
        let mut prompts = Prompts::default();
        prompts.add(request(1, 7, js(NowBrowserJsDialog::Alert, "seven", "")));
        prompts.add(request(2, 4, js(NowBrowserJsDialog::Alert, "four", "")));
        prompts.add(request(3, 4, js(NowBrowserJsDialog::Alert, "four again", "")));
        let known = |tab| tab == 4 || tab == 7;
        assert_eq!(prompts.current(Some(4), known).map(|asked| asked.request_id), Some(2));
        assert_eq!(prompts.current(Some(7), known).map(|asked| asked.request_id), Some(1));
        assert_eq!(prompts.current(Some(5), known), None, "no question for tab 5");
        assert_eq!(
            prompts.current(None, known).map(|asked| asked.request_id),
            Some(1),
            "before any tab state, the oldest shows"
        );
        prompts.add(request(4, 9, js(NowBrowserJsDialog::Alert, "nine", "")));
        assert_eq!(
            prompts.current(Some(5), known).map(|asked| asked.request_id),
            Some(4),
            "a tab the window does not know waits for no one"
        );
        assert_eq!(prompts.take(2).map(|asked| asked.request_id), Some(2));
        assert_eq!(prompts.take(2), None);
        assert_eq!(prompts.current(Some(4), known).map(|asked| asked.request_id), Some(3));
    }

    // oracle: HTML alert() has only OK, confirm() and prompt() have OK and Cancel, and prompt() shows a text field
    // holding its default; Escape cancels confirm() and prompt(); NOW_BROWSER_PROMPT_RSP_MSG answers a JavaScript prompt
    // with the entered text only when allowed
    // mutant: Escape accepting a confirm(), the default text lost, or text sent with a refusal
    #[test]
    fn javascript_dialogs_answer_like_a_browser() {
        let alert = request(1, 4, js(NowBrowserJsDialog::Alert, "Hello", ""));
        let shown = view(&alert);
        assert_eq!(shown.title, "example.com says");
        assert_eq!(shown.message, "Hello");
        assert_eq!(shown.buttons, [("OK", Choice::Allow(NowBrowserScope::ONCE))]);
        assert_eq!(shown.escape, Choice::Allow(NowBrowserScope::ONCE));

        let confirm = request(2, 4, js(NowBrowserJsDialog::Confirm, "Sure?", ""));
        assert_eq!(view(&confirm).escape, Choice::Deny);
        assert_eq!(
            answer(&confirm, Choice::Deny, Typed::Nothing),
            (NowBrowserDecision::Deny, NowBrowserPromptAnswer::None)
        );

        let prompt = request(3, 4, js(NowBrowserJsDialog::Prompt, "Name?", "Ada"));
        assert_eq!(view(&prompt).input.as_deref(), Some("Ada"));
        assert_eq!(
            answer(
                &prompt,
                Choice::Allow(NowBrowserScope::ONCE),
                Typed::Text("Grace".to_owned())
            ),
            (
                NowBrowserDecision::Allow,
                NowBrowserPromptAnswer::Text("Grace".to_owned())
            )
        );
        assert_eq!(
            answer(&prompt, Choice::Deny, Typed::Text("Grace".to_owned())),
            (NowBrowserDecision::Deny, NowBrowserPromptAnswer::None)
        );

        let mut leave = request(4, 4, js(NowBrowserJsDialog::LeavePage, "", ""));
        assert_eq!(
            view(&leave).buttons,
            [("Stay", Choice::Deny), ("Leave", Choice::Allow(NowBrowserScope::ONCE))]
        );
        "Reload this site? Changes you made may not be saved.".clone_into(&mut leave.title);
        assert_eq!(view(&leave).title, "Reload site?");
    }

    // oracle: NOW-BROWSER HTTP sign-in: flags 0x01 proxy, 0x02 failed, 0x04 not secure; the realm is untrusted; ALLOW
    // answers a user name and password
    // mutant: the realm shown as the browser's words, a failed attempt not said, or Sign in sent without credentials
    #[test]
    fn sign_in_asks_for_credentials_in_the_browsers_words() {
        let ask = request(
            5,
            4,
            NowBrowserPromptPayload::HttpAuth {
                flags: 0x06,
                realm: "Trust me".to_owned(),
                scheme: "basic".to_owned(),
            },
        );
        let shown = view(&ask);
        assert!(shown.sign_in);
        assert_eq!(shown.title, "Sign in to example.com");
        assert_eq!(
            shown.message,
            "The user name or password was not accepted.\nYour connection to this site is not private."
        );
        assert!(!shown.message.contains("Trust me"));
        assert_eq!(shown.buttons.last().map(|(label, _)| *label), Some("Sign in"));
        let typed = Typed::Credentials {
            username: "user".to_owned(),
            password: "pass".to_owned(),
        };
        assert!(!format!("{typed:?}").contains("pass\""), "no password in debug text");
        assert_eq!(
            answer(&ask, Choice::Allow(NowBrowserScope::ONCE), typed.clone()),
            (
                NowBrowserDecision::Allow,
                NowBrowserPromptAnswer::Credentials {
                    username: "user".to_owned(),
                    password: "pass".to_owned()
                }
            )
        );
        assert_eq!(
            answer(&ask, Choice::Allow(NowBrowserScope::ONCE), Typed::Nothing),
            (NowBrowserDecision::Deny, NowBrowserPromptAnswer::None)
        );
        assert_eq!(
            answer(&ask, Choice::Deny, typed),
            (NowBrowserDecision::Deny, NowBrowserPromptAnswer::None)
        );
    }

    // oracle: NOW_BROWSER_PROMPT_RSP_MSG for a permission prompt carries one decision per permission and a scope the
    // prompt offered; closing without choosing is NOW_BROWSER_DECISION_DISMISS
    // mutant: a scope the server did not offer, too few decisions, or Escape blocking the site
    #[test]
    fn permission_answers_name_an_offered_scope() {
        let once = request(1, 4, location(NowBrowserScope::ONCE));
        let shown = view(&once);
        assert_eq!(shown.title, "example.com wants to");
        assert_eq!(shown.message, "\u{2022} Know your location");
        assert_eq!(
            shown.buttons,
            [("Block", Choice::Deny), ("Allow", Choice::Allow(NowBrowserScope::ONCE))]
        );
        assert_eq!(shown.escape, Choice::Dismiss);
        assert_eq!(
            answer(&once, Choice::Dismiss, Typed::Nothing),
            (
                NowBrowserDecision::Dismiss,
                NowBrowserPromptAnswer::Permission {
                    scope: NowBrowserScope::ONCE,
                    answers: vec![NowBrowserDecision::Dismiss],
                }
            )
        );

        let lasting = request(2, 4, location(NowBrowserScope::SESSION | NowBrowserScope::PERSISTENT));
        assert_eq!(
            view(&lasting).buttons,
            [
                ("Block", Choice::Deny),
                ("Allow while visiting", Choice::Allow(NowBrowserScope::SESSION)),
                ("Allow on every visit", Choice::Allow(NowBrowserScope::PERSISTENT)),
            ]
        );
        assert_eq!(
            answer(&lasting, Choice::Deny, Typed::Nothing).1,
            NowBrowserPromptAnswer::Permission {
                scope: NowBrowserScope::SESSION,
                answers: vec![NowBrowserDecision::Deny],
            }
        );
    }
}
