use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cursor::CursorShape;
use crate::download::runtime::Downloads;
use crate::location::{SessionViewConfig, timezone_id_from_rdp};
use crate::pump::Pump;
use crate::remote_devices;
use crate::sound::{AudioOutput, CAPTURE_FRAMES_PER_BUFFER, CAPTURE_SAMPLE_RATE};
use anyhow::Context as _;
use cef::*;
use ironrdp_rdpel::server::LocationFix;

/// The websites allowed to use the redirected devices.
#[derive(Clone, Debug, Default)]
pub struct Permissions {
    /// May use the redirected camera and microphone.
    pub media: crate::origin::OriginPolicy,
    /// May read the redirected client location.
    pub location: crate::origin::OriginPolicy,
}

#[cfg(target_os = "macos")]
type NativeCursorHandle = *mut u8;
#[cfg(windows)]
type NativeCursorHandle = cef::sys::HCURSOR;
#[cfg(target_os = "linux")]
type NativeCursorHandle = std::os::raw::c_ulong;

#[derive(Debug)]
pub enum Event {
    Paint {
        tab: i32,
        popup: bool,
        generation: u64,
        width: u16,
        height: u16,
        /// The areas CEF repainted, each in the view's coordinates.
        rects: Vec<crate::damage::Rect>,
        /// Each rectangle's BGRA rows in turn, tightly packed.
        pixels: Vec<u8>,
    },
    Popup {
        tab: i32,
        rect: Rect,
    },
    HidePopup(i32),
    Cursor(i32, CursorShape),
    Url(i32, String),
    Title(i32, String),
    /// A tab started or stopped loading, and whether it can go back and forward.
    Loading(i32, bool, bool, bool),
    Error(i32, String),
    Open(String),
    Closed(i32),
    /// A page opened a file chooser, which [`Engine::finish_file_chooser`] answers.
    FileChooser(crate::files::Request),
    /// [`Engine::print_for_printer`] wrote the PDF of a print job for the client printer `device`, or of a PDF to save
    /// on the client's drives when `None`, or failed to.
    PrinterPdf {
        device: Option<u32>,
        title: String,
        path: std::path::PathBuf,
        ok: bool,
    },
    /// A page asked a question, which [`Engine::finish_prompt`] answers.
    Prompt(crate::prompt::Request),
    /// Question `id` is no longer asked, as its page navigated away or took it back.
    PromptGone(u64),
    /// A tab's status text changed, such as the target of a hovered link; empty when it has none.
    StatusText(i32, String),
    /// How far a tab's page loaded, in thousandths.
    LoadProgress(i32, u16),
    /// A tab's page entered or left fullscreen.
    Fullscreen(i32, bool),
    /// How find in page goes in a tab.
    Found(i32, Found),
}

/// How find in page goes: the matches so far, which one is selected, and where it is in the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub matches: u32,
    /// The selected match, counting from 1, or 0 when none is.
    pub active: u32,
    pub rect: now_browser_pdu::NowBrowserRect,
    /// The search is over, so the count is final.
    pub last: bool,
}

/// An entry of a tab's history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub title: String,
    pub url: String,
}

#[derive(Clone)]
struct Bridge {
    tab: i32,
    size: Rc<Cell<(u16, u16)>>,
    generation: Rc<Cell<u64>>,
    /// The generation and size the view last delivered a whole paint for. A resize clears the app's copy of the view,
    /// so the first paint after one carries the whole view, whatever CEF reports as dirty.
    painted: Rc<Cell<Option<(u64, u16, u16)>>>,
    events: Rc<RefCell<VecDeque<Event>>>,
    /// Paint buffers the app has finished with, reused so a full-view paint does not fault in fresh pages.
    buffers: Rc<RefCell<Vec<Vec<u8>>>>,
    fatal: Rc<RefCell<Option<String>>>,
    downloads: Downloads,
    download_callbacks: Rc<RefCell<BTreeMap<u32, DownloadItemCallback>>>,
    /// The downloads CEF reports paused.
    paused_downloads: Rc<RefCell<BTreeSet<u32>>>,
    browser_downloads: Rc<RefCell<BTreeSet<u32>>>,
    geolocation_ready: Rc<Cell<bool>>,
    closing: Rc<Cell<bool>>,
    permissions: Rc<Permissions>,
    sound: AudioOutput,
    /// The channels of the tab's playing audio stream, or 0 when it plays none.
    audio_channels: Arc<AtomicUsize>,
    file_choosers: FileChoosers,
    save_downloads: SaveDownloads,
    prompts: Prompts,
}

/// What a tab shows beside its page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabInfo {
    /// The zoom the user chose, in percent.
    pub zoom_percent: u32,
    /// It plays sound.
    pub audible: bool,
    /// The user muted it.
    pub muted: bool,
    /// The connection its page loaded over, once CEF reports one.
    pub ssl: Option<SslInfo>,
}

/// A page's connection, as CEF reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SslInfo {
    pub secure: bool,
    /// The certificate has errors.
    pub cert_errors: bool,
    /// The page loaded or ran content over HTTP.
    pub mixed_content: bool,
    /// Whom the certificate names, and who issued it.
    pub subject: String,
    pub issuer: String,
}

/// An edit command for a page, as its context menu offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    PastePlain,
    SelectAll,
    Delete,
}

/// The certificate status bits that are errors, not notes such as EV or revocation checking.
fn cert_errors() -> i32 {
    [
        CertStatus::COMMON_NAME_INVALID,
        CertStatus::DATE_INVALID,
        CertStatus::AUTHORITY_INVALID,
        CertStatus::REVOKED,
        CertStatus::INVALID,
        CertStatus::WEAK_SIGNATURE_ALGORITHM,
        CertStatus::NON_UNIQUE_NAME,
        CertStatus::WEAK_KEY,
        CertStatus::PINNED_KEY_MISSING,
        CertStatus::NAME_CONSTRAINT_VIOLATION,
        CertStatus::VALIDITY_TOO_LONG,
        CertStatus::CT_COMPLIANCE_FAILED,
    ]
    .iter()
    .fold(0, |bits, status| bits | status.get_raw())
}

/// Zoom level `level`, in CEF's steps of 20%, in percent.
pub fn zoom_percent(level: f64) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "levels are clamped to -5..=5"
    )]
    let percent = (100.0 * 1.2_f64.powf(level.clamp(-5.0, 5.0))).round() as u32;
    percent
}

/// The zoom level for `percent`, 0 meaning 100%.
pub fn zoom_level(percent: u32) -> f64 {
    if percent == 0 {
        return 0.0;
    }
    (f64::from(percent) / 100.0).log(1.2).clamp(-5.0, 5.0)
}

/// The questions pages asked and await an answer for, by identifier.
#[derive(Clone, Default)]
struct Prompts {
    open: Rc<RefCell<BTreeMap<u64, OpenPrompt>>>,
    next: Rc<Cell<u64>>,
    /// The websites and proxies, each with its realm, the user signed in to; asking again means the sign-in failed.
    signed_in: Rc<RefCell<BTreeSet<String>>>,
    /// Sign-in requests CEF made on its IO thread, which the UI thread turns into questions.
    sign_ins: Arc<Mutex<Vec<SignIn>>>,
}

/// A website's or proxy's request for a user name and password, as CEF made it.
struct SignIn {
    tab: i32,
    page: String,
    proxy: bool,
    host: String,
    port: i32,
    realm: String,
    scheme: String,
    callback: AuthCallback,
}

struct OpenPrompt {
    tab: i32,
    callback: PromptCallback,
}

enum PromptCallback {
    /// A JavaScript dialog, and the text a prompt returns when the user enters none.
    Dialog {
        callback: JsdialogCallback,
        default: String,
    },
    /// A permission prompt, and CEF's identifier for it.
    Permission {
        callback: PermissionPromptCallback,
        prompt: u64,
    },
    /// A website or proxy asking for a user name and password, and the website or proxy and realm it signs in to.
    Auth { callback: AuthCallback, key: String },
}

/// The origin of `url`, its scheme, host and port.
fn origin_of(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            format!("{scheme}://{host}")
        }
        None => url.to_owned(),
    }
}

/// Downloads saved on the client's drives through the file panel, while the client offers no download drive.
#[derive(Clone)]
pub struct SaveDownloads {
    pub saves: Rc<RefCell<crate::save::Saves>>,
    /// Whether downloads go there, which the app decides each turn.
    pub enabled: Rc<Cell<bool>>,
    /// The downloads that went there, which stop once their save is gone.
    ids: Rc<RefCell<BTreeSet<u32>>>,
    /// The largest download the browser takes.
    limit: u64,
}

impl SaveDownloads {
    pub fn new(saves: Rc<RefCell<crate::save::Saves>>, limit: u64) -> Self {
        Self {
            saves,
            enabled: Rc::new(Cell::new(false)),
            ids: Rc::new(RefCell::new(BTreeSet::new())),
            limit,
        }
    }
}

/// The file choosers pages opened and await an answer for, by identifier.
#[derive(Clone, Default)]
struct FileChoosers {
    callbacks: Rc<RefCell<BTreeMap<u64, FileDialogCallback>>>,
    next: Rc<Cell<u64>>,
}

impl Bridge {
    /// Holds `callback` until the user answers, and asks the app to put the question to them.
    fn ask(&self, origin: String, kind: crate::prompt::Kind, callback: PromptCallback) {
        let id = self.prompts.next.get().wrapping_add(1);
        self.prompts.next.set(id);
        self.prompts.open.borrow_mut().insert(
            id,
            OpenPrompt {
                tab: self.tab,
                callback,
            },
        );
        tracing::info!(id, tab = self.tab, %origin, ?kind, "Page asked a question");
        self.emit(Event::Prompt(crate::prompt::Request {
            id,
            tab: self.tab,
            origin,
            kind,
        }));
    }

    /// Forgets the questions of this tab that `gone` picks, which CEF no longer awaits.
    fn forget_prompts(&self, gone: impl Fn(&PromptCallback) -> bool) {
        let ids: Vec<u64> = {
            let mut open = self.prompts.open.borrow_mut();
            let ids = open
                .iter()
                .filter(|(_, prompt)| prompt.tab == self.tab && gone(&prompt.callback))
                .map(|(&id, _)| id)
                .collect::<Vec<_>>();
            for id in &ids {
                open.remove(id);
            }
            ids
        };
        for id in ids {
            self.emit(Event::PromptGone(id));
        }
    }

    /// Stages download `id` of a file named `name` for the client's drives, and asks the user where it goes there.
    fn save_download(&self, id: u32, name: &str, callback: &mut BeforeDownloadCallback) {
        let saves = &self.save_downloads;
        let staged = saves.saves.borrow_mut().download(id, name);
        match staged {
            Ok((save, path)) => {
                let request = self.file_choosers.next.get().wrapping_add(1);
                self.file_choosers.next.set(request);
                saves.saves.borrow_mut().set_request(save, request);
                saves.ids.borrow_mut().insert(id);
                callback.cont(Some(&path.to_string_lossy().as_ref().into()), 0);
                tracing::info!(id, "Download staged to save on a client drive");
                self.emit(Event::FileChooser(crate::files::Request {
                    id: request,
                    tab: self.tab,
                    mode: crate::files::Mode::Save,
                    title: String::new(),
                    accept: Vec::new(),
                    name: name.to_owned(),
                }));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not stage a download to save on a client drive");
                self.emit(Event::Error(self.tab, "the download could not be stored".to_owned()));
            }
        }
    }

    /// Follows download `id` that goes to the client's drives: it stops once its save is gone or it grows past the
    /// limit, and its save learns when it is complete.
    fn save_download_updated(
        &self,
        id: u32,
        (received, total): (u64, Option<u64>),
        complete: bool,
        cancelled: bool,
        callback: Option<&mut DownloadItemCallback>,
    ) {
        let saves = &self.save_downloads;
        let save = saves.saves.borrow().for_download(id);
        if let Some(save) = save {
            saves.saves.borrow_mut().downloaded(save, received, total);
        }
        if complete || cancelled {
            saves.ids.borrow_mut().remove(&id);
            self.download_callbacks.borrow_mut().remove(&id);
            if let Some(save) = save {
                let result = if complete {
                    Ok(())
                } else {
                    Err("the download stopped".to_owned())
                };
                saves.saves.borrow_mut().finished(save, result);
            }
            return;
        }
        let Some(callback) = callback else { return };
        let Some(save) = save else {
            callback.cancel();
            return;
        };
        if saves.limit < received {
            callback.cancel();
            let limit = crate::files::size_text(saves.limit);
            saves
                .saves
                .borrow_mut()
                .finished(save, Err(format!("it is larger than the {limit} download limit")));
            return;
        }
        self.download_callbacks.borrow_mut().insert(id, callback.clone());
    }

    fn emit(&self, mut event: Event) {
        if self.closing.get() && !matches!(&event, Event::Closed(_)) {
            return;
        }
        match &mut event {
            Event::Url(_, text)
            | Event::Title(_, text)
            | Event::Error(_, text)
            | Event::Open(text)
            | Event::StatusText(_, text) => {
                if 8192 < text.len() {
                    *text = text.chars().take(2048).collect();
                }
            }
            _ => {}
        }
        let mut events = self.events.borrow_mut();
        if let Event::Paint {
            tab,
            popup,
            generation,
            width,
            height,
            rects,
            pixels,
        } = &mut event
        {
            // A paint still queued for the same view is merged with this one, which the app then applies in order.
            if let Some(Event::Paint {
                rects: old_rects,
                pixels: old_pixels,
                ..
            }) = events.iter_mut().find(|old| {
                matches!(old, Event::Paint { tab: id, popup: p, generation: g, width: w, height: h, .. }
                    if id == tab && p == popup && g == generation && w == width && h == height)
            }) && !*popup
            {
                old_rects.append(rects);
                old_pixels.append(pixels);
                let mut buffers = self.buffers.borrow_mut();
                if buffers.len() < 4 {
                    buffers.push(std::mem::take(pixels));
                }
                return;
            }
            events.retain(|old| !matches!(old, Event::Paint { tab: id, popup: p, .. } if id == tab && p == popup));
        } else if let Event::Cursor(tab, _) = &event {
            events.retain(|old| !matches!(old, Event::Cursor(id, _) if id == tab));
        }
        if events.len() < 128 {
            events.push_back(event);
        } else {
            *self.fatal.borrow_mut() = Some("CEF callback queue exhausted".to_owned());
        }
    }
}

wrap_render_handler! {
    struct PaintHandler { bridge: Bridge }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let (width, height) = self.bridge.size.get();
                *rect = Rect { x: 0, y: 0, width: i32::from(width), height: i32::from(height) };
            }
        }
        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            if let Some(info) = info {
                let (width, height) = self.bridge.size.get();
                info.device_scale_factor = 1.0;
                info.depth = 32;
                info.depth_per_component = 8;
                info.rect = Rect { x: 0, y: 0, width: i32::from(width), height: i32::from(height) };
                info.available_rect = info.rect.clone();
                1
            } else {
                0
            }
        }
        fn on_paint(&self, _browser: Option<&mut Browser>, kind: PaintElementType,
                    dirty: Option<&[Rect]>, buffer: *const u8, width: i32, height: i32) {
            let Ok(width) = u16::try_from(width) else {
                *self.bridge.fatal.borrow_mut() = Some("invalid CEF paint width".to_owned());
                return;
            };
            let Ok(height) = u16::try_from(height) else {
                *self.bridge.fatal.borrow_mut() = Some("invalid CEF paint height".to_owned());
                return;
            };
            if buffer.is_null() || width == 0 || height == 0 || !(width <= 3840 && height <= 2160) {
                *self.bridge.fatal.borrow_mut() = Some("invalid CEF paint dimensions or buffer".to_owned());
                return;
            }
            let len = usize::from(width) * usize::from(height) * 4;
            // SAFETY: CEF owns width * height BGRA pixels for the duration of OnPaint.
            let buffer = unsafe { std::slice::from_raw_parts(buffer, len) };
            let full = crate::damage::Rect::new(0, 0, u32::from(width), u32::from(height));
            let popup = kind == PaintElementType::POPUP;
            let mut damage = crate::damage::Damage::default();
            let view = (self.bridge.generation.get(), width, height);
            if popup || self.bridge.painted.replace(Some(view)) != Some(view) {
                damage.add(full);
            } else {
                for rect in dirty.unwrap_or_default() {
                    let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                        u32::try_from(rect.x.max(0)),
                        u32::try_from(rect.y.max(0)),
                        u32::try_from(rect.width.max(0)),
                        u32::try_from(rect.height.max(0)),
                    ) else {
                        continue;
                    };
                    damage.add(crate::damage::Rect::new(x, y, w, h).clip(full.width, full.height));
                }
                if damage.is_empty() {
                    damage.add(full);
                }
            }
            let rects = damage.take();
            crate::stats::paint(rects.iter().map(|rect| rect.area()).sum());
            let stride = usize::from(width) * 4;
            let mut pixels = self.bridge.buffers.borrow_mut().pop().unwrap_or_default();
            pixels.clear();
            pixels.reserve(rects.iter().map(|rect| rect.area() as usize * 4).sum());
            for rect in &rects {
                for y in rect.y..rect.bottom() {
                    let start = y as usize * stride + rect.x as usize * 4;
                    pixels.extend_from_slice(&buffer[start..start + rect.width as usize * 4]);
                }
            }
            self.bridge.emit(Event::Paint { tab: self.bridge.tab, popup,
                generation: self.bridge.generation.get(), width, height, rects, pixels });
        }
        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            if let Some(rect) = rect {
                self.bridge.emit(Event::Popup { tab: self.bridge.tab, rect: rect.clone() });
            }
        }
        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: i32) {
            if show == 0 {
                self.bridge.emit(Event::HidePopup(self.bridge.tab));
            }
        }
    }
}

wrap_display_handler! {
    struct DisplayHandlerImpl { bridge: Bridge }
    impl DisplayHandler {
        fn on_address_change(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, url: Option<&CefString>) {
            if frame.is_some_and(|frame| frame.is_main() != 0) {
                self.bridge.emit(Event::Url(self.bridge.tab, url.map(ToString::to_string).unwrap_or_default()));
            }
        }
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            self.bridge.emit(Event::Title(self.bridge.tab, title.map(ToString::to_string).unwrap_or_default()));
        }
        fn on_status_message(&self, _browser: Option<&mut Browser>, value: Option<&CefString>) {
            self.bridge.emit(Event::StatusText(self.bridge.tab, value.map(ToString::to_string).unwrap_or_default()));
        }
        fn on_loading_progress_change(&self, _browser: Option<&mut Browser>, progress: f64) {
            // CEF reports a fraction; the channel carries thousandths.
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=1000")]
            let thousandths = (progress.clamp(0.0, 1.0) * 1000.0).round() as u16;
            self.bridge.emit(Event::LoadProgress(self.bridge.tab, thousandths));
        }
        fn on_fullscreen_mode_change(&self, _browser: Option<&mut Browser>, fullscreen: i32) {
            self.bridge.emit(Event::Fullscreen(self.bridge.tab, fullscreen != 0));
        }
        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: NativeCursorHandle,
            kind: CursorType,
            custom: Option<&CursorInfo>,
        ) -> i32 {
            self.bridge
                .emit(Event::Cursor(self.bridge.tab, CursorShape::from_cef(kind, custom)));
            1
        }
    }
}

wrap_find_handler! {
    struct FindHandlerImpl { bridge: Bridge }
    impl FindHandler {
        fn on_find_result(&self, _browser: Option<&mut Browser>, _identifier: i32, count: i32,
                          selection_rect: Option<&Rect>, active_match_ordinal: i32, final_update: i32) {
            self.bridge.emit(Event::Found(self.bridge.tab, Found {
                matches: u32::try_from(count).unwrap_or(0),
                active: u32::try_from(active_match_ordinal).unwrap_or(0),
                rect: selection_rect.map_or(now_browser_pdu::NowBrowserRect::new(0, 0, 0, 0), |rect| {
                    now_browser_pdu::NowBrowserRect::new(
                        rect.x,
                        rect.y,
                        u32::try_from(rect.width).unwrap_or(0),
                        u32::try_from(rect.height).unwrap_or(0),
                    )
                }),
                last: final_update != 0,
            }));
        }
    }
}

wrap_navigation_entry_visitor! {
    struct HistoryVisitor { history: Rc<RefCell<(Option<usize>, Vec<HistoryEntry>)>> }
    impl NavigationEntryVisitor {
        fn visit(&self, entry: Option<&mut NavigationEntry>, current: i32, _index: i32, _total: i32) -> i32 {
            let mut history = self.history.borrow_mut();
            if let Some(entry) = entry.filter(|entry| entry.is_valid() != 0) {
                if current != 0 {
                    history.0 = Some(history.1.len());
                }
                history.1.push(HistoryEntry {
                    title: CefString::from(&entry.title()).to_string(),
                    url: CefString::from(&entry.display_url()).to_string(),
                });
            }
            1
        }
    }
}

wrap_load_handler! {
    struct LoadHandlerImpl { bridge: Bridge }
    impl LoadHandler {
        fn on_loading_state_change(&self, _browser: Option<&mut Browser>, loading: i32, back: i32, forward: i32) {
            self.bridge.emit(Event::Loading(self.bridge.tab, loading != 0, back != 0, forward != 0));
        }
        fn on_load_error(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>,
                         code: Errorcode, text: Option<&CefString>, _url: Option<&CefString>) {
            if code != Errorcode::ABORTED && frame.is_some_and(|frame| frame.is_main() != 0) {
                self.bridge.emit(Event::Error(self.bridge.tab, text.map(ToString::to_string).unwrap_or_else(|| format!("{code:?}"))));
            }
        }
    }
}

wrap_life_span_handler! {
    struct LifeHandler { bridge: Bridge }
    impl LifeSpanHandler {
        fn on_before_popup(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
                           _popup_id: i32, target_url: Option<&CefString>, _target_frame_name: Option<&CefString>,
                           _disposition: WindowOpenDisposition, _gesture: i32, _features: Option<&PopupFeatures>,
                           _window: Option<&mut WindowInfo>, _client: Option<&mut Option<Client>>,
                           _settings: Option<&mut BrowserSettings>, _extra: Option<&mut Option<DictionaryValue>>,
                           _no_javascript_access: Option<&mut i32>) -> i32 {
            if let Some(url) = target_url {
                self.bridge.emit(Event::Open(url.to_string()));
            }
            1
        }
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            self.bridge.emit(Event::Closed(self.bridge.tab));
        }
    }
}

wrap_download_handler! {
    struct DownloadHandlerImpl { bridge: Bridge }
    impl DownloadHandler {
        fn can_download(&self, _browser: Option<&mut Browser>, _url: Option<&CefString>, _method: Option<&CefString>) -> i32 {
            if self.bridge.closing.get() {
                return 0;
            }
            match self.bridge.downloads.available() {
                Ok(()) => 1,
                Err(_) if self.bridge.save_downloads.enabled.get() => 1,
                Err(error) => {
                    self.bridge.downloads.notice(&error.to_string());
                    self.bridge.emit(Event::Error(self.bridge.tab, error.to_string()));
                    0
                }
            }
        }
        fn on_before_download(&self, _browser: Option<&mut Browser>, item: Option<&mut DownloadItem>,
                              name: Option<&CefString>, callback: Option<&mut BeforeDownloadCallback>) -> i32 {
            if self.bridge.closing.get() {
                return 1;
            }
            if let (Some(item), Some(name), Some(callback)) = (item, name, callback) {
                if self.bridge.downloads.available().is_err() && self.bridge.save_downloads.enabled.get() {
                    self.bridge.save_download(item.id(), &name.to_string(), callback);
                    return 1;
                }
                match self.bridge.downloads.begin(item.id(), &name.to_string()) {
                    Ok(path) => {
                        self.bridge.browser_downloads.borrow_mut().insert(item.id());
                        callback.cont(Some(&path.to_string_lossy().as_ref().into()), 0);
                    }
                    Err(error) => {
                        self.bridge.downloads.notice(&error.to_string());
                        self.bridge.emit(Event::Error(self.bridge.tab, error.to_string()));
                    }
                }
            }
            1
        }
        fn on_download_updated(&self, _browser: Option<&mut Browser>, item: Option<&mut DownloadItem>,
                               callback: Option<&mut DownloadItemCallback>) {
            if let Some(item) = item {
                let id = item.id();
                let complete = item.is_complete() != 0;
                let cancelled = item.is_canceled() != 0 || item.is_interrupted() != 0;
                if self.bridge.save_downloads.ids.borrow().contains(&id) {
                    if item.is_paused() != 0 && !complete && !cancelled {
                        self.bridge.paused_downloads.borrow_mut().insert(id);
                    } else {
                        self.bridge.paused_downloads.borrow_mut().remove(&id);
                    }
                    let received = item.received_bytes().max(0) as u64;
                    // CEF gives -1 when the site sends no size.
                    let total = u64::try_from(item.total_bytes()).ok();
                    self.bridge.save_download_updated(id, (received, total), complete, cancelled, callback);
                    return;
                }
                if item.is_paused() != 0 && !complete && !cancelled {
                    self.bridge.paused_downloads.borrow_mut().insert(id);
                } else {
                    self.bridge.paused_downloads.borrow_mut().remove(&id);
                }
                self.bridge.downloads.set_total(id, u64::try_from(item.total_bytes()).ok());
                self.bridge.downloads.progress(id, item.received_bytes().max(0) as u64, complete, cancelled);
                if complete || cancelled {
                    self.bridge.download_callbacks.borrow_mut().remove(&id);
                    self.bridge.browser_downloads.borrow_mut().remove(&id);
                } else if let Some(callback) = callback {
                    if self.bridge.downloads.should_cancel(id) {
                        callback.cancel();
                    } else if self.bridge.downloads.tracked(id) {
                        self.bridge.download_callbacks.borrow_mut().insert(id, callback.clone());
                    }
                }
            }
        }
    }
}

wrap_dialog_handler! {
    struct DialogPolicy { bridge: Bridge }
    impl DialogHandler {
        fn on_file_dialog(&self, _browser: Option<&mut Browser>, mode: FileDialogMode,
                          title: Option<&CefString>, path: Option<&CefString>,
                          filters: Option<&mut CefStringList>, extensions: Option<&mut CefStringList>,
                          _descriptions: Option<&mut CefStringList>, callback: Option<&mut FileDialogCallback>) -> i32 {
            let Some(callback) = callback else { return 1 };
            let mode = match mode {
                FileDialogMode::OPEN => crate::files::Mode::Open,
                FileDialogMode::OPEN_MULTIPLE => crate::files::Mode::OpenMultiple,
                FileDialogMode::OPEN_FOLDER => crate::files::Mode::Folder,
                FileDialogMode::SAVE => crate::files::Mode::Save,
                _ => {
                    callback.cancel();
                    return 1;
                }
            };
            // A save chooser suggests a name, or a path ending in one.
            let name = path
                .map(|path| {
                    let path = path.to_string();
                    path.rsplit(['/', '\\']).next().unwrap_or_default().to_owned()
                })
                .unwrap_or_default();
            let list = |list: Option<&mut CefStringList>| -> Vec<String> {
                list.map(|list| list.clone().into_iter().collect()).unwrap_or_default()
            };
            let choosers = &self.bridge.file_choosers;
            let id = choosers.next.get().wrapping_add(1);
            choosers.next.set(id);
            choosers.callbacks.borrow_mut().insert(id, callback.clone());
            self.bridge.emit(Event::FileChooser(crate::files::Request {
                id,
                tab: self.bridge.tab,
                mode,
                title: title.map(ToString::to_string).unwrap_or_default(),
                accept: crate::files::accept_list(&list(filters), &list(extensions)),
                name,
            }));
            1
        }
    }
}

wrap_print_handler! {
    struct PrintPolicy { bridge: Bridge }
    impl PrintHandler {
        fn on_print_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _has_selection: i32,
            callback: Option<&mut PrintDialogCallback>,
        ) -> i32 {
            if let Some(callback) = callback {
                callback.cancel();
            }
            self.bridge.emit(Event::Error(
                self.bridge.tab,
                "native print dialogs are disabled; press Ctrl+P to export PDF".to_owned(),
            ));
            1
        }
    }
}

wrap_pdf_print_callback! {
    struct PdfDoneCallback {
        bridge: Bridge,
        pdf_printing: Rc<Cell<bool>>,
        download_id: u32,
        path: std::path::PathBuf,
    }
    impl PdfPrintCallback {
        fn on_pdf_print_finished(&self, _path: Option<&CefString>, ok: i32) {
            self.pdf_printing.set(false);
            self.bridge.browser_downloads.borrow_mut().remove(&self.download_id);
            let received = std::fs::metadata(&self.path).map_or(0, |meta| meta.len());
            let cancelled = self.bridge.downloads.should_cancel(self.download_id);
            let complete = !cancelled && ok != 0 && received > 0;
            self.bridge
                .downloads
                .progress(self.download_id, received, complete, !complete);
            if !complete
                || self.bridge.downloads.should_cancel(self.download_id)
                || !self.bridge.downloads.tracked(self.download_id)
            {
                let _ = std::fs::remove_file(&self.path);
            }
            if !cancelled && !complete {
                self.bridge.emit(Event::Error(
                    self.bridge.tab,
                    "failed to render page to PDF".to_owned(),
                ));
            }
        }
    }
}

wrap_pdf_print_callback! {
    struct PrinterPdfCallback {
        bridge: Bridge,
        pdf_printing: Rc<Cell<bool>>,
        device: Option<u32>,
        title: String,
        path: std::path::PathBuf,
    }
    impl PdfPrintCallback {
        fn on_pdf_print_finished(&self, _path: Option<&CefString>, ok: i32) {
            self.pdf_printing.set(false);
            let written = std::fs::metadata(&self.path).is_ok_and(|meta| meta.len() > 0);
            self.bridge.emit(Event::PrinterPdf {
                device: self.device,
                title: self.title.clone(),
                path: self.path.clone(),
                ok: ok != 0 && written,
            });
        }
    }
}

wrap_jsdialog_handler! {
    struct JsDialogPolicy { bridge: Bridge }
    impl JsdialogHandler {
        fn on_jsdialog(&self, _browser: Option<&mut Browser>, origin: Option<&CefString>, dialog_type: JsdialogType,
                       message: Option<&CefString>, default: Option<&CefString>,
                       callback: Option<&mut JsdialogCallback>, _suppress: Option<&mut i32>) -> i32 {
            use crate::prompt::Kind;

            let Some(callback) = callback else {
                return 0;
            };
            let message = message.map(CefString::to_string).unwrap_or_default();
            let default = default.map(CefString::to_string).unwrap_or_default();
            let kind = if dialog_type == JsdialogType::CONFIRM {
                Kind::Confirm { message }
            } else if dialog_type == JsdialogType::PROMPT {
                Kind::Prompt { message, default: default.clone() }
            } else {
                Kind::Alert { message }
            };
            let origin = origin_of(&origin.map(CefString::to_string).unwrap_or_default());
            self.bridge.ask(origin, kind, PromptCallback::Dialog { callback: callback.clone(), default });
            1
        }
        fn on_before_unload_dialog(&self, browser: Option<&mut Browser>, _message: Option<&CefString>,
                                   reload: i32, callback: Option<&mut JsdialogCallback>) -> i32 {
            let Some(callback) = callback else {
                *self.bridge.fatal.borrow_mut() = Some("CEF before-unload callback is missing".to_owned());
                return 1;
            };
            // Closing a tab or the browser does not wait on the page.
            if self.bridge.closing.get() {
                callback.cont(1, None);
                return 1;
            }
            // UNTESTED: the leave-page question reaching the bottom bar or the client; the prompts suite covers the
            // other JavaScript dialogs.
            let url = browser
                .and_then(|browser| browser.main_frame())
                .map(|frame| CefString::from(&frame.url()).to_string())
                .unwrap_or_default();
            self.bridge.ask(
                origin_of(&url),
                crate::prompt::Kind::LeavePage { reload: reload != 0 },
                PromptCallback::Dialog { callback: callback.clone(), default: String::new() },
            );
            1
        }
        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            self.bridge.forget_prompts(|callback| matches!(callback, PromptCallback::Dialog { .. }));
        }
    }
}

wrap_request_handler! {
    struct RequestHandlerImpl { bridge: Bridge, tab: i32, sign_ins: Arc<Mutex<Vec<SignIn>>> }
    impl RequestHandler {
        fn on_before_browse(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
                            request: Option<&mut Request>, _gesture: i32, _redirect: i32) -> i32 {
            if let Some(request) = request {
                let url = CefString::from(&request.url()).to_string();
                if !allowed_url(&url) {
                    self.bridge.emit(Event::Error(self.bridge.tab, "only HTTP, HTTPS, and about:blank navigation is supported".to_owned()));
                    return 1;
                }
            }
            0
        }
        fn on_render_process_terminated(&self, _browser: Option<&mut Browser>, status: TerminationStatus,
                                        code: i32, _text: Option<&CefString>) {
            *self.bridge.fatal.borrow_mut() = Some(format!("CEF renderer terminated: {status:?} ({code})"));
        }
        // CEF calls this on its IO thread, where the bridge must not be touched: the UI thread asks the question.
        fn auth_credentials(&self, _browser: Option<&mut Browser>, origin_url: Option<&CefString>, is_proxy: i32,
                            host: Option<&CefString>, port: i32, realm: Option<&CefString>,
                            scheme: Option<&CefString>, callback: Option<&mut AuthCallback>) -> i32 {
            tracing::debug!(tab = self.tab, proxy = is_proxy, "CEF asks for sign-in");
            let Some(callback) = callback else { return 0 };
            let text = |value: Option<&CefString>| value.map(CefString::to_string).unwrap_or_default();
            let sign_in = SignIn {
                tab: self.tab,
                page: origin_of(&text(origin_url)),
                proxy: is_proxy != 0,
                host: text(host),
                port,
                realm: text(realm),
                scheme: text(scheme),
                callback: callback.clone(),
            };
            match self.sign_ins.lock() {
                Ok(mut sign_ins) => {
                    sign_ins.push(sign_in);
                    1
                }
                Err(_) => 0,
            }
        }
        fn resource_request_handler(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
                                    _request: Option<&mut Request>, _navigation: i32, _download: i32,
                                    _initiator: Option<&CefString>, _disable: Option<&mut i32>) -> Option<ResourceRequestHandler> {
            Some(ResourcePolicy::new())
        }
    }
}

wrap_resource_request_handler! {
    struct ResourcePolicy;
    impl ResourceRequestHandler {
        fn on_before_resource_load(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
                                   _request: Option<&mut Request>, _callback: Option<&mut Callback>) -> ReturnValue {
            ReturnValue::CONTINUE
        }
        fn on_protocol_execution(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
                                 _request: Option<&mut Request>, allow: Option<&mut i32>) {
            if let Some(allow) = allow { *allow = 0; }
        }
    }
}

wrap_context_menu_handler! {
    struct ContextMenuPolicy;
    impl ContextMenuHandler {
        fn on_before_context_menu(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
                                  _params: Option<&mut ContextMenuParams>, menu: Option<&mut MenuModel>) {
            if let Some(menu) = menu { menu.clear(); }
        }
    }
}

// UNTESTED: Permission must never expose host cameras, microphones, or location services.
// Check the remote-media switches, DevTools geolocation override, and device factory hooks when changing this policy.
wrap_permission_handler! {
    struct MediaPolicy {
        bridge: Bridge,
        permissions: Rc<Permissions>,
        geolocation_ready: Rc<Cell<bool>>,
    }
    impl PermissionHandler {
        fn on_request_media_access_permission(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
                                              origin: Option<&CefString>, requested: u32,
                                              callback: Option<&mut MediaAccessCallback>) -> std::ffi::c_int {
            use cef::sys::cef_media_access_permission_types_t as Types;
            const DEVICES: u32 =
                Types::CEF_MEDIA_PERMISSION_DEVICE_AUDIO_CAPTURE as u32 | Types::CEF_MEDIA_PERMISSION_DEVICE_VIDEO_CAPTURE as u32;
            // Screen capture would expose the host display, so only the remote camera and microphone qualify.
            let origin = origin.map(CefString::to_string).unwrap_or_default();
            let allowed = if self.permissions.media.allows(&origin) && requested & !DEVICES == 0 { requested } else { 0 };
            if allowed == 0 {
                tracing::info!(%origin, requested, "Denied camera or microphone access");
            }
            if let Some(callback) = callback { callback.cont(allowed); }
            1
        }
        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            prompt_id: u64,
            origin: Option<&CefString>,
            requested: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> std::ffi::c_int {
            // The raw enum is `u32` on Unix but `i32` with MSVC, so cast the discriminant rather than `get_raw()`.
            let geolocation = cef::sys::cef_permission_request_types_t::CEF_PERMISSION_TYPE_GEOLOCATION as u32;
            let origin = origin.map(CefString::to_string).unwrap_or_default();
            let ready = self.geolocation_ready.get();
            let Some(callback) = callback else {
                return 1;
            };
            if self.permissions.location.allows(&origin) && ready && requested == geolocation {
                callback.cont(PermissionRequestResult::ACCEPT);
                return 1;
            }
            // UNTESTED: asking for the client's location, which needs a client that redirects it over MS-RDPEL.
            match askable_permissions(requested, ready) {
                Some(permissions) => self.bridge.ask(
                    origin_of(&origin),
                    crate::prompt::Kind::Permission { permissions },
                    PromptCallback::Permission { callback: callback.clone(), prompt: prompt_id },
                ),
                None => {
                    tracing::info!(%origin, requested, ready, "Denied permission request");
                    callback.cont(PermissionRequestResult::DENY);
                }
            }
            1
        }
        fn on_dismiss_permission_prompt(&self, _browser: Option<&mut Browser>, prompt_id: u64,
                                        _result: PermissionRequestResult) {
            self.bridge.forget_prompts(|callback| {
                matches!(callback, PromptCallback::Permission { prompt, .. } if *prompt == prompt_id)
            });
        }
    }
}

/// The permissions of a request of the `requested` CEF permission types that the user may grant, or `None` when the
/// request includes one that would expose the host, or the client's location while it is not redirected.
fn askable_permissions(requested: u32, location_ready: bool) -> Option<Vec<crate::prompt::Permission>> {
    use crate::prompt::Permission;
    use cef::sys::cef_permission_request_types_t as Types;

    let mut rest = requested;
    let mut permissions = Vec::new();
    for (types, permission) in [
        (Types::CEF_PERMISSION_TYPE_GEOLOCATION as u32, Permission::Location),
        (
            Types::CEF_PERMISSION_TYPE_NOTIFICATIONS as u32,
            Permission::Notifications,
        ),
        (
            Types::CEF_PERMISSION_TYPE_MULTIPLE_DOWNLOADS as u32,
            Permission::AutomaticDownloads,
        ),
        (
            Types::CEF_PERMISSION_TYPE_STORAGE_ACCESS as u32,
            Permission::StorageAccess,
        ),
    ] {
        if requested & types != 0 {
            rest &= !types;
            permissions.push(permission);
        }
    }
    let location_blocked = permissions.contains(&Permission::Location) && !location_ready;
    (rest == 0 && !permissions.is_empty() && !location_blocked).then_some(permissions)
}

#[derive(Debug, PartialEq, Eq)]
enum SubtargetEvent {
    Attached {
        tab: i32,
        parent_session_id: Option<String>,
        session_id: String,
        target_type: String,
        waiting_for_debugger: bool,
    },
    Detached {
        tab: i32,
        session_id: String,
    },
}

fn remove_session_tree(
    session_parents: &mut BTreeMap<String, Option<String>>,
    child_sessions: &mut BTreeSet<String>,
    root_session_id: &str,
) -> bool {
    let mut stack = vec![root_session_id.to_owned()];
    let mut removed_emulation = false;
    while let Some(sid) = stack.pop() {
        if session_parents.remove(&sid).is_some() {
            removed_emulation |= child_sessions.remove(&sid);
        }
        let children: Vec<String> = session_parents
            .iter()
            .filter(|(_, parent)| parent.as_deref() == Some(sid.as_str()))
            .map(|(child, _)| child.clone())
            .collect();
        stack.extend(children);
    }
    removed_emulation
}

const CDP_SESSION_NOT_FOUND: i32 = -32001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CdpReply {
    Ok,
    Rejected,
    SessionNotFound,
}

/// CEF answered none of these DevTools commands in time. A page's session holds its commands while a cross-site
/// navigation waits for its response, until the navigation commits.
#[derive(Debug)]
struct DevToolsUnanswered {
    /// `id@tab/session` for each unanswered command.
    commands: Vec<String>,
    targets: Vec<(i32, Option<String>)>,
}

impl std::fmt::Display for DevToolsUnanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CEF DevTools commands got no answer: {}", self.commands.join(", "))
    }
}

/// How many overrides in a row a child target may leave unanswered before the server forgets it. A child whose
/// renderer went away, such as a frame swapped out by a navigation, can stop answering without CEF reporting it
/// detached.
const MAX_UNANSWERED_STRIKES: u8 = 5;

impl std::error::Error for DevToolsUnanswered {}

/// What became of a timezone override sent to a tab's targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimezoneOutcome {
    Confirmed,
    /// A target rejected it, even when sent again.
    Rejected,
    /// A target already holding an override did not answer in time.
    Unanswered,
}

/// How long a refresh of the tabs' overrides waits after one went unanswered before it tries again.
const OVERRIDE_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct DevToolsMail {
    expected: BTreeSet<i32>,
    results: BTreeMap<i32, CdpReply>,
    /// Commands whose whole reply is wanted, not only whether it succeeded.
    wanted: BTreeSet<i32>,
    replies: BTreeMap<i32, String>,
    subtargets: VecDeque<SubtargetEvent>,
}

impl DevToolsMail {
    fn expect_id(&mut self, id: i32) {
        self.expected.insert(id);
    }

    fn record_response(&mut self, id: i32, reply: CdpReply) {
        if self.expected.remove(&id) {
            self.results.insert(id, reply);
        }
    }

    /// Keeps the whole reply to command `id`, for [`Self::take_reply`].
    fn want_reply(&mut self, id: i32) {
        self.wanted.insert(id);
    }

    fn take_reply(&mut self, id: i32) -> Option<String> {
        self.wanted.remove(&id);
        self.replies.remove(&id)
    }

    fn release_ids(&mut self, ids: &[i32]) {
        for id in ids {
            self.expected.remove(id);
            self.results.remove(id);
        }
    }

    fn drain_detachments(&mut self, mut on_detached: impl FnMut(i32, &str)) {
        let mut retained: VecDeque<SubtargetEvent> = VecDeque::with_capacity(self.subtargets.len());
        while let Some(event) = self.subtargets.pop_front() {
            match event {
                SubtargetEvent::Detached { tab, session_id } => {
                    let mut dead = BTreeSet::from([session_id.clone()]);
                    loop {
                        let mut grew = false;
                        for queued in &retained {
                            if let SubtargetEvent::Attached {
                                tab: t,
                                parent_session_id: Some(parent),
                                session_id: child,
                                ..
                            } = queued
                                && *t == tab
                                && dead.contains(parent)
                                && !dead.contains(child)
                            {
                                dead.insert(child.clone());
                                grew = true;
                            }
                        }
                        if !grew {
                            break;
                        }
                    }
                    retained.retain(|queued| {
                        !matches!(
                            queued,
                            SubtargetEvent::Attached { tab: t, session_id: s, .. }
                                if *t == tab && dead.contains(s)
                        )
                    });
                    for sid in &dead {
                        on_detached(tab, sid);
                    }
                }
                attached => retained.push_back(attached),
            }
        }
        self.subtargets = retained;
    }

    fn resolve_single(&mut self, id: i32, target_gone: bool) -> Option<bool> {
        if target_gone {
            self.expected.remove(&id);
            self.results.remove(&id);
            return Some(true);
        }
        match self.results.get(&id).copied() {
            Some(CdpReply::Ok) => {
                self.results.remove(&id);
                Some(true)
            }
            Some(CdpReply::Rejected) => {
                self.results.remove(&id);
                Some(false)
            }
            // Hold `-32001` (`SESSION_NOT_FOUND`) pending across event-loop pumps until
            // `Target.detachedFromTarget` marks `target_gone`, or let the bounded wait deadline
            // fail closed if detachment never arrives.
            Some(CdpReply::SessionNotFound) | None => None,
        }
    }
}

wrap_dev_tools_message_observer! {
    struct DevToolsObserver {
        tab: i32,
        mail: Rc<RefCell<DevToolsMail>>,
    }
    impl DevToolsMessageObserver {
        fn on_dev_tools_message(
            &self,
            _browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> std::os::raw::c_int {
            let Some(raw) = message.and_then(|bytes| std::str::from_utf8(bytes).ok()) else {
                return 0;
            };
            let Some(dict) = parse_json(Some(&raw.into()), JsonParserOptions::default())
                .and_then(|value| value.dictionary())
            else {
                return 0;
            };
            if dict.get_type(Some(&"id".into())) == ValueType::INT {
                let id = dict.int(Some(&"id".into()));
                let reply = match dict.dictionary(Some(&"error".into())) {
                    None => CdpReply::Ok,
                    Some(err) if err.int(Some(&"code".into())) == CDP_SESSION_NOT_FOUND => CdpReply::SessionNotFound,
                    Some(_) => CdpReply::Rejected,
                };
                let mut mail = self.mail.borrow_mut();
                if mail.wanted.remove(&id) {
                    mail.replies.insert(id, raw.to_owned());
                }
                mail.record_response(id, reply);
                return 1;
            }
            let parent_session_id = {
                let outer_sid = CefString::from(&dict.string(Some(&"sessionId".into()))).to_string();
                is_safe_cdp_session_id(&outer_sid).then_some(outer_sid)
            };
            let method = CefString::from(&dict.string(Some(&"method".into()))).to_string();
            let Some(params) = dict.dictionary(Some(&"params".into())) else {
                return 1;
            };
            match method.as_str() {
                "Target.attachedToTarget" => {
                    let session_id = CefString::from(&params.string(Some(&"sessionId".into()))).to_string();
                    let target_type = params
                        .dictionary(Some(&"targetInfo".into()))
                        .map(|info| CefString::from(&info.string(Some(&"type".into()))).to_string())
                        .unwrap_or_default();
                    let waiting_for_debugger = params.bool(Some(&"waitingForDebugger".into())) != 0;
                    if is_safe_cdp_session_id(&session_id) {
                        self.mail.borrow_mut().subtargets.push_back(SubtargetEvent::Attached {
                            tab: self.tab,
                            parent_session_id,
                            session_id,
                            target_type,
                            waiting_for_debugger,
                        });
                    }
                }
                "Target.detachedFromTarget" => {
                    let session_id = CefString::from(&params.string(Some(&"sessionId".into()))).to_string();
                    if is_safe_cdp_session_id(&session_id) {
                        self.mail
                            .borrow_mut()
                            .subtargets
                            .push_back(SubtargetEvent::Detached { tab: self.tab, session_id });
                    }
                }
                _ => {}
            }
            1
        }
    }
}

wrap_audio_handler! {
    struct SoundCapture {
        tab: i32,
        sound: AudioOutput,
        channels: Arc<AtomicUsize>,
    }
    impl AudioHandler {
        fn audio_parameters(&self, _browser: Option<&mut Browser>, params: Option<&mut AudioParameters>) -> i32 {
            if let Some(params) = params {
                params.channel_layout = ChannelLayout::LAYOUT_STEREO;
                params.sample_rate = i32::try_from(CAPTURE_SAMPLE_RATE).expect("sample rate");
                params.frames_per_buffer = CAPTURE_FRAMES_PER_BUFFER;
            }
            1
        }
        fn on_audio_stream_started(
            &self,
            _browser: Option<&mut Browser>,
            _params: Option<&AudioParameters>,
            channels: i32,
        ) {
            self.channels.store(usize::try_from(channels).unwrap_or(0), Ordering::Release);
        }
        fn on_audio_stream_packet(
            &self,
            _browser: Option<&mut Browser>,
            data: *mut *const f32,
            frames: i32,
            pts: i64,
        ) {
            let Ok(frames) = usize::try_from(frames) else {
                return;
            };
            let channel_count = self.channels.load(Ordering::Acquire);
            if data.is_null() || frames == 0 || !(1..=8).contains(&channel_count) {
                return;
            }
            // SAFETY: CEF passes `channel_count` channel pointers, each holding `frames` f32 samples for this call.
            let raw_planes = unsafe { std::slice::from_raw_parts(data.cast_const(), channel_count) };
            let mut planes = Vec::with_capacity(channel_count);
            for &ptr in raw_planes {
                if ptr.is_null() {
                    return;
                }
                // SAFETY: Verified non-null channel buffer of `frames` f32 values owned by CEF during callback.
                planes.push(unsafe { std::slice::from_raw_parts(ptr, frames) });
            }
            self.sound.push_planar_f32(self.tab, &planes, frames, pts);
        }
        fn on_audio_stream_stopped(&self, _browser: Option<&mut Browser>) {
            self.channels.store(0, Ordering::Release);
        }
        fn on_audio_stream_error(&self, _browser: Option<&mut Browser>, message: Option<&CefString>) {
            let message = message.map(ToString::to_string).unwrap_or_default();
            tracing::warn!(tab = self.tab, %message, "CEF audio capture reported an error");
        }
    }
}

/// A browser's handlers, built once on the UI thread.
///
/// CEF asks the client for a handler on whichever thread needs one: the request handler, for instance, on the IO
/// thread for every resource load. Building a handler there would clone the bridge's `Rc`s off the UI thread and race
/// the UI thread's own counting, which ends in a freed `Rc` still in use. Handing out a handler only takes another
/// reference on CEF's atomic count.
#[derive(Clone)]
struct Handlers {
    audio: Option<AudioHandler>,
    render: RenderHandler,
    display: DisplayHandler,
    load: LoadHandler,
    life_span: LifeSpanHandler,
    download: DownloadHandler,
    dialog: DialogHandler,
    print: PrintHandler,
    jsdialog: JsdialogHandler,
    request: RequestHandler,
    context_menu: ContextMenuHandler,
    permission: PermissionHandler,
    find: FindHandler,
}

impl Handlers {
    fn new(bridge: &Bridge) -> Self {
        Self {
            audio: bridge
                .sound
                .is_enabled()
                .then(|| SoundCapture::new(bridge.tab, bridge.sound.clone(), Arc::clone(&bridge.audio_channels))),
            render: PaintHandler::new(bridge.clone()),
            display: DisplayHandlerImpl::new(bridge.clone()),
            load: LoadHandlerImpl::new(bridge.clone()),
            life_span: LifeHandler::new(bridge.clone()),
            download: DownloadHandlerImpl::new(bridge.clone()),
            dialog: DialogPolicy::new(bridge.clone()),
            print: PrintPolicy::new(bridge.clone()),
            jsdialog: JsDialogPolicy::new(bridge.clone()),
            request: RequestHandlerImpl::new(bridge.clone(), bridge.tab, Arc::clone(&bridge.prompts.sign_ins)),
            context_menu: ContextMenuPolicy::new(),
            find: FindHandlerImpl::new(bridge.clone()),
            permission: MediaPolicy::new(
                bridge.clone(),
                Rc::clone(&bridge.permissions),
                Rc::clone(&bridge.geolocation_ready),
            ),
        }
    }
}

wrap_client! {
    struct BrowserClient { handlers: Handlers }
    impl Client {
        fn audio_handler(&self) -> Option<AudioHandler> { self.handlers.audio.clone() }
        fn render_handler(&self) -> Option<RenderHandler> { Some(self.handlers.render.clone()) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(self.handlers.display.clone()) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(self.handlers.load.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.handlers.life_span.clone()) }
        fn download_handler(&self) -> Option<DownloadHandler> { Some(self.handlers.download.clone()) }
        fn dialog_handler(&self) -> Option<DialogHandler> { Some(self.handlers.dialog.clone()) }
        fn print_handler(&self) -> Option<PrintHandler> { Some(self.handlers.print.clone()) }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> { Some(self.handlers.jsdialog.clone()) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(self.handlers.request.clone()) }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> { Some(self.handlers.context_menu.clone()) }
        fn permission_handler(&self) -> Option<PermissionHandler> { Some(self.handlers.permission.clone()) }
        fn find_handler(&self) -> Option<FindHandler> { Some(self.handlers.find.clone()) }
    }
}

wrap_browser_process_handler! {
    struct ProcessHandler { ready: Rc<Cell<bool>>, pump: Arc<Pump> }
    impl BrowserProcessHandler {
        fn on_context_initialized(&self) { self.ready.set(true); }
        fn on_schedule_message_pump_work(&self, delay_ms: i64) { self.pump.schedule(delay_ms); }
    }
}

/// Where the browser sends its traffic, in Chromium's `--proxy-server` and `--proxy-bypass-list` forms.
pub struct Proxy {
    pub server: String,
    pub bypass_list: Option<String>,
}

// CEF asks for the process handler on several threads, so the app builds it once rather than clone `Rc`s per request.
wrap_app! {
    struct BrowserApp { process: BrowserProcessHandler, proxy: Rc<Option<Proxy>> }
    impl App {
        fn on_before_command_line_processing(&self, _kind: Option<&CefString>, command: Option<&mut CommandLine>) {
            if let Some(command) = command {
                if let Some(proxy) = self.proxy.as_ref() {
                    command.append_switch_with_value(
                        Some(&"proxy-server".into()),
                        Some(&proxy.server.as_str().into()),
                    );
                    if let Some(bypass_list) = &proxy.bypass_list {
                        command.append_switch_with_value(
                            Some(&"proxy-bypass-list".into()),
                            Some(&bypass_list.as_str().into()),
                        );
                    }
                }
                command.append_switch(Some(&"no-startup-window".into()));
                command.append_switch(Some(&"disable-gpu".into()));
                command.append_switch(Some(&"disable-gpu-compositing".into()));
                // Otherwise Chrome's own sign-in dialog, which nobody sees, answers HTTP and proxy sign-in instead of
                // the request handler.
                command.append_switch(Some(&"disable-chrome-login-prompt".into()));
                #[cfg(unix)]
                command.append_switch(Some(&"disable-chrome-shutdown-signal-handlers".into()));
                #[cfg(target_os = "macos")]
                command.append_switch(Some(&"use-mock-keychain".into()));
                #[cfg(target_os = "macos")]
                let disabled = format!("AperitifHelpers,GpuPersistentCache,{}", remote_devices::DISABLE_FEATURES);
                #[cfg(not(target_os = "macos"))]
                let disabled = remote_devices::DISABLE_FEATURES.to_owned();
                command.append_switch_with_value(Some(&"disable-features".into()), Some(&disabled.as_str().into()));
                command.append_switch_with_value(
                    Some(&"enable-features".into()),
                    Some(&remote_devices::ENABLE_FEATURES.into()),
                );
                // A patched runtime keeps page copies in process memory; stock CEF ignores the switch.
                command.append_switch(Some(&crate::private_clipboard::SWITCH.into()));
                // Pages only reach client-supplied capture devices and authenticators, never host ones.
                for switch in remote_devices::MEDIA_SWITCHES {
                    command.append_switch(Some(&switch.into()));
                }
                command.append_switch(Some(&remote_devices::WEBAUTHN_SWITCH.into()));
                command.append_switch(Some(&remote_devices::PERMISSION_PROMPTS_SWITCH.into()));
                #[cfg(target_os = "linux")]
                command.append_switch_with_value(Some(&"ozone-platform".into()), Some(&"headless".into()));
            }
        }
        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> { Some(self.process.clone()) }
    }
}

struct Tab {
    browser: Browser,
    _devtools_observer: Registration,
    session_parents: BTreeMap<String, Option<String>>,
    child_sessions: BTreeSet<String>,
    size: Rc<Cell<(u16, u16)>>,
    generation: Rc<Cell<u64>>,
    browser_downloads: Rc<RefCell<BTreeSet<u32>>>,
    geolocation_ready: Rc<Cell<bool>>,
    pdf_printing: Rc<Cell<bool>>,
    user_zoom: Cell<f64>,
    /// The user muted the tab.
    muted: Cell<bool>,
    /// The connection security of the page last loaded.
    ssl: RefCell<Option<SslInfo>>,
    audio_channels: Arc<AtomicUsize>,
    closing: Rc<Cell<bool>>,
    close_started: Cell<bool>,
}

pub struct Engine {
    tabs: BTreeMap<i32, Tab>,
    events: Rc<RefCell<VecDeque<Event>>>,
    buffers: Rc<RefCell<Vec<Vec<u8>>>>,
    fatal: Rc<RefCell<Option<String>>>,
    downloads: Downloads,
    download_callbacks: Rc<RefCell<BTreeMap<u32, DownloadItemCallback>>>,
    paused_downloads: Rc<RefCell<BTreeSet<u32>>>,
    file_choosers: FileChoosers,
    save_downloads: SaveDownloads,
    prompts: Prompts,
    devtools_mail: Rc<RefCell<DevToolsMail>>,
    permissions: Rc<Permissions>,
    sound: AudioOutput,
    location: Option<LocationFix>,
    session_view: SessionViewConfig,
    applied_timezone_id: String,
    timezone_targets_dirty: bool,
    /// The location override has yet to be confirmed for every open tab.
    location_dirty: bool,
    /// When the next refresh of the tabs' overrides may run, after one went unanswered.
    overrides_retry_at: Option<Instant>,
    /// Child targets whose configuration went unanswered, configured again once a retry is due.
    deferred_subtargets: Vec<SubtargetEvent>,
    /// Overrides in a row each child target left unanswered.
    unanswered_strikes: BTreeMap<(i32, String), u8>,
    configuring_subtargets: bool,
    updating_timezone_owners: bool,
    last_timezone_check: Instant,
    next_devtools_id: Cell<i32>,
    #[cfg(target_os = "macos")]
    _loader: cef::library_loader::LibraryLoader,
}

pub fn allowed_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://") || url == "about:blank"
}

impl Engine {
    #[expect(
        clippy::too_many_arguments,
        reason = "takes each startup input the browser process needs once"
    )]
    pub fn new(
        main_args: &cef::MainArgs,
        sandbox_info: *mut u8,
        profile: &std::path::Path,
        persistent: bool,
        log_file: &std::path::Path,
        downloads: Downloads,
        save_downloads: SaveDownloads,
        permissions: Permissions,
        sound: AudioOutput,
        proxy: Option<Proxy>,
        pump: Arc<Pump>,
    ) -> anyhow::Result<Self> {
        #[cfg(target_os = "macos")]
        let loader = cef::library_loader::LibraryLoader::new(&std::env::current_exe()?, false);
        #[cfg(target_os = "macos")]
        anyhow::ensure!(loader.load(), "failed to load the bundled CEF framework");
        let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
        let ready = Rc::new(Cell::new(false));
        let mut app = BrowserApp::new(ProcessHandler::new(Rc::clone(&ready), pump), Rc::new(proxy));
        #[cfg(target_os = "linux")]
        let directory = std::env::current_exe()?
            .parent()
            .context("browser executable has no directory")?
            .to_path_buf();
        let settings = Settings {
            windowless_rendering_enabled: 1,
            external_message_pump: 1,
            command_line_args_disabled: 1,
            disable_signal_handlers: 1,
            root_cache_path: profile.to_string_lossy().as_ref().into(),
            cache_path: profile.join("cache").to_string_lossy().as_ref().into(),
            // A persistent profile keeps session cookies too, so a site stays signed in across server restarts as
            // it would across browser restarts with session restore.
            persist_session_cookies: i32::from(persistent),
            log_file: log_file.to_string_lossy().as_ref().into(),
            // UNTESTED: The Linux helper must preserve Chromium's renderer sandbox for untrusted pages.
            // Check an unprivileged X11 launch and child sandbox status when changing packaging.
            #[cfg(target_os = "linux")]
            browser_subprocess_path: directory
                .join("devolutions-browser-server-helper")
                .to_string_lossy()
                .as_ref()
                .into(),
            #[cfg(target_os = "linux")]
            resources_dir_path: directory.to_string_lossy().as_ref().into(),
            #[cfg(target_os = "linux")]
            locales_dir_path: directory.join("locales").to_string_lossy().as_ref().into(),
            ..Default::default()
        };
        anyhow::ensure!(
            initialize(Some(main_args), Some(&settings), Some(&mut app), sandbox_info) == 1,
            "CEF initialization failed"
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready.get() {
            if deadline <= Instant::now() {
                cef::shutdown();
                anyhow::bail!("CEF initialization timed out");
            }
            cef::do_message_loop_work();
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Err(error) = disable_scripted_printing() {
            cef::shutdown();
            return Err(error);
        }
        Ok(Self {
            tabs: BTreeMap::new(),
            events: Rc::new(RefCell::new(VecDeque::new())),
            buffers: Rc::new(RefCell::new(Vec::new())),
            fatal: Rc::new(RefCell::new(None)),
            downloads,
            download_callbacks: Rc::new(RefCell::new(BTreeMap::new())),
            paused_downloads: Rc::new(RefCell::new(BTreeSet::new())),
            file_choosers: FileChoosers::default(),
            prompts: Prompts::default(),
            save_downloads,
            devtools_mail: Rc::new(RefCell::new(DevToolsMail::default())),
            permissions: Rc::new(permissions),
            sound,
            location: None,
            session_view: SessionViewConfig::default(),
            applied_timezone_id: "UTC".to_owned(),
            timezone_targets_dirty: false,
            location_dirty: false,
            overrides_retry_at: None,
            deferred_subtargets: Vec::new(),
            unanswered_strikes: BTreeMap::new(),
            configuring_subtargets: false,
            updating_timezone_owners: false,
            last_timezone_check: Instant::now(),
            next_devtools_id: Cell::new(1),
            #[cfg(target_os = "macos")]
            _loader: loader,
        })
    }

    pub fn create(&mut self, tab: i32, url: &str, width: u16, height: u16, generation: u64) -> anyhow::Result<()> {
        anyhow::ensure!(allowed_url(url), "unsupported navigation URL");
        anyhow::ensure!(self.tabs.len() < 16, "too many browser instances awaiting closure");
        let size = Rc::new(Cell::new((width, height)));
        let generation = Rc::new(Cell::new(generation));
        let browser_downloads = Rc::new(RefCell::new(BTreeSet::new()));
        let geolocation_ready = Rc::new(Cell::new(false));
        let closing = Rc::new(Cell::new(false));
        let audio_channels = Arc::new(AtomicUsize::new(0));
        let bridge = Bridge {
            tab,
            size: Rc::clone(&size),
            generation: Rc::clone(&generation),
            painted: Rc::new(Cell::new(None)),
            events: Rc::clone(&self.events),
            buffers: Rc::clone(&self.buffers),
            fatal: Rc::clone(&self.fatal),
            downloads: self.downloads.clone(),
            download_callbacks: Rc::clone(&self.download_callbacks),
            paused_downloads: Rc::clone(&self.paused_downloads),
            browser_downloads: Rc::clone(&browser_downloads),
            geolocation_ready: Rc::clone(&geolocation_ready),
            closing: Rc::clone(&closing),
            permissions: Rc::clone(&self.permissions),
            sound: self.sound.clone(),
            audio_channels: Arc::clone(&audio_channels),
            file_choosers: self.file_choosers.clone(),
            save_downloads: self.save_downloads.clone(),
            prompts: self.prompts.clone(),
        };
        let window = WindowInfo {
            windowless_rendering_enabled: 1,
            ..Default::default()
        };
        let settings = BrowserSettings {
            windowless_frame_rate: 60,
            background_color: 0xFFFF_FFFF,
            ..Default::default()
        };
        let browser = browser_host_create_browser_sync(
            Some(&window),
            Some(&mut BrowserClient::new(Handlers::new(&bridge))),
            Some(&"about:blank".into()),
            Some(&settings),
            None,
            None,
        )
        .context("failed to create an offscreen browser")?;
        let host = browser.host().context("created browser has no CEF host")?;
        if !self.sound.is_enabled() {
            host.set_audio_muted(1);
        }
        let mut observer = DevToolsObserver::new(tab, Rc::clone(&self.devtools_mail));
        let Some(registration) = host.add_dev_tools_message_observer(Some(&mut observer)) else {
            closing.set(true);
            host.close_browser(1);
            anyhow::bail!("failed to register CEF DevTools message observer");
        };
        self.tabs.insert(
            tab,
            Tab {
                browser: browser.clone(),
                _devtools_observer: registration,
                session_parents: BTreeMap::new(),
                child_sessions: BTreeSet::new(),
                size,
                generation,
                browser_downloads,
                geolocation_ready,
                pdf_printing: Rc::new(Cell::new(false)),
                user_zoom: Cell::new(0.0),
                muted: Cell::new(false),
                ssl: RefCell::new(None),
                audio_channels,
                closing,
                close_started: Cell::new(false),
            },
        );
        // Confirm fail-closed geolocation (`POSITION_UNAVAILABLE`), timezone (`UTC` default), and zoom
        // overrides via DevTools observer completion before loading any requested document URL.
        if let Err(error) = self.confirm_new_tab_overrides(tab) {
            if let Some(entry) = self.tabs.get(&tab) {
                entry.geolocation_ready.set(false);
                entry.closing.set(true);
                entry.close_started.set(true);
            }
            host.close_browser(1);
            return Err(error);
        }
        if url != "about:blank"
            && let Some(frame) = browser.main_frame()
        {
            frame.load_url(Some(&url.into()));
        }
        Ok(())
    }

    pub fn browser(&self, tab: i32) -> Option<&Browser> {
        self.tabs.get(&tab).map(|tab| &tab.browser)
    }

    pub fn activate(&self, active: i32) {
        self.sound.set_active_tab(active);
        for (&id, tab) in &self.tabs {
            if let Some(host) = tab.browser.host() {
                if self.sound.is_enabled() {
                    host.set_audio_muted(i32::from(id != active || tab.muted.get()));
                }
                host.was_hidden(i32::from(id != active));
                host.set_focus(i32::from(id == active));
                if id == active {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
        }
    }

    pub fn resize(&self, width: u16, height: u16, generation: u64) {
        self.events
            .borrow_mut()
            .retain(|event| !matches!(event, Event::Popup { .. } | Event::HidePopup(_)));
        for tab in self.tabs.values() {
            tab.size.set((width, height));
            // UNTESTED: CEF paints must follow UI-thread resize order.
            // Paints have no native resize token; check rapid size cycling when updating CEF.
            tab.generation.set(generation);
            if let Some(host) = tab.browser.host() {
                host.was_resized();
                host.notify_screen_info_changed();
            }
        }
    }

    pub fn close(&self, tab: i32) -> anyhow::Result<()> {
        if let Some(tab) = self.tabs.get(&tab) {
            tab.geolocation_ready.set(false);
            if tab.closing.replace(true) {
                return Ok(());
            }
            let host = tab.browser.host().context("closed tab has no CEF host")?;
            host.set_focus(0);
            host.was_hidden(1);
            if tab.browser_downloads.borrow().is_empty() {
                tab.close_started.set(true);
                host.close_browser(1);
            } else {
                let frame = tab.browser.main_frame().context("closed tab has no CEF main frame")?;
                frame.load_url(Some(&"about:blank".into()));
            }
        }
        Ok(())
    }

    /// Answers file chooser `id` with `paths`, or with no file.
    pub fn finish_file_chooser(&self, id: u64, paths: Option<&[std::path::PathBuf]>) {
        let Some(callback) = self.file_choosers.callbacks.borrow_mut().remove(&id) else {
            return;
        };
        match paths {
            Some(paths) => {
                let mut list = CefStringList::new();
                for path in paths {
                    list.append(&path.to_string_lossy());
                }
                callback.cont(Some(&mut list));
            }
            None => callback.cancel(),
        }
    }

    /// Answers question `id`, which [`Event::Prompt`] asked.
    pub fn finish_prompt(&self, id: u64, answer: &crate::prompt::Answer) {
        use crate::prompt::Answer;

        let Some(prompt) = self.prompts.open.borrow_mut().remove(&id) else {
            return;
        };
        match prompt.callback {
            PromptCallback::Dialog { callback, default } => match answer {
                Answer::Allow(text) => {
                    let text = text.as_deref().unwrap_or(&default);
                    callback.cont(1, Some(&text.into()));
                }
                Answer::Credentials { .. } | Answer::Deny | Answer::Dismiss => callback.cont(0, None),
            },
            PromptCallback::Permission { callback, .. } => callback.cont(match answer {
                Answer::Allow(_) | Answer::Credentials { .. } => PermissionRequestResult::ACCEPT,
                Answer::Deny => PermissionRequestResult::DENY,
                Answer::Dismiss => PermissionRequestResult::DISMISS,
            }),
            PromptCallback::Auth { callback, key } => match answer {
                Answer::Credentials { username, password } => {
                    self.prompts.signed_in.borrow_mut().insert(key);
                    callback.cont(Some(&username.as_str().into()), Some(&password.as_str().into()));
                }
                Answer::Allow(_) | Answer::Deny | Answer::Dismiss => callback.cancel(),
            },
        }
    }

    /// Forgets question `id` without answering it, as its tab is gone.
    pub fn forget_prompt(&self, id: u64) {
        self.prompts.open.borrow_mut().remove(&id);
    }

    pub fn cancel_downloads(&self) {
        self.downloads.cancel_all();
    }

    /// Cancels download `id`, which goes to the client's download drive.
    pub fn cancel_download(&self, id: u32) {
        self.downloads.cancel(id);
    }

    /// The downloads that go to the client's download drive.
    pub fn listed_downloads(&self) -> Vec<crate::download::Listed> {
        self.downloads.listed()
    }

    /// Finds `text` in tab `tab`'s page: the next match of the previous search when `next`, else a new search.
    pub fn find(&self, tab: i32, text: &str, forward: bool, match_case: bool, next: bool) {
        tracing::debug!(tab, forward, match_case, next, "Finding in the page");
        if let Some(host) = self.tabs.get(&tab).and_then(|entry| entry.browser.host()) {
            host.find(
                Some(&text.into()),
                i32::from(forward),
                i32::from(match_case),
                i32::from(next),
            );
        }
    }

    /// Ends find in page in tab `tab`, clearing the selected match when `clear`.
    pub fn stop_finding(&self, tab: i32, clear: bool) {
        if let Some(host) = self.tabs.get(&tab).and_then(|entry| entry.browser.host()) {
            host.stop_finding(i32::from(clear));
        }
    }

    /// Moves tab `tab` `offset` entries through its history: back when negative, forward when positive.
    pub fn go_to_history(&mut self, tab: i32, offset: i32) -> anyhow::Result<()> {
        let id = self.send_cdp(tab, None, "Page.getNavigationHistory", "{}", true)?;
        let outcomes = self.wait_devtools_outcomes(&[(id, (tab, None))]);
        let reply = self.devtools_mail.borrow_mut().take_reply(id);
        anyhow::ensure!(outcomes? == [true], "CEF rejected Page.getNavigationHistory");
        let entry = history_entry_id(&reply.context("CEF sent no history")?, offset)?;
        let params = format!("{{\"entryId\":{entry}}}");
        let id = self.send_cdp_command(tab, None, "Page.navigateToHistoryEntry", &params)?;
        let outcomes = self.wait_devtools_outcomes(&[(id, (tab, None))])?;
        anyhow::ensure!(outcomes == [true], "CEF rejected Page.navigateToHistoryEntry");
        Ok(())
    }

    /// Tab `tab`'s history and the index of its current entry, or `None` when it has none yet.
    pub fn history(&self, tab: i32) -> Option<(usize, Vec<HistoryEntry>)> {
        let host = self.tabs.get(&tab)?.browser.host()?;
        let history = Rc::new(RefCell::new((None, Vec::new())));
        let mut visitor = HistoryVisitor::new(Rc::clone(&history));
        // CEF visits the entries before it returns, as the app runs on its UI thread.
        host.navigation_entries(Some(&mut visitor), 0);
        let (current, entries) = history.take();
        Some((current?, entries))
    }

    /// Whether downloads reach the client's download drive.
    pub fn downloads_available(&self) -> bool {
        self.downloads.available().is_ok()
    }

    /// Stops download `id`, which was going to the client's drives.
    /// Pauses or resumes download `id`, saved or to the client's download drive.
    pub fn pause_download(&self, id: u32, pause: bool) {
        if let Some(callback) = self.download_callbacks.borrow().get(&id) {
            if pause {
                callback.pause();
            } else {
                callback.resume();
            }
        }
    }

    /// Whether CEF reports download `id` paused.
    pub fn download_paused(&self, id: u32) -> bool {
        self.paused_downloads.borrow().contains(&id)
    }

    pub fn cancel_save_download(&self, id: u32) {
        if let Some(callback) = self.download_callbacks.borrow_mut().remove(&id) {
            callback.cancel();
        }
    }

    /// Takes an identifier for a file panel request no page opened.
    pub fn chooser_id(&self) -> u64 {
        let id = self.file_choosers.next.get().wrapping_add(1);
        self.file_choosers.next.set(id);
        id
    }

    pub fn print_to_pdf(&self, tab: i32, title: &str) -> anyhow::Result<()> {
        let entry = self.tabs.get(&tab).context("unknown browser tab")?;
        anyhow::ensure!(!entry.closing.get(), "browser tab is closing");
        anyhow::ensure!(!entry.pdf_printing.get(), "a PDF export is already in progress");
        let host = entry.browser.host().context("browser tab has no CEF host")?;
        let (download_id, path) = match self.downloads.begin_print(title) {
            Ok(started) => started,
            Err(error) => {
                self.downloads.notice(&error.to_string());
                return Err(error);
            }
        };
        entry.pdf_printing.set(true);
        entry.browser_downloads.borrow_mut().insert(download_id);
        let bridge = self.tab_bridge(tab, entry);
        let cef_path: CefString = path.to_string_lossy().as_ref().into();
        let mut callback = PdfDoneCallback::new(bridge, Rc::clone(&entry.pdf_printing), download_id, path);
        host.print_to_pdf(Some(&cef_path), Some(&pdf_settings()), Some(&mut callback));
        Ok(())
    }

    /// Prints tab `tab` to a PDF at `path` for a job on the client printer `device`, or to save on the client's drives
    /// when `None`; [`Event::PrinterPdf`] reports when the PDF is written.
    pub fn print_for_printer(
        &self,
        tab: i32,
        path: std::path::PathBuf,
        device: Option<u32>,
        title: String,
    ) -> anyhow::Result<()> {
        let entry = self.tabs.get(&tab).context("unknown browser tab")?;
        anyhow::ensure!(!entry.closing.get(), "browser tab is closing");
        anyhow::ensure!(!entry.pdf_printing.get(), "the page is already being printed");
        let host = entry.browser.host().context("browser tab has no CEF host")?;
        entry.pdf_printing.set(true);
        let bridge = self.tab_bridge(tab, entry);
        let cef_path: CefString = path.to_string_lossy().as_ref().into();
        let mut callback = PrinterPdfCallback::new(bridge, Rc::clone(&entry.pdf_printing), device, title, path);
        host.print_to_pdf(Some(&cef_path), Some(&pdf_settings()), Some(&mut callback));
        Ok(())
    }

    /// Asks the sign-ins CEF requested since the last turn, or refuses those of tabs that are gone.
    fn ask_sign_ins(&self) {
        let sign_ins = match self.prompts.sign_ins.lock() {
            Ok(mut sign_ins) => std::mem::take(&mut *sign_ins),
            Err(_) => return,
        };
        for sign_in in sign_ins {
            let Some(entry) = self.tabs.get(&sign_in.tab) else {
                sign_in.callback.cancel();
                continue;
            };
            // A proxy is named by its host and port, as the page's origin is not what asks.
            // UNTESTED: proxy sign-in; check a proxy answering 407 asks with the proxy flag and takes the answer.
            let origin = if sign_in.proxy {
                format!("http://{}:{}", sign_in.host, sign_in.port)
            } else {
                sign_in.page.clone()
            };
            let key = format!("{origin} {}", sign_in.realm);
            let failed = self.prompts.signed_in.borrow_mut().remove(&key);
            let kind = crate::prompt::Kind::HttpAuth {
                realm: sign_in.realm,
                scheme: sign_in.scheme,
                proxy: sign_in.proxy,
                failed,
                insecure: !sign_in.page.starts_with("https://"),
            };
            self.tab_bridge(sign_in.tab, entry).ask(
                origin,
                kind,
                PromptCallback::Auth {
                    callback: sign_in.callback,
                    key,
                },
            );
        }
    }

    /// A bridge for callbacks of tab `tab` that outlive its handlers' calls.
    fn tab_bridge(&self, tab: i32, entry: &Tab) -> Bridge {
        Bridge {
            tab,
            size: Rc::clone(&entry.size),
            generation: Rc::clone(&entry.generation),
            painted: Rc::new(Cell::new(None)),
            events: Rc::clone(&self.events),
            buffers: Rc::clone(&self.buffers),
            fatal: Rc::clone(&self.fatal),
            downloads: self.downloads.clone(),
            download_callbacks: Rc::clone(&self.download_callbacks),
            paused_downloads: Rc::clone(&self.paused_downloads),
            browser_downloads: Rc::clone(&entry.browser_downloads),
            geolocation_ready: Rc::clone(&entry.geolocation_ready),
            closing: Rc::clone(&entry.closing),
            permissions: Rc::clone(&self.permissions),
            sound: self.sound.clone(),
            audio_channels: Arc::clone(&entry.audio_channels),
            file_choosers: self.file_choosers.clone(),
            save_downloads: self.save_downloads.clone(),
            prompts: self.prompts.clone(),
        }
    }

    pub fn set_location(&mut self, location: Option<LocationFix>) -> anyhow::Result<()> {
        if self.location == location {
            return Ok(());
        }
        self.location = location;
        self.refresh_location()
    }

    pub fn set_session_view(&mut self, view: SessionViewConfig) -> anyhow::Result<()> {
        let tz_changed = self.session_view.timezone != view.timezone;
        self.session_view = view;
        if tz_changed {
            self.last_timezone_check = Instant::now();
        }
        if tz_changed {
            self.refresh_timezone()?;
        }
        for id in self.active_tab_ids() {
            self.apply_tab_zoom(id);
        }
        Ok(())
    }

    pub fn reset_session_overrides(&mut self) -> anyhow::Result<()> {
        self.location = None;
        self.session_view = SessionViewConfig::default();
        self.last_timezone_check = Instant::now();
        for entry in self.tabs.values() {
            entry.geolocation_ready.set(false);
        }
        self.refresh_location()?;
        self.refresh_timezone()?;
        for id in self.active_tab_ids() {
            self.apply_tab_zoom(id);
        }
        Ok(())
    }

    /// Sends the location override to every open tab again, retrying on a later poll when a tab does not answer.
    ///
    /// Each tab already holds a confirmed override, a fix the client sent earlier or none, and refuses location
    /// requests until the new one is confirmed, so a tab that does not answer in time, such as one whose
    /// cross-site navigation still waits for its response, keeps the session.
    fn refresh_location(&mut self) -> anyhow::Result<()> {
        let ids = self.active_tab_ids();
        self.location_dirty = !self.confirm_location_for_tabs(&ids)?;
        if self.location_dirty {
            self.retry_overrides_later("location");
        }
        Ok(())
    }

    /// Sends the timezone override to every target of the open tabs again, retrying on a later poll when a target
    /// does not answer.
    ///
    /// Each target already holds a confirmed override: a zone the client reported earlier, or UTC, never the host's,
    /// since the browser's processes run in UTC. A target that does not answer in time, such as a page whose
    /// cross-site navigation still waits for its response, keeps that zone until a later poll confirms the new one,
    /// and the session goes on.
    fn refresh_timezone(&mut self) -> anyhow::Result<()> {
        let ids = self.active_tab_ids();
        if !self.confirm_timezone_for_tabs(&ids)? {
            self.timezone_targets_dirty = true;
            self.retry_overrides_later("timezone");
        }
        Ok(())
    }

    fn retry_due(&self) -> bool {
        self.overrides_retry_at.is_none_or(|at| at <= Instant::now())
    }

    /// Counts a strike against each child target `error` names, forgetting a child that reaches
    /// [`MAX_UNANSWERED_STRIKES`] so that its commands resolve as gone from then on.
    fn count_unanswered(&mut self, error: &anyhow::Error) {
        let Some(unanswered) = error.downcast_ref::<DevToolsUnanswered>() else {
            return;
        };
        for (tab, session) in &unanswered.targets {
            let Some(sid) = session else {
                continue;
            };
            let strikes = self.unanswered_strikes.entry((*tab, sid.clone())).or_default();
            *strikes += 1;
            if *strikes < MAX_UNANSWERED_STRIKES {
                continue;
            }
            self.unanswered_strikes.remove(&(*tab, sid.clone()));
            if let Some(entry) = self.tabs.get_mut(tab) {
                tracing::warn!(tab, session = %sid, "Forgetting a CEF child target that stopped answering");
                remove_session_tree(&mut entry.session_parents, &mut entry.child_sessions, sid);
            }
        }
    }

    /// Queues the child targets whose configuration went unanswered to be configured again, skipping those that
    /// detached or were forgotten meanwhile.
    fn requeue_deferred_subtargets(&mut self) {
        let deferred = std::mem::take(&mut self.deferred_subtargets);
        let mut mail = self.devtools_mail.borrow_mut();
        for event in deferred {
            if let SubtargetEvent::Attached {
                tab, ref session_id, ..
            } = event
                && self
                    .tabs
                    .get(&tab)
                    .is_some_and(|entry| !entry.closing.get() && entry.session_parents.contains_key(session_id))
            {
                mail.subtargets.push_back(event);
            }
        }
    }

    fn retry_overrides_later(&mut self, overrides: &str) {
        tracing::warn!(
            overrides,
            "CEF did not confirm the override for every tab in time; retrying"
        );
        self.overrides_retry_at = Some(Instant::now() + OVERRIDE_RETRY_DELAY);
    }

    pub fn adjust_zoom(&self, tab: i32, delta: i8) {
        let Some(entry) = self.tabs.get(&tab) else {
            return;
        };
        let next = match delta {
            0 => 0.0,
            d => (entry.user_zoom.get() + f64::from(d) * 0.5).clamp(-5.0, 5.0),
        };
        entry.user_zoom.set(next);
        self.apply_tab_zoom(tab);
    }

    pub fn refresh_tab_zoom(&self, tab: i32) {
        self.apply_tab_zoom(tab);
    }

    /// Sets tab `tab`'s zoom to `percent`, or back to 100% when 0.
    pub fn set_zoom_percent(&self, tab: i32, percent: u32) {
        let Some(entry) = self.tabs.get(&tab) else {
            return;
        };
        entry.user_zoom.set(zoom_level(percent));
        self.apply_tab_zoom(tab);
    }

    /// Mutes or unmutes tab `tab` for the user; a tab in the background stays muted either way.
    pub fn set_muted(&self, tab: i32, muted: bool) {
        let Some(entry) = self.tabs.get(&tab) else {
            return;
        };
        entry.muted.set(muted);
        if let Some(host) = entry.browser.host().filter(|_| self.sound.is_enabled()) {
            host.set_audio_muted(i32::from(muted || tab != self.sound.active_tab()));
        }
    }

    /// Leaves fullscreen in tab `tab`'s page.
    pub fn exit_fullscreen(&self, tab: i32) {
        if let Some(host) = self.tabs.get(&tab).and_then(|entry| entry.browser.host()) {
            host.exit_fullscreen(1);
        }
    }

    /// Carries out edit command `edit` in tab `tab`'s focused frame, as the page's context menu would.
    pub fn edit(&self, tab: i32, edit: Edit) {
        let Some(frame) = self
            .tabs
            .get(&tab)
            .and_then(|entry| entry.browser.focused_frame().or_else(|| entry.browser.main_frame()))
        else {
            return;
        };
        match edit {
            Edit::Undo => frame.undo(),
            Edit::Redo => frame.redo(),
            Edit::Cut => frame.cut(),
            Edit::Copy => frame.copy(),
            Edit::Paste => frame.paste(),
            Edit::PastePlain => frame.paste_and_match_style(),
            Edit::SelectAll => frame.select_all(),
            Edit::Delete => frame.del(),
        }
    }

    /// What tab `tab` shows beside its page: zoom, sound and connection security.
    pub fn tab_info(&self, tab: i32) -> TabInfo {
        let Some(entry) = self.tabs.get(&tab) else {
            return TabInfo::default();
        };
        TabInfo {
            zoom_percent: zoom_percent(entry.user_zoom.get()),
            audible: self.audible(entry),
            muted: entry.muted.get(),
            ssl: entry.ssl.borrow().clone(),
        }
    }

    /// Reads again the connection security of tab `tab`'s page, as it loaded or moved.
    pub fn refresh_security(&self, tab: i32) {
        let Some(entry) = self.tabs.get(&tab) else {
            return;
        };
        let ssl = entry
            .browser
            .host()
            .and_then(|host| host.visible_navigation_entry())
            .filter(|entry| entry.is_valid() != 0)
            .and_then(|entry| entry.sslstatus());
        let security = ssl.map(|ssl| SslInfo {
            secure: ssl.is_secure_connection() != 0,
            cert_errors: ssl.cert_status().get_raw() & cert_errors() != 0,
            mixed_content: ssl.content_status() != SslContentStatus::NORMAL_CONTENT,
            subject: ssl
                .x509_certificate()
                .and_then(|cert| cert.subject())
                .map(|subject| CefString::from(&subject.display_name()).to_string())
                .unwrap_or_default(),
            issuer: ssl
                .x509_certificate()
                .and_then(|cert| cert.issuer())
                .map(|issuer| CefString::from(&issuer.display_name()).to_string())
                .unwrap_or_default(),
        });
        *entry.ssl.borrow_mut() = security;
    }

    fn audible(&self, entry: &Tab) -> bool {
        self.sound.is_enabled() && entry.audio_channels.load(Ordering::Acquire) != 0
    }

    fn active_tab_ids(&self) -> Vec<i32> {
        self.tabs
            .iter()
            .filter_map(|(&id, entry)| (!entry.closing.get()).then_some(id))
            .collect()
    }

    fn confirm_new_tab_overrides(&mut self, tab: i32) -> anyhow::Result<()> {
        self.confirm_auto_attach(tab, None)?;
        // A new tab has no override yet, so it must answer.
        anyhow::ensure!(
            self.confirm_location_for_tabs(&[tab])?,
            "CEF did not confirm the new tab's location override"
        );
        anyhow::ensure!(
            self.confirm_timezone_for_tabs(&[tab])?,
            "CEF did not confirm the new tab's timezone override"
        );
        self.apply_tab_zoom(tab);
        Ok(())
    }

    fn confirm_auto_attach(&mut self, tab: i32, session_id: Option<&str>) -> anyhow::Result<()> {
        let id = self.send_cdp_command(
            tab,
            session_id,
            "Target.setAutoAttach",
            "{\"autoAttach\":true,\"waitForDebuggerOnStart\":true,\"flatten\":true}",
        )?;
        let outcomes = self.wait_devtools_outcomes(&[(id, (tab, session_id.map(ToOwned::to_owned)))])?;
        anyhow::ensure!(outcomes == [true], "CEF rejected Target.setAutoAttach");
        Ok(())
    }

    fn next_message_id(&self) -> i32 {
        let id = self.next_devtools_id.get();
        self.next_devtools_id.set(id.wrapping_add(1).max(1));
        id
    }

    fn send_cdp_command(
        &self,
        tab: i32,
        session_id: Option<&str>,
        method: &str,
        params_json: &str,
    ) -> anyhow::Result<i32> {
        self.send_cdp(tab, session_id, method, params_json, false)
    }

    /// Sends a DevTools command, keeping its whole reply for [`DevToolsMail::take_reply`] when `want_reply`.
    fn send_cdp(
        &self,
        tab: i32,
        session_id: Option<&str>,
        method: &str,
        params_json: &str,
        want_reply: bool,
    ) -> anyhow::Result<i32> {
        let entry = self.tabs.get(&tab).context("unknown browser tab")?;
        let host = entry.browser.host().context("browser tab has no CEF host")?;
        let id = self.next_message_id();
        let payload = match session_id {
            Some(sid) => {
                format!("{{\"id\":{id},\"sessionId\":\"{sid}\",\"method\":\"{method}\",\"params\":{params_json}}}")
            }
            None => format!("{{\"id\":{id},\"method\":\"{method}\",\"params\":{params_json}}}"),
        };
        tracing::debug!(
            id,
            tab,
            session = session_id.unwrap_or("page"),
            method,
            "Sending DevTools command"
        );
        {
            let mut mail = self.devtools_mail.borrow_mut();
            mail.expect_id(id);
            // CEF may answer before it returns.
            if want_reply {
                mail.want_reply(id);
            }
        }
        if host.send_dev_tools_message(Some(payload.as_bytes())) == 0 {
            let mut mail = self.devtools_mail.borrow_mut();
            mail.release_ids(&[id]);
            mail.take_reply(id);
            anyhow::bail!("failed to send DevTools command {method}");
        }
        Ok(id)
    }

    /// Overrides the location of `tabs` and returns whether every tab confirmed it; a tab that does not answer in time
    /// keeps refusing location requests.
    fn confirm_location_for_tabs(&mut self, tabs: &[i32]) -> anyhow::Result<bool> {
        let mut submitted = Vec::with_capacity(tabs.len());
        for &tab in tabs {
            let Some(entry) = self.tabs.get(&tab) else {
                continue;
            };
            entry.geolocation_ready.set(false);
            if entry.closing.get() {
                continue;
            }
            let params_json = match self.location {
                Some(fix) => {
                    let accuracy = fix.horizontal_accuracy.unwrap_or(25.0).max(1.0);
                    let mut fields = format!(
                        "\"latitude\":{},\"longitude\":{},\"accuracy\":{},\"altitude\":{}",
                        fix.latitude, fix.longitude, accuracy, fix.altitude
                    );
                    if let Some(speed) = fix.speed {
                        fields.push_str(&format!(",\"speed\":{speed}"));
                    }
                    if let Some(heading) = fix.heading {
                        fields.push_str(&format!(",\"heading\":{heading}"));
                    }
                    format!("{{{fields}}}")
                }
                // Empty params instruct Chromium's DevTools emulation to report POSITION_UNAVAILABLE,
                // keeping host OS location providers unreachable whenever no client fix is active.
                None => "{}".to_owned(),
            };
            let assigned = self.send_cdp_command(tab, None, "Emulation.setGeolocationOverride", &params_json)?;
            submitted.push((assigned, (tab, None)));
        }
        let outcomes = match self.wait_devtools_outcomes(&submitted) {
            Err(error) if error.is::<DevToolsUnanswered>() => {
                tracing::warn!(%error, "Location override unconfirmed");
                self.count_unanswered(&error);
                return Ok(false);
            }
            outcomes => outcomes?,
        };
        anyhow::ensure!(
            outcomes.iter().all(|&ok| ok),
            "CEF rejected Emulation.setGeolocationOverride"
        );
        for (_, (tab, _)) in submitted {
            if let Some(entry) = self.tabs.get(&tab)
                && !entry.closing.get()
            {
                entry.geolocation_ready.set(true);
            }
        }
        Ok(true)
    }

    fn desired_timezone_id(&self) -> String {
        self.session_view
            .timezone
            .as_ref()
            .and_then(timezone_id_from_rdp)
            .filter(|id| is_safe_timezone_id(id))
            .unwrap_or_else(|| "UTC".to_owned())
    }

    /// Overrides the timezone of every target of `tabs` and returns whether all confirmed it; a target that does not
    /// answer in time keeps the zone it had.
    fn confirm_timezone_for_tabs(&mut self, tabs: &[i32]) -> anyhow::Result<bool> {
        let desired = self.desired_timezone_id();
        // Record `applied_timezone_id` up front so any child target attaching while responses are
        // in flight receives the new timezone rather than a stale value.
        self.applied_timezone_id.clone_from(&desired);
        if tabs.is_empty() {
            self.timezone_targets_dirty = false;
            return Ok(true);
        }
        // `desired` comes exclusively from our closed set of verified ICU zone IDs (`UTC`,
        // `GMT±HH:MM`, or invariant ICU zones), and updates directly in-place without ever
        // clearing to `""`.
        match self.apply_timezone_in_place(tabs, &desired)? {
            TimezoneOutcome::Confirmed => Ok(true),
            TimezoneOutcome::Unanswered => Ok(false),
            TimezoneOutcome::Rejected => anyhow::bail!("CEF rejected timezone override {desired}"),
        }
    }

    fn apply_timezone_in_place(&mut self, tabs: &[i32], timezone_id: &str) -> anyhow::Result<TimezoneOutcome> {
        for _ in 0..8 {
            self.timezone_targets_dirty = false;
            let mut targets = Vec::new();
            for &tab in tabs {
                let Some(entry) = self.tabs.get(&tab) else {
                    continue;
                };
                if entry.closing.get() {
                    continue;
                }
                targets.push((tab, None));
                for sid in &entry.child_sessions {
                    targets.push((tab, Some(sid.clone())));
                }
            }
            if !targets.is_empty() {
                // Update existing renderer owners BEFORE configuring newly queued paused children so
                // a same-process worker/OOPIF never contends with a stale owner override.
                self.updating_timezone_owners = true;
                let owner_res = (|| -> anyhow::Result<TimezoneOutcome> {
                    let failed = self.submit_and_collect_failed_timezone(&targets, timezone_id)?;
                    if !failed.is_empty() {
                        let retry_failed = self.submit_and_collect_failed_timezone(&failed, timezone_id)?;
                        if !retry_failed.is_empty() {
                            return Ok(TimezoneOutcome::Rejected);
                        }
                    }
                    Ok(TimezoneOutcome::Confirmed)
                })();
                self.updating_timezone_owners = false;
                match owner_res {
                    Ok(TimezoneOutcome::Confirmed) => {}
                    // Every owner confirmed an override when it attached, so one that is late keeps that zone.
                    Err(error) if error.is::<DevToolsUnanswered>() => {
                        tracing::warn!(%error, "Timezone override unconfirmed");
                        self.count_unanswered(&error);
                        return Ok(TimezoneOutcome::Unanswered);
                    }
                    outcome => return outcome,
                }
            }
            self.process_subtarget_events()?;
            if !self.timezone_targets_dirty && self.devtools_mail.borrow().subtargets.is_empty() {
                return Ok(TimezoneOutcome::Confirmed);
            }
        }
        anyhow::bail!("CEF subtarget timezone overrides did not converge")
    }

    fn submit_and_collect_failed_timezone(
        &mut self,
        targets: &[(i32, Option<String>)],
        timezone_id: &str,
    ) -> anyhow::Result<Vec<(i32, Option<String>)>> {
        let params_json = format!("{{\"timezoneId\":\"{timezone_id}\"}}");
        let mut pending = Vec::with_capacity(targets.len());
        for (tab, session) in targets {
            let Some(entry) = self.tabs.get(tab) else {
                continue;
            };
            if entry.closing.get() {
                continue;
            }
            if let Some(sid) = session
                && !entry.child_sessions.contains(sid)
            {
                continue;
            }
            let id = self.send_cdp_command(*tab, session.as_deref(), "Emulation.setTimezoneOverride", &params_json)?;
            pending.push((id, (*tab, session.clone())));
        }
        let outcomes = self.wait_devtools_outcomes(&pending)?;
        let mut failed = Vec::new();
        for ((_, target), ok) in pending.into_iter().zip(outcomes) {
            if !ok {
                failed.push(target);
            }
        }
        Ok(failed)
    }

    /// Sends a paused worker its timezone override and resumes it, then waits for both answers. Returns the worker
    /// as failed if it rejected the override.
    ///
    /// CDP delivers a session's commands in order, so the override reaches the worker ahead of the resume. Every
    /// browser process runs in UTC, so even a worker that ran before its override would see UTC, never the host's
    /// zone.
    fn override_timezone_and_resume(
        &mut self,
        tab: i32,
        session_id: &str,
        timezone_id: &str,
    ) -> anyhow::Result<Vec<(i32, Option<String>)>> {
        let target = (tab, Some(session_id.to_owned()));
        let params_json = format!("{{\"timezoneId\":\"{timezone_id}\"}}");
        let override_id =
            self.send_cdp_command(tab, Some(session_id), "Emulation.setTimezoneOverride", &params_json)?;
        let resume_id = self.send_cdp_command(tab, Some(session_id), "Runtime.runIfWaitingForDebugger", "{}")?;
        let outcomes = self.wait_devtools_outcomes(&[(override_id, target.clone()), (resume_id, target.clone())])?;
        anyhow::ensure!(outcomes[1], "CEF failed to resume child worker");
        Ok(if outcomes[0] { Vec::new() } else { vec![target] })
    }

    fn drain_detached_subtargets(&mut self) {
        let mut dirty = false;
        let tabs = &mut self.tabs;
        self.devtools_mail.borrow_mut().drain_detachments(|tab, session_id| {
            if let Some(entry) = tabs.get_mut(&tab) {
                dirty |= remove_session_tree(&mut entry.session_parents, &mut entry.child_sessions, session_id);
            }
        });
        self.timezone_targets_dirty |= dirty;
    }

    fn is_subtarget_gone(&self, tab: i32, session_id: Option<&str>) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        self.tabs
            .get(&tab)
            .is_none_or(|entry| entry.closing.get() || !entry.session_parents.contains_key(sid))
    }

    /// Sets a newly attached child target's auto-attach and timezone override, then resumes it if it waits for the
    /// debugger.
    fn configure_subtarget(
        &mut self,
        tab: i32,
        session_id: &str,
        target_type: &str,
        waiting_for_debugger: bool,
    ) -> anyhow::Result<()> {
        let supports_emulation = matches!(
            target_type,
            "page" | "iframe" | "webview" | "worker" | "shared_worker" | "service_worker"
        );
        // A paused worker, such as a page's service worker, answers commands only once it runs, so
        // it is resumed together with its override instead of after the override's answer.
        let paused_worker =
            waiting_for_debugger && matches!(target_type, "worker" | "shared_worker" | "service_worker");
        let mut resumed = false;
        if supports_emulation {
            self.confirm_auto_attach(tab, Some(session_id))?;
            if !self.is_subtarget_gone(tab, Some(session_id)) {
                let tz = self.applied_timezone_id.clone();
                let single = [(tab, Some(session_id.to_owned()))];
                let failed = if paused_worker {
                    resumed = true;
                    self.override_timezone_and_resume(tab, session_id, &tz)?
                } else {
                    self.submit_and_collect_failed_timezone(&single, &tz)?
                };
                if !failed.is_empty() && !self.is_subtarget_gone(tab, Some(session_id)) {
                    // Ensure any existing owner across active tabs has updated to `tz`,
                    // then retry the paused child target before failing closed.
                    let mut all_targets = Vec::new();
                    for (&id, entry) in &self.tabs {
                        if !entry.closing.get() {
                            all_targets.push((id, None));
                            for sid in &entry.child_sessions {
                                all_targets.push((id, Some(sid.clone())));
                            }
                        }
                    }
                    let _ = self.submit_and_collect_failed_timezone(&all_targets, &tz)?;
                    let retry = self.submit_and_collect_failed_timezone(&single, &tz)?;
                    anyhow::ensure!(
                        retry.is_empty(),
                        "CEF rejected child target Emulation.setTimezoneOverride"
                    );
                }
            }
        }
        if waiting_for_debugger && !resumed && !self.is_subtarget_gone(tab, Some(session_id)) {
            let resume_id = self.send_cdp_command(tab, Some(session_id), "Runtime.runIfWaitingForDebugger", "{}")?;
            let outcomes = self.wait_devtools_outcomes(&[(resume_id, (tab, Some(session_id.to_owned())))])?;
            anyhow::ensure!(
                outcomes == [true],
                "CEF failed to resume child target after override confirmation"
            );
        }
        Ok(())
    }

    fn process_subtarget_events(&mut self) -> anyhow::Result<()> {
        if self.configuring_subtargets || self.updating_timezone_owners {
            self.drain_detached_subtargets();
            return Ok(());
        }
        self.configuring_subtargets = true;
        let result = (|| -> anyhow::Result<()> {
            loop {
                // Always fold queued detachments first so an `[Attached(S), Detached(S)]` pair
                // cancels out before any command is ever sent to the dead session `S`.
                self.drain_detached_subtargets();
                let next = self.devtools_mail.borrow_mut().subtargets.pop_front();
                let Some(event) = next else {
                    break;
                };
                if let SubtargetEvent::Attached {
                    tab,
                    parent_session_id,
                    session_id,
                    target_type,
                    waiting_for_debugger,
                } = event
                {
                    tracing::debug!(
                        tab,
                        %session_id,
                        target_type,
                        waiting_for_debugger,
                        "CEF child target attached"
                    );
                    let supports_emulation = matches!(
                        target_type.as_str(),
                        "page" | "iframe" | "webview" | "worker" | "shared_worker" | "service_worker"
                    );
                    {
                        let Some(entry) = self.tabs.get_mut(&tab) else {
                            continue;
                        };
                        if entry.closing.get() {
                            continue;
                        }
                        if let Some(ref parent) = parent_session_id
                            && !entry.session_parents.contains_key(parent)
                        {
                            // Parent session already detached before its child's attach was popped.
                            continue;
                        }
                        entry
                            .session_parents
                            .insert(session_id.clone(), parent_session_id.clone());
                        if supports_emulation {
                            entry.child_sessions.insert(session_id.clone());
                            self.timezone_targets_dirty = true;
                        }
                    }
                    match self.configure_subtarget(tab, &session_id, &target_type, waiting_for_debugger) {
                        Ok(()) => {
                            self.unanswered_strikes.remove(&(tab, session_id));
                        }
                        // A paused child stays paused, so it runs nothing before its override; one already running
                        // has the browser processes' UTC. Either way it is configured again once a retry is due.
                        // UNTESTED: a child target that leaves its configuration unanswered keeps the session and
                        // is configured again, or forgotten after `MAX_UNANSWERED_STRIKES`.
                        Err(error) if error.is::<DevToolsUnanswered>() => {
                            tracing::warn!(%error, tab, %session_id, "CEF child target configuration unconfirmed");
                            self.count_unanswered(&error);
                            self.deferred_subtargets.push(SubtargetEvent::Attached {
                                tab,
                                parent_session_id,
                                session_id,
                                target_type,
                                waiting_for_debugger,
                            });
                            self.retry_overrides_later("child target");
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            Ok(())
        })();
        self.configuring_subtargets = false;
        result
    }

    fn wait_devtools_outcomes(&mut self, pending: &[(i32, (i32, Option<String>))]) -> anyhow::Result<Vec<bool>> {
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        struct CleanupGuard {
            mail: Rc<RefCell<DevToolsMail>>,
            ids: Vec<i32>,
        }
        impl Drop for CleanupGuard {
            fn drop(&mut self) {
                self.mail.borrow_mut().release_ids(&self.ids);
            }
        }
        let ids: Vec<i32> = pending.iter().map(|&(id, _)| id).collect();
        let _guard = CleanupGuard {
            mail: Rc::clone(&self.devtools_mail),
            ids,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut resolved: BTreeMap<i32, bool> = BTreeMap::new();
        loop {
            self.process_subtarget_events()?;
            for &(id, (tab, ref sid)) in pending {
                if resolved.contains_key(&id) {
                    continue;
                }
                let gone = self.is_subtarget_gone(tab, sid.as_deref());
                if let Some(ok) = self.devtools_mail.borrow_mut().resolve_single(id, gone) {
                    resolved.insert(id, ok);
                }
            }
            if resolved.len() == pending.len() {
                return Ok(pending.iter().map(|(id, _)| resolved[id]).collect());
            }
            if Instant::now() >= deadline {
                let unanswered: Vec<_> = pending.iter().filter(|(id, _)| !resolved.contains_key(id)).collect();
                let mut targets: Vec<(i32, Option<String>)> =
                    unanswered.iter().map(|(_, target)| target.clone()).collect();
                targets.dedup();
                return Err(DevToolsUnanswered {
                    commands: unanswered
                        .iter()
                        .map(|(id, (tab, sid))| format!("{id}@{tab}/{}", sid.as_deref().unwrap_or("page")))
                        .collect(),
                    targets,
                }
                .into());
            }
            cef::do_message_loop_work();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn apply_tab_zoom(&self, tab: i32) {
        let Some(entry) = self.tabs.get(&tab) else {
            return;
        };
        let Some(host) = entry.browser.host() else {
            return;
        };
        let combined = (self.session_view.base_zoom + entry.user_zoom.get()).clamp(-6.0, 8.0);
        if (host.zoom_level() - combined).abs() > 1e-4 {
            host.set_zoom_level(combined);
        }
    }

    pub fn download_status(&self) -> String {
        self.downloads.status()
    }

    /// The CEF identifier of tab `tab`'s browser.
    pub fn browser_id(&self, tab: i32) -> Option<i32> {
        self.tabs.get(&tab).map(|entry| entry.browser.identifier())
    }

    /// Hands back a paint event's pixel buffer for the next paint to reuse.
    pub fn recycle(&self, buffer: Vec<u8>) {
        let mut buffers = self.buffers.borrow_mut();
        // One per queued paint is plenty: views and popups each keep at most one paint queued.
        if buffers.len() < 4 {
            buffers.push(buffer);
        }
    }

    pub fn poll(&mut self) -> anyhow::Result<Vec<Event>> {
        cef::do_message_loop_work();
        if !self.deferred_subtargets.is_empty() && self.retry_due() {
            self.requeue_deferred_subtargets();
        }
        self.process_subtarget_events()?;
        let cancelled = self
            .download_callbacks
            .borrow()
            .iter()
            .filter(|(id, _)| self.downloads.should_cancel(**id))
            .map(|(_, callback)| callback.clone())
            .collect::<Vec<_>>();
        for callback in cancelled {
            callback.cancel();
        }
        for tab in self.tabs.values() {
            // Release the downloads borrow before closing: CEF may call back into them.
            let idle = tab.closing.get() && !tab.close_started.get() && tab.browser_downloads.borrow().is_empty();
            if idle && let Some(host) = tab.browser.host() {
                tab.close_started.set(true);
                host.close_browser(1);
            }
        }
        if let Some(error) = self.fatal.borrow_mut().take() {
            anyhow::bail!("{error}");
        }
        self.ask_sign_ins();
        let events: Vec<_> = self.events.borrow_mut().drain(..).collect();
        for event in &events {
            if let Event::Closed(tab) = event
                && self.tabs.remove(tab).is_some()
            {
                self.timezone_targets_dirty = true;
            }
        }
        let dst_shifted =
            self.session_view.timezone.is_some() && self.last_timezone_check.elapsed() >= Duration::from_secs(1) && {
                self.last_timezone_check = Instant::now();
                self.desired_timezone_id() != self.applied_timezone_id
            };
        let retry_due = self.retry_due();
        if retry_due && self.location_dirty {
            self.refresh_location()?;
        }
        if retry_due && (self.timezone_targets_dirty || dst_shifted) {
            self.refresh_timezone()?;
        }
        Ok(events)
    }

    pub fn shutdown(mut self) -> anyhow::Result<()> {
        self.downloads.cancel_all();
        let callbacks = self.download_callbacks.borrow().values().cloned().collect::<Vec<_>>();
        for callback in callbacks {
            callback.cancel();
        }
        for tab in self.tabs.values() {
            tab.closing.set(true);
            if !tab.close_started.replace(true)
                && let Some(host) = tab.browser.host()
            {
                host.close_browser(1);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut failure = None;
        while !self.tabs.is_empty() {
            if deadline <= Instant::now() {
                // UNTESTED: A timed-out browser must keep CEF and its callbacks alive until process exit.
                // Force a browser-close timeout and check the library is not unloaded while helpers are alive.
                std::mem::forget(self);
                anyhow::bail!("CEF browser shutdown timed out");
            }
            if let Err(error) = self.poll() {
                tracing::error!(%error, "CEF failed while closing browsers");
                failure = Some(error);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.download_callbacks.borrow_mut().clear();
        cef::shutdown();
        failure.map_or(Ok(()), Err)
    }
}

fn is_safe_cdp_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// The id of the entry `offset` entries from the current one in a `Page.getNavigationHistory` reply.
fn history_entry_id(reply: &str, offset: i32) -> anyhow::Result<i64> {
    let reply: serde_json::Value = serde_json::from_str(reply).context("CEF sent an unreadable history")?;
    let history = &reply["result"];
    let current = history["currentIndex"]
        .as_i64()
        .context("CEF sent no current history entry")?;
    let index = current
        .checked_add(i64::from(offset))
        .and_then(|index| usize::try_from(index).ok())
        .context("the tab's history has no such entry")?;
    history["entries"]
        .get(index)
        .and_then(|entry| entry["id"].as_i64())
        .context("the tab's history has no such entry")
}

fn is_safe_timezone_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+' | b':'))
}

/// How pages print to PDF: with their backgrounds, on the page size their CSS asks for, else Chromium's default.
fn pdf_settings() -> PdfPrintSettings {
    PdfPrintSettings {
        print_background: 1,
        prefer_css_page_size: 1,
        ..Default::default()
    }
}

fn disable_scripted_printing() -> anyhow::Result<()> {
    let context = request_context_get_global_context().context("global CEF request context is unavailable")?;
    let mut disabled = value_create().context("failed to allocate CEF preference value")?;
    anyhow::ensure!(
        disabled.set_bool(0) == 1,
        "failed to initialize printing.enabled preference"
    );
    let mut error = CefString::from("");
    anyhow::ensure!(
        context.set_preference(Some(&"printing.enabled".into()), Some(&mut disabled), Some(&mut error)) == 1,
        "failed to disable scripted printing: {error}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: CEF zoom levels are powers of 1.2, so level 1 is 120% and level -1 about 83%; Chromium's 110% step is
    // level 0.5 rounded
    // mutant: a linear mapping, or a percent of 0 not resetting
    #[test]
    fn zoom_levels_and_percents_convert_both_ways() {
        assert_eq!(zoom_percent(0.0), 100);
        assert_eq!(zoom_percent(1.0), 120);
        assert_eq!(zoom_percent(-1.0), 83);
        assert_eq!(zoom_percent(0.5), 110);
        assert!(zoom_level(0).abs() < 1e-9);
        assert!((zoom_level(144) - 2.0).abs() < 1e-9);
        assert_eq!(zoom_percent(zoom_level(150)), 150);
        assert_eq!(zoom_percent(zoom_level(5000)), zoom_percent(5.0), "clamped");
    }

    // oracle: CDP Page.getNavigationHistory returns { currentIndex, entries: [{ id, ... }] } oldest first, and
    // Page.navigateToHistoryEntry takes the id of the entry to go to
    // mutant: the offset counted from the first entry rather than the current one, or an index past either end
    // wrapping onto an entry
    #[test]
    fn history_moves_pick_the_entry_that_many_steps_from_the_current_one() {
        let reply = r#"{"id":4,"result":{"currentIndex":2,"entries":[{"id":10},{"id":11},{"id":12},{"id":13}]}}"#;
        assert_eq!(history_entry_id(reply, -2).unwrap(), 10);
        assert_eq!(history_entry_id(reply, 1).unwrap(), 13);
        assert!(history_entry_id(reply, -3).is_err(), "before the first entry");
        assert!(history_entry_id(reply, 2).is_err(), "after the last entry");
        assert!(history_entry_id(r#"{"id":4,"error":{"code":-32000}}"#, -1).is_err());
    }

    // oracle: the browser's media policy, which never exposes host devices: a request asks the user only when every
    // permission in it is one the browser can grant without the host
    // mutant: asking for a request that includes a host-backed permission, or for location before it is redirected
    #[test]
    fn only_permissions_free_of_the_host_are_put_to_the_user() {
        use crate::prompt::Permission;
        use cef::sys::cef_permission_request_types_t as Types;

        let notifications = Types::CEF_PERMISSION_TYPE_NOTIFICATIONS as u32;
        let geolocation = Types::CEF_PERMISSION_TYPE_GEOLOCATION as u32;
        let window_management = Types::CEF_PERMISSION_TYPE_WINDOW_MANAGEMENT as u32;
        assert_eq!(
            askable_permissions(notifications, false),
            Some(vec![Permission::Notifications])
        );
        assert_eq!(
            askable_permissions(notifications | geolocation, true),
            Some(vec![Permission::Location, Permission::Notifications])
        );
        assert_eq!(askable_permissions(geolocation, false), None);
        assert_eq!(askable_permissions(notifications | window_management, true), None);
        assert_eq!(askable_permissions(0, true), None);
    }

    // oracle: HTML origin serialization, scheme "://" host [":" port]
    // mutant: a path or query kept in the origin
    #[test]
    fn origins_drop_the_path() {
        assert_eq!(
            origin_of("http://localhost:8080/prompts.html?x#y"),
            "http://localhost:8080"
        );
        assert_eq!(origin_of("https://example.com"), "https://example.com");
    }

    // oracle: CDP Target.attachedToTarget/detachedFromTarget ordering; mutant sending commands to
    // `[Attached, Detached]` churn, leaking orphaned `results` entries, or failing when a detached
    // target's `-32001` error arrives alongside detachment.
    #[test]
    fn devtools_mail_cancels_queued_attach_drops_untracked_replies_and_ignores_detached_error() {
        let mut mail = DevToolsMail::default();
        mail.subtargets.push_back(SubtargetEvent::Attached {
            tab: 1,
            parent_session_id: None,
            session_id: "s-ephemeral".to_owned(),
            target_type: "iframe".to_owned(),
            waiting_for_debugger: true,
        });
        mail.subtargets.push_back(SubtargetEvent::Attached {
            tab: 1,
            parent_session_id: Some("s-ephemeral".to_owned()),
            session_id: "s-ephemeral-worker".to_owned(),
            target_type: "worker".to_owned(),
            waiting_for_debugger: true,
        });
        mail.subtargets.push_back(SubtargetEvent::Attached {
            tab: 1,
            parent_session_id: None,
            session_id: "s-live".to_owned(),
            target_type: "worker".to_owned(),
            waiting_for_debugger: true,
        });
        mail.subtargets.push_back(SubtargetEvent::Detached {
            tab: 1,
            session_id: "s-ephemeral".to_owned(),
        });

        let mut detached = Vec::new();
        mail.drain_detachments(|tab, sid| detached.push((tab, sid.to_owned())));
        assert_eq!(
            detached,
            vec![(1, "s-ephemeral".to_owned()), (1, "s-ephemeral-worker".to_owned())]
        );
        assert_eq!(
            mail.subtargets.iter().collect::<Vec<_>>(),
            vec![&SubtargetEvent::Attached {
                tab: 1,
                parent_session_id: None,
                session_id: "s-live".to_owned(),
                target_type: "worker".to_owned(),
                waiting_for_debugger: true,
            }]
        );

        // Active parent teardown without a separate child `Detached` notification must also
        // cascade-remove tracked descendants so their `-32001` replies resolve immediately.
        let mut parents = BTreeMap::from([
            ("s-oopif".to_owned(), None),
            ("s-nested-worker".to_owned(), Some("s-oopif".to_owned())),
            ("s-grandchild".to_owned(), Some("s-nested-worker".to_owned())),
        ]);
        let mut children = BTreeSet::from([
            "s-oopif".to_owned(),
            "s-nested-worker".to_owned(),
            "s-grandchild".to_owned(),
        ]);
        mail.expect_id(5);
        mail.record_response(5, CdpReply::SessionNotFound);
        assert_eq!(mail.resolve_single(5, !parents.contains_key("s-grandchild")), None);
        assert!(remove_session_tree(&mut parents, &mut children, "s-oopif"));
        assert!(parents.is_empty());
        assert!(children.is_empty());
        assert_eq!(
            mail.resolve_single(5, !parents.contains_key("s-grandchild")),
            Some(true)
        );

        // Untracked/late replies must be discarded instead of accumulating in `results`.
        mail.record_response(99, CdpReply::Rejected);
        assert!(mail.results.is_empty());

        // `-32001` (`SessionNotFound`) stays pending across multiple pumps until `Detached`
        // arrives, then resolves as cancelled (`true`) once `target_gone` flips true.
        mail.expect_id(7);
        mail.record_response(7, CdpReply::SessionNotFound);
        assert_eq!(mail.resolve_single(7, false), None);
        assert_eq!(mail.resolve_single(7, false), None);
        assert_eq!(mail.resolve_single(7, true), Some(true));
        assert!(mail.results.is_empty());
        assert!(mail.expected.is_empty());

        // A live target's non-detach error response (`Rejected`, e.g. `-32000`) immediately reports `false`.
        mail.expect_id(8);
        mail.record_response(8, CdpReply::Rejected);
        assert_eq!(mail.resolve_single(8, false), Some(false));
    }
}
