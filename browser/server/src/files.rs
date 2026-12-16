//! The file panel a page's file chooser opens: it browses the drives the RDP client redirects, and picks files or a
//! folder there to upload, or the place to save a file.

use std::collections::BTreeSet;

/// The most rows the panel shows at once.
pub const ROW_SLOTS: usize = 10;

/// A drive the client redirects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// The drive's RDPDR device.
    pub id: u32,
    pub name: String,
}

/// An item of a client folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub directory: bool,
    pub size: u64,
}

/// What a chooser picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// One file to upload.
    Open,
    /// Files to upload.
    OpenMultiple,
    /// A folder to upload, with everything in it.
    Folder,
    /// Where to save a file.
    Save,
}

/// What a page's file chooser asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Identifies the chooser to answer.
    pub id: u64,
    /// The tab whose page opened it.
    pub tab: i32,
    pub mode: Mode,
    /// The page's title for the chooser, often empty.
    pub title: String,
    /// The lowercase file name extensions the page asks for, such as `.png`; `*` or none takes any file.
    pub accept: Vec<String>,
    /// The file name a save chooser starts with.
    pub name: String,
}

/// Where a save chooser saves its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub drive: u32,
    /// The file's path from the drive's root, a component each.
    pub path: Vec<String>,
    /// The user chose to replace the client's file of that name.
    pub replace: bool,
    /// The folder, as the panel showed it.
    pub location: String,
}

/// A client file to upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub drive: u32,
    /// The file's path from the drive's root, a component each.
    pub path: Vec<String>,
    pub size: u64,
}

/// What the panel asks the uploads for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// List this folder of a drive; an empty path is its root.
    Browse { drive: u32, path: Vec<String> },
    /// Upload these files to the page.
    Upload(Vec<Pick>),
    /// Upload this folder of a drive to the page, which sees it as `name`.
    UploadFolder {
        drive: u32,
        path: Vec<String>,
        name: String,
    },
    /// Save the file there.
    Save(Target),
    /// Give the page no file.
    Cancel,
}

/// What a row of the panel stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Drive,
    Folder,
    File,
}

/// A row as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub kind: RowKind,
    pub name: String,
    /// The size of a file, empty for the rest.
    pub detail: String,
    pub selected: bool,
    /// Keyboard input moves from this row.
    pub focused: bool,
    /// A file the page did not ask for, which can still be picked.
    pub dimmed: bool,
}

/// What the panel shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub title: String,
    /// Where the rows are from.
    pub location: String,
    /// Progress, errors and hints.
    pub status: String,
    pub rows: Vec<Row>,
    /// What the main button does: upload or save.
    pub action: String,
    /// The file name a save chooser saves under, as typed; `None` for other choosers.
    pub name: Option<String>,
    pub can_up: bool,
    /// Whether the main button can be chosen.
    pub can_act: bool,
    pub can_page_up: bool,
    pub can_page_down: bool,
}

/// The drive name a client gives its user's Downloads folder, where save choosers start.
pub const DOWNLOADS_DRIVE: &str = "Downloads";

/// A chooser a page opened, as the panel browses for it.
#[derive(Debug, Clone)]
pub struct Chooser {
    request: Request,
    client: String,
    drives: Vec<Drive>,
    /// The folder shown, by drive and path, or `None` for the drive list.
    place: Option<(u32, Vec<String>)>,
    entries: Vec<Entry>,
    /// The folder being listed; its entries replace the shown ones once they arrive.
    opening: Option<(u32, Vec<String>)>,
    /// Bytes uploaded of the total, while files upload.
    uploading: Option<(u64, u64)>,
    status: String,
    /// The first row shown.
    first: usize,
    focus: usize,
    selected: BTreeSet<usize>,
    /// The file name a save chooser saves under.
    name: String,
    /// The user was told the file of that name exists, so saving again replaces it.
    replacing: bool,
    /// The status is about the file name.
    name_status: bool,
}

impl Chooser {
    /// A chooser for `request`, opening on the drives `client` redirects.
    pub fn new(request: Request, client: &str, drives: Vec<Drive>) -> Self {
        let mut chooser = Self {
            request: request.clone(),
            client: client.to_owned(),
            drives: Vec::new(),
            place: None,
            entries: Vec::new(),
            opening: None,
            uploading: None,
            status: String::new(),
            first: 0,
            focus: 0,
            selected: BTreeSet::new(),
            name: String::new(),
            replacing: false,
            name_status: false,
        };
        request.name.clone_into(&mut chooser.name);
        chooser.apply_drives(drives);
        chooser
    }

    pub fn request(&self) -> &Request {
        &self.request
    }

    /// Opens the folder a chooser starts in, if it has one: a save chooser opens the client's Downloads folder
    /// when the client redirects it as a [`DOWNLOADS_DRIVE`] drive. Other choosers start on the drive list.
    pub fn start(&mut self) -> Option<Step> {
        if self.request.mode != Mode::Save || self.place.is_some() || self.opening.is_some() {
            return None;
        }
        let drive = self
            .drives
            .iter()
            .find(|drive| drive.name.eq_ignore_ascii_case(DOWNLOADS_DRIVE))?
            .id;
        Some(self.open(drive, Vec::new()))
    }

    /// Whether files are uploading, which leaves only cancelling.
    pub fn uploading(&self) -> bool {
        self.uploading.is_some()
    }

    /// Follows the drives the client redirects, and returns whether that changed the panel. A drive that goes away
    /// takes its folder with it.
    pub fn set_drives(&mut self, drives: Vec<Drive>) -> bool {
        if drives == self.drives {
            return false;
        }
        self.apply_drives(drives);
        true
    }

    fn apply_drives(&mut self, drives: Vec<Drive>) {
        let gone = |place: &Option<(u32, Vec<String>)>| {
            place
                .as_ref()
                .is_some_and(|(drive, _)| !drives.iter().any(|known| known.id == *drive))
        };
        if gone(&self.opening) {
            self.opening = None;
        }
        let removed = gone(&self.place);
        if removed || self.place.is_none() {
            self.place = None;
            self.entries.clear();
            self.reset_rows();
        }
        self.drives = drives;
        let hint = self.no_drives_hint();
        if removed {
            self.status = "The drive was disconnected.".to_owned();
        } else if self.drives.is_empty() && self.place.is_none() {
            self.status = hint;
        } else if self.status == hint {
            self.status.clear();
        }
    }

    fn no_drives_hint(&self) -> String {
        let client = if self.client.is_empty() {
            "The RDP client"
        } else {
            &self.client
        };
        format!("{client} redirects no drives. Turn on drive redirection in the RDP client, then reconnect.")
    }

    /// Takes the listing of the folder being opened: its entries, whether it had more than were listed, or why it
    /// could not be listed.
    pub fn listed(&mut self, result: Result<(Vec<Entry>, bool), String>) {
        let Some(place) = self.opening.take() else {
            return;
        };
        match result {
            Ok((mut entries, truncated)) => {
                entries.sort_by(|a, b| {
                    b.directory
                        .cmp(&a.directory)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
                self.status = if truncated {
                    format!("Showing the first {} items.", entries.len())
                } else if entries.is_empty() {
                    "This folder is empty.".to_owned()
                } else {
                    String::new()
                };
                self.entries = entries;
                self.place = Some(place);
                self.reset_rows();
            }
            Err(error) => self.status = error,
        }
    }

    /// Shows upload progress: `received` bytes of `total`.
    ///
    /// A folder upload reads the folder first, which shows until the copying starts.
    pub fn progress(&mut self, received: u64, total: u64) {
        self.uploading = Some((received, total));
        self.status = format!("Uploading {} of {}…", size_text(received), size_text(total));
    }

    /// The upload failed, for `error`; the files can be picked again.
    pub fn upload_failed(&mut self, error: String) {
        self.uploading = None;
        self.status = error;
    }

    /// The panel as it shows with `rows` rows.
    pub fn view(&self, rows: usize) -> View {
        let rows = rows.clamp(1, ROW_SLOTS);
        let first = self.first.min(self.len().saturating_sub(1));
        let mode = self.request.mode;
        let title = if self.request.title.is_empty() {
            match mode {
                Mode::Open => "Choose a file to upload",
                Mode::OpenMultiple => "Choose files to upload",
                Mode::Folder => "Choose a folder to upload",
                Mode::Save => "Choose where to save",
            }
            .to_owned()
        } else {
            self.request.title.clone()
        };
        let preposition = if mode == Mode::Save { "on" } else { "from" };
        let location = match &self.place {
            None => format!("Drives on {}", self.client_name()),
            Some((drive, path)) => {
                let mut location = self.drive_name(*drive).to_owned();
                for component in path {
                    location.push('\\');
                    location.push_str(component);
                }
                location
            }
        };
        let status = if self.opening.is_some() && self.uploading.is_none() {
            "Opening…".to_owned()
        } else {
            self.status.clone()
        };
        let idle = self.uploading.is_none();
        View {
            title: format!("{title} {preposition} {}", self.client_name()),
            location,
            status,
            rows: (first..self.len().min(first + rows))
                .map(|index| self.row(index))
                .collect(),
            action: match mode {
                Mode::Open | Mode::OpenMultiple => "Upload",
                Mode::Folder => "Upload folder",
                Mode::Save => "Save",
            }
            .to_owned(),
            name: (mode == Mode::Save).then(|| self.name.clone()),
            can_up: self.place.is_some() && idle,
            can_act: idle
                && match mode {
                    Mode::Open | Mode::OpenMultiple => !self.selected.is_empty(),
                    Mode::Folder => self.place.is_some(),
                    Mode::Save => self.place.is_some() && !self.name.trim().is_empty(),
                },
            can_page_up: 0 < first,
            can_page_down: first + rows < self.len(),
        }
    }

    /// Clicks row `slot` of the `rows` shown: a drive or folder opens, a file is picked.
    pub fn click(&mut self, slot: usize, rows: usize) -> Option<Step> {
        if self.uploading.is_some() || rows <= slot {
            return None;
        }
        let index = self.first.min(self.len().saturating_sub(1)) + slot;
        if self.len() <= index {
            return None;
        }
        self.focus = index;
        self.activate(index)
    }

    /// Goes to the folder above, or from a drive's root to the drive list.
    pub fn up(&mut self) -> Option<Step> {
        if self.uploading.is_some() {
            return None;
        }
        let (drive, path) = self.place.as_ref()?;
        if path.is_empty() {
            self.place = None;
            self.opening = None;
            self.entries.clear();
            self.reset_rows();
            let drives = std::mem::take(&mut self.drives);
            self.apply_drives(drives);
            return None;
        }
        let drive = *drive;
        let path = path[..path.len() - 1].to_vec();
        Some(self.open(drive, path))
    }

    /// Chooses the main button: uploads the picked files, uploads the folder shown, or saves.
    pub fn act(&mut self) -> Option<Step> {
        match self.request.mode {
            Mode::Open | Mode::OpenMultiple => self.upload(),
            Mode::Folder => self.upload_folder(),
            Mode::Save => self.save(),
        }
    }

    /// Uploads the folder shown.
    fn upload_folder(&mut self) -> Option<Step> {
        if self.uploading.is_some() {
            return None;
        }
        let (drive, path) = self.place.clone()?;
        let name = path
            .last()
            .cloned()
            .unwrap_or_else(|| self.drive_name(drive).to_owned());
        self.uploading = Some((0, 0));
        self.status = "Reading the folder…".to_owned();
        Some(Step::UploadFolder { drive, path, name })
    }

    /// Saves under the typed name in the folder shown. A file of that name is only replaced when the user saves
    /// again after being told it exists.
    fn save(&mut self) -> Option<Step> {
        let (drive, path) = self.place.clone()?;
        if let Some(error) = save_name_error(&self.name) {
            self.name_status(error);
            return None;
        }
        let existing = self
            .entries
            .iter()
            .find(|entry| entry.name.to_lowercase() == self.name.to_lowercase());
        let replace = match existing {
            Some(entry) if entry.directory => {
                let status = format!("{} is a folder.", entry.name);
                self.name_status(status);
                return None;
            }
            Some(entry) if !self.replacing => {
                let status = format!("{} already exists. Choose Save again to replace it.", entry.name);
                self.name_status(status);
                self.replacing = true;
                return None;
            }
            Some(_) => true,
            None => false,
        };
        let location = self.view(1).location;
        Some(Step::Save(Target {
            drive,
            path: path.into_iter().chain([self.name.clone()]).collect(),
            replace,
            location,
        }))
    }

    /// Types `text` into the file name of a save chooser, and returns whether it took it.
    pub fn type_text(&mut self, text: &str) -> bool {
        if self.request.mode != Mode::Save {
            return false;
        }
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        if !text.is_empty() && self.name.encode_utf16().count() + text.encode_utf16().count() <= 255 {
            self.name.push_str(&text);
            self.name_changed();
        }
        true
    }

    /// Whether the chooser takes typed text, as a save chooser's file name does.
    pub fn takes_text(&self) -> bool {
        self.request.mode == Mode::Save && self.uploading.is_none()
    }

    fn name_changed(&mut self) {
        self.replacing = false;
        if std::mem::take(&mut self.name_status) {
            self.status.clear();
        }
    }

    /// Shows `status` about the file name, which goes once the name changes.
    fn name_status(&mut self, status: String) {
        self.status = status;
        self.name_status = true;
    }

    /// Uploads the picked files.
    fn upload(&mut self) -> Option<Step> {
        if self.uploading.is_some() || self.selected.is_empty() {
            return None;
        }
        let (drive, path) = self.place.as_ref()?;
        let picks: Vec<Pick> = self
            .selected
            .iter()
            .filter_map(|&index| self.entries.get(index))
            .map(|entry| Pick {
                drive: *drive,
                path: path.iter().cloned().chain([entry.name.clone()]).collect(),
                size: entry.size,
            })
            .collect();
        let total = picks.iter().map(|pick| pick.size).sum();
        self.progress(0, total);
        Some(Step::Upload(picks))
    }

    /// Scrolls by `pages` of `rows` rows.
    pub fn page(&mut self, pages: isize, rows: usize) {
        let rows = rows.clamp(1, ROW_SLOTS);
        self.scroll(pages.saturating_mul(rows.cast_signed()), rows);
    }

    /// Scrolls by `lines` rows, down when positive, with `rows` rows shown; the focus stays on a shown row.
    pub fn scroll(&mut self, lines: isize, rows: usize) {
        let rows = rows.clamp(1, ROW_SLOTS);
        let last = self.len().saturating_sub(rows);
        let first = self.first.min(last);
        self.first = first.saturating_add_signed(lines).min(last);
        self.focus = self.focus.clamp(self.first, self.first + rows - 1);
    }

    /// Follows a key with `rows` rows shown, returning `None` for keys the panel leaves alone.
    pub fn key(&mut self, key: ChooserKey, rows: usize) -> Option<Option<Step>> {
        let rows = rows.clamp(1, ROW_SLOTS);
        if key == ChooserKey::Escape {
            return Some(Some(Step::Cancel));
        }
        if self.uploading.is_some() {
            return Some(None);
        }
        let len = self.len();
        let step = match key {
            ChooserKey::Up => {
                self.move_focus(self.focus.saturating_sub(1), rows);
                None
            }
            ChooserKey::Down => {
                self.move_focus((self.focus + 1).min(len.saturating_sub(1)), rows);
                None
            }
            ChooserKey::PageUp => {
                self.move_focus(self.focus.saturating_sub(rows), rows);
                None
            }
            ChooserKey::PageDown => {
                self.move_focus((self.focus + rows).min(len.saturating_sub(1)), rows);
                None
            }
            ChooserKey::Home => {
                self.move_focus(0, rows);
                None
            }
            ChooserKey::End => {
                self.move_focus(len.saturating_sub(1), rows);
                None
            }
            ChooserKey::Space if self.request.mode == Mode::Save => {
                self.type_text(" ");
                None
            }
            ChooserKey::Space => {
                if self.focus < len && self.place.is_some() && !self.entries[self.focus].directory {
                    self.toggle(self.focus);
                }
                None
            }
            ChooserKey::Enter => match self.request.mode {
                Mode::Open | Mode::OpenMultiple if !self.selected.is_empty() => self.upload(),
                Mode::Open | Mode::OpenMultiple if self.focus < len => {
                    let step = self.activate(self.focus);
                    step.or_else(|| self.upload())
                }
                Mode::Open | Mode::OpenMultiple => None,
                Mode::Folder => {
                    let folder =
                        self.place.is_none() || self.entries.get(self.focus).is_some_and(|entry| entry.directory);
                    if self.focus < len && folder {
                        self.activate(self.focus)
                    } else {
                        self.upload_folder()
                    }
                }
                Mode::Save => self.save(),
            },
            ChooserKey::Backspace if self.request.mode == Mode::Save && !self.name.is_empty() => {
                self.name.pop();
                self.name_changed();
                None
            }
            ChooserKey::Backspace => self.up(),
            ChooserKey::Escape => unreachable!("handled above"),
        };
        Some(step)
    }

    fn client_name(&self) -> &str {
        if self.client.is_empty() {
            "the client"
        } else {
            &self.client
        }
    }

    fn drive_name(&self, id: u32) -> &str {
        self.drives
            .iter()
            .find(|drive| drive.id == id)
            .map_or("Drive", |drive| drive.name.as_str())
    }

    fn len(&self) -> usize {
        if self.place.is_some() {
            self.entries.len()
        } else {
            self.drives.len()
        }
    }

    fn reset_rows(&mut self) {
        self.first = 0;
        self.focus = 0;
        self.selected.clear();
    }

    fn move_focus(&mut self, index: usize, rows: usize) {
        self.focus = index;
        if index < self.first {
            self.first = index;
        } else if self.first + rows <= index {
            self.first = index + 1 - rows;
        }
    }

    fn activate(&mut self, index: usize) -> Option<Step> {
        let Some((drive, path)) = &self.place else {
            let drive = self.drives.get(index)?.id;
            return Some(self.open(drive, Vec::new()));
        };
        let entry = self.entries.get(index)?;
        if entry.directory {
            let drive = *drive;
            let path = path.iter().cloned().chain([entry.name.clone()]).collect();
            return Some(self.open(drive, path));
        }
        match self.request.mode {
            Mode::Open | Mode::OpenMultiple => self.toggle(index),
            Mode::Folder => {}
            Mode::Save => {
                self.name = entry.name.clone();
                self.name_changed();
            }
        }
        None
    }

    fn toggle(&mut self, index: usize) {
        if self.request.mode == Mode::OpenMultiple {
            if !self.selected.remove(&index) {
                self.selected.insert(index);
            }
        } else if self.selected.contains(&index) {
            self.selected.clear();
        } else {
            self.selected = BTreeSet::from([index]);
        }
    }

    fn open(&mut self, drive: u32, path: Vec<String>) -> Step {
        self.opening = Some((drive, path.clone()));
        Step::Browse { drive, path }
    }

    fn row(&self, index: usize) -> Row {
        let focused = index == self.focus;
        if self.place.is_none() {
            return Row {
                kind: RowKind::Drive,
                name: self.drives[index].name.clone(),
                detail: String::new(),
                selected: false,
                focused,
                dimmed: false,
            };
        }
        let entry = &self.entries[index];
        Row {
            kind: if entry.directory {
                RowKind::Folder
            } else {
                RowKind::File
            },
            name: entry.name.clone(),
            detail: if entry.directory {
                String::new()
            } else {
                size_text(entry.size)
            },
            selected: self.selected.contains(&index),
            focused,
            dimmed: !entry.directory
                && (self.request.mode == Mode::Folder || !accepts(&self.request.accept, &entry.name)),
        }
    }
}

/// The keys the panel follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChooserKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Space,
    Enter,
    Backspace,
    Escape,
}

/// Why the client cannot take a file named `name`, or `None` when it can. Names follow Windows rules, which the other
/// clients' file systems also take.
pub fn save_name_error(name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return Some("Type a file name.".to_owned());
    }
    if name
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Some("A file name cannot hold \\ / : * ? \" < > or |.".to_owned());
    }
    if name.ends_with(['.', ' ']) {
        return Some("A file name cannot end with a dot or a space.".to_owned());
    }
    if 255 < name.encode_utf16().count() {
        return Some("The file name is too long.".to_owned());
    }
    if crate::upload::reserved_name(name) {
        return Some(format!("Windows keeps the name {name} for devices."));
    }
    None
}

/// Whether a file named `name` is one the page asks for, by `accept`'s extensions.
pub fn accepts(accept: &[String], name: &str) -> bool {
    let name = name.to_lowercase();
    accept.is_empty()
        || accept
            .iter()
            .any(|pattern| pattern == "*" || (pattern.starts_with('.') && name.ends_with(pattern.as_str())))
}

/// The extensions a page's `accept` attribute asks for, from CEF's filters and the extensions it found for each.
///
/// A filter is an extension such as `.png`, or a MIME type such as `image/*` that CEF lists extensions for, separated
/// by semicolons. A MIME type without any known extension takes any file, as a native chooser can only offer all files
/// for it.
pub fn accept_list(filters: &[String], extensions: &[String]) -> Vec<String> {
    let mut accept = Vec::new();
    for (index, filter) in filters.iter().enumerate() {
        let filter = filter.trim().to_lowercase();
        if filter.starts_with('.') {
            accept.push(filter);
            continue;
        }
        let known: Vec<String> = extensions
            .get(index)
            .map(|list| {
                list.split(';')
                    .map(|extension| extension.trim().to_lowercase())
                    .filter(|extension| extension.starts_with('.') && 1 < extension.len())
                    .collect()
            })
            .unwrap_or_default();
        if known.is_empty() {
            return Vec::new();
        }
        accept.extend(known);
    }
    accept.sort();
    accept.dedup();
    accept
}

/// `bytes` as a short size, such as `12 KB` or `3.4 MB`.
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    #[expect(clippy::cast_precision_loss, reason = "sizes show to one decimal")]
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while 1024.0 <= value && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(multiple: bool, accept: &[&str]) -> Request {
        let mode = if multiple { Mode::OpenMultiple } else { Mode::Open };
        with_mode(mode, accept)
    }

    fn with_mode(mode: Mode, accept: &[&str]) -> Request {
        Request {
            id: 7,
            tab: 1,
            mode,
            title: String::new(),
            accept: accept.iter().map(|&pattern| pattern.to_owned()).collect(),
            name: String::new(),
        }
    }

    fn drives() -> Vec<Drive> {
        vec![
            Drive {
                id: 3,
                name: "C".to_owned(),
            },
            Drive {
                id: 5,
                name: "Data".to_owned(),
            },
        ]
    }

    fn entry(name: &str, directory: bool, size: u64) -> Entry {
        Entry {
            name: name.to_owned(),
            directory,
            size,
        }
    }

    /// A chooser showing the root of drive 5, listed with `entries`.
    fn browsing(multiple: bool, entries: Vec<Entry>) -> Chooser {
        let mut chooser = Chooser::new(request(multiple, &[".png"]), "DESK", drives());
        assert_eq!(
            chooser.click(1, 10),
            Some(Step::Browse {
                drive: 5,
                path: Vec::new()
            })
        );
        chooser.listed(Ok((entries, false)));
        chooser
    }

    #[test]
    fn drives_open_into_sorted_folders_and_files_pick() {
        let mut chooser = browsing(
            false,
            vec![
                entry("zeta.png", false, 2048),
                entry("photos", true, 0),
                entry("Alpha.txt", false, 10),
            ],
        );
        let view = chooser.view(10);
        assert_eq!(view.location, "Data");
        let names: Vec<_> = view.rows.iter().map(|row| row.name.as_str()).collect();
        // oracle: folders come first, then names regardless of case.
        assert_eq!(names, ["photos", "Alpha.txt", "zeta.png"]);
        assert_eq!(view.rows[2].detail, "2.0 KB");
        // oracle: the page asked for PNG files, so the text file shows dimmed but can still be picked.
        assert!(view.rows[1].dimmed && !view.rows[2].dimmed);
        assert!(!view.can_act);

        assert_eq!(chooser.click(2, 10), None);
        assert_eq!(chooser.click(1, 10), None);
        // mutant: keeping the earlier pick in a single-file chooser would upload both files.
        assert_eq!(
            chooser.act(),
            Some(Step::Upload(vec![Pick {
                drive: 5,
                path: vec!["Alpha.txt".to_owned()],
                size: 10
            }]))
        );
        assert!(chooser.uploading());
        assert_eq!(chooser.click(0, 10), None, "rows wait while files upload");
    }

    #[test]
    fn multiple_choosers_pick_several_files_and_folders_nest() {
        let mut chooser = browsing(true, vec![entry("a.png", false, 1), entry("b.png", false, 2)]);
        chooser.click(0, 10);
        chooser.click(1, 10);
        let Some(Step::Upload(picks)) = chooser.act() else {
            panic!("an upload");
        };
        assert_eq!(picks.len(), 2);

        let mut chooser = browsing(true, vec![entry("photos", true, 0)]);
        assert_eq!(
            chooser.click(0, 10),
            Some(Step::Browse {
                drive: 5,
                path: vec!["photos".to_owned()]
            })
        );
        chooser.listed(Ok((vec![entry("cat.png", false, 5)], false)));
        assert_eq!(chooser.view(10).location, "Data\\photos");
        // oracle: up from a folder lists its parent, and up from a drive's root shows the drives without a request.
        assert_eq!(
            chooser.up(),
            Some(Step::Browse {
                drive: 5,
                path: Vec::new()
            })
        );
        chooser.listed(Ok((vec![entry("photos", true, 0)], false)));
        assert_eq!(chooser.up(), None);
        assert_eq!(chooser.view(10).location, "Drives on DESK");
        assert_eq!(chooser.view(10).rows.len(), 2);
    }

    #[test]
    fn listing_errors_keep_the_folder_and_say_why() {
        let mut chooser = browsing(false, vec![entry("photos", true, 0)]);
        chooser.click(0, 10);
        assert_eq!(chooser.view(10).status, "Opening…");
        chooser.listed(Err("Access is denied.".to_owned()));
        let view = chooser.view(10);
        assert_eq!(view.location, "Data");
        assert_eq!(view.status, "Access is denied.");
    }

    #[test]
    fn removed_drives_close_their_folder() {
        let mut chooser = browsing(false, vec![entry("a.png", false, 1)]);
        chooser.click(0, 10);
        assert!(chooser.set_drives(drives()[..1].to_vec()));
        let view = chooser.view(10);
        assert_eq!(view.location, "Drives on DESK");
        assert_eq!(view.status, "The drive was disconnected.");
        assert!(!view.can_act);

        let empty = Chooser::new(request(false, &[]), "", Vec::new());
        assert!(empty.view(10).status.starts_with("The RDP client redirects no drives"));
    }

    #[test]
    fn keys_move_page_and_pick() {
        let entries = (0..25)
            .map(|index| entry(&format!("{index:02}.png"), false, 1))
            .collect();
        let mut chooser = browsing(false, entries);
        assert_eq!(chooser.key(ChooserKey::PageDown, 10), Some(None));
        assert_eq!(chooser.key(ChooserKey::Down, 10), Some(None));
        let view = chooser.view(10);
        // oracle: the focused row, 11, scrolls into view as the last of ten rows.
        assert_eq!(view.rows.first().map(|row| row.name.as_str()), Some("02.png"));
        assert!(view.rows[9].focused);
        assert!(view.can_page_up && view.can_page_down);
        let Some(Some(Step::Upload(picks))) = chooser.key(ChooserKey::Enter, 10) else {
            panic!("Enter on a file uploads it");
        };
        assert_eq!(picks[0].path, ["11.png"]);
        assert_eq!(chooser.key(ChooserKey::Escape, 10), Some(Some(Step::Cancel)));

        let mut chooser = browsing(
            false,
            (0..25).map(|index| entry(&index.to_string(), false, 1)).collect(),
        );
        chooser.page(1, 10);
        chooser.page(1, 10);
        // mutant: paging past the end would leave rows blank.
        assert_eq!(chooser.view(10).rows.len(), 10);
        assert!(!chooser.view(10).can_page_down);
    }

    #[test]
    fn the_wheel_scrolls_by_rows_within_the_listing() {
        let entries = (0..25).map(|index| entry(&format!("{index:02}"), false, 1)).collect();
        let mut chooser = browsing(false, entries);
        chooser.scroll(3, 10);
        // oracle: three rows down shows rows 3 to 12, and the focus follows onto a shown row.
        let view = chooser.view(10);
        assert_eq!(view.rows.first().map(|row| row.name.as_str()), Some("03"));
        assert!(view.rows[0].focused);
        chooser.scroll(-1, 10);
        assert_eq!(chooser.view(10).rows.first().map(|row| row.name.as_str()), Some("02"));
        chooser.scroll(100, 10);
        // mutant: scrolling past the end would leave rows blank.
        assert_eq!(chooser.view(10).rows.first().map(|row| row.name.as_str()), Some("15"));
        chooser.scroll(-100, 10);
        assert_eq!(chooser.view(10).rows.first().map(|row| row.name.as_str()), Some("00"));
    }

    #[test]
    fn saves_start_in_the_clients_downloads_folder() {
        let mut with_downloads = drives();
        with_downloads.push(Drive {
            id: 27,
            name: "Downloads".to_owned(),
        });
        let mut chooser = Chooser::new(with_mode(Mode::Save, &[]), "DESK", with_downloads.clone());
        // oracle: the Downloads drive's root is listed first, as if the user had opened it.
        assert_eq!(
            chooser.start(),
            Some(Step::Browse {
                drive: 27,
                path: Vec::new()
            })
        );
        // mutant: starting again while the listing is on its way would list it twice.
        assert_eq!(chooser.start(), None);

        // Uploads start on the drive list, as does a save from a client that redirects no Downloads folder.
        let mut upload = Chooser::new(with_mode(Mode::Open, &[]), "DESK", with_downloads);
        assert_eq!(upload.start(), None);
        let mut save = Chooser::new(with_mode(Mode::Save, &[]), "DESK", drives());
        assert_eq!(save.start(), None);
    }

    /// A chooser of `mode` showing the root of drive 5, listed with `entries`.
    fn browsing_as(mode: Mode, name: &str, entries: Vec<Entry>) -> Chooser {
        let mut request = with_mode(mode, &[]);
        request.name = name.to_owned();
        let mut chooser = Chooser::new(request, "DESK", drives());
        chooser.click(1, 10);
        chooser.listed(Ok((entries, false)));
        chooser
    }

    #[test]
    fn folder_choosers_upload_the_folder_shown() {
        let mut chooser = Chooser::new(with_mode(Mode::Folder, &[]), "DESK", drives());
        let view = chooser.view(10);
        assert_eq!(view.title, "Choose a folder to upload from DESK");
        assert_eq!(view.action, "Upload folder");
        // oracle: the drive list is no folder to upload.
        assert!(!view.can_act);
        assert_eq!(chooser.act(), None);

        let mut chooser = browsing_as(
            Mode::Folder,
            "",
            vec![entry("photos", true, 0), entry("a.png", false, 1)],
        );
        let view = chooser.view(10);
        assert!(view.can_act);
        assert!(view.rows[1].dimmed, "files only show what the folder holds");
        assert_eq!(chooser.click(1, 10), None, "a file is not picked");
        // oracle: Enter on a folder opens it rather than uploading the one shown.
        chooser.key(ChooserKey::Home, 10);
        assert_eq!(
            chooser.key(ChooserKey::Enter, 10),
            Some(Some(Step::Browse {
                drive: 5,
                path: vec!["photos".to_owned()]
            }))
        );
        chooser.listed(Ok((vec![entry("cat.png", false, 5)], false)));
        assert_eq!(
            chooser.key(ChooserKey::Enter, 10),
            Some(Some(Step::UploadFolder {
                drive: 5,
                path: vec!["photos".to_owned()],
                name: "photos".to_owned()
            }))
        );
        assert_eq!(chooser.view(10).status, "Reading the folder\u{2026}");
        assert!(chooser.uploading());

        // mutant: a drive's root has no folder name, so it goes by the drive's.
        let mut chooser = browsing_as(Mode::Folder, "", Vec::new());
        assert!(matches!(chooser.act(), Some(Step::UploadFolder { name, .. }) if name == "Data"));
    }

    #[test]
    fn save_choosers_take_a_typed_name_in_the_folder_shown() {
        let chooser = Chooser::new(with_mode(Mode::Save, &[]), "DESK", drives());
        let view = chooser.view(10);
        assert_eq!(view.title, "Choose where to save on DESK");
        assert_eq!(view.action, "Save");
        assert_eq!(view.name.as_deref(), Some(""));
        assert!(!view.can_act, "no folder is shown");

        let mut chooser = browsing_as(
            Mode::Save,
            "report.pdf",
            vec![entry("old", true, 0), entry("notes.txt", false, 3)],
        );
        assert!(chooser.takes_text());
        assert!(chooser.view(10).can_act);
        // oracle: Backspace edits the name instead of going up.
        assert_eq!(chooser.key(ChooserKey::Backspace, 10), Some(None));
        assert!(chooser.type_text("f2"));
        assert_eq!(chooser.view(10).name.as_deref(), Some("report.pdf2"));
        assert_eq!(chooser.view(10).location, "Data");
        assert_eq!(
            chooser.key(ChooserKey::Enter, 10),
            Some(Some(Step::Save(Target {
                drive: 5,
                path: vec!["report.pdf2".to_owned()],
                replace: false,
                location: "Data".to_owned(),
            })))
        );

        // A file's row takes its name, which saves only once the user is told it is replaced.
        chooser.click(1, 10);
        assert_eq!(chooser.view(10).name.as_deref(), Some("notes.txt"));
        assert_eq!(chooser.act(), None);
        assert_eq!(
            chooser.view(10).status,
            "notes.txt already exists. Choose Save again to replace it."
        );
        // mutant: replacing without that second choice would overwrite the client's file unasked.
        assert!(matches!(chooser.act(), Some(Step::Save(Target { replace: true, .. }))));

        // oracle: typing after the warning asks again, and clears it.
        chooser.click(1, 10);
        chooser.act();
        chooser.type_text("x");
        assert_eq!(chooser.view(10).status, "");
        assert!(matches!(chooser.act(), Some(Step::Save(Target { replace: false, .. }))));

        chooser.click(0, 10);
        assert_eq!(chooser.view(10).location, "Data", "a folder opens on its own listing");
        let mut chooser = browsing_as(Mode::Save, "OLD", vec![entry("old", true, 0)]);
        assert_eq!(chooser.act(), None);
        assert_eq!(chooser.view(10).status, "old is a folder.");
    }

    #[test]
    fn save_names_follow_windows_rules() {
        assert_eq!(save_name_error("report.pdf"), None);
        assert_eq!(save_name_error(" leading space.txt"), None);
        for name in [
            "", "   ", "a/b", "a\\b", "what?", "tab\t", "dot.", "space ", "CON", "com1.txt",
        ] {
            assert!(save_name_error(name).is_some(), "{name:?}");
        }
        assert!(save_name_error(&"x".repeat(256)).is_some());
        let mut chooser = browsing_as(Mode::Save, "a:b", Vec::new());
        assert_eq!(chooser.act(), None);
        assert!(chooser.view(10).status.starts_with("A file name cannot hold"));
        // oracle: Backspace on an empty name goes up, as the name has nothing left to edit.
        chooser.key(ChooserKey::Backspace, 10);
        chooser.key(ChooserKey::Backspace, 10);
        chooser.key(ChooserKey::Backspace, 10);
        assert_eq!(chooser.key(ChooserKey::Backspace, 10), Some(None));
        assert_eq!(chooser.view(10).location, "Drives on DESK");
    }

    #[test]
    fn accept_lists_extensions_and_lets_unknown_types_take_anything() {
        let accept = accept_list(
            &[".PDF".to_owned(), "image/*".to_owned()],
            &[String::new(), ".png;.jpg;.JPEG".to_owned()],
        );
        assert_eq!(accept, [".jpeg", ".jpg", ".pdf", ".png"]);
        assert!(accepts(&accept, "Scan.JPEG"));
        assert!(!accepts(&accept, "notes.txt"));
        // oracle: a MIME type with no known extension can only offer every file.
        assert!(accept_list(&["application/x-custom".to_owned()], &[]).is_empty());
        assert!(accepts(&[], "anything"));
    }

    #[test]
    fn sizes_read_in_binary_units() {
        assert_eq!(size_text(512), "512 bytes");
        assert_eq!(size_text(1536), "1.5 KB");
        assert_eq!(size_text(20 * 1024 * 1024), "20 MB");
    }
}
