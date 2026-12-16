//! The browser chrome: the tab strip, the toolbar and the bottom bar, which shows downloads, passkeys to sign in
//! with or the client's printers to print on, or the file panel while a page's file chooser is open.
//!
//! They are a small Avalonia UI tree drawn in memory by rustolonia's Rust core (`rustolonia_core::offscreen`),
//! into the frame rows the chrome owns; web content never passes through here. The model pushes what the chrome
//! shows ([`BarState`], [`Chrome::set_download_status`], [`Chrome::set_passkeys`], [`Chrome::set_printers`]) and forwards pointer input; the
//! chrome reports what was clicked as [`Command`]s and draws only what changed, reporting those rectangles as damage.
//!
//! The UI tree lives in the thread's rustolonia arena, so a `Chrome` must stay on the thread that created it.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use rustolonia_core::Value;
pub use rustolonia_core::offscreen::PixelRect;
use rustolonia_core::offscreen::{OffscreenView, PointerButton};
use rustolonia_core::props::p;
use rustolonia_core::text;
use rustolonia_core::tree::{NodeId, with_ui};
use rustolonia_core::types::Kind;

use crate::files::{self, RowKind, View as FileView};
use crate::prompt::PromptChoice;
use rustolonia_core::value::Transform;

/// The tab strip and toolbar's height, in device-independent pixels.
pub const BAR_HEIGHT: f64 = 80.0;
/// The tab strip's height, in device-independent pixels.
pub const TAB_STRIP_HEIGHT: f64 = 40.0;
/// The bottom bar's height, in device-independent pixels.
pub const DOWNLOAD_BAR_HEIGHT: f64 = 36.0;
/// The file panel's height above its rows, in device-independent pixels.
pub const FILE_HEADER_HEIGHT: f64 = 82.0;
/// A file panel row's height, in device-independent pixels.
pub const FILE_ROW_HEIGHT: f64 = 28.0;
/// The most passkeys the bottom bar offers at once.
pub const PASSKEY_SLOTS: usize = 3;
/// The most printers the bottom bar offers at once.
pub const PRINTER_SLOTS: usize = 3;
/// The most tabs the strip shows.
pub const TAB_SLOTS: usize = 8;
/// Steps of the loading indicator's turn.
pub const SPINNER_STEPS: u32 = 24;

const LEFT_MARGIN: f64 = 8.0;
const NEW_TAB_WIDTH: f64 = 36.0;
const MAX_TAB_WIDTH: f64 = 240.0;
const MIN_TAB_WIDTH: f64 = 40.0;
/// Below this width an inactive tab hides its close button, as the title needs the room.
const CLOSE_BUTTON_MIN_TAB_WIDTH: f64 = 76.0;

/// What a click on the chrome asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Activate(usize),
    Close(usize),
    NewTab,
    Back,
    Forward,
    Reload,
    Stop,
    CancelDownloads,
    /// Sign in with the offered passkey at this index.
    SignIn(usize),
    DismissPasskeys,
    /// Print the page on the offered printer at this index.
    PrintOn(usize),
    /// Save the page as a PDF download instead of printing it.
    SavePdf,
    DismissPrint,
    /// Close how the latest save to the client went.
    DismissSave,
    /// Answer the question the bottom bar shows with OK, Leave or Allow.
    PromptAllow,
    /// Answer the question the bottom bar shows with Cancel, Stay or Block.
    PromptDeny,
    /// Close the question the bottom bar shows without choosing.
    DismissPrompt,
    /// Open or pick the file panel row in this slot.
    FileRow(usize),
    FileUp,
    FileUpload,
    FileCancel,
    FilePageUp,
    FilePageDown,
}

/// Passkeys a page offers for sign-in, which the bottom bar shows instead of downloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyChoice {
    /// The site the passkeys sign in to.
    pub rp_id: String,
    /// A label for each passkey, such as its account name; the bar shows the first [`PASSKEY_SLOTS`].
    pub accounts: Vec<String>,
}

/// The client's printers offered for printing a page, which the bottom bar shows instead of downloads or passkeys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterChoice {
    /// The page's title.
    pub title: String,
    /// The printers' names; the bar shows the first [`PRINTER_SLOTS`].
    pub printers: Vec<String>,
    /// Whether the page can also be saved as a PDF download.
    pub save_pdf: bool,
}

/// What is under a point of the chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// A button: a tab, its close button, new tab, back, forward, reload or cancel.
    Button,
    /// The address field.
    Address,
    /// Chrome with nothing to click.
    Background,
}

/// A tab as the strip shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabState {
    pub title: String,
    pub loading: bool,
    pub active: bool,
}

/// What the tab strip and toolbar show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarState {
    pub tabs: Vec<TabState>,
    pub can_add_tab: bool,
    /// Back, forward and reload apply to an active tab.
    pub navigable: bool,
    /// The active tab is loading: reload becomes stop.
    pub loading: bool,
    pub address: String,
    pub focused: bool,
    /// The address selection as (anchor, caret), in characters.
    pub selection: (usize, usize),
    pub error: bool,
    pub secure: bool,
    /// The loading indicators' step, `0..SPINNER_STEPS`.
    pub spinner: u32,
}

struct TabNodes {
    button: NodeId,
    title: NodeId,
    icon: NodeId,
    spinner: NodeId,
    close: NodeId,
    separator: NodeId,
}

struct BarNodes {
    tabs: Vec<TabNodes>,
    new_tab: NodeId,
    back: NodeId,
    forward: NodeId,
    reload: NodeId,
    reload_icon: NodeId,
    stop_icon: NodeId,
    address_box: NodeId,
    address: NodeId,
    lock: NodeId,
    info: NodeId,
}

/// Where a pointer event goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Bar,
    Download,
}

struct FileRowNodes {
    button: NodeId,
    name: NodeId,
    detail: NodeId,
    drive: NodeId,
    folder: NodeId,
    file: NodeId,
}

struct FileNodes {
    title: NodeId,
    location: NodeId,
    status: NodeId,
    up: NodeId,
    upload: NodeId,
    action: NodeId,
    name_box: NodeId,
    name: NodeId,
    page_up: NodeId,
    page_down: NodeId,
    rows: Vec<FileRowNodes>,
}

struct PasskeyNodes {
    panel: NodeId,
    download_panel: NodeId,
    prompt: NodeId,
    buttons: Vec<(NodeId, NodeId)>,
}

struct PromptNodes {
    panel: NodeId,
    text: NodeId,
    allow_label: NodeId,
    deny: NodeId,
    deny_label: NodeId,
}

struct PrinterNodes {
    panel: NodeId,
    prompt: NodeId,
    save_pdf: NodeId,
    buttons: Vec<(NodeId, NodeId)>,
}

pub struct Chrome {
    scale: f64,
    width: u32,
    bar: OffscreenView,
    nodes: BarNodes,
    download: OffscreenView,
    download_status: NodeId,
    /// The download icon and **Cancel all**, which show only with a download status.
    download_extras: [NodeId; 2],
    print_status: (NodeId, NodeId),
    /// The save status's panel, its text and its close button.
    save_status: (NodeId, NodeId, NodeId),
    passkeys: PasskeyNodes,
    printers: PrinterNodes,
    prompt: PromptNodes,
    /// Which offers the bottom bar has: a question shows over the printers, and the printers over the passkeys.
    offering_passkeys: bool,
    offering_printers: bool,
    offering_prompt: bool,
    /// The file panel, which takes the bottom bar's place while it shows.
    files: OffscreenView,
    file_nodes: FileNodes,
    /// The rows the file panel has room for.
    file_rows: usize,
    /// What the file panel shows, while it shows.
    shown_files: Option<FileView>,
    commands: Rc<RefCell<Vec<Command>>>,
    /// What was last pushed to the bar, to skip unchanged updates.
    shown: Option<BarState>,
    /// The surface a pressed button went down on, which keeps the pointer until it is released.
    captured: Option<Surface>,
    /// The surface under the pointer.
    hovered: Option<Surface>,
}

impl Chrome {
    /// A chrome `width` device pixels wide at `scale`, drawing text in the system's UI font.
    pub fn new(width: u32, scale: f64) -> anyhow::Result<Self> {
        install_theme();
        let bar = OffscreenView::from_xaml(&bar_xaml(), width, device_length(BAR_HEIGHT, scale), scale)
            .map_err(|error| anyhow::anyhow!("invalid chrome markup: {error}"))?;
        let download = OffscreenView::from_xaml(
            &download_xaml(),
            width,
            device_length(DOWNLOAD_BAR_HEIGHT, scale),
            scale,
        )
        .map_err(|error| anyhow::anyhow!("invalid download bar markup: {error}"))?;
        let files = OffscreenView::from_xaml(&files_xaml(), width, file_panel_height(files::ROW_SLOTS, scale), scale)
            .map_err(|error| anyhow::anyhow!("invalid file panel markup: {error}"))?;
        let find = |view: &OffscreenView, name: &str| {
            view.find(name)
                .ok_or_else(|| anyhow::anyhow!("chrome markup lacks {name}"))
        };
        let tabs = (0..TAB_SLOTS)
            .map(|index| {
                Ok(TabNodes {
                    button: find(&bar, &format!("Tab{index}"))?,
                    title: find(&bar, &format!("TabTitle{index}"))?,
                    icon: find(&bar, &format!("TabIcon{index}"))?,
                    spinner: find(&bar, &format!("TabSpinner{index}"))?,
                    close: find(&bar, &format!("TabClose{index}"))?,
                    separator: find(&bar, &format!("TabSeparator{index}"))?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let nodes = BarNodes {
            tabs,
            new_tab: find(&bar, "NewTab")?,
            back: find(&bar, "Back")?,
            forward: find(&bar, "Forward")?,
            reload: find(&bar, "Reload")?,
            reload_icon: find(&bar, "ReloadIcon")?,
            stop_icon: find(&bar, "StopIcon")?,
            address_box: find(&bar, "AddressBox")?,
            address: find(&bar, "Address")?,
            lock: find(&bar, "Lock")?,
            info: find(&bar, "Info")?,
        };
        let download_status = find(&download, "Status")?;
        let download_cancel = find(&download, "Cancel")?;
        let download_extras = [find(&download, "DownloadIcon")?, download_cancel];
        let print_status = (find(&download, "PrintStatusPanel")?, find(&download, "PrintStatus")?);
        let save_dismiss = find(&download, "SaveDismiss")?;
        let save_status = (
            find(&download, "SaveStatusPanel")?,
            find(&download, "SaveStatus")?,
            save_dismiss,
        );
        let passkeys = PasskeyNodes {
            panel: find(&download, "PasskeyPanel")?,
            download_panel: find(&download, "DownloadPanel")?,
            prompt: find(&download, "PasskeyPrompt")?,
            buttons: (0..PASSKEY_SLOTS)
                .map(|index| {
                    Ok((
                        find(&download, &format!("Passkey{index}"))?,
                        find(&download, &format!("PasskeyLabel{index}"))?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        };
        let passkey_dismiss = find(&download, "PasskeyDismiss")?;
        let printers = PrinterNodes {
            panel: find(&download, "PrintPanel")?,
            prompt: find(&download, "PrintPrompt")?,
            save_pdf: find(&download, "PrintSavePdf")?,
            buttons: (0..PRINTER_SLOTS)
                .map(|index| {
                    Ok((
                        find(&download, &format!("Printer{index}"))?,
                        find(&download, &format!("PrinterLabel{index}"))?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        };
        let print_dismiss = find(&download, "PrintDismiss")?;
        let prompt = PromptNodes {
            panel: find(&download, "PromptPanel")?,
            text: find(&download, "PromptText")?,
            allow_label: find(&download, "PromptAllowLabel")?,
            deny: find(&download, "PromptDeny")?,
            deny_label: find(&download, "PromptDenyLabel")?,
        };
        let prompt_allow = find(&download, "PromptAllow")?;
        let prompt_dismiss = find(&download, "PromptDismiss")?;
        let file_nodes = FileNodes {
            title: find(&files, "FileTitle")?,
            location: find(&files, "FileLocation")?,
            status: find(&files, "FileStatus")?,
            up: find(&files, "FileUp")?,
            upload: find(&files, "FileUpload")?,
            action: find(&files, "FileAction")?,
            name_box: find(&files, "SaveNameBox")?,
            name: find(&files, "SaveName")?,
            page_up: find(&files, "FilePageUp")?,
            page_down: find(&files, "FilePageDown")?,
            rows: (0..files::ROW_SLOTS)
                .map(|index| {
                    Ok(FileRowNodes {
                        button: find(&files, &format!("FileRow{index}"))?,
                        name: find(&files, &format!("FileName{index}"))?,
                        detail: find(&files, &format!("FileDetail{index}"))?,
                        drive: find(&files, &format!("FileDriveIcon{index}"))?,
                        folder: find(&files, &format!("FileFolderIcon{index}"))?,
                        file: find(&files, &format!("FileIcon{index}"))?,
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        };
        let file_cancel = find(&files, "FileCancel")?;
        let commands = Rc::new(RefCell::new(Vec::new()));
        let on = |view: &OffscreenView, node: NodeId, command: Command| {
            let commands = Rc::clone(&commands);
            view.on_click(node, move || commands.borrow_mut().push(command));
        };
        for (index, tab) in nodes.tabs.iter().enumerate() {
            on(&bar, tab.button, Command::Activate(index));
            on(&bar, tab.close, Command::Close(index));
        }
        on(&bar, nodes.new_tab, Command::NewTab);
        on(&bar, nodes.back, Command::Back);
        on(&bar, nodes.forward, Command::Forward);
        on(&download, download_cancel, Command::CancelDownloads);
        for (index, &(button, _)) in passkeys.buttons.iter().enumerate() {
            on(&download, button, Command::SignIn(index));
        }
        on(&download, passkey_dismiss, Command::DismissPasskeys);
        for (index, &(button, _)) in printers.buttons.iter().enumerate() {
            on(&download, button, Command::PrintOn(index));
        }
        on(&download, printers.save_pdf, Command::SavePdf);
        on(&download, print_dismiss, Command::DismissPrint);
        on(&download, save_dismiss, Command::DismissSave);
        on(&download, prompt_allow, Command::PromptAllow);
        on(&download, prompt.deny, Command::PromptDeny);
        on(&download, prompt_dismiss, Command::DismissPrompt);
        for (index, row) in file_nodes.rows.iter().enumerate() {
            on(&files, row.button, Command::FileRow(index));
        }
        on(&files, file_nodes.up, Command::FileUp);
        on(&files, file_nodes.upload, Command::FileUpload);
        on(&files, file_cancel, Command::FileCancel);
        on(&files, file_nodes.page_up, Command::FilePageUp);
        on(&files, file_nodes.page_down, Command::FilePageDown);
        // Reload and stop share a button.
        {
            let commands = Rc::clone(&commands);
            let stop_icon = nodes.stop_icon;
            bar.on_click(nodes.reload, move || {
                let stopping = with_ui(|ui| ui.get_bool(stop_icon, p::IS_VISIBLE));
                commands
                    .borrow_mut()
                    .push(if stopping { Command::Stop } else { Command::Reload });
            });
        }
        let mut chrome = Self {
            scale,
            width,
            bar,
            nodes,
            download,
            download_status,
            download_extras,
            print_status,
            save_status,
            passkeys,
            printers,
            prompt,
            offering_passkeys: false,
            offering_printers: false,
            offering_prompt: false,
            files,
            file_nodes,
            file_rows: files::ROW_SLOTS,
            shown_files: None,
            commands,
            shown: None,
            captured: None,
            hovered: None,
        };
        chrome.bar.update();
        chrome.download.update();
        chrome.files.update();
        Ok(chrome)
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Draws text in `family`, a font family the font database holds (see [`load_font`]).
    pub fn set_font_family(&mut self, family: &str) {
        let windows = [self.bar.window(), self.download.window(), self.files.window()];
        with_ui(|ui| {
            for window in windows {
                set(ui, window, p::FONT_FAMILY, Value::from(family));
            }
        });
        self.bar.update();
        self.download.update();
        self.files.update();
    }

    /// The tab strip and toolbar's height in device pixels.
    pub fn bar_height(&self) -> u32 {
        self.bar.pixel_size().1
    }

    /// The bottom bar's height in device pixels, or the file panel's while it shows.
    pub fn download_height(&self) -> u32 {
        self.bottom().pixel_size().1
    }

    /// The surface at the bottom: the file panel while it shows, else the bottom bar.
    fn bottom(&self) -> &OffscreenView {
        if self.shown_files.is_some() {
            &self.files
        } else {
            &self.download
        }
    }

    fn bottom_mut(&mut self) -> &mut OffscreenView {
        if self.shown_files.is_some() {
            &mut self.files
        } else {
            &mut self.download
        }
    }

    /// The rows the file panel shows.
    pub fn file_rows(&self) -> usize {
        self.file_rows
    }

    /// Gives the file panel room for `rows` rows.
    pub fn set_file_rows(&mut self, rows: usize) {
        let rows = rows.clamp(1, files::ROW_SLOTS);
        if rows == self.file_rows {
            return;
        }
        self.file_rows = rows;
        self.files
            .resize(self.width, file_panel_height(rows, self.scale), self.scale);
        // The rows shown follow the room.
        if let Some(view) = self.shown_files.take() {
            self.show_files(Some(&view));
        }
    }

    /// Shows `view` in the file panel in place of the bottom bar, or goes back to the bottom bar.
    pub fn show_files(&mut self, view: Option<&FileView>) {
        if self.shown_files.as_ref() == view {
            return;
        }
        if self.shown_files.is_some() != view.is_some() {
            // The bottom surface changes under the pointer.
            if self.hovered == Some(Surface::Download) {
                self.bottom_mut().pointer_leave();
                self.hovered = None;
            }
            if self.captured == Some(Surface::Download) {
                self.captured = None;
            }
        }
        self.shown_files = view.cloned();
        let Some(view) = view else {
            return;
        };
        let nodes = &self.file_nodes;
        let rows = self.file_rows;
        with_ui(|ui| {
            set(ui, nodes.title, p::TEXT, Value::from(view.title.as_str()));
            set(ui, nodes.location, p::TEXT, Value::from(view.location.as_str()));
            set(ui, nodes.status, p::TEXT, Value::from(view.status.as_str()));
            set(ui, nodes.up, p::IS_ENABLED, Value::Bool(view.can_up));
            set(ui, nodes.upload, p::IS_ENABLED, Value::Bool(view.can_act));
            set(ui, nodes.action, p::TEXT, Value::from(view.action.as_str()));
            set(ui, nodes.name_box, p::IS_VISIBLE, Value::Bool(view.name.is_some()));
            set(
                ui,
                nodes.name,
                p::TEXT,
                Value::from(view.name.as_deref().unwrap_or_default()),
            );
            set(ui, nodes.page_up, p::IS_ENABLED, Value::Bool(view.can_page_up));
            set(ui, nodes.page_down, p::IS_ENABLED, Value::Bool(view.can_page_down));
            for (index, row_nodes) in nodes.rows.iter().enumerate() {
                let row = view.rows.get(index).filter(|_| index < rows);
                set(ui, row_nodes.button, p::IS_VISIBLE, Value::Bool(row.is_some()));
                let Some(row) = row else { continue };
                set(ui, row_nodes.name, p::TEXT, Value::from(row.name.as_str()));
                set(ui, row_nodes.detail, p::TEXT, Value::from(row.detail.as_str()));
                set(
                    ui,
                    row_nodes.drive,
                    p::IS_VISIBLE,
                    Value::Bool(row.kind == RowKind::Drive),
                );
                set(
                    ui,
                    row_nodes.folder,
                    p::IS_VISIBLE,
                    Value::Bool(row.kind == RowKind::Folder),
                );
                set(
                    ui,
                    row_nodes.file,
                    p::IS_VISIBLE,
                    Value::Bool(row.kind == RowKind::File),
                );
                set_class(ui, row_nodes.button, "selected", row.selected);
                set_class(ui, row_nodes.button, "focused", row.focused);
                set_class(ui, row_nodes.button, "dimmed", row.dimmed);
            }
        });
        self.files.update();
    }

    /// Changes the width or scale; the next render draws everything.
    pub fn resize(&mut self, width: u32, scale: f64) {
        if width == self.width && scale == self.scale {
            return;
        }
        self.width = width;
        self.scale = scale;
        self.bar.resize(width, device_length(BAR_HEIGHT, scale), scale);
        self.download
            .resize(width, device_length(DOWNLOAD_BAR_HEIGHT, scale), scale);
        self.files
            .resize(width, file_panel_height(self.file_rows, scale), scale);
        // Tab widths follow the width.
        self.shown = None;
    }

    /// Shows `state` in the tab strip and toolbar.
    pub fn show(&mut self, state: &BarState) {
        if self.shown.as_ref() == Some(state) {
            return;
        }
        let logical_width = f64::from(self.width) / self.scale;
        let count = state.tabs.len().min(TAB_SLOTS);
        let room = logical_width - LEFT_MARGIN - NEW_TAB_WIDTH - 8.0;
        let tab_width = (room / count.max(1) as f64).clamp(MIN_TAB_WIDTH, MAX_TAB_WIDTH).floor();
        let previous = self.shown.take();
        let address = self.nodes.address;
        let focused_before = previous.as_ref().is_some_and(|shown| shown.focused);
        with_ui(|ui| {
            for (index, nodes) in self.nodes.tabs.iter().enumerate() {
                let tab = state.tabs.get(index);
                set(ui, nodes.button, p::IS_VISIBLE, Value::Bool(tab.is_some()));
                let Some(tab) = tab else { continue };
                set(ui, nodes.button, p::WIDTH, Value::Double(tab_width));
                set_class(ui, nodes.button, "active", tab.active);
                let title = if tab.title.is_empty() {
                    "New Tab"
                } else {
                    tab.title.as_str()
                };
                set(ui, nodes.title, p::TEXT, Value::from(title));
                set(ui, nodes.icon, p::IS_VISIBLE, Value::Bool(!tab.loading));
                set(ui, nodes.spinner, p::IS_VISIBLE, Value::Bool(tab.loading));
                if tab.loading {
                    let angle = f64::from(state.spinner % SPINNER_STEPS) * 360.0 / f64::from(SPINNER_STEPS);
                    set(
                        ui,
                        nodes.spinner,
                        p::RENDER_TRANSFORM,
                        Value::Transform(Rc::new(Transform::Rotate { angle })),
                    );
                }
                let close = tab.active || CLOSE_BUTTON_MIN_TAB_WIDTH <= tab_width;
                set(ui, nodes.close, p::IS_VISIBLE, Value::Bool(close));
                // Separators part inactive tabs from their right neighbour, the new tab button included, as the
                // active tab stands out on its own.
                let next_active = state.tabs.get(index + 1).is_some_and(|next| next.active);
                let separator = !tab.active && !next_active;
                set(ui, nodes.separator, p::IS_VISIBLE, Value::Bool(separator));
            }
            set(ui, self.nodes.new_tab, p::IS_VISIBLE, Value::Bool(state.can_add_tab));
            for button in [self.nodes.back, self.nodes.forward, self.nodes.reload] {
                set(ui, button, p::IS_ENABLED, Value::Bool(state.navigable));
            }
            set(ui, self.nodes.reload_icon, p::IS_VISIBLE, Value::Bool(!state.loading));
            set(ui, self.nodes.stop_icon, p::IS_VISIBLE, Value::Bool(state.loading));
            set(
                ui,
                self.nodes.lock,
                p::IS_VISIBLE,
                Value::Bool(state.secure && !state.focused),
            );
            set(
                ui,
                self.nodes.info,
                p::IS_VISIBLE,
                Value::Bool(!state.secure && !state.focused),
            );
            set_class(ui, self.nodes.address_box, "error", state.error);
            set(ui, address, p::TEXT, Value::from(state.address.as_str()));
        });
        if state.focused != focused_before || previous.is_none() {
            self.bar.focus(state.focused.then_some(address), false);
        }
        // Focus can move the caret, so the selection goes in after it.
        let (anchor, caret) = state.selection;
        with_ui(|ui| {
            // A caret index clears the selection, which the selection end then extends from the anchor.
            ui.set(address, p::CARET_INDEX, Value::Int(char_count(anchor)));
            ui.set(address, p::SELECTION_END, Value::Int(char_count(caret)));
        });
        self.shown = Some(state.clone());
        // Hit testing reads the layout, so it must reflect what was just shown.
        self.bar.update();
    }

    /// Shows `status` in the bottom bar while it offers no passkeys.
    pub fn set_download_status(&mut self, status: &str) {
        let (node, extras) = (self.download_status, self.download_extras);
        with_ui(|ui| {
            set(ui, node, p::TEXT, Value::from(status));
            for extra in extras {
                set(ui, extra, p::IS_VISIBLE, Value::Bool(!status.is_empty()));
            }
        });
        self.download.update();
    }

    /// Shows how printing goes beside the download status; empty hides it.
    pub fn set_print_status(&mut self, status: &str) {
        let (panel, node) = self.print_status;
        with_ui(|ui| {
            set(ui, panel, p::IS_VISIBLE, Value::Bool(!status.is_empty()));
            set(ui, node, p::TEXT, Value::from(status));
        });
        self.download.update();
    }

    /// Shows how saves to the client go beside the download status, with a close button once `dismissable`; empty
    /// hides it.
    pub fn set_save_status(&mut self, status: &str, dismissable: bool) {
        let (panel, node, dismiss) = self.save_status;
        with_ui(|ui| {
            set(ui, panel, p::IS_VISIBLE, Value::Bool(!status.is_empty()));
            set(ui, node, p::TEXT, Value::from(status));
            set(ui, dismiss, p::IS_VISIBLE, Value::Bool(dismissable));
        });
        self.download.update();
    }

    /// Shows the question if there is one, else the printer offer if there is one, else the passkey offer if there
    /// is one, else the download status.
    fn show_bottom_panel(&self) {
        let prompt = self.offering_prompt;
        let printers = self.offering_printers && !prompt;
        let passkeys = self.offering_passkeys && !self.offering_printers && !prompt;
        let (prompt_panel, printer_panel, passkey_panel, download_panel) = (
            self.prompt.panel,
            self.printers.panel,
            self.passkeys.panel,
            self.passkeys.download_panel,
        );
        with_ui(|ui| {
            set(ui, prompt_panel, p::IS_VISIBLE, Value::Bool(prompt));
            set(ui, printer_panel, p::IS_VISIBLE, Value::Bool(printers));
            set(ui, passkey_panel, p::IS_VISIBLE, Value::Bool(passkeys));
            set(
                ui,
                download_panel,
                p::IS_VISIBLE,
                Value::Bool(!prompt && !printers && !passkeys),
            );
        });
    }

    /// Puts `choice`, a page's question, in the bottom bar in place of everything else, or goes back to it.
    pub fn set_prompt(&mut self, choice: Option<&PromptChoice>) {
        self.offering_prompt = choice.is_some();
        self.show_bottom_panel();
        let nodes = &self.prompt;
        with_ui(|ui| {
            let Some(choice) = choice else { return };
            set(ui, nodes.text, p::TEXT, Value::from(choice.text.as_str()));
            set(ui, nodes.allow_label, p::TEXT, Value::from(choice.allow));
            set(ui, nodes.deny, p::IS_VISIBLE, Value::Bool(choice.deny.is_some()));
            if let Some(deny) = choice.deny {
                set(ui, nodes.deny_label, p::TEXT, Value::from(deny));
            }
        });
        self.download.update();
    }

    /// Offers `choice` in the bottom bar in place of the download status, or goes back to it.
    pub fn set_passkeys(&mut self, choice: Option<&PasskeyChoice>) {
        self.offering_passkeys = choice.is_some();
        self.show_bottom_panel();
        let nodes = &self.passkeys;
        with_ui(|ui| {
            let Some(choice) = choice else { return };
            let prompt = format!("Sign in to {} with a passkey", choice.rp_id);
            set(ui, nodes.prompt, p::TEXT, Value::from(prompt.as_str()));
            for (index, &(button, label)) in nodes.buttons.iter().enumerate() {
                let account = choice.accounts.get(index);
                set(ui, button, p::IS_VISIBLE, Value::Bool(account.is_some()));
                if let Some(account) = account {
                    set(ui, label, p::TEXT, Value::from(account.as_str()));
                }
            }
        });
        self.download.update();
    }

    /// Offers `choice` in the bottom bar in place of the download status and any passkeys, or goes back to them.
    pub fn set_printers(&mut self, choice: Option<&PrinterChoice>) {
        self.offering_printers = choice.is_some();
        self.show_bottom_panel();
        let nodes = &self.printers;
        with_ui(|ui| {
            let Some(choice) = choice else { return };
            let prompt = format!("Print \u{201c}{}\u{201d} on", choice.title);
            set(ui, nodes.prompt, p::TEXT, Value::from(prompt.as_str()));
            set(ui, nodes.save_pdf, p::IS_VISIBLE, Value::Bool(choice.save_pdf));
            for (index, &(button, label)) in nodes.buttons.iter().enumerate() {
                let printer = choice.printers.get(index);
                set(ui, button, p::IS_VISIBLE, Value::Bool(printer.is_some()));
                if let Some(printer) = printer {
                    set(ui, label, p::TEXT, Value::from(printer.as_str()));
                }
            }
        });
        self.download.update();
    }

    /// The address selection as (anchor, caret) in characters, as pointer input left it.
    pub fn address_selection(&self) -> (usize, usize) {
        let address = self.nodes.address;
        with_ui(|ui| {
            let index = |prop| usize::try_from(ui.get_i64(address, prop)).unwrap_or(0);
            (index(p::SELECTION_START), index(p::SELECTION_END))
        })
    }

    /// Renders the tab strip and toolbar into `target`, BGRA rows of `stride` bytes, and returns what changed.
    pub fn render_bar(&mut self, target: &mut [u8], stride: usize) -> Vec<PixelRect> {
        self.bar.render(target, stride)
    }

    /// Renders the download bar into `target`, BGRA rows of `stride` bytes from the bar's top, and returns what
    /// changed.
    pub fn render_download(&mut self, target: &mut [u8], stride: usize) -> Vec<PixelRect> {
        self.bottom_mut().render(target, stride)
    }

    /// Draws the whole tab strip and toolbar into `target`, leaving what [`Self::render_bar`] tracks alone.
    pub fn snapshot_bar(&mut self, target: &mut [u8], stride: usize) {
        self.bar.snapshot(target, stride);
    }

    /// Draws the whole download bar into `target`, leaving what [`Self::render_download`] tracks alone.
    pub fn snapshot_download(&mut self, target: &mut [u8], stride: usize) {
        self.bottom_mut().snapshot(target, stride);
    }

    /// Makes the next renders draw everything, for a frame that was recomposed.
    pub fn invalidate(&mut self) {
        self.bar.invalidate();
        self.download.invalidate();
        self.files.invalidate();
    }

    /// What is at (`x`, `y`) of the tab strip and toolbar, in device pixels.
    pub fn hit_bar(&self, x: f64, y: f64) -> Hit {
        self.classify(&self.bar, x, y)
    }

    /// What is at (`x`, `y`) of the download bar, in device pixels from its top.
    pub fn hit_download(&self, x: f64, y: f64) -> Hit {
        self.classify(self.bottom(), x, y)
    }

    fn classify(&self, view: &OffscreenView, x: f64, y: f64) -> Hit {
        let Some(hit) = view.hit_test(x, y) else {
            return Hit::Background;
        };
        let address_box = self.nodes.address_box;
        with_ui(|ui| {
            let mut node = Some(hit);
            while let Some(current) = node {
                if current == address_box {
                    return Hit::Address;
                }
                if ui.kind(current) == Kind::Button {
                    return if ui.get_bool(current, p::IS_ENABLED) {
                        Hit::Button
                    } else {
                        Hit::Background
                    };
                }
                node = ui.parent(current).or_else(|| ui.node(current).inheritance_parent);
            }
            Hit::Background
        })
    }

    /// Moves the pointer to (`x`, `y`) device pixels of the surface given by `download_top`: the download bar when
    /// it shows and `y` is below its top, else the bar. A surface that holds a pressed button keeps the pointer.
    pub fn pointer_move(&mut self, x: f64, y: f64, download_top: Option<u32>) {
        let surface = self.captured.or_else(|| self.surface_at(y, download_top));
        if self.hovered != surface {
            match self.hovered {
                Some(Surface::Bar) => self.bar.pointer_leave(),
                Some(Surface::Download) => self.bottom_mut().pointer_leave(),
                None => {}
            }
            self.hovered = surface;
        }
        match surface {
            Some(Surface::Bar) => self.bar.pointer_move(x, y),
            Some(Surface::Download) => self.bottom_mut().pointer_move(x, y - top(download_top)),
            None => {}
        }
    }

    /// Presses or releases the primary button at (`x`, `y`) device pixels, as for [`Self::pointer_move`], and returns
    /// what that clicked.
    pub fn pointer_button(&mut self, x: f64, y: f64, pressed: bool, download_top: Option<u32>) -> Vec<Command> {
        self.pointer_move(x, y, download_top);
        let surface = self.captured.or_else(|| self.surface_at(y, download_top));
        match surface {
            Some(Surface::Bar) => self.bar.pointer_button(x, y, PointerButton::Left, pressed),
            Some(Surface::Download) => {
                self.bottom_mut()
                    .pointer_button(x, y - top(download_top), PointerButton::Left, pressed);
            }
            None => {}
        }
        self.captured = if pressed { surface } else { None };
        std::mem::take(&mut *self.commands.borrow_mut())
    }

    /// The pointer left the chrome.
    pub fn pointer_leave(&mut self) {
        if self.captured.is_some() {
            return;
        }
        match self.hovered.take() {
            Some(Surface::Bar) => self.bar.pointer_leave(),
            Some(Surface::Download) => self.bottom_mut().pointer_leave(),
            None => {}
        }
    }

    /// Whether a button pressed on the chrome is still down.
    pub fn has_capture(&self) -> bool {
        self.captured.is_some()
    }

    /// How long until the chrome changes on its own (a timer or an animation), so the next render picks it up; `None`
    /// when nothing is scheduled.
    pub fn next_wakeup(&self) -> Option<std::time::Duration> {
        rustolonia_core::offscreen::next_wakeup()
    }

    fn surface_at(&self, y: f64, download_top: Option<u32>) -> Option<Surface> {
        if let Some(top) = download_top
            && f64::from(top) <= y
        {
            return Some(Surface::Download);
        }
        (0.0 <= y && y < f64::from(self.bar_height())).then_some(Surface::Bar)
    }
}

/// Loads the font `bytes` hold into the font database and returns its family name.
pub fn load_font(bytes: Vec<u8>) -> anyhow::Result<String> {
    let known: HashSet<_> = text::with_fonts(|fonts| fonts.db().faces().map(|face| face.id).collect());
    text::load_font_data(bytes);
    text::with_fonts(|fonts| {
        fonts
            .db()
            .faces()
            .filter(|face| !known.contains(&face.id))
            .find_map(|face| face.families.first().map(|(name, _)| name.clone()))
    })
    .ok_or_else(|| anyhow::anyhow!("invalid shell font"))
}

/// Installs the Fluent theme into this thread's UI tree, once.
fn install_theme() {
    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if !INSTALLED.with(|installed| installed.replace(true)) {
        with_ui(rustolonia_theme_fluent::install);
    }
}

/// A character index as the text box stores it.
fn char_count(index: usize) -> i64 {
    i64::try_from(index).unwrap_or(i64::MAX)
}

/// The file panel's height in device pixels with `rows` rows at `scale`.
pub fn file_panel_height(rows: usize, scale: f64) -> u32 {
    let rows = rows.clamp(1, files::ROW_SLOTS) as f64;
    device_length(FILE_HEADER_HEIGHT + rows * FILE_ROW_HEIGHT, scale)
}

fn top(download_top: Option<u32>) -> f64 {
    download_top.map_or(0.0, f64::from)
}

/// `length` device-independent pixels in device pixels at `scale`.
pub fn device_length(length: f64, scale: f64) -> u32 {
    // Clamped to a few thousand pixels, so the cast is exact.
    (length * scale).round().clamp(1.0, 4096.0) as u32
}

fn set(ui: &mut rustolonia_core::Ui, node: NodeId, prop: rustolonia_core::props::Prop, value: Value) {
    if !ui.get(node, prop).same(&value) {
        ui.set(node, prop, value);
    }
}

fn set_class(ui: &mut rustolonia_core::Ui, node: NodeId, class: &str, on: bool) {
    if ui.node(node).has_class(class) != on {
        if on {
            ui.add_class(node, class);
        } else {
            ui.remove_class(node, class);
        }
    }
}

// Icons are strokes in a 16-unit box, after the Fluent System Icons that Microsoft Edge draws.
const BACK: &str = "M14.5,8 H1.75 M6.75,3 L1.75,8 L6.75,13";
const FORWARD: &str = "M1.5,8 H14.25 M9.25,3 L14.25,8 L9.25,13";
const RELOAD: &str = "M13.5,8 A5.5,5.5 0 1 1 11.9,4.1 M12.5,1.25 V4.6 H9.15";
const STOP: &str = "M3,3 L13,13 M13,3 L3,13";
const PLUS: &str = "M8,1.5 V14.5 M1.5,8 H14.5";
const CLOSE: &str = "M3.25,3.25 L10.75,10.75 M10.75,3.25 L3.25,10.75";
const GLOBE: &str = "M8,1.5 A6.5,6.5 0 1 0 8,14.5 A6.5,6.5 0 1 0 8,1.5 M1.5,8 H14.5 M2.4,4.9 H13.6 M2.4,11.1 H13.6 \
                     M8,1.5 C5.6,3.8 5.6,12.2 8,14.5 M8,1.5 C10.4,3.8 10.4,12.2 8,14.5";
const SPINNER: &str = "M8,2 A6,6 0 1 1 2,8";
const LOCK: &str = "M5.25,6.5 V4.75 A2.75,2.75 0 0 1 10.75,4.75 V6.5 M4.75,6.5 H11.25 A1.5,1.5 0 0 1 12.75,8 V12.5 \
                    A1.5,1.5 0 0 1 11.25,14 H4.75 A1.5,1.5 0 0 1 3.25,12.5 V8 A1.5,1.5 0 0 1 4.75,6.5 Z M8,10 V10.5";
const INFO: &str = "M8,1.5 A6.5,6.5 0 1 0 8,14.5 A6.5,6.5 0 1 0 8,1.5 M8,7.25 V11.25 M8,4.75 V4.85";
const PRINTER: &str = "M4,6 V1.5 H12 V6 M4,12 H2.5 A1,1 0 0 1 1.5,11 V7 A1,1 0 0 1 2.5,6 H13.5 A1,1 0 0 1 14.5,7 \
                       V11 A1,1 0 0 1 13.5,12 H12 M4,9.5 H12 V14.5 H4 Z";
const DOWNLOAD: &str = "M8,1.5 V10.5 M4.25,6.75 L8,10.5 L11.75,6.75 M2.5,14 H13.5";
const UP: &str = "M8,14.25 V1.75 M3,6.75 L8,1.75 L13,6.75";
const CHEVRON_UP: &str = "M3.5,10 L8,5.5 L12.5,10";
const CHEVRON_DOWN: &str = "M3.5,6 L8,10.5 L12.5,6";
const UPLOAD: &str = "M8,10.5 V1.5 M4.25,5.25 L8,1.5 L11.75,5.25 M2.5,14 H13.5";
const FOLDER: &str = "M1.75,4.25 A1,1 0 0 1 2.75,3.25 H6.25 L7.75,4.75 H13.25 A1,1 0 0 1 14.25,5.75 V12 A1,1 0 0 1 \
                      13.25,13 H2.75 A1,1 0 0 1 1.75,12 Z";
const DOCUMENT: &str = "M3.75,1.75 H9.5 L12.25,4.5 V14.25 H3.75 Z M9.25,1.75 V4.75 H12.25";
const DRIVE: &str = "M1.75,6.25 H14.25 V12.25 H1.75 Z M1.75,6.25 L3.5,2.75 H12.5 L14.25,6.25 M11.25,9.25 V9.35";
const KEY: &str = "M10.75,1.75 A3.5,3.5 0 1 1 10.75,8.75 A3.5,3.5 0 1 1 10.75,1.75 M8.3,7.7 L2,14 M3.75,12.25 L5.5,14 \
                   M5.5,10.5 L7,12 M11.5,4.25 V4.35";

// Microsoft Edge's light theme, measured from Edge 158 on Windows 11: a grey strip, a white active tab outlined
// like the toolbar it opens into, a white toolbar with square-rounded buttons and a pill address field with a thin
// outline.
const STYLES: &str = r##"
  <Window.Styles>
    <Style Selector="Button.chrome">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="Foreground" Value="#242424"/>
      <Setter Property="BorderBrush" Value="Transparent"/>
      <Setter Property="BorderThickness" Value="0"/>
      <Setter Property="CornerRadius" Value="4"/>
      <Setter Property="Padding" Value="0"/>
      <Setter Property="Focusable" Value="False"/>
      <Setter Property="RenderTransform" Value="none"/>
      <Setter Property="HorizontalContentAlignment" Value="Center"/>
      <Setter Property="VerticalContentAlignment" Value="Center"/>
      <Setter Property="Template">
        <ControlTemplate>
          <Border Name="Bg" Background="{TemplateBinding Background}" CornerRadius="{TemplateBinding CornerRadius}"
                  BorderBrush="{TemplateBinding BorderBrush}" BorderThickness="{TemplateBinding BorderThickness}">
            <ContentPresenter Name="Presenter" Content="{TemplateBinding Content}"
                              Padding="{TemplateBinding Padding}"
                              HorizontalContentAlignment="{TemplateBinding HorizontalContentAlignment}"
                              VerticalContentAlignment="{TemplateBinding VerticalContentAlignment}"/>
          </Border>
        </ControlTemplate>
      </Setter>
    </Style>
    <Style Selector="Button.chrome:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#0F000000"/>
    </Style>
    <Style Selector="Button.chrome:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#1F000000"/>
    </Style>
    <Style Selector="Button.chrome:disabled">
      <Setter Property="Opacity" Value="0.36"/>
    </Style>
    <Style Selector="Button.tool">
      <Setter Property="Width" Value="36"/>
      <Setter Property="Height" Value="32"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.small">
      <Setter Property="Width" Value="20"/>
      <Setter Property="Height" Value="20"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.strip:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#99FFFFFF"/>
    </Style>
    <Style Selector="Button.strip:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#E6FFFFFF"/>
    </Style>
    <Style Selector="Button.tab">
      <Setter Property="ClickMode" Value="Press"/>
      <Setter Property="Height" Value="36"/>
      <Setter Property="CornerRadius" Value="8,8,0,0"/>
      <Setter Property="BorderThickness" Value="1,1,1,0"/>
      <Setter Property="VerticalAlignment" Value="Bottom"/>
      <Setter Property="HorizontalContentAlignment" Value="Stretch"/>
    </Style>
    <Style Selector="Button.tab:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#99FFFFFF"/>
    </Style>
    <Style Selector="Button.tab:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#CCFFFFFF"/>
    </Style>
    <Style Selector="Button.tab.active /template/ Border#Bg">
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#D1D1D1"/>
    </Style>
    <Style Selector="Path.icon">
      <Setter Property="Width" Value="16"/>
      <Setter Property="Height" Value="16"/>
      <Setter Property="Stretch" Value="None"/>
      <Setter Property="Stroke" Value="#242424"/>
      <Setter Property="StrokeThickness" Value="1.25"/>
      <Setter Property="StrokeLineCap" Value="Round"/>
      <Setter Property="StrokeJoin" Value="Round"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
      <Setter Property="HorizontalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Path.tiny">
      <Setter Property="Width" Value="14"/>
      <Setter Property="Height" Value="14"/>
      <Setter Property="StrokeThickness" Value="1.1"/>
    </Style>
    <Style Selector="Path.faint">
      <Setter Property="Stroke" Value="#616161"/>
    </Style>
    <Style Selector="Path.spinner">
      <Setter Property="Stroke" Value="#0F6CBD"/>
      <Setter Property="StrokeThickness" Value="2"/>
      <Setter Property="RenderTransformOrigin" Value="50%,50%"/>
    </Style>
    <Style Selector="Button.row">
      <Setter Property="Height" Value="28"/>
      <Setter Property="HorizontalAlignment" Value="Stretch"/>
      <Setter Property="Padding" Value="8,0"/>
      <Setter Property="HorizontalContentAlignment" Value="Stretch"/>
      <Setter Property="BorderThickness" Value="1"/>
    </Style>
    <Style Selector="Button.row.selected /template/ Border#Bg">
      <Setter Property="Background" Value="#CFE4FA"/>
    </Style>
    <Style Selector="Button.row.focused">
      <Setter Property="BorderBrush" Value="#0F6CBD"/>
    </Style>
    <Style Selector="Button.row.dimmed">
      <Setter Property="Opacity" Value="0.55"/>
    </Style>
    <Style Selector="Button.outline">
      <Setter Property="Height" Value="28"/>
      <Setter Property="Padding" Value="12,0"/>
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#D1D1D1"/>
      <Setter Property="BorderThickness" Value="1"/>
      <Setter Property="FontSize" Value="12"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.primary">
      <Setter Property="Background" Value="#0F6CBD"/>
      <Setter Property="BorderBrush" Value="#0F6CBD"/>
      <Setter Property="Foreground" Value="#FFFFFF"/>
    </Style>
    <Style Selector="Button.primary:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#115EA3"/>
    </Style>
    <Style Selector="Border.address">
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#D1D1D1"/>
      <Setter Property="BorderThickness" Value="1"/>
      <Setter Property="Padding" Value="1"/>
    </Style>
    <Style Selector="Border.address:pointerover">
      <Setter Property="Background" Value="#F5F5F5"/>
      <Setter Property="BorderBrush" Value="#C7C7C7"/>
    </Style>
    <Style Selector="Border.address:focus-within">
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#0F6CBD"/>
      <Setter Property="BorderThickness" Value="2"/>
      <Setter Property="Padding" Value="0"/>
    </Style>
    <Style Selector="Border.address.error:not(:focus-within)">
      <Setter Property="BorderBrush" Value="#C50F1F"/>
    </Style>
    <Style Selector="TextBox.address">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="BorderThickness" Value="0"/>
      <Setter Property="MinHeight" Value="0"/>
      <Setter Property="MinWidth" Value="0"/>
      <Setter Property="Padding" Value="0"/>
      <Setter Property="FontSize" Value="14"/>
      <Setter Property="Foreground" Value="#242424"/>
      <Setter Property="CaretBrush" Value="#242424"/>
      <Setter Property="SelectionBrush" Value="#2169EB"/>
      <Setter Property="SelectionForegroundBrush" Value="#FFFFFF"/>
      <Setter Property="CaretBlinkInterval" Value="0"/>
      <Setter Property="VerticalContentAlignment" Value="Center"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
      <Setter Property="ContextFlyout" Value="{x:Null}"/>
    </Style>
    <Style Selector="TextBox.address /template/ Border#PART_BorderElement, TextBox.address:pointerover /template/ Border#PART_BorderElement, TextBox.address:focus /template/ Border#PART_BorderElement">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="BorderThickness" Value="0"/>
    </Style>
    <Style Selector="TextBox.address:pointerover, TextBox.address:focus">
      <Setter Property="Foreground" Value="#242424"/>
    </Style>
    <Style Selector="Border.address.error TextBox.address">
      <Setter Property="Foreground" Value="#B10E1C"/>
    </Style>
  </Window.Styles>"##;

fn tab_xaml(index: usize) -> String {
    format!(
        r##"
      <Button Name="Tab{index}" Classes="chrome tab" IsVisible="False">
        <Grid ColumnDefinitions="Auto,*,Auto" Margin="9,0,7,3">
          <Grid Width="16" Height="16" VerticalAlignment="Center">
            <Path Name="TabIcon{index}" Classes="icon tiny" Data="{GLOBE}"/>
            <Path Name="TabSpinner{index}" Classes="icon spinner" Data="{SPINNER}" IsVisible="False"/>
          </Grid>
          <TextBlock Name="TabTitle{index}" Grid.Column="1" Margin="8,0,4,0" VerticalAlignment="Center"
                     FontSize="12" Foreground="#242424" TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
          <Button Name="TabClose{index}" Grid.Column="2" Classes="chrome small">
            <Path Classes="icon tiny" Data="{CLOSE}" StrokeThickness="1"/>
          </Button>
          <Border Name="TabSeparator{index}" Grid.Column="2" Width="1" Height="20" Margin="0,0,-8,0"
                  HorizontalAlignment="Right" VerticalAlignment="Center" Background="#9A9A9A" IsVisible="False"/>
        </Grid>
      </Button>"##
    )
}

fn bar_xaml() -> String {
    let tabs: String = (0..TAB_SLOTS).map(tab_xaml).collect();
    format!(
        r##"<Window xmlns="https://github.com/avaloniaui" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#E3E3E3" FontFamily="$Default">
  {STYLES}
  <Grid RowDefinitions="{TAB_STRIP_HEIGHT},*">
    <Border Height="1" VerticalAlignment="Bottom" Background="#D1D1D1"/>
    <StackPanel Orientation="Horizontal" Margin="{LEFT_MARGIN},0,0,0">
      {tabs}
      <Button Name="NewTab" Classes="chrome strip" Width="28" Height="28" Margin="7,0,0,2"
              VerticalAlignment="Center">
        <Path Classes="icon" Data="{PLUS}" StrokeThickness="1.1"/>
      </Button>
    </StackPanel>
    <Border Grid.Row="1" Background="#FFFFFF" BorderBrush="#E0E0E0" BorderThickness="0,0,0,1">
      <DockPanel Margin="5,0,8,0">
        <Button Name="Back" Classes="chrome tool" DockPanel.Dock="Left">
          <Path Classes="icon" Data="{BACK}"/>
        </Button>
        <Button Name="Forward" Classes="chrome tool" DockPanel.Dock="Left">
          <Path Classes="icon" Data="{FORWARD}"/>
        </Button>
        <Button Name="Reload" Classes="chrome tool" DockPanel.Dock="Left">
          <Grid>
            <Path Name="ReloadIcon" Classes="icon" Data="{RELOAD}"/>
            <Path Name="StopIcon" Classes="icon" Data="{STOP}" IsVisible="False"/>
          </Grid>
        </Button>
        <Border Name="AddressBox" Classes="address" Height="32" CornerRadius="16"
                Margin="6,0,0,0" VerticalAlignment="Center" Cursor="Ibeam">
          <DockPanel Margin="10,0,14,0">
            <Grid DockPanel.Dock="Left" Width="16" Margin="0,0,8,0" VerticalAlignment="Center">
              <Path Name="Lock" Classes="icon faint" Data="{LOCK}" StrokeThickness="1.1"/>
              <Path Name="Info" Classes="icon faint" Data="{INFO}" StrokeThickness="1.1" IsVisible="False"/>
            </Grid>
            <TextBox Name="Address" Classes="address"/>
          </DockPanel>
        </Border>
      </DockPanel>
    </Border>
  </Grid>
</Window>"##
    )
}

fn passkey_xaml(index: usize) -> String {
    format!(
        r##"
          <Button Name="Passkey{index}" Classes="chrome" Height="28" Padding="12,0" Margin="0,0,6,0"
                  VerticalAlignment="Center" Background="#FFFFFF" BorderBrush="#D1D1D1" BorderThickness="1"
                  MaxWidth="240" IsVisible="False">
            <TextBlock Name="PasskeyLabel{index}" FontSize="12" Foreground="#242424"
                       TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
          </Button>"##
    )
}

fn printer_xaml(index: usize) -> String {
    format!(
        r##"
          <Button Name="Printer{index}" Classes="chrome" Height="28" Padding="12,0" Margin="0,0,6,0"
                  VerticalAlignment="Center" Background="#FFFFFF" BorderBrush="#D1D1D1" BorderThickness="1"
                  MaxWidth="240" IsVisible="False">
            <TextBlock Name="PrinterLabel{index}" FontSize="12" Foreground="#242424"
                       TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
          </Button>"##
    )
}

fn download_xaml() -> String {
    let passkeys: String = (0..PASSKEY_SLOTS).map(passkey_xaml).collect();
    let printers: String = (0..PRINTER_SLOTS).map(printer_xaml).collect();
    format!(
        r##"<Window xmlns="https://github.com/avaloniaui" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#FFFFFF" FontFamily="$Default">
  {STYLES}
  <Border BorderBrush="#E0E0E0" BorderThickness="0,1,0,0">
    <Grid>
      <DockPanel Name="DownloadPanel" Margin="12,0,8,0">
        <Button Name="Cancel" Classes="chrome" DockPanel.Dock="Right" Height="28" Padding="12,0"
                VerticalAlignment="Center" Background="#FFFFFF" BorderBrush="#D1D1D1" BorderThickness="1"
                FontSize="12" Content="Cancel all" IsVisible="False"/>
        <StackPanel Name="PrintStatusPanel" DockPanel.Dock="Left" Orientation="Horizontal" Margin="0,0,16,0"
                    IsVisible="False">
          <Path Classes="icon faint" Data="{PRINTER}" Margin="0,0,10,0" VerticalAlignment="Center"/>
          <TextBlock Name="PrintStatus" VerticalAlignment="Center" FontSize="12" Foreground="#424242" MaxWidth="360"
                     TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
        </StackPanel>
        <StackPanel Name="SaveStatusPanel" DockPanel.Dock="Left" Orientation="Horizontal" Margin="0,0,16,0"
                    IsVisible="False">
          <Path Classes="icon faint" Data="{DOWNLOAD}" Margin="0,0,10,0" VerticalAlignment="Center"/>
          <TextBlock Name="SaveStatus" VerticalAlignment="Center" FontSize="12" Foreground="#424242" MaxWidth="720"
                     TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
          <Button Name="SaveDismiss" Classes="chrome small" Margin="6,0,0,0" IsVisible="False">
            <Path Classes="icon tiny" Data="{CLOSE}" StrokeThickness="1"/>
          </Button>
        </StackPanel>
        <Path Name="DownloadIcon" DockPanel.Dock="Left" Classes="icon faint" Data="{DOWNLOAD}" Margin="0,0,10,0"
              IsVisible="False"/>
        <TextBlock Name="Status" VerticalAlignment="Center" FontSize="12" Foreground="#424242"
                   TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
      </DockPanel>
      <DockPanel Name="PasskeyPanel" Margin="12,0,8,0" IsVisible="False">
        <Button Name="PasskeyDismiss" Classes="chrome small" DockPanel.Dock="Right">
          <Path Classes="icon tiny" Data="{CLOSE}" StrokeThickness="1"/>
        </Button>
        <Path DockPanel.Dock="Left" Classes="icon faint" Data="{KEY}" Margin="0,0,10,0"/>
        <TextBlock Name="PasskeyPrompt" DockPanel.Dock="Left" VerticalAlignment="Center" FontSize="12"
                   Foreground="#424242" Margin="0,0,12,0" MaxWidth="320" TextTrimming="CharacterEllipsis"
                   TextWrapping="NoWrap"/>
        <StackPanel Orientation="Horizontal" VerticalAlignment="Center">{passkeys}
        </StackPanel>
      </DockPanel>
      <DockPanel Name="PromptPanel" Margin="12,0,8,0" IsVisible="False">
        <Button Name="PromptDismiss" Classes="chrome small" DockPanel.Dock="Right">
          <Path Classes="icon tiny" Data="{CLOSE}" StrokeThickness="1"/>
        </Button>
        <Button Name="PromptDeny" Classes="chrome" DockPanel.Dock="Right" Width="80" Height="28" Margin="0,0,6,0"
                VerticalAlignment="Center" Background="#FFFFFF" BorderBrush="#D1D1D1" BorderThickness="1">
          <TextBlock Name="PromptDenyLabel" FontSize="12" Foreground="#242424" HorizontalAlignment="Center"/>
        </Button>
        <Button Name="PromptAllow" Classes="chrome" DockPanel.Dock="Right" Width="80" Height="28"
                Margin="0,0,6,0" VerticalAlignment="Center" Background="#0F6CBD" BorderBrush="#0F6CBD"
                BorderThickness="1">
          <TextBlock Name="PromptAllowLabel" FontSize="12" Foreground="#FFFFFF" HorizontalAlignment="Center"/>
        </Button>
        <Path DockPanel.Dock="Left" Classes="icon faint" Data="{INFO}" Margin="0,0,10,0"/>
        <TextBlock Name="PromptText" VerticalAlignment="Center" FontSize="12" Foreground="#242424" Margin="0,0,12,0"
                   TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
      </DockPanel>
      <DockPanel Name="PrintPanel" Margin="12,0,8,0" IsVisible="False">
        <Button Name="PrintDismiss" Classes="chrome small" DockPanel.Dock="Right">
          <Path Classes="icon tiny" Data="{CLOSE}" StrokeThickness="1"/>
        </Button>
        <Button Name="PrintSavePdf" Classes="chrome" DockPanel.Dock="Right" Height="28" Padding="12,0"
                Margin="0,0,6,0" VerticalAlignment="Center" Background="#FFFFFF" BorderBrush="#D1D1D1"
                BorderThickness="1" FontSize="12" Content="Save as PDF"/>
        <Path DockPanel.Dock="Left" Classes="icon faint" Data="{PRINTER}" Margin="0,0,10,0"/>
        <TextBlock Name="PrintPrompt" DockPanel.Dock="Left" VerticalAlignment="Center" FontSize="12"
                   Foreground="#424242" Margin="0,0,12,0" MaxWidth="320" TextTrimming="CharacterEllipsis"
                   TextWrapping="NoWrap"/>
        <StackPanel Orientation="Horizontal" VerticalAlignment="Center">{printers}
        </StackPanel>
      </DockPanel>
    </Grid>
  </Border>
</Window>"##
    )
}

fn file_row_xaml(index: usize) -> String {
    format!(
        r##"
        <Button Name="FileRow{index}" Classes="chrome row" IsVisible="False">
          <DockPanel>
            <TextBlock Name="FileDetail{index}" DockPanel.Dock="Right" FontSize="12" Foreground="#616161"
                       VerticalAlignment="Center" Margin="12,0,0,0"/>
            <Grid DockPanel.Dock="Left" Width="16" Height="16" Margin="0,0,10,0" VerticalAlignment="Center">
              <Path Name="FileDriveIcon{index}" Classes="icon faint" Data="{DRIVE}" IsVisible="False"/>
              <Path Name="FileFolderIcon{index}" Classes="icon faint" Data="{FOLDER}" IsVisible="False"/>
              <Path Name="FileIcon{index}" Classes="icon faint" Data="{DOCUMENT}" IsVisible="False"/>
            </Grid>
            <TextBlock Name="FileName{index}" FontSize="12" Foreground="#242424" VerticalAlignment="Center"
                       TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
          </DockPanel>
        </Button>"##
    )
}

fn files_xaml() -> String {
    let rows: String = (0..files::ROW_SLOTS).map(file_row_xaml).collect();
    format!(
        r##"<Window xmlns="https://github.com/avaloniaui" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#FFFFFF" FontFamily="$Default">
  {STYLES}
  <Border BorderBrush="#E0E0E0" BorderThickness="0,1,0,0">
    <DockPanel Margin="12,6,8,6">
      <DockPanel DockPanel.Dock="Top" Height="34">
        <Button Name="FileCancel" Classes="chrome outline" DockPanel.Dock="Right" Content="Cancel"/>
        <Button Name="FileUpload" Classes="chrome outline primary" DockPanel.Dock="Right" Margin="0,0,6,0">
          <TextBlock Name="FileAction" Text="Upload" VerticalAlignment="Center"/>
        </Button>
        <Border Name="SaveNameBox" DockPanel.Dock="Right" Width="280" Height="28" Margin="12,0,10,0"
                Background="#FFFFFF" BorderBrush="#8A8A8A" BorderThickness="1" CornerRadius="4" IsVisible="False">
          <DockPanel Margin="8,0" VerticalAlignment="Center">
            <Rectangle DockPanel.Dock="Right" Width="1" Height="16" Fill="#242424" VerticalAlignment="Center"/>
            <TextBlock Name="SaveName" FontSize="12" Foreground="#242424" VerticalAlignment="Center"
                       HorizontalAlignment="Right" TextTrimming="LeadingCharacterEllipsis" TextWrapping="NoWrap"/>
          </DockPanel>
        </Border>
        <Path DockPanel.Dock="Left" Classes="icon faint" Data="{UPLOAD}" Margin="0,0,10,0"/>
        <TextBlock Name="FileTitle" VerticalAlignment="Center" FontSize="13" Foreground="#242424"
                   TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
      </DockPanel>
      <DockPanel DockPanel.Dock="Top" Height="34">
        <Button Name="FileUp" Classes="chrome small" DockPanel.Dock="Left" Width="28" Height="28" Margin="0,0,8,0">
          <Path Classes="icon" Data="{UP}"/>
        </Button>
        <Button Name="FilePageDown" Classes="chrome small" DockPanel.Dock="Right" Width="28" Height="28">
          <Path Classes="icon" Data="{CHEVRON_DOWN}"/>
        </Button>
        <Button Name="FilePageUp" Classes="chrome small" DockPanel.Dock="Right" Width="28" Height="28">
          <Path Classes="icon" Data="{CHEVRON_UP}"/>
        </Button>
        <TextBlock Name="FileStatus" DockPanel.Dock="Right" VerticalAlignment="Center" FontSize="12"
                   Foreground="#616161" Margin="12,0" MaxWidth="420" TextTrimming="CharacterEllipsis"
                   TextWrapping="NoWrap"/>
        <TextBlock Name="FileLocation" VerticalAlignment="Center" FontSize="12" Foreground="#424242"
                   TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
      </DockPanel>
      <StackPanel Orientation="Vertical">{rows}
      </StackPanel>
    </DockPanel>
  </Border>
</Window>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_lengths_round_and_stay_positive() {
        assert_eq!(device_length(88.0, 1.0), 88);
        assert_eq!(device_length(88.0, 1.5), 132);
        assert_eq!(device_length(88.0, 1.25), 110);
        assert_eq!(device_length(36.0, 0.0), 1);
    }
}
