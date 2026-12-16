//! The browser chrome's bottom bar, which shows downloads, passkeys to sign in with or the client's printers to print
//! on, or the file panel while a page's file chooser is open. The tab strip and toolbar are the shared
//! [`devolutions_browser_chrome::Toolbar`].
//!
//! They are small Avalonia UI trees drawn in memory by rustolonia's Rust core (`rustolonia_core::offscreen`), into
//! the frame rows the bottom bar owns; web content never passes through here. The model pushes what the bar shows
//! ([`Chrome::set_download_status`], [`Chrome::set_passkeys`], [`Chrome::set_printers`]) and forwards pointer input;
//! the bar reports what was clicked as [`Command`]s and draws only what changed, reporting those rectangles as damage.
//!
//! The UI tree lives in the thread's rustolonia arena, so a `Chrome` must stay on the thread that created it.

use std::cell::RefCell;
use std::rc::Rc;

pub use devolutions_browser_chrome::style::Hit;
use devolutions_browser_chrome::style::{
    CHEVRON_DOWN, CHEVRON_UP, CLOSE, DOCUMENT, DOWNLOAD, DRIVE, FOLDER, INFO, KEY, PRINTER, STYLES, UP, UPLOAD,
    classify, install_theme, set, set_class,
};
pub use devolutions_browser_chrome::{BAR_HEIGHT, PixelRect, SPINNER_STEPS, TAB_SLOTS, device_length, load_font};
use rustolonia_core::Value;
use rustolonia_core::offscreen::{OffscreenView, PointerButton};
use rustolonia_core::props::p;
use rustolonia_core::tree::{NodeId, with_ui};

use crate::files::{self, RowKind, View as FileView};
use crate::prompt::PromptChoice;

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
/// What a click on the bottom bar asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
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
    /// Whether a pressed button went down on the bar, which keeps the pointer until it is released.
    captured: bool,
    /// Whether the bar has the pointer.
    hovered: bool,
}

impl Chrome {
    /// A bottom bar `width` device pixels wide at `scale`, drawing text in the system's UI font.
    pub fn new(width: u32, scale: f64) -> anyhow::Result<Self> {
        install_theme();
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
        let mut chrome = Self {
            scale,
            width,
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
            captured: false,
            hovered: false,
        };
        chrome.download.update();
        chrome.files.update();
        Ok(chrome)
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Draws text in `family`, a font family the font database holds (see [`load_font`]).
    pub fn set_font_family(&mut self, family: &str) {
        let windows = [self.download.window(), self.files.window()];
        with_ui(|ui| {
            for window in windows {
                set(ui, window, p::FONT_FAMILY, Value::from(family));
            }
        });
        self.download.update();
        self.files.update();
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
            if std::mem::take(&mut self.hovered) {
                self.bottom_mut().pointer_leave();
            }
            self.captured = false;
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
        self.download
            .resize(width, device_length(DOWNLOAD_BAR_HEIGHT, scale), scale);
        self.files
            .resize(width, file_panel_height(self.file_rows, scale), scale);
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

    /// Renders the download bar into `target`, BGRA rows of `stride` bytes from the bar's top, and returns what
    /// changed.
    pub fn render_download(&mut self, target: &mut [u8], stride: usize) -> Vec<PixelRect> {
        self.bottom_mut().render(target, stride)
    }

    /// Draws the whole download bar into `target`, leaving what [`Self::render_download`] tracks alone.
    pub fn snapshot_download(&mut self, target: &mut [u8], stride: usize) {
        self.bottom_mut().snapshot(target, stride);
    }

    /// Makes the next renders draw everything, for a frame that was recomposed.
    pub fn invalidate(&mut self) {
        self.download.invalidate();
        self.files.invalidate();
    }

    /// What is at (`x`, `y`) of the download bar, in device pixels from its top.
    pub fn hit_download(&self, x: f64, y: f64) -> Hit {
        classify(self.bottom(), x, y, None)
    }

    /// Moves the pointer to (`x`, `y`) device pixels from the bar's top.
    pub fn pointer_move(&mut self, x: f64, y: f64) {
        self.hovered = true;
        self.bottom_mut().pointer_move(x, y);
    }

    /// Presses or releases the primary button at (`x`, `y`) device pixels from the bar's top, and returns what that
    /// clicked.
    pub fn pointer_button(&mut self, x: f64, y: f64, pressed: bool) -> Vec<Command> {
        self.pointer_move(x, y);
        self.bottom_mut().pointer_button(x, y, PointerButton::Left, pressed);
        self.captured = pressed;
        std::mem::take(&mut *self.commands.borrow_mut())
    }

    /// The pointer left the bar.
    pub fn pointer_leave(&mut self) {
        if self.captured {
            return;
        }
        if std::mem::take(&mut self.hovered) {
            self.bottom_mut().pointer_leave();
        }
    }

    /// Whether a button pressed on the bar is still down.
    pub fn has_capture(&self) -> bool {
        self.captured
    }
}

/// The file panel's height in device pixels with `rows` rows at `scale`.
pub fn file_panel_height(rows: usize, scale: f64) -> u32 {
    let rows = rows.clamp(1, files::ROW_SLOTS) as f64;
    device_length(FILE_HEADER_HEIGHT + rows * FILE_ROW_HEIGHT, scale)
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
