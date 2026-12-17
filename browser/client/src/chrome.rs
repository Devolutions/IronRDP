//! The tab strip and toolbar this window draws when the server leaves them to it: the shared
//! `devolutions-browser-chrome` toolbar, fed with the tab states the server sends, turning what the user does into tab
//! commands.
//!
//! The chrome is drawn in memory and shown as a layer of the window's pixel surface, above the remote desktop, which
//! is then only the page.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use devolutions_browser_chrome::{
    AddressKey, BLANK_PAGE, HistoryButton, Hit, Key, Modifiers, Page, PixelRect, SPINNER_STEPS, TAB_SLOTS, TabState,
    Toolbar, ToolbarCommand, strip_title,
};
use now_browser_pdu::{
    NowBrowserTabChanged, NowBrowserTabCommand as Command, NowBrowserTabCommandMsg, NowBrowserTabFlags,
    NowBrowserTabStateMsg,
};

/// How long each step of the loading indicators shows, as the server's chrome draws them.
const SPINNER_STEP: Duration = Duration::from_millis(50);

/// Who draws the chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The session has not said yet; the window shows its chrome, expecting the server to agree.
    Waiting,
    /// The server agreed: the window draws the chrome.
    Client,
    /// The server draws its chrome in the remote desktop, which fills the window.
    Server,
}

/// What the window does with a key.
#[derive(Debug, PartialEq)]
pub enum KeyOutcome {
    /// The remote page gets it.
    Page,
    /// The chrome took it; it may have sent commands or changed what it shows.
    Chrome(Vec<NowBrowserTabCommandMsg>),
    /// The chrome took it and asks to copy `text` to the clipboard.
    Copy(String),
    /// The chrome took it and asks for the clipboard's text, for [`Chrome::paste`].
    Paste,
}

/// The window's chrome.
pub struct Chrome {
    toolbar: Toolbar,
    mode: Mode,
    /// Every tab's latest state, by tab.
    tabs: BTreeMap<u32, NowBrowserTabStateMsg>,
    /// The tabs the window knew when the user asked for a new one, whose address field then takes focus.
    awaiting: Option<Vec<u32>>,
    started: Instant,
    spinner: u32,
    /// The toolbar's width in device pixels.
    width: u32,
    /// The toolbar's pixels, BGRA rows.
    pixels: Vec<u8>,
}

impl Chrome {
    /// A chrome `width` device pixels wide at `scale`.
    pub fn new(width: u32, scale: f64) -> anyhow::Result<Self> {
        let width = width.max(1);
        let toolbar = Toolbar::new(width, scale)?;
        let mut chrome = Self {
            width,
            pixels: Vec::new(),
            toolbar,
            mode: Mode::Waiting,
            tabs: BTreeMap::new(),
            awaiting: None,
            started: Instant::now(),
            spinner: 0,
        };
        chrome.allocate();
        chrome.sync();
        Ok(chrome)
    }

    fn allocate(&mut self) {
        let (width, height) = self.size();
        self.pixels = vec![0; usize::try_from(u64::from(width) * u64::from(height) * 4).expect("fits memory")];
        self.toolbar.invalidate();
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether the window shows the chrome.
    pub fn shown(&self) -> bool {
        self.mode != Mode::Server
    }

    /// Changes who draws the chrome; returns whether the window shows it differently.
    pub fn set_mode(&mut self, mode: Mode) -> bool {
        let shown = self.shown();
        self.mode = mode;
        if !self.shown() {
            self.blur();
        }
        shown != self.shown()
    }

    /// The chrome's size in device pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.toolbar.height())
    }

    /// The rows the chrome takes from the window, in device pixels; 0 while the server draws it.
    pub fn height(&self) -> u32 {
        if self.shown() { self.toolbar.height() } else { 0 }
    }

    /// Lays the chrome out `width` device pixels wide at `scale`.
    pub fn resize(&mut self, width: u32, scale: f64) {
        let width = width.max(1);
        if (width, scale) == (self.width, self.toolbar.scale()) {
            return;
        }
        self.width = width;
        self.toolbar.resize(width, scale);
        self.allocate();
        self.toolbar.refresh();
    }

    /// The whole chrome, BGRA rows of `size().0 * 4` bytes.
    pub fn snapshot(&mut self) -> &[u8] {
        let stride = self.size().0 as usize * 4;
        self.toolbar.snapshot(&mut self.pixels, stride);
        &self.pixels
    }

    /// Draws what changed, and returns each changed rectangle with its pixels, tightly packed.
    pub fn render(&mut self) -> Vec<(PixelRect, Vec<u8>)> {
        let stride = self.size().0 as usize * 4;
        let rects = self.toolbar.render(&mut self.pixels, stride);
        rects
            .into_iter()
            .map(|rect| {
                let row = rect.width as usize * 4;
                let mut pixels = Vec::with_capacity(row * rect.height as usize);
                for y in rect.y..rect.y + rect.height {
                    let start = y as usize * stride + rect.x as usize * 4;
                    pixels.extend_from_slice(&self.pixels[start..start + row]);
                }
                (rect, pixels)
            })
            .collect()
    }

    /// Steps the loading indicators; returns whether that changed the chrome.
    pub fn animate(&mut self) -> bool {
        if !self
            .tabs
            .values()
            .any(|tab| tab.state.contains(NowBrowserTabFlags::LOADING))
        {
            return false;
        }
        let step =
            u32::try_from(self.started.elapsed().as_millis() / SPINNER_STEP.as_millis() % u128::from(SPINNER_STEPS))
                .expect("below the step count");
        if step == self.spinner {
            return false;
        }
        self.spinner = step;
        self.sync();
        true
    }

    /// Whether the chrome changes on its own: loading indicators, or the toolbar's own timers.
    pub fn animating(&self) -> bool {
        self.shown()
            && (self
                .tabs
                .values()
                .any(|tab| tab.state.contains(NowBrowserTabFlags::LOADING))
                || devolutions_browser_chrome::next_wakeup().is_some())
    }

    /// The tabs in strip order.
    fn ordered(&self) -> Vec<&NowBrowserTabStateMsg> {
        let mut tabs: Vec<_> = self.tabs.values().collect();
        tabs.sort_by_key(|tab| (tab.index, tab.context.tab_id));
        tabs
    }

    fn active(&self) -> Option<&NowBrowserTabStateMsg> {
        self.tabs
            .values()
            .find(|tab| tab.state.contains(NowBrowserTabFlags::ACTIVE))
    }

    /// Whether the server named tab `id`.
    pub fn knows_tab(&self, id: u32) -> bool {
        self.tabs.contains_key(&id)
    }

    /// The active tab's identifier, once the server named one.
    pub fn active_tab(&self) -> Option<u32> {
        self.active().map(|tab| tab.context.tab_id)
    }

    /// The active tab's title, for the window's.
    pub fn title(&self) -> Option<&str> {
        self.active()
            .map(|tab| strip_title(&tab.title, &tab.url))
            .filter(|title| !title.is_empty())
    }

    fn url(&self) -> String {
        self.active()
            .map(|tab| tab.url.as_str())
            .filter(|url| *url != BLANK_PAGE)
            .unwrap_or_default()
            .to_owned()
    }

    fn page(&self) -> Page {
        let active = self.active();
        Page {
            tabs: self
                .ordered()
                .into_iter()
                .map(|tab| TabState {
                    title: strip_title(&tab.title, &tab.url).to_owned(),
                    loading: tab.state.contains(NowBrowserTabFlags::LOADING),
                    active: tab.state.contains(NowBrowserTabFlags::ACTIVE),
                })
                .collect(),
            can_add_tab: self.tabs.len() < TAB_SLOTS,
            navigable: active.is_some(),
            loading: active.is_some_and(|tab| tab.state.contains(NowBrowserTabFlags::LOADING)),
            url: self.url(),
            error: false,
            spinner: self.spinner,
        }
    }

    /// Shows the tabs and the address field as they are now.
    fn sync(&mut self) {
        let page = self.page();
        if !self.toolbar.address().focused() {
            self.toolbar.address_mut().show(&page.url);
        }
        self.toolbar.show(&page);
    }

    /// Applies a tab's state from the server.
    pub fn tab(&mut self, state: NowBrowserTabStateMsg) {
        let id = state.context.tab_id;
        match self.tabs.get_mut(&id) {
            Some(tab) => merge(tab, &state),
            None => {
                self.tabs.insert(id, state);
            }
        }
        let active = self.active().map(|tab| tab.context.tab_id);
        if let (Some(known), Some(active)) = (&self.awaiting, active)
            && !known.contains(&active)
        {
            self.awaiting = None;
            self.sync();
            self.toolbar.address_mut().await_address("");
            self.toolbar.refresh();
            return;
        }
        // The active tab changing takes the focus away from an address being typed for the previous one.
        self.sync();
    }

    /// A tab went away.
    pub fn closed(&mut self, id: u32) {
        self.tabs.remove(&id);
        self.sync();
    }

    /// Forgets every tab, as the server is about to send them anew.
    pub fn forget_tabs(&mut self) {
        self.tabs.clear();
        self.sync();
    }

    /// What is at (`x`, `y`) device pixels of the chrome.
    pub fn hit(&self, x: f64, y: f64) -> Hit {
        self.toolbar.hit(x, y)
    }

    /// The active tab and the back or forward button at (`x`, `y`) device pixels, when the tab has history that way.
    pub fn history_button(&self, x: f64, y: f64) -> Option<(u32, HistoryButton)> {
        let tab = self.active().filter(|_| self.shown())?;
        let button = self.toolbar.history_button(x, y)?;
        let way = match button {
            HistoryButton::Back => NowBrowserTabFlags::CAN_GO_BACK,
            HistoryButton::Forward => NowBrowserTabFlags::CAN_GO_FORWARD,
        };
        tab.state.contains(way).then_some((tab.context.tab_id, button))
    }

    /// Whether the address field has the keyboard.
    pub fn takes_keys(&self) -> bool {
        self.shown() && self.toolbar.address().focused()
    }

    /// Whether a press on the chrome is still down, so the chrome takes the pointer wherever it goes.
    pub fn has_capture(&self) -> bool {
        self.toolbar.has_capture()
    }

    pub fn pointer_move(&mut self, x: f64, y: f64) {
        self.toolbar.pointer_move(x, y);
    }

    pub fn pointer_leave(&mut self) {
        self.toolbar.pointer_leave();
    }

    /// Presses or releases the primary button at (`x`, `y`) device pixels of the chrome, and returns the commands
    /// that sends.
    pub fn pointer_button(&mut self, x: f64, y: f64, pressed: bool) -> Vec<NowBrowserTabCommandMsg> {
        let commands = self.toolbar.pointer_button(x, y, pressed);
        commands
            .into_iter()
            .filter_map(|command| self.command(command))
            .collect()
    }

    /// Gives the keyboard back to the page, showing the active tab's address again.
    pub fn blur(&mut self) {
        let url = self.url();
        self.toolbar.address_mut().blur(&url);
        self.toolbar.refresh();
    }

    /// Gives the keyboard to the address field with everything selected.
    pub fn focus_address(&mut self) {
        self.toolbar.address_mut().focus();
        self.toolbar.refresh();
    }

    /// Types `text` into the address field.
    pub fn text(&mut self, text: &str) {
        if self.takes_keys() {
            self.toolbar.address_mut().type_text(text);
            self.toolbar.refresh();
        }
    }

    /// Puts `text` from the clipboard in the address field.
    pub fn paste(&mut self, text: &str) {
        if self.takes_keys() {
            self.toolbar.address_mut().type_text(text);
            self.toolbar.refresh();
        }
    }

    /// Follows a key going down: the address field's editing while it has focus, else the browser's shortcuts.
    pub fn key(&mut self, key: Key, modifiers: Modifiers) -> KeyOutcome {
        if !self.shown() {
            return KeyOutcome::Page;
        }
        if self.toolbar.address().focused() {
            return match self.toolbar.address_mut().key(key, modifiers) {
                AddressKey::Unhandled => {
                    // Shortcuts that act on tabs still apply; everything else stays with the field.
                    match self.shortcut(key, modifiers) {
                        Some(commands) => KeyOutcome::Chrome(commands),
                        None => KeyOutcome::Chrome(Vec::new()),
                    }
                }
                AddressKey::Consumed => {
                    self.toolbar.refresh();
                    KeyOutcome::Chrome(Vec::new())
                }
                AddressKey::Submit(text) => {
                    self.toolbar.refresh();
                    let commands = self
                        .active()
                        .filter(|_| !text.is_empty())
                        .map(|tab| NowBrowserTabCommandMsg::new(tab.context.tab_id, Command::NAVIGATE).with_text(text))
                        .into_iter()
                        .collect();
                    // The field shows the address until the page reports where it went.
                    KeyOutcome::Chrome(commands)
                }
                AddressKey::Copy(text) => {
                    self.toolbar.refresh();
                    KeyOutcome::Copy(text)
                }
                AddressKey::Paste => KeyOutcome::Paste,
                AddressKey::Cancel => {
                    self.blur();
                    KeyOutcome::Chrome(Vec::new())
                }
            };
        }
        match self.shortcut(key, modifiers) {
            Some(commands) => KeyOutcome::Chrome(commands),
            None => KeyOutcome::Page,
        }
    }

    /// The browser's own shortcuts, which the window keeps from the page while it draws the chrome.
    fn shortcut(&mut self, key: Key, modifiers: Modifiers) -> Option<Vec<NowBrowserTabCommandMsg>> {
        let active = self.active().map(|tab| tab.context.tab_id);
        let on_active = |command: Command| active.map(|id| NowBrowserTabCommandMsg::new(id, command));
        let commands = match key {
            Key::Character('l' | 'L') if modifiers.ctrl && !modifiers.alt => {
                self.focus_address();
                Vec::new()
            }
            Key::Character('d' | 'D') if modifiers.alt && !modifiers.ctrl => {
                self.focus_address();
                Vec::new()
            }
            Key::Character('t' | 'T') if modifiers.ctrl && !modifiers.alt => {
                self.command(ToolbarCommand::NewTab).into_iter().collect()
            }
            Key::Character('w' | 'W') if modifiers.ctrl && !modifiers.alt => {
                on_active(Command::CLOSE).into_iter().collect()
            }
            Key::Character('r' | 'R') if modifiers.ctrl && !modifiers.alt => {
                on_active(Command::RELOAD).into_iter().collect()
            }
            Key::F5 => on_active(Command::RELOAD).into_iter().collect(),
            Key::Left if modifiers.alt && !modifiers.ctrl => on_active(Command::BACK).into_iter().collect(),
            Key::Right if modifiers.alt && !modifiers.ctrl => on_active(Command::FORWARD).into_iter().collect(),
            Key::Tab | Key::PageDown | Key::PageUp if modifiers.ctrl => {
                let backwards = key == Key::PageUp || (key == Key::Tab && modifiers.shift);
                let tabs = self.ordered();
                let Some(index) = tabs.iter().position(|tab| Some(tab.context.tab_id) == active) else {
                    return Some(Vec::new());
                };
                let next = if backwards {
                    (index + tabs.len() - 1) % tabs.len()
                } else {
                    (index + 1) % tabs.len()
                };
                vec![NowBrowserTabCommandMsg::new(
                    tabs[next].context.tab_id,
                    Command::ACTIVATE,
                )]
            }
            _ => return None,
        };
        Some(commands)
    }

    /// The command a toolbar click sends.
    fn command(&mut self, command: ToolbarCommand) -> Option<NowBrowserTabCommandMsg> {
        let active = self.active().map(|tab| tab.context.tab_id);
        let ordered: Vec<u32> = self.ordered().iter().map(|tab| tab.context.tab_id).collect();
        let message = match command {
            ToolbarCommand::Activate(index) => NowBrowserTabCommandMsg::new(*ordered.get(index)?, Command::ACTIVATE),
            ToolbarCommand::Close(index) => NowBrowserTabCommandMsg::new(*ordered.get(index)?, Command::CLOSE),
            ToolbarCommand::NewTab => {
                if self.tabs.len() >= TAB_SLOTS {
                    return None;
                }
                // The new tab's address field takes typing as soon as the server reports the tab.
                self.awaiting = Some(ordered);
                NowBrowserTabCommandMsg::new(active.unwrap_or(0), Command::NEW_TAB)
            }
            ToolbarCommand::Back => NowBrowserTabCommandMsg::new(active?, Command::BACK),
            ToolbarCommand::Forward => NowBrowserTabCommandMsg::new(active?, Command::FORWARD),
            ToolbarCommand::Reload => NowBrowserTabCommandMsg::new(active?, Command::RELOAD),
            ToolbarCommand::Stop => NowBrowserTabCommandMsg::new(active?, Command::STOP),
        };
        Some(message)
    }
}

/// Takes the fields `update` names as changed into `tab`.
fn merge(tab: &mut NowBrowserTabStateMsg, update: &NowBrowserTabStateMsg) {
    let changed = update.changed;
    if changed.contains(NowBrowserTabChanged::STATE) {
        tab.state = update.state;
    }
    if changed.contains(NowBrowserTabChanged::INDEX) {
        tab.index = update.index;
    }
    if changed.contains(NowBrowserTabChanged::LOAD_PROGRESS) {
        tab.load_progress = update.load_progress;
    }
    if changed.contains(NowBrowserTabChanged::ZOOM) {
        tab.zoom_percent = update.zoom_percent;
    }
    if changed.contains(NowBrowserTabChanged::SECURITY) {
        tab.security = update.security;
        tab.security_summary.clone_from(&update.security_summary);
    }
    if changed.contains(NowBrowserTabChanged::FAVICON) {
        tab.favicon = update.favicon;
    }
    if changed.contains(NowBrowserTabChanged::TITLE) {
        tab.title.clone_from(&update.title);
    }
    if changed.contains(NowBrowserTabChanged::URL) {
        tab.url.clone_from(&update.url);
        tab.origin.clone_from(&update.origin);
    }
    if changed.contains(NowBrowserTabChanged::DOCUMENT) {
        tab.context.document_id = update.context.document_id;
    }
    tab.opener_tab_id = update.opener_tab_id;
}

/// The chrome's name for a key the window reports, if the chrome uses it.
pub fn chrome_key(key: rustolonia::Key) -> Option<Key> {
    use rustolonia::Key as K;

    Some(match key {
        K::Return => Key::Enter,
        K::Escape => Key::Escape,
        K::Back => Key::Backspace,
        K::Delete => Key::Delete,
        K::Left => Key::Left,
        K::Right => Key::Right,
        K::Up => Key::Up,
        K::Down => Key::Down,
        K::PageUp => Key::PageUp,
        K::PageDown => Key::PageDown,
        K::Home => Key::Home,
        K::End => Key::End,
        K::Tab => Key::Tab,
        K::F5 => Key::F5,
        K::A => Key::Character('a'),
        K::C => Key::Character('c'),
        K::D => Key::Character('d'),
        K::L => Key::Character('l'),
        K::R => Key::Character('r'),
        K::T => Key::Character('t'),
        K::V => Key::Character('v'),
        K::W => Key::Character('w'),
        K::X => Key::Character('x'),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use now_browser_pdu::NowBrowserContext;

    use super::*;

    fn state(id: u32, index: u32, url: &str, active: bool) -> NowBrowserTabStateMsg {
        let mut state = NowBrowserTabStateMsg::new(NowBrowserContext {
            tab_id: id,
            document_id: 0,
        });
        state.index = index;
        url.clone_into(&mut state.url);
        state.state.set(NowBrowserTabFlags::ACTIVE, active);
        state
    }

    fn chrome() -> Chrome {
        let mut chrome = Chrome::new(1280, 1.0).unwrap();
        chrome.set_mode(Mode::Client);
        chrome.tab(state(1, 0, "https://a.test/", true));
        chrome.tab(state(2, 1, "https://b.test/", false));
        chrome
    }

    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        shift: false,
        alt: false,
        meta: false,
    };

    // oracle: NOW_BROWSER_TAB_STATE_MSG: changedFields names the fields that carry new values; the others keep the
    // last values the client received
    // mutant: an update replacing the whole tab, or ignoring what it names
    #[test]
    fn tab_states_merge_only_what_changed() {
        let mut chrome = chrome();
        let mut update = state(1, 0, "https://ignored.test/", true);
        update.changed = NowBrowserTabChanged::TITLE;
        "Alpha".clone_into(&mut update.title);
        chrome.tab(update);
        let tab = &chrome.tabs[&1];
        assert_eq!((tab.title.as_str(), tab.url.as_str()), ("Alpha", "https://a.test/"));
        assert_eq!(chrome.title(), Some("Alpha"));
        assert_eq!(chrome.toolbar.address().text(), "https://a.test/");

        let mut update = state(2, 1, "", true);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        let mut update = state(1, 0, "", false);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        assert_eq!(
            chrome.toolbar.address().text(),
            "https://b.test/",
            "the address follows the active tab"
        );
        chrome.closed(2);
        assert_eq!(chrome.page().tabs.len(), 1);
    }

    // oracle: NOW_BROWSER_TAB_COMMAND_MSG: Navigate carries the typed text for the active tab; Back, Reload, Close and
    // Activate name their tab
    // mutant: a typed address sent for another tab, or a shortcut reaching the page instead of the server
    #[test]
    fn typed_addresses_and_shortcuts_become_tab_commands() {
        let mut chrome = chrome();
        assert_eq!(chrome.key(Key::Character('l'), CTRL), KeyOutcome::Chrome(Vec::new()));
        assert!(chrome.takes_keys());
        chrome.text("example.test");
        let KeyOutcome::Chrome(commands) = chrome.key(Key::Enter, Modifiers::default()) else {
            panic!("the field takes Enter");
        };
        assert_eq!(
            commands,
            [NowBrowserTabCommandMsg::new(1, Command::NAVIGATE).with_text("example.test".to_owned())]
        );
        assert!(!chrome.takes_keys(), "Enter gives the keyboard back to the page");

        assert_eq!(chrome.key(Key::Character('a'), Modifiers::default()), KeyOutcome::Page);
        assert_eq!(
            chrome.key(Key::F5, Modifiers::default()),
            KeyOutcome::Chrome(vec![NowBrowserTabCommandMsg::new(1, Command::RELOAD)])
        );
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(
            chrome.key(Key::Left, alt),
            KeyOutcome::Chrome(vec![NowBrowserTabCommandMsg::new(1, Command::BACK)])
        );
        assert_eq!(
            chrome.key(Key::Tab, CTRL),
            KeyOutcome::Chrome(vec![NowBrowserTabCommandMsg::new(2, Command::ACTIVATE)])
        );
        assert_eq!(
            chrome.key(Key::Character('w'), CTRL),
            KeyOutcome::Chrome(vec![NowBrowserTabCommandMsg::new(1, Command::CLOSE)])
        );

        // While the server draws the chrome, every key is the page's.
        chrome.set_mode(Mode::Server);
        assert_eq!(chrome.key(Key::F5, Modifiers::default()), KeyOutcome::Page);
    }

    // oracle: Chrome's new tab takes typing in an empty address field
    // mutant: the new tab's address field left without focus, or focused for a tab a page opened
    #[test]
    fn a_tab_the_user_opens_takes_typing_in_its_address_field() {
        let mut chrome = chrome();
        let KeyOutcome::Chrome(commands) = chrome.key(Key::Character('t'), CTRL) else {
            panic!("Ctrl+T is the chrome's");
        };
        assert_eq!(commands[0].command, Command::NEW_TAB);
        assert!(!chrome.takes_keys(), "not before the tab exists");
        let mut update = state(1, 0, "", false);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        chrome.tab(state(3, 2, BLANK_PAGE, true));
        assert!(chrome.takes_keys());
        assert_eq!(chrome.toolbar.address().text(), "");

        // A tab a page opens leaves the focus alone.
        chrome.blur();
        let mut update = state(3, 2, "", false);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        chrome.tab(state(4, 3, "https://popup.test/", true));
        assert!(!chrome.takes_keys());
    }

    // oracle: the tab strip's buttons: a tab activates on press, the new tab button on release
    // mutant: a click on a tab activating another tab
    #[test]
    fn toolbar_clicks_name_the_tab_they_hit() {
        let mut chrome = chrome();
        // The second tab's slot starts after the first's; the strip lays both out at their widest.
        let commands = chrome.pointer_button(300.0, 20.0, true);
        chrome.pointer_button(300.0, 20.0, false);
        assert_eq!(commands, [NowBrowserTabCommandMsg::new(2, Command::ACTIVATE)]);
        let rendered = chrome.render();
        assert!(!rendered.is_empty());
        for (rect, pixels) in rendered {
            assert_eq!(pixels.len(), rect.width as usize * rect.height as usize * 4);
        }
    }
}
