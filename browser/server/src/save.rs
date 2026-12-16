//! Files the user saves on the client's redirected drives through the file panel: downloads and PDFs when the client
//! offers no download drive, and files pages save through a save chooser.
//!
//! Each file is staged in the browser profile and written to the client once it is complete and its place is chosen.
//! A page saving through a save chooser may write its file again later, as the File System Access API lets it, and
//! each version is written to the client once it has stopped changing.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::files::Target;

/// How long a page's file must stay unchanged before it is written to the client.
pub const SETTLE: Duration = Duration::from_millis(500);
/// The most files of pages watched at once; the oldest goes first.
const WATCHED: usize = 16;

/// What a staged file comes from.
#[derive(Debug)]
enum Source {
    /// A download, by its CEF identifier, written once complete.
    Download { id: u32, ready: bool },
    /// A PDF of a page, written once complete.
    Pdf { ready: bool },
    /// A file a page saves, written whenever it settles after a change.
    Page {
        /// The size and time of the version last written or being written.
        written: Option<(u64, SystemTime)>,
        /// The version seen last, and since when.
        seen: Option<((u64, SystemTime), Instant)>,
    },
}

#[derive(Debug)]
struct Save {
    id: u64,
    /// The file panel request that asks where it goes, while it shows or waits to.
    request: Option<u64>,
    name: String,
    staged: PathBuf,
    source: Source,
    target: Option<Target>,
    /// The client write under way.
    job: Option<u64>,
    /// Saved once, so later versions replace the client's file.
    saved: bool,
    /// Bytes a download received, and its size when the site gives one, while it runs.
    received: Option<(u64, Option<u64>)>,
}

/// A staged file to write to the client.
#[derive(Debug, PartialEq, Eq)]
pub struct Due {
    pub save: u64,
    pub drive: u32,
    pub path: Vec<String>,
    pub replace: bool,
    /// The file to write, which stays as it is until the write ends.
    pub source: PathBuf,
}

/// The saves of a browser run.
#[derive(Debug)]
pub struct Saves {
    root: PathBuf,
    client: String,
    next: u64,
    saves: Vec<Save>,
    /// How the latest save went, shown until another starts.
    latest: String,
}

impl Saves {
    /// Saves staged under `root`, which it creates.
    pub fn new(root: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            client: String::new(),
            next: 1,
            saves: Vec::new(),
            latest: String::new(),
        })
    }

    /// Names the client in what the status says.
    pub fn set_client(&mut self, client: &str) {
        client.clone_into(&mut self.client);
    }

    /// Stages the download `id` of a file named `name`, and returns the save and the path CEF writes the download to.
    pub fn download(&mut self, id: u32, name: &str) -> anyhow::Result<(u64, PathBuf)> {
        self.stage(name, Source::Download { id, ready: false })
    }

    /// Stages a PDF named `name`, and returns the save and the path the PDF is written to.
    pub fn pdf(&mut self, name: &str) -> anyhow::Result<(u64, PathBuf)> {
        self.stage(name, Source::Pdf { ready: false })
    }

    /// Stages the file a page saves through a save chooser at `target`, and returns the path the page writes it to.
    pub fn page(&mut self, target: Target) -> anyhow::Result<PathBuf> {
        let name = target.path.last().cloned().unwrap_or_default();
        let (id, path) = self.stage(
            &name,
            Source::Page {
                written: None,
                seen: None,
            },
        )?;
        self.set_target(id, target);
        let pages: Vec<u64> = self
            .saves
            .iter()
            .filter(|save| matches!(save.source, Source::Page { .. }) && save.job.is_none())
            .map(|save| save.id)
            .collect();
        for &old in pages.iter().rev().skip(WATCHED) {
            self.remove(old);
        }
        Ok(path)
    }

    fn stage(&mut self, name: &str, source: Source) -> anyhow::Result<(u64, PathBuf)> {
        let id = self.next;
        self.next += 1;
        let directory = self.root.join(id.to_string());
        std::fs::create_dir_all(&directory)?;
        let staged = directory.join(crate::upload::staging_name(name));
        self.saves.push(Save {
            id,
            request: None,
            name: name.to_owned(),
            staged: staged.clone(),
            source,
            target: None,
            job: None,
            saved: false,
            received: None,
        });
        Ok((id, staged))
    }

    /// Ties the save `id` to the file panel request that asks where it goes.
    pub fn set_request(&mut self, id: u64, request: u64) {
        if let Some(save) = self.get(id) {
            save.request = Some(request);
        }
    }

    /// The save the file panel request `request` asks the place of.
    pub fn for_request(&self, request: u64) -> Option<u64> {
        self.saves
            .iter()
            .find(|save| save.request == Some(request))
            .map(|save| save.id)
    }

    /// The save of the download `id`.
    pub fn for_download(&self, id: u32) -> Option<u64> {
        self.saves
            .iter()
            .find(|save| matches!(save.source, Source::Download { id: download, .. } if download == id))
            .map(|save| save.id)
    }

    /// The save whose PDF is written to `path`.
    pub fn for_pdf(&self, path: &Path) -> Option<u64> {
        self.saves
            .iter()
            .find(|save| matches!(save.source, Source::Pdf { .. }) && save.staged == path)
            .map(|save| save.id)
    }

    /// The download of the save `id` has received `received` bytes of `total`, if the site gave its size.
    pub fn downloaded(&mut self, id: u64, received: u64, total: Option<u64>) {
        if let Some(save) = self.get(id) {
            save.received = Some((received, total.filter(|&total| 0 < total)));
        }
    }

    /// The user chose where the save `id` goes.
    pub fn set_target(&mut self, id: u64, target: Target) {
        let Some(save) = self.get(id) else { return };
        save.request = None;
        save.target = Some(target);
        self.latest.clear();
    }

    /// The download or PDF of the save `id` is complete, or failed for `error`.
    pub fn finished(&mut self, id: u64, result: Result<(), String>) {
        let Some(save) = self.get(id) else { return };
        match result {
            Ok(()) => {
                if let Source::Download { ready, .. } | Source::Pdf { ready } = &mut save.source {
                    *ready = true;
                }
            }
            Err(error) => {
                let name = save.name.clone();
                let asked = save.request.is_some() || save.target.is_some();
                self.remove(id);
                if asked {
                    self.latest = format!("Could not save {name}: {error}");
                }
            }
        }
    }

    /// Forgets the save `id`, whose place the user declined to choose, and returns the download to cancel, if any.
    pub fn cancel(&mut self, id: u64) -> Option<u32> {
        let download = match self.get(id)?.source {
            Source::Download { id, ready: false } => Some(id),
            _ => None,
        };
        self.remove(id);
        download
    }

    /// The staged files due to be written to the client at `now`, which it then takes as being written.
    pub fn due(&mut self, now: Instant) -> Vec<Due> {
        let mut due = Vec::new();
        for save in &mut self.saves {
            let Some(target) = &save.target else { continue };
            if save.job.is_some() {
                continue;
            }
            let source = match &mut save.source {
                Source::Download { ready: true, .. } | Source::Pdf { ready: true } => save.staged.clone(),
                Source::Download { .. } | Source::Pdf { .. } => continue,
                Source::Page { written, seen } => {
                    let Some(version) = version(&save.staged) else { continue };
                    if *written == Some(version) {
                        continue;
                    }
                    match seen {
                        Some((last, since)) if *last == version => {
                            if now.saturating_duration_since(*since) < SETTLE {
                                continue;
                            }
                        }
                        _ => {
                            *seen = Some((version, now));
                            continue;
                        }
                    }
                    // The page may change its file again while it is written, so a copy is written.
                    let copy = save.staged.with_file_name(".written");
                    if std::fs::copy(&save.staged, &copy).is_err() {
                        continue;
                    }
                    *written = Some(version);
                    copy
                }
            };
            due.push(Due {
                save: save.id,
                drive: target.drive,
                path: target.path.clone(),
                replace: target.replace || save.saved,
                source,
            });
        }
        due
    }

    /// The client write `job` of the save `id` started.
    pub fn writing(&mut self, id: u64, job: u64) {
        if let Some(save) = self.get(id) {
            save.job = Some(job);
            self.latest.clear();
        }
    }

    /// The client write `job` ended with `result`.
    pub fn written(&mut self, job: u64, result: Result<(), String>) {
        let Some(save) = self.saves.iter_mut().find(|save| save.job == Some(job)) else {
            return;
        };
        save.job = None;
        let place = save
            .target
            .as_ref()
            .map_or(String::new(), |target| target.location.clone());
        let client = if self.client.is_empty() {
            "the client"
        } else {
            &self.client
        };
        self.latest = match &result {
            Ok(()) => format!("Saved {} to {place} on {client}", save.name),
            Err(error) => format!("Could not save {}: {error}", save.name),
        };
        let id = save.id;
        match (&save.source, result) {
            (Source::Page { .. }, Ok(())) => save.saved = true,
            // A version that failed is not written again until the page changes the file.
            (Source::Page { .. }, Err(_)) => {}
            _ => self.remove(id),
        }
    }

    /// What the bottom bar says about saves: the one being written, else the downloads still running for a place the
    /// user chose, else how the latest went.
    pub fn status(&self, writing: Option<(u64, u64, u64)>) -> String {
        if let Some(save) = self.saves.iter().find(|save| save.job.is_some()) {
            let progress = match writing {
                Some((job, done, total)) if Some(job) == save.job && 0 < total => {
                    format!(" ({}%)", done * 100 / total)
                }
                _ => String::new(),
            };
            return format!("Saving {}{progress}", save.name);
        }
        let downloading: Vec<&Save> = self.saves.iter().filter(|save| save.downloading()).collect();
        let Some(first) = downloading.first() else {
            return self.latest.clone();
        };
        let progress = match first.received {
            Some((received, Some(total))) => format!(" ({}%)", received.min(total) * 100 / total),
            Some((received, None)) => format!(" ({})", crate::files::size_text(received)),
            None => String::new(),
        };
        let more = match downloading.len() {
            1 => String::new(),
            2 => " and 1 more".to_owned(),
            count => format!(" and {} more", count - 1),
        };
        format!("Downloading {}{progress}{more}", first.name)
    }

    /// Whether the status is a result the user may close: no save is being written or downloaded.
    pub fn dismissable(&self) -> bool {
        !self.latest.is_empty() && !self.saves.iter().any(|save| save.job.is_some() || save.downloading())
    }

    /// Stops showing how the latest save went.
    pub fn dismiss(&mut self) {
        self.latest.clear();
    }

    /// Forgets every save, as the client that would get them disconnected.
    pub fn clear(&mut self) -> Vec<u32> {
        let downloads = self
            .saves
            .iter()
            .filter_map(|save| match save.source {
                Source::Download { id, ready: false } => Some(id),
                _ => None,
            })
            .collect();
        let ids: Vec<u64> = self.saves.iter().map(|save| save.id).collect();
        for id in ids {
            self.remove(id);
        }
        self.latest.clear();
        downloads
    }

    fn get(&mut self, id: u64) -> Option<&mut Save> {
        self.saves.iter_mut().find(|save| save.id == id)
    }

    fn remove(&mut self, id: u64) {
        let Some(index) = self.saves.iter().position(|save| save.id == id) else {
            return;
        };
        let save = self.saves.remove(index);
        if let Some(directory) = save.staged.parent() {
            // A staged file left behind goes with the profile when the browser exits.
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

/// The size and modification time of the file at `path`, if it exists.
fn version(path: &Path) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

impl Save {
    /// Whether it is a download still running for a place the user chose; until then the file panel shows instead.
    fn downloading(&self) -> bool {
        matches!(self.source, Source::Download { ready: false, .. }) && self.target.is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn saves() -> Saves {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ironrdp-browser-saves-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut saves = Saves::new(root).unwrap();
        saves.set_client("DESK");
        saves
    }

    fn target(name: &str, replace: bool) -> Target {
        Target {
            drive: 3,
            path: vec!["Users".to_owned(), name.to_owned()],
            replace,
            location: "C\\Users".to_owned(),
        }
    }

    #[test]
    fn downloads_are_written_once_complete_and_placed() {
        let mut saves = saves();
        let (save, path) = saves.download(7, "report.zip").unwrap();
        saves.set_request(save, 40);
        assert_eq!(saves.for_request(40), Some(save));
        assert_eq!(saves.for_download(7), Some(save));
        std::fs::write(&path, b"zip").unwrap();
        saves.finished(save, Ok(()));
        // oracle: a complete download waits for its place.
        assert!(saves.due(Instant::now()).is_empty());
        saves.set_target(save, target("report.zip", false));
        assert_eq!(saves.for_request(40), None, "the panel answered");
        let due = saves.due(Instant::now());
        assert_eq!(
            due,
            [Due {
                save,
                drive: 3,
                path: vec!["Users".to_owned(), "report.zip".to_owned()],
                replace: false,
                source: path.clone(),
            }]
        );
        saves.writing(save, 9);
        // mutant: offering a save again while its write runs would write it twice.
        assert!(saves.due(Instant::now()).is_empty());
        assert_eq!(saves.status(Some((9, 1, 4))), "Saving report.zip (25%)");
        saves.written(9, Ok(()));
        assert_eq!(saves.status(None), "Saved report.zip to C\\Users on DESK");
        // oracle: a written download leaves nothing staged.
        assert!(!path.exists());
        assert_eq!(saves.for_download(7), None);
    }

    #[test]
    fn running_downloads_show_progress_and_results_can_be_closed() {
        let mut saves = saves();
        let (save, path) = saves.download(7, "setup.exe").unwrap();
        saves.downloaded(save, 50, Some(200));
        // While the user picks a place, the file panel shows instead of the status.
        assert_eq!(saves.status(None), "");
        saves.set_target(save, target("setup.exe", false));
        // oracle: a quarter of the site's size received.
        assert_eq!(saves.status(None), "Downloading setup.exe (25%)");
        assert!(!saves.dismissable(), "a running download cannot be closed");
        saves.downloaded(save, 3_000_000, None);
        assert_eq!(saves.status(None), "Downloading setup.exe (2.9 MB)");
        let (other, _) = saves.download(8, "notes.txt").unwrap();
        saves.set_target(other, target("notes.txt", false));
        assert_eq!(saves.status(None), "Downloading setup.exe (2.9 MB) and 1 more");
        saves.cancel(other);

        std::fs::write(&path, b"exe").unwrap();
        saves.finished(save, Ok(()));
        saves.due(Instant::now());
        saves.writing(save, 4);
        assert!(!saves.dismissable(), "a running write cannot be closed");
        saves.written(4, Ok(()));
        assert!(saves.dismissable());
        saves.dismiss();
        // mutant: a result that stays after closing would keep the bottom bar open for good.
        assert_eq!(saves.status(None), "");
        assert!(!saves.dismissable());
    }

    #[test]
    fn unfinished_downloads_wait_and_cancelling_stops_them() {
        let mut saves = saves();
        let (save, path) = saves.download(7, "big.iso").unwrap();
        saves.set_target(save, target("big.iso", false));
        assert!(saves.due(Instant::now()).is_empty(), "the download is still running");
        assert_eq!(saves.cancel(save), Some(7));
        assert!(!path.parent().unwrap().exists());

        let (save, _) = saves.download(8, "gone.bin").unwrap();
        saves.set_request(save, 41);
        saves.finished(save, Err("the download stopped".to_owned()));
        assert_eq!(saves.for_request(41), None);
        assert_eq!(saves.status(None), "Could not save gone.bin: the download stopped");

        let (_, _) = saves.download(9, "a").unwrap();
        let (pdf, pdf_path) = saves.pdf("page.pdf").unwrap();
        assert_eq!(saves.for_pdf(&pdf_path), Some(pdf));
        // oracle: a disconnect stops the downloads still running and forgets the PDF.
        // mutant: keeping saves across a disconnect would write to drives the new connection may not offer.
        assert_eq!(saves.clear(), [9]);
        assert_eq!(saves.for_pdf(&pdf_path), None);
    }

    #[test]
    fn page_files_are_written_each_time_they_settle() {
        let mut saves = saves();
        let path = saves.page(target("notes.txt", false)).unwrap();
        let start = Instant::now();
        assert!(saves.due(start).is_empty(), "the page has not written the file");
        std::fs::write(&path, b"one").unwrap();
        assert!(saves.due(start).is_empty(), "the file just changed");
        assert!(saves.due(start + SETTLE / 2).is_empty());
        let due = saves.due(start + SETTLE);
        assert_eq!(due.len(), 1);
        assert!(!due[0].replace, "the user did not choose to replace a file");
        // oracle: a copy is written, so the page may change its file meanwhile.
        assert_ne!(due[0].source, path);
        assert_eq!(std::fs::read(&due[0].source).unwrap(), b"one");
        saves.writing(due[0].save, 1);
        saves.written(1, Ok(()));
        assert!(saves.due(start + SETTLE * 4).is_empty(), "nothing changed");

        std::fs::write(&path, b"second").unwrap();
        let later = start + SETTLE * 5;
        assert!(saves.due(later).is_empty());
        let due = saves.due(later + SETTLE);
        // mutant: a later version that did not replace the first would fail on the client.
        assert!(due[0].replace);
        assert_eq!(std::fs::read(&due[0].source).unwrap(), b"second");
    }
}
