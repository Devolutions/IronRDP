use std::time::Duration;

use anyhow::{bail, ensure};

use crate::chrome::{self, BarState, Chrome, Command, Hit, TabState};
pub use crate::chrome::{PasskeyChoice, PrinterChoice};
use crate::damage::{Damage, Rect};
use crate::files::{self, Chooser, ChooserKey, Pick, Step, Target};

pub const INITIAL_WIDTH: u32 = 1280;
pub const INITIAL_HEIGHT: u32 = 800;
pub const MIN_WIDTH: u32 = 320;
pub const MIN_HEIGHT: u32 = 240;
pub const MAX_WIDTH: u32 = 3840;
pub const MAX_HEIGHT: u32 = 2160;
pub const MAX_TABS: usize = chrome::TAB_SLOTS;
/// The tab strip and toolbar's height at scale 1; [`Model::chrome_height`] gives it at the current scale.
pub const CHROME_HEIGHT: u32 = 80;
/// How long each step of the loading indicator's turn shows.
const SPINNER_STEP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeHover {
    Content,
    Address,
    Interactive,
    Arrow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Navigate {
        tab: i32,
        url: String,
    },
    NewTab,
    CloseTab {
        id: i32,
    },
    Activate {
        id: i32,
    },
    Back {
        id: i32,
    },
    Forward {
        id: i32,
    },
    Reload {
        id: i32,
    },
    Stop {
        id: i32,
    },
    Print {
        id: i32,
    },
    Zoom {
        id: i32,
        delta: i8,
    },
    CancelDownloads,
    /// Sign in with passkey `index` of passkey offer `offer`.
    SignIn {
        offer: u64,
        index: usize,
    },
    /// Hide passkey offer `offer`.
    DismissPasskeys {
        offer: u64,
    },
    /// Print tab `tab` on printer `index` of the printer offer.
    PrintOn {
        tab: i32,
        index: usize,
    },
    /// Save tab `tab` as a PDF download, as the printer offer allows.
    SavePdf {
        tab: i32,
    },
    /// Hide the printer offer.
    DismissPrint,
    /// Stop showing how the latest save to the client went.
    DismissSave,
    /// Answer question `id`, which the bottom bar shows.
    AnswerPrompt {
        id: u64,
        answer: crate::prompt::Answer,
    },
    /// Put this text, which the address field copied or cut, on the clipboard.
    Copy {
        text: String,
    },
    /// Paste the clipboard's text into the address field.
    Paste,
    /// List a folder of a client drive for the file chooser; an empty path is the drive's root.
    Browse {
        drive: u32,
        path: Vec<String>,
    },
    /// Upload these client files to the page whose chooser is open.
    Upload {
        picks: Vec<Pick>,
    },
    /// Upload this client folder to the page whose chooser is open, which sees it as `name`.
    UploadFolder {
        drive: u32,
        path: Vec<String>,
        name: String,
    },
    /// Save the file the open save chooser is for there.
    Save {
        target: Target,
    },
    /// Close the file chooser without giving the page a file.
    CancelChooser,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyResult {
    Unhandled,
    Consumed,
    Action(Action),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Character(char),
    Enter,
    Escape,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Tab,
    F5,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

#[derive(Debug)]
pub struct Tab {
    pub id: i32,
    pub title: String,
    pub url: String,
    pub loading: bool,
    pub error: Option<String>,
    pixels: Vec<u8>,
    popup: Option<Popup>,
}

#[derive(Debug)]
struct Popup {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

pub struct Model {
    width: u32,
    height: u32,
    generation: u64,
    tabs: Vec<Tab>,
    active: i32,
    next_id: i32,
    address: String,
    focused: bool,
    cursor: usize,
    anchor: usize,
    pending_surrogate: Option<u16>,
    /// Wheel rotation over the file panel not yet worth a row, in wheel units.
    file_wheel: i32,
    download_status: String,
    /// How printing goes, which the bottom bar shows beside the download status.
    print_status: String,
    /// How saves to the client go, and whether that can be closed.
    save_status: (String, bool),
    /// The passkey offer the bottom bar shows, by its identifier.
    passkeys: Option<(u64, PasskeyChoice)>,
    /// The printer offer the bottom bar shows, by the tab it prints.
    printers: Option<(i32, PrinterChoice)>,
    /// The question the bottom bar shows, by its identifier.
    prompt: Option<(u64, crate::prompt::PromptChoice)>,
    /// The file chooser a page opened, which the file panel shows in place of the bottom bar.
    chooser: Option<Chooser>,
    /// The tab strip, toolbar and bottom bar, drawn in memory.
    chrome: Chrome,
    /// The scale the client asked for; the chrome is drawn at it as far as the desktop has room.
    scale: f64,
    /// The loading indicators' step.
    spinner: u32,
    /// Where the primary button's last press went, which decides where its release goes.
    press: Press,
    /// Content areas painted since the last [`Model::compose_into`], in desktop coordinates.
    damage: Damage,
    /// What the frame given to [`Model::compose_into`] was last composed for: desktop size, generation and active
    /// tab. Any change recomposes the whole frame.
    composed: Option<(u32, u32, u64, i32)>,
    chrome_stats: ChromeStats,
}

/// How often the chrome was drawn into a frame since the model was made, and what that changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChromeStats {
    /// Draws of the chrome into a frame, full or incremental.
    pub renders: u64,
    /// Draws that changed pixels.
    pub damaged_renders: u64,
    /// Rectangles those draws changed, and their area in pixels.
    pub rects: u64,
    pub pixels: u64,
}

/// Where a press of the primary button went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Press {
    /// Nowhere the model tracks: content, or no press.
    Released,
    /// The chrome, which also gets the release.
    Chrome,
    /// The address field, which the press focused; the release has nothing to do.
    Focused,
}

impl Model {
    pub fn new(width: u32, height: u32) -> anyhow::Result<Self> {
        validate_dimensions(width, height)?;
        let mut model = Self {
            width,
            height,
            generation: 0,
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            address: String::new(),
            focused: false,
            cursor: 0,
            anchor: 0,
            pending_surrogate: None,
            file_wheel: 0,
            download_status: String::new(),
            print_status: String::new(),
            save_status: (String::new(), false),
            passkeys: None,
            printers: None,
            prompt: None,
            chooser: None,
            chrome: Chrome::new(width, 1.0)?,
            scale: 1.0,
            spinner: 0,
            press: Press::Released,
            damage: Damage::default(),
            chrome_stats: ChromeStats::default(),
            composed: None,
        };
        model.fit_file_rows();
        model.new_tab("about:blank")?;
        Ok(model)
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn content_dimensions(&self) -> (u32, u32) {
        (self.width, self.height - self.chrome_height() - self.download_height())
    }

    /// The tab strip and toolbar's height in desktop pixels.
    pub fn chrome_height(&self) -> u32 {
        self.chrome.bar_height()
    }

    /// Whether the bottom bar shows, for downloads, passkeys or printers, or the file panel in its place.
    fn bottom_bar_shown(&self) -> bool {
        !self.download_status.is_empty()
            || !self.print_status.is_empty()
            || !self.save_status.0.is_empty()
            || self.passkeys.is_some()
            || self.printers.is_some()
            || self.prompt.is_some()
            || self.chooser.is_some()
    }

    /// The bottom bar's height in desktop pixels, 0 while it is hidden.
    fn download_height(&self) -> u32 {
        if self.bottom_bar_shown() {
            self.chrome.download_height()
        } else {
            0
        }
    }

    /// The bottom bar's top row, while it shows.
    fn download_top(&self) -> Option<u32> {
        self.bottom_bar_shown()
            .then(|| self.height - self.chrome.download_height())
    }

    /// The scale the chrome is drawn at.
    pub fn chrome_scale(&self) -> f64 {
        self.chrome.scale()
    }

    /// The scale the client asked for, limited so the bars take at most half the desktop's height.
    fn fitted_scale(&self) -> f64 {
        let room = f64::from(self.height) / 2.0 / (chrome::BAR_HEIGHT + chrome::DOWNLOAD_BAR_HEIGHT);
        self.scale.min(room).max(1.0)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn active_id(&self) -> i32 {
        self.active
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn address_focused(&self) -> bool {
        self.focused
    }

    pub fn set_download_status(&mut self, status: &str) -> anyhow::Result<bool> {
        if self.download_status == status {
            return Ok(false);
        }
        self.change_bottom_bar(|model| {
            model.download_status = status.to_owned();
            model.chrome.set_download_status(status);
        })?;
        Ok(true)
    }

    /// Shows how printing goes in the bottom bar, beside any download status; empty hides it.
    pub fn set_print_status(&mut self, status: &str) -> anyhow::Result<bool> {
        if self.print_status == status {
            return Ok(false);
        }
        self.change_bottom_bar(|model| {
            model.print_status = status.to_owned();
            model.chrome.set_print_status(status);
        })?;
        Ok(true)
    }

    /// Shows how saves to the client go in the bottom bar, closable once `dismissable`; empty hides it.
    pub fn set_save_status(&mut self, status: &str, dismissable: bool) -> anyhow::Result<bool> {
        if self.save_status.0 == status && self.save_status.1 == dismissable {
            return Ok(false);
        }
        self.change_bottom_bar(|model| {
            model.save_status = (status.to_owned(), dismissable);
            model.chrome.set_save_status(status, dismissable);
        })?;
        Ok(true)
    }

    /// Offers the passkeys of `offer`, an identifier and its choice, in the bottom bar in place of downloads, or
    /// stops offering any.
    pub fn set_passkey_offer(&mut self, offer: Option<(u64, PasskeyChoice)>) -> anyhow::Result<bool> {
        if self.passkeys == offer {
            return Ok(false);
        }
        self.change_bottom_bar(|model| {
            model.chrome.set_passkeys(offer.as_ref().map(|(_, choice)| choice));
            model.passkeys = offer;
        })?;
        Ok(true)
    }

    /// Offers the printers of `offer`, the tab to print and its choice, in the bottom bar in place of downloads and
    /// passkeys, or stops offering any.
    pub fn set_print_offer(&mut self, offer: Option<(i32, PrinterChoice)>) -> anyhow::Result<bool> {
        if self.printers == offer {
            return Ok(false);
        }
        self.change_bottom_bar(|model| {
            model.chrome.set_printers(offer.as_ref().map(|(_, choice)| choice));
            model.printers = offer;
        })?;
        Ok(true)
    }

    /// Puts `prompt`, a question's identifier and how it shows, in the bottom bar in place of everything else, or
    /// stops showing one.
    pub fn set_prompt(&mut self, prompt: Option<(u64, crate::prompt::PromptChoice)>) -> anyhow::Result<bool> {
        if self.prompt == prompt {
            return Ok(false);
        }
        self.change_bottom_bar(|model| {
            model.chrome.set_prompt(prompt.as_ref().map(|(_, choice)| choice));
            model.prompt = prompt;
        })?;
        Ok(true)
    }

    /// The printer offer the bottom bar shows, by the tab it prints.
    pub fn print_offer(&self) -> Option<&(i32, PrinterChoice)> {
        self.printers.as_ref()
    }

    /// Shows the file panel for `chooser` in place of the bottom bar, which resizes the content.
    pub fn open_chooser(&mut self, chooser: Chooser) -> anyhow::Result<()> {
        self.change_bottom_bar(|model| {
            model.chrome.show_files(Some(&chooser.view(model.chrome.file_rows())));
            model.chooser = Some(chooser);
        })
    }

    /// Closes the file panel and returns its chooser.
    pub fn close_chooser(&mut self) -> anyhow::Result<Option<Chooser>> {
        let mut chooser = None;
        self.change_bottom_bar(|model| {
            chooser = model.chooser.take();
            model.chrome.show_files(None);
        })?;
        Ok(chooser)
    }

    /// The file chooser the file panel shows.
    pub fn chooser(&self) -> Option<&Chooser> {
        self.chooser.as_ref()
    }

    pub fn chooser_mut(&mut self) -> Option<&mut Chooser> {
        self.chooser.as_mut()
    }

    /// Gives the file panel as many rows as fit in half the room below the toolbar.
    fn fit_file_rows(&mut self) {
        let scale = self.chrome.scale();
        let room = f64::from(self.height.saturating_sub(self.chrome_height())) / 2.0 / scale;
        let rows = ((room - chrome::FILE_HEADER_HEIGHT) / chrome::FILE_ROW_HEIGHT).floor();
        // At most ROW_SLOTS, so the cast is exact.
        let rows = if 1.0 <= rows {
            rows.min(files::ROW_SLOTS as f64) as usize
        } else {
            1
        };
        self.chrome.set_file_rows(rows);
    }

    /// Applies `change` to what the bottom bar shows; showing, hiding or resizing it resizes the content.
    fn change_bottom_bar(&mut self, change: impl FnOnce(&mut Self)) -> anyhow::Result<()> {
        let height = self.download_height();
        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("resize generation exhausted"))?;
        change(self);
        if height != self.download_height() {
            self.generation = generation;
            self.clear_surfaces();
        }
        Ok(())
    }

    /// Draws the chrome's text in the font `bytes` hold instead of the system's UI font.
    pub fn set_font(&mut self, bytes: Vec<u8>) -> anyhow::Result<()> {
        let family = chrome::load_font(bytes)?;
        self.chrome.set_font_family(&family);
        Ok(())
    }

    /// Draws the chrome at `scale`, the client's desktop scale factor, as far as the desktop has room for it.
    ///
    /// Returns whether the content area changed, which starts a new layout generation as a resize does.
    pub fn set_scale(&mut self, scale: f64) -> anyhow::Result<bool> {
        self.scale = if scale.is_finite() { scale } else { 1.0 };
        let fitted = self.fitted_scale();
        if fitted == self.chrome.scale() {
            return Ok(false);
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("resize generation exhausted"))?;
        self.chrome.resize(self.width, fitted);
        self.fit_file_rows();
        self.generation = generation;
        self.clear_surfaces();
        Ok(true)
    }

    pub fn resize(&mut self, width: u32, height: u32) -> anyhow::Result<()> {
        validate_dimensions(width, height)?;
        if (width, height) == self.dimensions() {
            return Ok(());
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("resize generation exhausted"))?;
        self.width = width;
        self.height = height;
        self.generation = generation;
        self.chrome.resize(width, self.fitted_scale());
        self.fit_file_rows();
        self.clear_surfaces();
        Ok(())
    }

    fn clear_surfaces(&mut self) {
        let (width, height) = self.content_dimensions();
        for tab in &mut self.tabs {
            tab.pixels = vec![255; byte_len(width, height)];
            tab.popup = None;
        }
    }

    pub fn new_tab(&mut self, url: &str) -> anyhow::Result<i32> {
        ensure!(self.tabs.len() < MAX_TABS, "tab limit reached");
        let id = self.next_id;
        let next = id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("tab identifiers exhausted"))?;
        let (width, height) = self.content_dimensions();
        self.tabs.push(Tab {
            id,
            title: String::new(),
            url: url.to_owned(),
            loading: false,
            error: None,
            pixels: vec![255; byte_len(width, height)],
            popup: None,
        });
        self.next_id = next;
        self.activate(id)?;
        Ok(id)
    }

    /// Readies the address field for an address the user is about to type, as Chrome does for a tab the user opens
    /// blank: the field takes typing at once, and starts empty while the active tab shows a blank page.
    pub fn await_address(&mut self) {
        self.focus_address();
        if self.address == BLANK_PAGE {
            self.address.clear();
            self.cursor = 0;
            self.anchor = 0;
        }
    }

    pub fn activate(&mut self, id: i32) -> anyhow::Result<()> {
        ensure!(self.tabs.iter().any(|tab| tab.id == id), "unknown tab");
        self.active = id;
        self.blur_address();
        Ok(())
    }

    pub fn close_tab(&mut self, id: i32) -> anyhow::Result<()> {
        let index = self.tab_index(id)?;
        self.tabs.remove(index);
        if self.active == id {
            self.active = self
                .tabs
                .get(index.min(self.tabs.len().saturating_sub(1)))
                .map_or(0, |tab| tab.id);
            self.blur_address();
        }
        Ok(())
    }

    pub fn update_tab(
        &mut self,
        id: i32,
        title: Option<&str>,
        url: Option<&str>,
        loading: Option<bool>,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let index = self.tab_index(id)?;
        let tab = &mut self.tabs[index];
        if let Some(title) = title {
            tab.title = title.to_owned();
        }
        if let Some(url) = url {
            tab.url = url.to_owned();
        }
        if let Some(loading) = loading {
            tab.loading = loading;
        }
        if let Some(error) = error {
            tab.error = Some(error.to_owned());
        }
        if id == self.active && !self.focused {
            self.sync_address();
        }
        Ok(())
    }

    pub fn set_error(&mut self, id: i32, error: Option<&str>) -> anyhow::Result<()> {
        let index = self.tab_index(id)?;
        self.tabs[index].error = error.map(str::to_owned);
        Ok(())
    }

    pub fn paint_view(
        &mut self,
        id: i32,
        generation: u64,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> anyhow::Result<()> {
        self.paint_view_rects(id, generation, width, height, &[Rect::new(0, 0, width, height)], pixels)
    }

    /// Paints the given rectangles of a tab's view. `data` holds each rectangle's BGRA rows in turn, tightly packed.
    pub fn paint_view_rects(
        &mut self,
        id: i32,
        generation: u64,
        width: u32,
        height: u32,
        rects: &[Rect],
        data: &[u8],
    ) -> anyhow::Result<()> {
        let index = self.tab_index(id)?;
        ensure!(generation == self.generation, "stale paint generation");
        ensure!(
            (width, height) == self.content_dimensions(),
            "view paint dimensions do not match"
        );
        ensure!(
            rects
                .iter()
                .all(|rect| rect.right() <= width && rect.bottom() <= height),
            "view paint rectangle outside the view"
        );
        ensure!(
            data.len() as u64 == rects.iter().map(|rect| rect.area() * 4).sum::<u64>(),
            "invalid BGRA buffer length"
        );
        let stride = width as usize * 4;
        let pixels = &mut self.tabs[index].pixels;
        let mut source = data;
        for rect in rects {
            let row_len = rect.width as usize * 4;
            for y in rect.y..rect.bottom() {
                let start = y as usize * stride + rect.x as usize * 4;
                let (row, rest) = source.split_at(row_len);
                pixels[start..start + row_len].copy_from_slice(row);
                source = rest;
            }
        }
        if id == self.active {
            let top = self.chrome_height();
            for rect in rects {
                self.damage
                    .add(Rect::new(rect.x, rect.y + top, rect.width, rect.height));
            }
        }
        Ok(())
    }

    /// Where a tab's popup shows on the desktop, clipped to the content area.
    fn popup_rect(&self, popup: &Popup) -> Rect {
        let (_, content_height) = self.content_dimensions();
        let left = i64::from(popup.x).clamp(0, i64::from(self.width));
        let top = i64::from(popup.y).clamp(0, i64::from(content_height));
        let right = (i64::from(popup.x) + i64::from(popup.width)).clamp(left, i64::from(self.width));
        let bottom = (i64::from(popup.y) + i64::from(popup.height)).clamp(top, i64::from(content_height));
        // Each value lies within the desktop, so it fits in u32.
        let [left, top, right, bottom] = [left, top, right, bottom].map(|value| value as u32);
        Rect::new(left, top + self.chrome_height(), right - left, bottom - top)
    }

    fn damage_popup(&mut self, index: usize) {
        if self.tabs[index].id == self.active
            && let Some(popup) = &self.tabs[index].popup
        {
            let rect = self.popup_rect(popup);
            self.damage.add(rect);
        }
    }

    pub fn paint_popup(
        &mut self,
        id: i32,
        generation: u64,
        position: (i32, i32),
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> anyhow::Result<()> {
        let index = self.tab_index(id)?;
        ensure!(generation == self.generation, "stale popup generation");
        ensure!(
            0 < width && width <= MAX_WIDTH && 0 < height && height <= MAX_HEIGHT,
            "invalid popup dimensions"
        );
        ensure!(
            pixels.len() == byte_len(width, height),
            "invalid popup BGRA buffer length"
        );
        self.damage_popup(index);
        self.tabs[index].popup = Some(Popup {
            x: position.0,
            y: position.1,
            width,
            height,
            pixels: pixels.to_vec(),
        });
        self.damage_popup(index);
        Ok(())
    }

    pub fn hide_popup(&mut self, id: i32) -> anyhow::Result<()> {
        let index = self.tab_index(id)?;
        self.damage_popup(index);
        self.tabs[index].popup = None;
        Ok(())
    }

    pub fn content_point(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let top = i32::try_from(self.chrome_height()).ok()?;
        let bottom = i32::try_from(self.height - self.download_height()).ok()?;
        let width = i32::try_from(self.width).ok()?;
        (0 <= x && x < width && top <= y && y < bottom).then(|| (x, y - top))
    }

    fn inside(&self, x: i32, y: i32) -> bool {
        u32::try_from(x).is_ok_and(|x| x < self.width) && u32::try_from(y).is_ok_and(|y| y < self.height)
    }

    /// Scrolls the file panel by `delta` wheel units, positive away from the user, when (`x`, `y`) is on it, and
    /// returns whether it was. A notch scrolls [`FILE_WHEEL_ROWS`] rows; finer wheels add up to whole rows.
    pub fn file_wheel(&mut self, x: i32, y: i32, delta: i32) -> bool {
        let over = self.chooser.is_some()
            && self.inside(x, y)
            && self.download_top().is_some_and(|top| i64::from(top) <= i64::from(y));
        if !over {
            return false;
        }
        let units = self.file_wheel.saturating_add(delta);
        let per_row = WHEEL_NOTCH / FILE_WHEEL_ROWS;
        let lines = units / per_row;
        self.file_wheel = units % per_row;
        let rows = self.chrome.file_rows();
        if let Some(chooser) = self.chooser.as_mut()
            && lines != 0
        {
            // Turning the wheel away from the user moves up the list.
            chooser.scroll(isize::try_from(-lines).unwrap_or(0), rows);
        }
        true
    }

    /// What of the chrome is at (`x`, `y`), or `None` outside it.
    fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        if !self.inside(x, y) || self.content_point(x, y).is_some() {
            return None;
        }
        Some(match self.download_top() {
            Some(top) if i64::from(top) <= i64::from(y) => {
                self.chrome.hit_download(f64::from(x), f64::from(y) - f64::from(top))
            }
            _ => self.chrome.hit_bar(f64::from(x), f64::from(y)),
        })
    }

    pub fn chrome_hover(&self, x: i32, y: i32) -> ChromeHover {
        if !self.inside(x, y) {
            return ChromeHover::Arrow;
        }
        match self.hit(x, y) {
            None => ChromeHover::Content,
            Some(Hit::Address) => ChromeHover::Address,
            Some(Hit::Button) => ChromeHover::Interactive,
            Some(Hit::Background) => ChromeHover::Arrow,
        }
    }

    /// Moves the pointer to (`x`, `y`) on the desktop, which the chrome follows for hover and for drags that started
    /// on it.
    pub fn pointer_move(&mut self, x: i32, y: i32) {
        self.sync_chrome();
        if self.chrome.has_capture() || self.hit(x, y).is_some() {
            self.chrome
                .pointer_move(f64::from(x), f64::from(y), self.download_top());
            self.sync_selection();
        } else {
            self.chrome.pointer_leave();
        }
    }

    /// The pointer left the desktop, or a touch or pen contact ended.
    pub fn pointer_leave(&mut self) {
        self.chrome.pointer_leave();
    }

    /// Whether the primary button went down on the chrome, which then also takes its release.
    pub fn chrome_pressed(&self) -> bool {
        self.press != Press::Released
    }

    /// Presses or releases the primary button at (`x`, `y`) on the desktop, and returns what that asks for.
    ///
    /// Tabs activate as they are pressed, other buttons when released over them. A press anywhere but the address
    /// field blurs it; a press on it focuses it with everything selected, and once it has focus, presses and drags
    /// place the caret and select.
    pub fn pointer_button(&mut self, x: i32, y: i32, pressed: bool) -> Option<Action> {
        self.sync_chrome();
        let (px, py) = (f64::from(x), f64::from(y));
        if !pressed {
            return match std::mem::replace(&mut self.press, Press::Released) {
                Press::Released => None,
                Press::Focused => {
                    self.pointer_move(x, y);
                    None
                }
                Press::Chrome => {
                    let commands = self.chrome.pointer_button(px, py, false, self.download_top());
                    self.sync_selection();
                    self.command_action(&commands)
                }
            };
        }
        let Some(hit) = self.hit(x, y) else {
            self.blur_address();
            self.sync_chrome();
            self.chrome.pointer_leave();
            return None;
        };
        if hit == Hit::Address && !self.focused {
            self.focus_address();
            self.press = Press::Focused;
            self.pointer_move(x, y);
            return None;
        }
        if hit != Hit::Address {
            self.blur_address();
            self.sync_chrome();
        }
        self.press = Press::Chrome;
        let commands = self.chrome.pointer_button(px, py, true, self.download_top());
        self.sync_selection();
        self.command_action(&commands)
    }

    /// A press and release of the primary button at (`x`, `y`), as a tap gives.
    pub fn click(&mut self, x: i32, y: i32) -> Option<Action> {
        let pressed = self.pointer_button(x, y, true);
        let released = self.pointer_button(x, y, false);
        pressed.or(released)
    }

    /// Advances the loading indicators to `elapsed`, measured from any fixed start, and returns whether the chrome
    /// changed. With nothing loading, no indicator shows, so nothing changes.
    pub fn animate(&mut self, elapsed: Duration) -> bool {
        if !self.tabs.iter().any(|tab| tab.loading) {
            return false;
        }
        let steps = u128::from(chrome::SPINNER_STEPS);
        // The remainder is below the step count, so it fits in u32.
        let step = (elapsed.as_millis() / SPINNER_STEP.as_millis() % steps) as u32;
        let changed = step != self.spinner;
        self.spinner = step;
        changed
    }

    fn command_action(&mut self, commands: &[Command]) -> Option<Action> {
        commands.iter().find_map(|&command| self.command(command))
    }

    fn command(&mut self, command: Command) -> Option<Action> {
        let id = self.active;
        let rows = self.chrome.file_rows();
        match command {
            Command::Activate(index) => self.tabs.get(index).map(|tab| Action::Activate { id: tab.id }),
            Command::Close(index) => self.tabs.get(index).map(|tab| Action::CloseTab { id: tab.id }),
            Command::NewTab => (self.tabs.len() < MAX_TABS).then_some(Action::NewTab),
            Command::Back => (id != 0).then_some(Action::Back { id }),
            Command::Forward => (id != 0).then_some(Action::Forward { id }),
            Command::Reload => (id != 0).then_some(Action::Reload { id }),
            Command::Stop => (id != 0).then_some(Action::Stop { id }),
            Command::CancelDownloads => (!self.download_status.is_empty()).then_some(Action::CancelDownloads),
            Command::SignIn(index) => self
                .passkeys
                .as_ref()
                .filter(|(_, choice)| index < choice.accounts.len())
                .map(|&(offer, _)| Action::SignIn { offer, index }),
            Command::DismissPasskeys => self
                .passkeys
                .as_ref()
                .map(|&(offer, _)| Action::DismissPasskeys { offer }),
            Command::PrintOn(index) => self
                .printers
                .as_ref()
                .filter(|(_, choice)| index < choice.printers.len())
                .map(|&(tab, _)| Action::PrintOn { tab, index }),
            Command::SavePdf => self
                .printers
                .as_ref()
                .filter(|(_, choice)| choice.save_pdf)
                .map(|&(tab, _)| Action::SavePdf { tab }),
            Command::DismissPrint => self.printers.is_some().then_some(Action::DismissPrint),
            Command::DismissSave => self.save_status.1.then_some(Action::DismissSave),
            Command::PromptAllow | Command::PromptDeny | Command::DismissPrompt => {
                use crate::prompt::Answer;

                self.prompt.as_ref().and_then(|(id, choice)| {
                    let answer = match command {
                        Command::PromptAllow => Answer::Allow(None),
                        Command::PromptDeny => choice.deny.map(|_| Answer::Deny)?,
                        _ => Answer::Dismiss,
                    };
                    Some(Action::AnswerPrompt { id: *id, answer })
                })
            }
            Command::FileRow(slot) => self.chooser_step(|chooser| chooser.click(slot, rows)),
            Command::FileUp => self.chooser_step(Chooser::up),
            Command::FileUpload => self.chooser_step(Chooser::act),
            Command::FileCancel => self.chooser.is_some().then_some(Action::CancelChooser),
            Command::FilePageUp | Command::FilePageDown => {
                let pages = if command == Command::FilePageUp { -1 } else { 1 };
                if let Some(chooser) = self.chooser.as_mut() {
                    chooser.page(pages, rows);
                }
                None
            }
        }
    }

    /// Applies `step` to the file chooser and returns the action its step asks for.
    fn chooser_step(&mut self, step: impl FnOnce(&mut Chooser) -> Option<Step>) -> Option<Action> {
        self.chooser.as_mut().and_then(step).map(chooser_action)
    }

    /// What the tab strip and toolbar show for the model.
    fn bar_state(&self) -> BarState {
        let active = self.tabs.iter().find(|tab| tab.id == self.active);
        BarState {
            tabs: self
                .tabs
                .iter()
                .map(|tab| TabState {
                    title: tab_title(tab).to_owned(),
                    loading: tab.loading,
                    active: tab.id == self.active,
                })
                .collect(),
            can_add_tab: self.tabs.len() < MAX_TABS,
            navigable: active.is_some(),
            loading: active.is_some_and(|tab| tab.loading),
            address: self.address.clone(),
            focused: self.focused,
            selection: (
                self.address[..self.anchor].chars().count(),
                self.address[..self.cursor].chars().count(),
            ),
            error: active.is_some_and(|tab| tab.error.is_some()),
            secure: self.address.starts_with("https://"),
            spinner: self.spinner,
        }
    }

    fn sync_chrome(&mut self) {
        let state = self.bar_state();
        self.chrome.show(&state);
        if let Some(chooser) = &self.chooser {
            let view = chooser.view(self.chrome.file_rows());
            self.chrome.show_files(Some(&view));
        }
    }

    /// Takes the selection pointer input made in the address field.
    fn sync_selection(&mut self) {
        if !self.focused {
            return;
        }
        let (anchor, caret) = self.chrome.address_selection();
        let byte = |chars: usize| {
            self.address
                .char_indices()
                .nth(chars)
                .map_or(self.address.len(), |(index, _)| index)
        };
        (self.anchor, self.cursor) = (byte(anchor), byte(caret));
    }

    /// Whether typed text goes to the chrome: to the address field, or to the file name of a save chooser.
    pub fn takes_text(&self) -> bool {
        self.focused || self.chooser.as_ref().is_some_and(Chooser::takes_text)
    }

    /// Types `text` where [`Self::takes_text`] says.
    fn insert_text(&mut self, text: &str) {
        if self.focused {
            self.replace_selection(text);
        } else if let Some(chooser) = self.chooser.as_mut() {
            chooser.type_text(text);
        }
    }

    pub fn text(&mut self, text: &str) -> bool {
        if !self.takes_text() {
            return false;
        }
        self.pending_surrogate = None;
        let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
        self.insert_text(&clean);
        true
    }

    pub fn text_utf16(&mut self, unit: u16) -> bool {
        if !self.takes_text() {
            return false;
        }
        if let Some(high) = self.pending_surrogate.take() {
            if (0xdc00..=0xdfff).contains(&unit) {
                let scalar = 0x10000 + ((u32::from(high) - 0xd800) << 10) + u32::from(unit) - 0xdc00;
                let mut bytes = [0; 4];
                self.insert_text(
                    char::from_u32(scalar)
                        .unwrap_or(char::REPLACEMENT_CHARACTER)
                        .encode_utf8(&mut bytes),
                );
                return true;
            }
            self.insert_text("\u{fffd}");
        }
        if (0xd800..=0xdbff).contains(&unit) {
            self.pending_surrogate = Some(unit);
        } else {
            let ch = char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER);
            if !ch.is_control() {
                let mut bytes = [0; 4];
                self.insert_text(ch.encode_utf8(&mut bytes));
            }
        }
        true
    }

    pub fn key(&mut self, key: Key, modifiers: Modifiers) -> KeyResult {
        let command = modifiers.ctrl || modifiers.meta;
        if command {
            match key {
                Key::Character('l' | 'L') => {
                    self.focus_address();
                    return KeyResult::Consumed;
                }
                Key::Character('t' | 'T') => {
                    return if self.tabs.len() < MAX_TABS {
                        KeyResult::Action(Action::NewTab)
                    } else {
                        KeyResult::Consumed
                    };
                }
                Key::Character('w' | 'W') if self.active != 0 => {
                    return KeyResult::Action(Action::CloseTab { id: self.active });
                }
                Key::Character('r' | 'R') if self.active != 0 => {
                    return KeyResult::Action(Action::Reload { id: self.active });
                }
                Key::Character('p' | 'P') if self.active != 0 => {
                    return KeyResult::Action(Action::Print { id: self.active });
                }
                Key::Character('=' | '+') if self.active != 0 => {
                    return KeyResult::Action(Action::Zoom {
                        id: self.active,
                        delta: 1,
                    });
                }
                Key::Character('-' | '_') if self.active != 0 => {
                    return KeyResult::Action(Action::Zoom {
                        id: self.active,
                        delta: -1,
                    });
                }
                Key::Character('0') if self.active != 0 => {
                    return KeyResult::Action(Action::Zoom {
                        id: self.active,
                        delta: 0,
                    });
                }
                Key::Tab if !self.tabs.is_empty() => {
                    let index = self.tabs.iter().position(|tab| tab.id == self.active).unwrap_or(0);
                    let next = if modifiers.shift {
                        (index + self.tabs.len() - 1) % self.tabs.len()
                    } else {
                        (index + 1) % self.tabs.len()
                    };
                    return KeyResult::Action(Action::Activate { id: self.tabs[next].id });
                }
                Key::Character('a' | 'A') if self.focused => {
                    self.anchor = 0;
                    self.cursor = self.address.len();
                    return KeyResult::Consumed;
                }
                Key::Character(key @ ('c' | 'C' | 'x' | 'X')) if self.focused => {
                    self.pending_surrogate = None;
                    let (start, end) = (self.cursor.min(self.anchor), self.cursor.max(self.anchor));
                    if start == end {
                        return KeyResult::Consumed;
                    }
                    let text = self.address[start..end].to_owned();
                    if key.eq_ignore_ascii_case(&'x') {
                        self.replace_selection("");
                    }
                    return KeyResult::Action(Action::Copy { text });
                }
                Key::Character('v' | 'V') if self.focused => {
                    self.pending_surrogate = None;
                    return KeyResult::Action(Action::Paste);
                }
                _ => {}
            }
        }
        if self.active != 0 {
            match key {
                Key::F5 => return KeyResult::Action(Action::Reload { id: self.active }),
                Key::Left if modifiers.alt => return KeyResult::Action(Action::Back { id: self.active }),
                Key::Right if modifiers.alt => return KeyResult::Action(Action::Forward { id: self.active }),
                _ => {}
            }
        }
        if !self.focused {
            return self.chooser_key(key);
        }
        self.pending_surrogate = None;
        match key {
            Key::Enter => {
                let url = self.address.trim().to_owned();
                self.focused = false;
                return if url.is_empty() || self.active == 0 {
                    KeyResult::Consumed
                } else {
                    KeyResult::Action(Action::Navigate { tab: self.active, url })
                };
            }
            Key::Escape | Key::Tab => self.blur_address(),
            Key::Backspace => {
                if self.cursor == self.anchor {
                    self.anchor = self.previous_boundary();
                }
                self.replace_selection("");
            }
            Key::Delete => {
                if self.cursor == self.anchor {
                    self.anchor = self.next_boundary();
                }
                self.replace_selection("");
            }
            Key::Left => {
                self.cursor = if !modifiers.shift && self.cursor != self.anchor {
                    self.cursor.min(self.anchor)
                } else {
                    self.previous_boundary()
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Right => {
                self.cursor = if !modifiers.shift && self.cursor != self.anchor {
                    self.cursor.max(self.anchor)
                } else {
                    self.next_boundary()
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Home => {
                self.cursor = 0;
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::End => {
                self.cursor = self.address.len();
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Character(_) => return KeyResult::Unhandled,
            Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::F5 => {}
        }
        KeyResult::Consumed
    }

    /// Follows `key` in the file panel while it shows; it keeps every key from the page meanwhile.
    fn chooser_key(&mut self, key: Key) -> KeyResult {
        let rows = self.chrome.file_rows();
        let Some(chooser) = self.chooser.as_mut() else {
            return KeyResult::Unhandled;
        };
        if chooser.takes_text() && matches!(key, Key::Character(_)) {
            // Typed text names the file, through the keyboard's text.
            return KeyResult::Unhandled;
        }
        let key = match key {
            Key::Up => ChooserKey::Up,
            Key::Down => ChooserKey::Down,
            Key::PageUp => ChooserKey::PageUp,
            Key::PageDown => ChooserKey::PageDown,
            Key::Home => ChooserKey::Home,
            Key::End => ChooserKey::End,
            Key::Character(' ') => ChooserKey::Space,
            Key::Enter => ChooserKey::Enter,
            Key::Backspace => ChooserKey::Backspace,
            Key::Escape => ChooserKey::Escape,
            _ => return KeyResult::Consumed,
        };
        match chooser.key(key, rows).flatten() {
            Some(step) => KeyResult::Action(chooser_action(step)),
            None => KeyResult::Consumed,
        }
    }

    pub fn compose(&mut self) -> Vec<u8> {
        self.sync_chrome();
        let mut frame = vec![255; byte_len(self.width, self.height)];
        let (width, height) = self.content_dimensions();
        self.compose_content(&mut frame, Rect::new(0, self.chrome_height(), width, height));
        let stride = self.width as usize * 4;
        self.chrome
            .snapshot_bar(&mut frame[..byte_len(self.width, self.chrome_height())], stride);
        if let Some(top) = self.download_top() {
            self.chrome
                .snapshot_download(&mut frame[byte_len(self.width, top)..], stride);
        }
        frame
    }

    /// Brings `frame` up to date with the model and returns the areas that changed.
    ///
    /// `frame` must hold what the previous call left in it. Painted content is copied in where it was painted, and the
    /// chrome draws what changed in it. A change of desktop size, layout generation or active tab recomposes the whole
    /// frame.
    pub fn compose_into(&mut self, frame: &mut Vec<u8>) -> Vec<Rect> {
        self.sync_chrome();
        let key = (self.width, self.height, self.generation, self.active);
        if frame.len() != byte_len(self.width, self.height) || self.composed != Some(key) {
            frame.clear();
            frame.resize(byte_len(self.width, self.height), 255);
            let (width, height) = self.content_dimensions();
            self.compose_content(frame, Rect::new(0, self.chrome_height(), width, height));
            self.chrome.invalidate();
            self.render_chrome(frame);
            self.composed = Some(key);
            self.damage.clear();
            return vec![Rect::new(0, 0, self.width, self.height)];
        }
        let mut changed = Damage::default();
        let (width, height) = self.content_dimensions();
        let content = Rect::new(0, self.chrome_height(), width, height);
        for rect in self.damage.take() {
            let rect = rect.intersect(&content);
            if !rect.is_empty() {
                self.compose_content(frame, rect);
                changed.add(rect);
            }
        }
        changed.extend(self.render_chrome(frame));
        changed.take()
    }

    /// Draws what changed in the chrome into its rows of `frame`, and returns where.
    fn render_chrome(&mut self, frame: &mut [u8]) -> Vec<Rect> {
        let stride = self.width as usize * 4;
        let rect = |area: chrome::PixelRect, top: u32| Rect::new(area.x, area.y + top, area.width, area.height);
        let bar = byte_len(self.width, self.chrome_height());
        let mut changed: Vec<Rect> = self
            .chrome
            .render_bar(&mut frame[..bar], stride)
            .into_iter()
            .map(|area| rect(area, 0))
            .collect();
        if let Some(top) = self.download_top() {
            let rows = &mut frame[byte_len(self.width, top)..];
            changed.extend(
                self.chrome
                    .render_download(rows, stride)
                    .into_iter()
                    .map(|area| rect(area, top)),
            );
        }
        let stats = &mut self.chrome_stats;
        stats.renders += 1;
        if !changed.is_empty() {
            stats.damaged_renders += 1;
            stats.rects += changed.len() as u64;
            stats.pixels += changed
                .iter()
                .map(|rect| u64::from(rect.width) * u64::from(rect.height))
                .sum::<u64>();
        }
        changed
    }

    /// How long until the chrome changes on its own, such as a blinking caret or a running transition: compose again
    /// once it is due. `None` when nothing is scheduled, as on an idle desktop.
    pub fn chrome_wakeup(&self) -> Option<Duration> {
        self.chrome.next_wakeup()
    }

    /// How often the chrome was drawn, and what that changed.
    pub fn chrome_stats(&self) -> ChromeStats {
        self.chrome_stats
    }

    /// Composes the active tab's view and popup into `rect` of the content area of `frame`.
    fn compose_content(&self, frame: &mut [u8], rect: Rect) {
        let stride = self.width as usize * 4;
        let row_len = rect.width as usize * 4;
        let top = self.chrome_height();
        let tab = self.tabs.iter().find(|tab| tab.id == self.active);
        for y in rect.y..rect.bottom() {
            let target = y as usize * stride + rect.x as usize * 4;
            let row = &mut frame[target..target + row_len];
            match tab {
                Some(tab) => {
                    let source = (y - top) as usize * stride + rect.x as usize * 4;
                    row.copy_from_slice(&tab.pixels[source..source + row_len]);
                }
                None => row.fill(255),
            }
        }
        let Some(popup) = tab.and_then(|tab| tab.popup.as_ref()) else {
            return;
        };
        let overlap = self.popup_rect(popup).intersect(&rect);
        let length = overlap.width as usize * 4;
        for y in overlap.y..overlap.bottom() {
            // The overlap lies inside the popup, so these offsets are within its pixels.
            let popup_y = (i64::from(y) - i64::from(top) - i64::from(popup.y)) as usize;
            let popup_x = (i64::from(overlap.x) - i64::from(popup.x)) as usize;
            let source = (popup_y * popup.width as usize + popup_x) * 4;
            let target = y as usize * stride + overlap.x as usize * 4;
            frame[target..target + length].copy_from_slice(&popup.pixels[source..source + length]);
        }
    }

    fn tab_index(&self, id: i32) -> anyhow::Result<usize> {
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            return Ok(index);
        }
        bail!("unknown tab")
    }

    fn sync_address(&mut self) {
        self.address = self
            .tabs
            .iter()
            .find(|tab| tab.id == self.active)
            .map_or_else(String::new, |tab| tab.url.clone());
        self.cursor = self.address.len();
        self.anchor = self.cursor;
    }

    fn blur_address(&mut self) {
        self.focused = false;
        self.pending_surrogate = None;
        self.sync_address();
    }

    fn focus_address(&mut self) {
        self.focused = true;
        self.cursor = self.address.len();
        self.anchor = 0;
        self.pending_surrogate = None;
    }

    fn replace_selection(&mut self, text: &str) {
        let start = self.cursor.min(self.anchor);
        let end = self.cursor.max(self.anchor);
        self.address.replace_range(start..end, text);
        self.cursor = start + text.len();
        self.anchor = self.cursor;
    }

    fn previous_boundary(&self) -> usize {
        self.address[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self) -> usize {
        self.address[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |ch| self.cursor + ch.len_utf8())
    }
}

/// The page a new tab opens on before the user types an address.
const BLANK_PAGE: &str = "about:blank";

/// Wheel units in one notch of a mouse wheel.
const WHEEL_NOTCH: i32 = 120;

/// Rows the file panel scrolls for each notch of the wheel, as Windows lists do by default.
const FILE_WHEEL_ROWS: i32 = 3;

/// What a tab's strip entry calls it: its title, else its address while that says more than a blank page.
fn tab_title(tab: &Tab) -> &str {
    if !tab.title.is_empty() {
        &tab.title
    } else if tab.url == BLANK_PAGE {
        ""
    } else {
        &tab.url
    }
}

/// The action a file chooser step asks for.
fn chooser_action(step: Step) -> Action {
    match step {
        Step::Browse { drive, path } => Action::Browse { drive, path },
        Step::Upload(picks) => Action::Upload { picks },
        Step::UploadFolder { drive, path, name } => Action::UploadFolder { drive, path, name },
        Step::Save(target) => Action::Save { target },
        Step::Cancel => Action::CancelChooser,
    }
}

fn validate_dimensions(width: u32, height: u32) -> anyhow::Result<()> {
    ensure!(
        (MIN_WIDTH..=MAX_WIDTH).contains(&width) && (MIN_HEIGHT..=MAX_HEIGHT).contains(&height),
        "desktop dimensions outside supported bounds"
    );
    Ok(())
}

fn byte_len(width: u32, height: u32) -> usize {
    width as usize * height as usize * 4
}
