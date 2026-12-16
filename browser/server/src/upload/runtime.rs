//! The RDPDR side of uploads and saves: lists the client's redirected drives, copies the files and folders a chooser
//! picks, writes files the user saves there, and routes the channel's devices between these and downloads.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::*;
use ironrdp_server::{RdpdrServerBackend, RdpdrServerFactory, RdpdrServerMessage, ServerEvent, ServerEventSender};
use tokio::sync::mpsc::UnboundedSender;

use super::{Limits, listed_name, query_pattern, staging_name, wire_path};
use crate::files::{Drive, Entry, Pick};

/// Bytes read from the client per request.
const CHUNK: u32 = 64 * 1024;
/// How long the client may take to answer a request before its drives are given up on.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// The most entries a folder listing shows.
pub const MAX_ENTRIES: usize = 2000;
/// The most folders a folder upload takes, counting every level.
pub const MAX_FOLDERS: usize = 1000;
/// How deep folders of a folder upload may nest.
const MAX_DEPTH: usize = 32;

/// What an upload job came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A folder's entries, and whether it had more than [`MAX_ENTRIES`], or why it could not be listed.
    Listed {
        job: u64,
        result: Result<(Vec<Entry>, bool), String>,
    },
    /// The staged copies of the picked files, in order, or the staged copy of the picked folder; or why they could
    /// not be copied.
    Uploaded {
        job: u64,
        result: Result<Vec<PathBuf>, String>,
    },
    /// A file was written to the client, or why it could not be.
    Saved { job: u64, result: Result<(), String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Create,
    Directory,
    Read,
    Write,
    Close,
}

#[derive(Debug)]
struct Pending {
    device: u32,
    kind: Kind,
    since: Instant,
    /// The job the request is for, or `None` for closing a handle a stopped job left open.
    job: Option<u64>,
}

#[derive(Debug)]
enum Work {
    List {
        device: u32,
        path: Vec<String>,
        entries: Vec<Entry>,
        queried: bool,
        truncated: bool,
        done: bool,
    },
    /// Lists a folder and every folder in it, then copies what they hold.
    Walk {
        device: u32,
        root: Vec<String>,
        /// The name the page sees the folder under.
        name: String,
        /// Folders still to list, by path from the root.
        queue: VecDeque<Vec<String>>,
        /// The folder being listed.
        current: Option<Vec<String>>,
        queried: bool,
        done: bool,
        folders: Vec<Vec<String>>,
        /// The files found, by path from the root, and their sizes.
        files: Vec<(Vec<String>, u64)>,
        directory: PathBuf,
    },
    Upload {
        picks: Vec<Pick>,
        /// Where each pick is staged.
        targets: Vec<PathBuf>,
        /// The staged folder the page gets, or `None` when it gets the staged files.
        folder: Option<PathBuf>,
        /// The pick being copied.
        index: usize,
        offset: u64,
        received: u64,
        total: u64,
        file: Option<(File, PathBuf)>,
        /// The pick was read to its end; its handle closes before the next one opens.
        read: bool,
        directory: PathBuf,
        staged: Vec<PathBuf>,
    },
    /// Writes a browser file to the client.
    Save {
        device: u32,
        path: Vec<String>,
        /// Whether a client file of that name may be replaced.
        replace: bool,
        source: File,
        offset: u64,
        total: u64,
        /// The bytes of the write awaiting its completion.
        writing: usize,
        /// Every byte was written; the handle closes next.
        written: bool,
    },
}

#[derive(Debug)]
struct Job {
    id: u64,
    work: Work,
    /// The client handle the job has open, by device and file.
    open: Option<(u32, u32)>,
    /// Why the job stopped; it finishes once its handle is closed.
    error: Option<String>,
}

impl Job {
    /// Whether the job uses the client drive `device`.
    fn uses(&self, device: u32) -> bool {
        match &self.work {
            Work::List { device: used, .. } | Work::Walk { device: used, .. } | Work::Save { device: used, .. } => {
                *used == device
            }
            Work::Upload { picks, .. } => picks.iter().any(|pick| pick.drive == device),
        }
    }

    /// Stops the job for `error` unless it already stopped, forgetting its handle when the client's handles are gone.
    fn stop(&mut self, error: &str, handles_gone: bool) {
        if handles_gone {
            self.open = None;
        }
        self.error.get_or_insert_with(|| error.to_owned());
    }
}

#[derive(Debug)]
struct State {
    enabled: bool,
    root: PathBuf,
    limits: Limits,
    /// Bytes staged since the client connected.
    staged: u64,
    /// Counts connections, so callbacks of an earlier one change nothing.
    epoch: u64,
    sender: Option<UnboundedSender<ServerEvent>>,
    client: String,
    drives: BTreeMap<u32, String>,
    /// The one request awaiting its completion.
    pending: Option<Pending>,
    /// Handles of stopped jobs, closed before anything else is sent.
    stale: Vec<(u32, u32)>,
    /// The job of the file chooser, which a later one replaces.
    job: Option<Job>,
    /// Files to write to the client, in turn, while the chooser has no job.
    saves: VecDeque<Job>,
    next_job: u64,
    outcomes: VecDeque<Outcome>,
}

impl State {
    /// Every job, the chooser's first.
    fn jobs(&mut self) -> impl Iterator<Item = &mut Job> {
        self.job.iter_mut().chain(self.saves.iter_mut())
    }
}

/// Uploads from, and saves to, the client's redirected drives, shared by the browser and its RDP connection.
#[derive(Clone, Debug)]
pub struct Uploads(Arc<Mutex<State>>);

impl Uploads {
    /// Uploads staged under `profile`, taking the client's drives when `enabled`.
    pub fn new(profile: &Path, enabled: bool, limits: Limits) -> anyhow::Result<Self> {
        let limits = limits.validate()?;
        let root = profile.join("uploads");
        std::fs::create_dir_all(&root)?;
        Ok(Self(Arc::new(Mutex::new(State {
            enabled,
            root,
            limits,
            staged: 0,
            epoch: 0,
            sender: None,
            client: String::new(),
            drives: BTreeMap::new(),
            pending: None,
            stale: Vec::new(),
            job: None,
            saves: VecDeque::new(),
            next_job: 1,
            outcomes: VecDeque::new(),
        }))))
    }

    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }

    /// Counts the client's connections, which each name their drives anew.
    pub fn connection(&self) -> u64 {
        self.lock().epoch
    }

    /// The client's computer name, empty until it sends one.
    pub fn client_name(&self) -> String {
        self.lock().client.clone()
    }

    /// The drives the client redirects.
    pub fn drives(&self) -> Vec<Drive> {
        self.lock()
            .drives
            .iter()
            .map(|(&id, name)| Drive { id, name: name.clone() })
            .collect()
    }

    /// Bytes copied of the total, while files upload.
    pub fn progress(&self) -> Option<(u64, u64)> {
        match self.lock().job.as_ref().map(|job| &job.work) {
            Some(Work::Upload { received, total, .. }) => Some((*received, *total)),
            _ => None,
        }
    }

    /// The save being written, with the bytes written of its total.
    pub fn save_progress(&self) -> Option<(u64, u64, u64)> {
        let state = self.lock();
        match state.saves.front() {
            Some(Job {
                id,
                work: Work::Save { offset, total, .. },
                ..
            }) => Some((*id, *offset, *total)),
            _ => None,
        }
    }

    /// Lists the folder at `path` of drive `drive`, in place of any running chooser job, and returns the job's
    /// identifier.
    pub fn list(&self, drive: u32, path: Vec<String>) -> u64 {
        self.start(|_| Work::List {
            device: drive,
            path,
            entries: Vec::new(),
            queried: false,
            truncated: false,
            done: false,
        })
    }

    /// Copies `picks`, in place of any running chooser job, and returns the job's identifier.
    pub fn upload(&self, picks: Vec<Pick>) -> u64 {
        let total = picks.iter().map(|pick| pick.size).sum();
        self.start(|directory| Work::Upload {
            targets: picks
                .iter()
                .enumerate()
                .map(|(index, pick)| {
                    directory
                        .join(index.to_string())
                        .join(staging_name(pick.path.last().map_or("", String::as_str)))
                })
                .collect(),
            picks,
            folder: None,
            index: 0,
            offset: 0,
            received: 0,
            total,
            file: None,
            read: false,
            directory,
            staged: Vec::new(),
        })
    }

    /// Copies the folder at `path` of drive `drive` with everything in it, which the page sees as `name`, in place of
    /// any running chooser job, and returns the job's identifier.
    pub fn upload_folder(&self, drive: u32, path: Vec<String>, name: &str) -> u64 {
        self.start(|directory| Work::Walk {
            device: drive,
            root: path,
            name: staging_name(name),
            queue: VecDeque::from([Vec::new()]),
            current: None,
            queried: false,
            done: false,
            folders: Vec::new(),
            files: Vec::new(),
            directory,
        })
    }

    /// Writes the file at `source` to `path` of drive `drive`, replacing a file of that name only when `replace`, and
    /// returns the job's identifier. Saves go one after another and outlast the chooser's jobs.
    pub fn save(&self, drive: u32, path: Vec<String>, replace: bool, source: &Path) -> u64 {
        let mut state = self.lock();
        let id = state.next_job;
        state.next_job += 1;
        let opened = File::open(source).and_then(|file| Ok((file.metadata()?.len(), file)));
        let (total, source) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                tracing::warn!(%error, "Could not open a file to save on the client");
                state.outcomes.push_back(Outcome::Saved {
                    job: id,
                    result: Err("The browser could not read the file.".to_owned()),
                });
                return id;
            }
        };
        let error =
            (path.is_empty() || !state.drives.contains_key(&drive)).then(|| "The drive was disconnected.".to_owned());
        state.saves.push_back(Job {
            id,
            work: Work::Save {
                device: drive,
                path,
                replace,
                source,
                offset: 0,
                total,
                writing: 0,
                written: false,
            },
            open: None,
            error,
        });
        advance(&mut state);
        id
    }

    /// Stops the running chooser job, if any, without an outcome.
    pub fn cancel(&self) {
        let mut state = self.lock();
        stop_job(&mut state);
        advance(&mut state);
    }

    /// Takes what finished jobs came to. A request the client left unanswered too long ends every job, and the drives
    /// with them, as the channel's state is then unknown.
    // UNTESTED: an unanswered request ends its job after RESPONSE_TIMEOUT and forgets the drives.
    // Check with a client that holds a completion back when changing the timeout or the request bookkeeping.
    pub fn poll(&self) -> Vec<Outcome> {
        let mut state = self.lock();
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| RESPONSE_TIMEOUT <= pending.since.elapsed())
        {
            let device = state.pending.take().map(|pending| pending.device);
            tracing::warn!(?device, "Client drive stopped answering requests");
            state.drives.clear();
            state.stale.clear();
            for job in state.jobs() {
                job.stop("The client stopped answering.", true);
            }
            advance(&mut state);
        }
        state.outcomes.drain(..).collect()
    }

    /// Forgets the client that disconnected: its drives, the running jobs and every file staged from it.
    pub fn disconnected(&self) {
        let mut state = self.lock();
        state.drives.clear();
        state.pending = None;
        state.stale.clear();
        state.client.clear();
        let jobs: Vec<Job> = state.job.take().into_iter().chain(state.saves.drain(..)).collect();
        for job in jobs {
            discard(&job);
            state
                .outcomes
                .push_back(finished(job.id, &job.work, Err("The client disconnected.".to_owned())));
        }
        clear_staged(&mut state);
    }

    /// Forwards requests to the client through `sender`.
    pub fn set_sender(&self, sender: UnboundedSender<ServerEvent>) {
        self.lock().sender = Some(sender);
    }

    /// Starts a connection, forgetting the previous one's drives and requests.
    fn connect(&self) -> Connection {
        let mut state = self.lock();
        state.epoch += 1;
        state.drives.clear();
        state.pending = None;
        state.stale.clear();
        // Device identifiers of the new connection may name other drives, so no job carries over.
        for job in state.jobs() {
            job.stop("The client reconnected.", true);
        }
        advance(&mut state);
        Connection {
            uploads: self.clone(),
            epoch: state.epoch,
        }
    }

    /// Starts the chooser job `work` makes from the directory it may stage files in.
    fn start(&self, work: impl FnOnce(PathBuf) -> Work) -> u64 {
        let mut state = self.lock();
        stop_job(&mut state);
        let id = state.next_job;
        state.next_job += 1;
        let work = work(state.root.join(id.to_string()));
        let error = match &work {
            Work::List { device, .. } | Work::Walk { device, .. } if !state.drives.contains_key(device) => {
                Some("The drive was disconnected.".to_owned())
            }
            Work::Upload { picks, .. } if picks.is_empty() => Some("No file was picked.".to_owned()),
            Work::Upload { picks, .. } if state.limits.files < picks.len() => {
                Some(format!("Pick at most {} files.", state.limits.files))
            }
            Work::Upload { picks, .. } if picks.iter().any(|pick| !state.drives.contains_key(&pick.drive)) => {
                Some("The drive was disconnected.".to_owned())
            }
            _ => None,
        };
        state.job = Some(Job {
            id,
            work,
            open: None,
            error,
        });
        advance(&mut state);
        id
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("upload state poisoned")
    }
}

/// Stops the running chooser job, keeping its client handle to close.
fn stop_job(state: &mut State) {
    if let Some(job) = state.job.take() {
        if let Some(open) = job.open {
            state.stale.push(open);
        }
        discard(&job);
    }
}

/// Deletes what a job staged that the page will not get.
fn discard(job: &Job) {
    if let Work::Upload { directory, .. } | Work::Walk { directory, .. } = &job.work
        && let Err(error) = std::fs::remove_dir_all(directory)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "Could not delete an unfinished upload");
    }
}

fn clear_staged(state: &mut State) {
    state.staged = 0;
    let Ok(entries) = std::fs::read_dir(&state.root) else {
        return;
    };
    for entry in entries.flatten() {
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(%error, "Could not delete staged uploads");
        }
    }
}

fn finished(id: u64, work: &Work, error: Result<(), String>) -> Outcome {
    match work {
        Work::List { entries, truncated, .. } => Outcome::Listed {
            job: id,
            result: error.map(|()| (entries.clone(), *truncated)),
        },
        Work::Walk { .. } => Outcome::Uploaded {
            job: id,
            result: error.map(|()| Vec::new()),
        },
        Work::Upload { staged, folder, .. } => Outcome::Uploaded {
            job: id,
            result: error.map(|()| match folder {
                Some(folder) => vec![folder.clone()],
                None => staged.clone(),
            }),
        },
        Work::Save { .. } => Outcome::Saved { job: id, result: error },
    }
}

/// What a job does next.
enum Next {
    Send(u32, Kind, RdpdrServerMessage),
    /// Look again: the job changed without a request.
    Again,
    Done,
}

/// Sends the next request, unless one awaits its completion; finishes jobs once nothing is left to send for them.
///
/// The chooser's job goes first, as its user waits on it; saves go in turn while it has none.
fn advance(state: &mut State) {
    loop {
        if state.pending.is_some() {
            return;
        }
        if let Some((device, file_id)) = state.stale.pop() {
            let close = RdpdrServerMessage::Close {
                device_id: device,
                file_id,
            };
            if send(state, device, Kind::Close, None, close) {
                return;
            }
            continue;
        }
        let chooser = state.job.is_some();
        let Some(mut job) = (if chooser {
            state.job.take()
        } else {
            state.saves.pop_front()
        }) else {
            return;
        };
        let next = step(&mut job);
        let id = job.id;
        if let Next::Done = next {
            let error = job.error.clone().map_or(Ok(()), Err);
            if error.is_err() {
                discard(&job);
            }
            state.outcomes.push_back(finished(job.id, &job.work, error));
            continue;
        }
        if chooser {
            state.job = Some(job);
        } else {
            state.saves.push_front(job);
        }
        if let Next::Send(device, kind, message) = next
            && send(state, device, kind, Some(id), message)
        {
            return;
        }
    }
}

/// What `job` does next, which may change it.
fn step(job: &mut Job) -> Next {
    let closing = job.error.is_some()
        || matches!(
            job.work,
            Work::List { done: true, .. }
                | Work::Walk { done: true, .. }
                | Work::Upload { read: true, .. }
                | Work::Save { written: true, .. }
        );
    if closing && let Some((device, file_id)) = job.open {
        return Next::Send(
            device,
            Kind::Close,
            RdpdrServerMessage::Close {
                device_id: device,
                file_id,
            },
        );
    }
    if job.error.is_some() {
        return Next::Done;
    }
    match &mut job.work {
        Work::List { done: true, .. } | Work::Save { written: true, .. } => Next::Done,
        Work::List {
            device, path, queried, ..
        } => match job.open {
            None => open_folder(*device, path),
            Some((_, file_id)) => query_folder(*device, file_id, path, queried),
        },
        Work::Walk {
            device,
            root,
            queue,
            current,
            queried,
            ..
        } => {
            let folder = match current {
                Some(folder) => folder,
                None => match queue.pop_front() {
                    Some(next) => {
                        *queried = false;
                        current.insert(next)
                    }
                    None => {
                        walked(job);
                        return Next::Again;
                    }
                },
            };
            let path: Vec<String> = root.iter().chain(folder.iter()).cloned().collect();
            match job.open {
                None => open_folder(*device, &path),
                Some((_, file_id)) => query_folder(*device, file_id, &path, queried),
            }
        }
        Work::Upload { picks, index, .. } if picks.len() <= *index => Next::Done,
        Work::Upload {
            picks,
            targets,
            index,
            offset,
            file,
            ..
        } => {
            let pick = &picks[*index];
            if let Some((device, file_id)) = job.open {
                return Next::Send(
                    device,
                    Kind::Read,
                    RdpdrServerMessage::Read {
                        device_id: device,
                        file_id,
                        length: CHUNK,
                        offset: *offset,
                    },
                );
            }
            let path = &targets[*index];
            let created = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| File::create_new(path));
            match created {
                Ok(created) => {
                    *file = Some((created, path.clone()));
                    *offset = 0;
                    Next::Send(
                        pick.drive,
                        Kind::Create,
                        RdpdrServerMessage::Create {
                            device_id: pick.drive,
                            path: wire_path(&pick.path),
                            desired_access: DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY
                                | DesiredAccess::FILE_READ_ATTRIBUTES
                                | DesiredAccess::SYNCHRONIZE,
                            create_disposition: CreateDisposition::FILE_OPEN,
                            create_options: CreateOptions::FILE_NON_DIRECTORY_FILE
                                | CreateOptions::FILE_SEQUENTIAL_ONLY
                                | CreateOptions::FILE_SYNCHRONOUS_IO_NONALERT,
                        },
                    )
                }
                Err(error) => {
                    tracing::warn!(%error, "Could not stage an upload");
                    job.error = Some("The browser could not store the file.".to_owned());
                    Next::Again
                }
            }
        }
        Work::Save {
            device,
            path,
            replace,
            source,
            offset,
            total,
            writing,
            written,
        } => {
            let Some((_, file_id)) = job.open else {
                return Next::Send(
                    *device,
                    Kind::Create,
                    RdpdrServerMessage::Create {
                        device_id: *device,
                        path: wire_path(path),
                        desired_access: DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE | DesiredAccess::SYNCHRONIZE,
                        create_disposition: if *replace {
                            CreateDisposition::FILE_OVERWRITE_IF
                        } else {
                            CreateDisposition::FILE_CREATE
                        },
                        create_options: CreateOptions::FILE_NON_DIRECTORY_FILE
                            | CreateOptions::FILE_SEQUENTIAL_ONLY
                            | CreateOptions::FILE_SYNCHRONOUS_IO_NONALERT,
                    },
                );
            };
            if *total <= *offset {
                *written = true;
                return Next::Again;
            }
            let length = usize::try_from((*total - *offset).min(u64::from(CHUNK))).unwrap_or(CHUNK as usize);
            let mut data = vec![0; length];
            if let Err(error) = source.read_exact(&mut data) {
                tracing::warn!(%error, "Could not read a file to save on the client");
                job.error = Some("The file changed while it was saved.".to_owned());
                return Next::Again;
            }
            *writing = length;
            Next::Send(
                *device,
                Kind::Write,
                RdpdrServerMessage::Write {
                    device_id: *device,
                    file_id,
                    data,
                    offset: *offset,
                },
            )
        }
    }
}

fn open_folder(device: u32, path: &[String]) -> Next {
    Next::Send(
        device,
        Kind::Create,
        RdpdrServerMessage::Create {
            device_id: device,
            path: wire_path(path),
            desired_access: DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY
                | DesiredAccess::FILE_READ_ATTRIBUTES
                | DesiredAccess::SYNCHRONIZE,
            create_disposition: CreateDisposition::FILE_OPEN,
            create_options: CreateOptions::FILE_DIRECTORY_FILE | CreateOptions::FILE_SYNCHRONOUS_IO_NONALERT,
        },
    )
}

fn query_folder(device: u32, file_id: u32, path: &[String], queried: &mut bool) -> Next {
    let initial_query = !*queried;
    *queried = true;
    Next::Send(
        device,
        Kind::Directory,
        RdpdrServerMessage::QueryDirectory {
            device_id: device,
            file_id,
            info_class: FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
            path: if initial_query {
                query_pattern(path)
            } else {
                String::new()
            },
            initial_query,
        },
    )
}

/// Turns a folder walk that listed everything into the upload of what it found, staged under the folder's name.
fn walked(job: &mut Job) {
    let Work::Walk {
        device,
        root,
        name,
        folders,
        files,
        directory,
        ..
    } = &mut job.work
    else {
        return;
    };
    let staged = |path: &[String]| -> PathBuf { path.iter().map(|component| staging_name(component)).collect() };
    let folder = directory.join(name.as_str());
    let created = std::iter::once(folder.clone())
        .chain(folders.iter().map(|path| folder.join(staged(path))))
        .try_for_each(std::fs::create_dir_all);
    if let Err(error) = created {
        tracing::warn!(%error, "Could not stage a folder upload");
        job.error = Some("The browser could not store the folder.".to_owned());
        return;
    }
    let files = std::mem::take(files);
    let total = files.iter().map(|(_, size)| size).sum();
    job.work = Work::Upload {
        targets: files.iter().map(|(path, _)| folder.join(staged(path))).collect(),
        picks: files
            .into_iter()
            .map(|(path, size)| Pick {
                drive: *device,
                path: root.iter().cloned().chain(path).collect(),
                size,
            })
            .collect(),
        folder: Some(folder),
        index: 0,
        offset: 0,
        received: 0,
        total,
        file: None,
        read: false,
        directory: std::mem::take(directory),
        staged: Vec::new(),
    };
}

/// Sends `message` to the client, or stops every job when it cannot, as their requests then have nowhere to go.
fn send(state: &mut State, device: u32, kind: Kind, job: Option<u64>, message: RdpdrServerMessage) -> bool {
    let sent = state
        .sender
        .as_ref()
        .is_some_and(|sender| sender.send(ServerEvent::Rdpdr(message)).is_ok());
    if sent {
        state.pending = Some(Pending {
            device,
            kind,
            since: Instant::now(),
            job,
        });
        return true;
    }
    tracing::warn!("RDPDR channel unavailable for client drives");
    state.stale.clear();
    for job in state.jobs() {
        job.stop("The client's drives are unavailable.", true);
    }
    false
}

/// Why the client could not open a file or folder.
fn open_error(status: NtStatus) -> String {
    match status {
        NtStatus::ACCESS_DENIED => "Access is denied.".to_owned(),
        NtStatus::NO_SUCH_FILE | NtStatus::OBJECT_PATH_NOT_FOUND | NtStatus::OBJECT_NAME_INVALID => {
            "It no longer exists.".to_owned()
        }
        NtStatus::SHARING_VIOLATION => "Another program is using it.".to_owned(),
        NtStatus::FILE_IS_A_DIRECTORY => "It is a folder.".to_owned(),
        NtStatus::NOT_A_DIRECTORY => "It is not a folder.".to_owned(),
        status => format!("The client could not open it ({status:?})."),
    }
}

/// The RDPDR connection of the uploads, which only acts while its connection is the current one.
#[derive(Debug)]
struct Connection {
    uploads: Uploads,
    epoch: u64,
}

impl Connection {
    /// The state, while this connection is the current one.
    fn state(&self) -> Option<MutexGuard<'_, State>> {
        let state = self.uploads.lock();
        (state.epoch == self.epoch).then_some(state)
    }

    /// Takes the client's drive `device` for uploads, if enabled.
    fn announce(&self, device: &DeviceAnnounceHeader) -> bool {
        let Some(mut state) = self.state() else {
            return false;
        };
        if !state.enabled {
            return false;
        }
        let name = drive_name(device);
        tracing::info!(device_id = device.device_id(), %name, "Client drive announced for uploads");
        state.drives.insert(device.device_id(), name);
        true
    }

    fn remove(&self, ids: &[u32]) {
        let Some(mut state) = self.state() else {
            return;
        };
        for id in ids {
            state.drives.remove(id);
        }
        state.stale.retain(|(device, _)| !ids.contains(device));
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| ids.contains(&pending.device))
        {
            state.pending = None;
        }
        for job in state.jobs() {
            if job.open.is_some_and(|(device, _)| ids.contains(&device)) {
                job.open = None;
            }
            if ids.iter().any(|&id| job.uses(id)) {
                job.stop("The drive was disconnected.", false);
            }
        }
        advance(&mut state);
    }

    fn client_name(&self, name: &str) {
        if let Some(mut state) = self.state() {
            name.trim_end_matches('\0').clone_into(&mut state.client);
        }
    }

    /// Takes the completion of a request of `kind` to `device`, returning the state and the job it was for.
    fn complete(&self, device: u32, kind: Kind) -> Option<(MutexGuard<'_, State>, Option<u64>)> {
        let mut state = self.state()?;
        match &state.pending {
            Some(pending) if pending.device == device && pending.kind == kind => {
                let job = pending.job;
                state.pending = None;
                Some((state, job))
            }
            _ => {
                tracing::warn!(device, ?kind, "Unexpected upload completion");
                None
            }
        }
    }

    fn on_create(&self, response: &DeviceCreateResponse) {
        let device = response.device_io_reply.device_id;
        let Some((mut state, job)) = self.complete(device, Kind::Create) else {
            return;
        };
        let success = response.device_io_reply.io_status == NtStatus::SUCCESS;
        match current(&mut state, job) {
            Some(job) if success => job.open = Some((device, response.file_id)),
            Some(job) => {
                job.error = Some(match (&job.work, response.device_io_reply.io_status) {
                    (Work::Save { path, .. }, NtStatus::OBJECT_NAME_COLLISION) => {
                        format!("{} already exists.", path.last().map_or("", String::as_str))
                    }
                    (_, status) => open_error(status),
                });
            }
            None if success => state.stale.push((device, response.file_id)),
            None => {}
        }
        advance(&mut state);
    }

    fn on_directory(&self, response: &ClientDriveQueryDirectoryResponse) {
        let Some((mut state, job)) = self.complete(response.device_io_reply.device_id, Kind::Directory) else {
            return;
        };
        let limits = state.limits;
        let room = limits.session_bytes.saturating_sub(state.staged);
        if let Some(job) = current(&mut state, job) {
            let found = match (response.device_io_reply.io_status, &response.buffer) {
                (NtStatus::SUCCESS, Some(FileInformationClass::Directory(info))) => {
                    let attributes = &info.file_attributes;
                    let hidden = attributes
                        .intersects(FileAttributes::FILE_ATTRIBUTE_HIDDEN | FileAttributes::FILE_ATTRIBUTE_SYSTEM);
                    (listed_name(&info.file_name) && !hidden).then(|| Entry {
                        name: info.file_name.clone(),
                        directory: attributes.contains(FileAttributes::FILE_ATTRIBUTE_DIRECTORY),
                        size: u64::try_from(info.end_of_file).unwrap_or(0),
                    })
                }
                (NtStatus::NO_MORE_FILES | NtStatus::NO_SUCH_FILE, _) => {
                    if let Work::List { done, .. } | Work::Walk { done, .. } = &mut job.work {
                        *done = true;
                    }
                    None
                }
                (NtStatus::SUCCESS, _) => {
                    job.error = Some("The client sent a folder listing the browser cannot read.".to_owned());
                    None
                }
                (status, _) => {
                    job.error = Some(open_error(status));
                    None
                }
            };
            if let Some(entry) = found {
                let error = match &mut job.work {
                    Work::List {
                        entries,
                        truncated,
                        done,
                        ..
                    } => {
                        entries.push(entry);
                        if MAX_ENTRIES <= entries.len() {
                            *truncated = true;
                            *done = true;
                        }
                        None
                    }
                    Work::Walk {
                        current,
                        queue,
                        folders,
                        files,
                        ..
                    } => found_in_walk(
                        entry,
                        current.as_deref().unwrap_or_default(),
                        queue,
                        folders,
                        files,
                        limits,
                        room,
                    ),
                    _ => None,
                };
                if error.is_some() {
                    job.error = error;
                }
            }
        }
        advance(&mut state);
    }

    fn on_read(&self, response: &DeviceReadResponse) {
        let Some((mut state, job)) = self.complete(response.device_io_reply.device_id, Kind::Read) else {
            return;
        };
        let limits = state.limits;
        let staged = state.staged;
        let mut added = 0;
        if let Some(job) = current(&mut state, job)
            && let Work::Upload {
                picks,
                index,
                offset,
                received,
                file,
                read,
                staged: done,
                ..
            } = &mut job.work
        {
            let data = &response.read_data;
            match response.device_io_reply.io_status {
                NtStatus::SUCCESS if data.is_empty() => *read = true,
                NtStatus::END_OF_FILE => *read = true,
                NtStatus::SUCCESS if (CHUNK as usize) < data.len() => {
                    job.error = Some("The client sent more than the browser asked for.".to_owned());
                }
                NtStatus::SUCCESS => {
                    let length = data.len() as u64;
                    let name = picks[*index].path.last().cloned().unwrap_or_default();
                    if limits.file_bytes < *offset + length {
                        job.error = Some(format!(
                            "{name} is larger than the {} upload limit.",
                            crate::files::size_text(limits.file_bytes)
                        ));
                    } else if limits.session_bytes < staged + length {
                        job.error = Some("This session's upload limit is used up.".to_owned());
                    } else if let Some((handle, _)) = file.as_mut() {
                        match handle.write_all(data) {
                            Ok(()) => {
                                *offset += length;
                                *received += length;
                                added = length;
                            }
                            Err(error) => {
                                tracing::warn!(%error, "Could not stage an upload");
                                job.error = Some("The browser could not store the file.".to_owned());
                            }
                        }
                    }
                }
                status => {
                    let name = picks[*index].path.last().cloned().unwrap_or_default();
                    job.error = Some(format!("Could not read {name} ({status:?})."));
                }
            }
            if *read && let Some((handle, path)) = file.take() {
                match handle.sync_all() {
                    Ok(()) => done.push(path),
                    Err(error) => {
                        tracing::warn!(%error, "Could not stage an upload");
                        job.error = Some("The browser could not store the file.".to_owned());
                    }
                }
            }
        }
        state.staged += added;
        advance(&mut state);
    }

    fn on_write(&self, response: &DeviceWriteResponse) {
        let Some((mut state, job)) = self.complete(response.device_io_reply.device_id, Kind::Write) else {
            return;
        };
        if let Some(job) = current(&mut state, job)
            && let Work::Save {
                path, offset, writing, ..
            } = &mut job.work
        {
            let written = std::mem::take(writing);
            match response.device_io_reply.io_status {
                NtStatus::SUCCESS if response.length as usize == written => *offset += written as u64,
                NtStatus::SUCCESS => job.error = Some("The client wrote less than it was sent.".to_owned()),
                NtStatus::DISK_FULL => job.error = Some("The client's drive is full.".to_owned()),
                status => {
                    let name = path.last().cloned().unwrap_or_default();
                    job.error = Some(format!("Could not write {name} ({status:?})."));
                }
            }
        }
        advance(&mut state);
    }

    fn on_close(&self, response: &DeviceCloseResponse) {
        let device = response.device_io_response.device_id;
        let Some((mut state, job)) = self.complete(device, Kind::Close) else {
            return;
        };
        if let Some(job) = current(&mut state, job) {
            job.open = None;
            match &mut job.work {
                Work::Upload { index, read, .. } if *read => {
                    *read = false;
                    *index += 1;
                }
                Work::Walk { current, done, .. } if *done => {
                    *done = false;
                    *current = None;
                }
                _ => {}
            }
        }
        advance(&mut state);
    }

    fn reinitialize(&self) {
        if let Some(mut state) = self.state() {
            state.drives.clear();
            state.pending = None;
            state.stale.clear();
            for job in state.jobs() {
                job.stop("The client's drives were reset.", true);
            }
            advance(&mut state);
        }
    }
}

/// The running job, if it is the one `job` names.
fn current(state: &mut State, job: Option<u64>) -> Option<&mut Job> {
    state.jobs().find(|running| Some(running.id) == job)
}

/// Takes `entry` of the folder at `folder` into a folder walk, or says why the walk stops.
fn found_in_walk(
    entry: Entry,
    folder: &[String],
    queue: &mut VecDeque<Vec<String>>,
    folders: &mut Vec<Vec<String>>,
    files: &mut Vec<(Vec<String>, u64)>,
    limits: Limits,
    room: u64,
) -> Option<String> {
    let path: Vec<String> = folder.iter().cloned().chain([entry.name.clone()]).collect();
    if entry.directory {
        if MAX_DEPTH < path.len() {
            return Some("The folder is nested too deeply.".to_owned());
        }
        folders.push(path.clone());
        queue.push_back(path);
        return (MAX_FOLDERS < folders.len()).then(|| format!("The folder holds more than {MAX_FOLDERS} folders."));
    }
    if limits.file_bytes < entry.size {
        return Some(format!(
            "{} is larger than the {} upload limit.",
            entry.name,
            crate::files::size_text(limits.file_bytes)
        ));
    }
    files.push((path, entry.size));
    if limits.files < files.len() {
        return Some(format!("The folder holds more than {} files.", limits.files));
    }
    let total: u64 = files.iter().map(|(_, size)| size).sum();
    (room < total).then(|| "The folder is larger than this session's upload limit allows.".to_owned())
}

/// The name a client drive shows under: its full name, else its DOS name.
fn drive_name(device: &DeviceAnnounceHeader) -> String {
    let data = device.device_data();
    let end = data.iter().position(|&byte| byte == 0).unwrap_or(data.len());
    let full: String = String::from_utf8_lossy(&data[..end])
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    let full = full.trim();
    if full.is_empty() {
        device.preferred_dos_name().to_owned()
    } else {
        full.to_owned()
    }
}

/// Routes the RDPDR channel: the download drive to downloads, other client drives to uploads.
pub fn router(downloads: Box<dyn RdpdrServerFactory>, uploads: Uploads) -> Box<dyn RdpdrServerFactory> {
    Box::new(RouterFactory { downloads, uploads })
}

struct RouterFactory {
    downloads: Box<dyn RdpdrServerFactory>,
    uploads: Uploads,
}

impl ServerEventSender for RouterFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.downloads.set_sender(sender.clone());
        self.uploads.set_sender(sender);
    }
}

impl RdpdrServerFactory for RouterFactory {
    fn build_backend(&self) -> Box<dyn RdpdrServerBackend> {
        Box::new(Router {
            downloads: self.downloads.build_backend(),
            uploads: self.uploads.connect(),
            devices: BTreeSet::new(),
        })
    }
}

#[derive(Debug)]
struct Router {
    downloads: Box<dyn RdpdrServerBackend>,
    uploads: Connection,
    /// The devices uploads took.
    devices: BTreeSet<u32>,
}

impl_as_any!(Router);

impl Router {
    /// Splits `ids` into the upload devices, which it forgets, and the rest.
    fn split(&mut self, ids: &[u32]) -> (Vec<u32>, Vec<u32>) {
        let (ours, theirs): (Vec<u32>, Vec<u32>) = ids.iter().partition(|id| self.devices.contains(id));
        for id in &ours {
            self.devices.remove(id);
        }
        (ours, theirs)
    }
}

/// Routes completions of requests uploads never send to downloads, unless they name an upload device.
macro_rules! download_completions {
    ($($method:ident($ty:ty) => $($field:ident).+),* $(,)?) => {
        $(fn $method(&mut self, response: &$ty) -> PduResult<()> {
            if self.devices.contains(&response.$($field).+.device_id) {
                tracing::warn!("Unexpected upload completion");
                return Ok(());
            }
            self.downloads.$method(response)
        })*
    };
}

impl RdpdrServerBackend for Router {
    fn max_message_size(&self) -> Option<usize> {
        self.downloads.max_message_size()
    }

    fn on_device_announce(&mut self, devices: &[DeviceAnnounceHeader]) -> Vec<(u32, bool)> {
        let mut answers = self.downloads.on_device_announce(devices);
        for device in devices {
            let id = device.device_id();
            let accepted = answers.iter().any(|&(answered, accepted)| answered == id && accepted);
            if accepted
                || device.device_type() != DeviceType::Filesystem
                || device.preferred_dos_name() == "DL"
                || !self.uploads.announce(device)
            {
                continue;
            }
            self.devices.insert(id);
            match answers.iter_mut().find(|(answered, _)| *answered == id) {
                Some(answer) => answer.1 = true,
                None => answers.push((id, true)),
            }
        }
        answers
    }

    fn on_device_remove(&mut self, ids: &[u32]) {
        let (ours, theirs) = self.split(ids);
        self.uploads.remove(&ours);
        self.downloads.on_device_remove(&theirs);
    }

    fn try_on_device_remove(&mut self, ids: &[u32]) -> PduResult<()> {
        let (ours, theirs) = self.split(ids);
        self.uploads.remove(&ours);
        self.downloads.try_on_device_remove(&theirs)
    }

    fn on_reinitialize(&mut self, ids: &[u32]) -> PduResult<()> {
        let (_, theirs) = self.split(ids);
        self.devices.clear();
        self.uploads.reinitialize();
        self.downloads.on_reinitialize(&theirs)
    }

    fn on_client_name(&mut self, computer_name: &str) {
        self.uploads.client_name(computer_name);
        self.downloads.on_client_name(computer_name);
    }

    fn on_create_complete(&mut self, response: &DeviceCreateResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply.device_id) {
            self.uploads.on_create(response);
            return Ok(());
        }
        self.downloads.on_create_complete(response)
    }

    fn on_close_complete(&mut self, response: &DeviceCloseResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_response.device_id) {
            self.uploads.on_close(response);
            return Ok(());
        }
        self.downloads.on_close_complete(response)
    }

    fn on_read_complete(&mut self, response: &DeviceReadResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply.device_id) {
            self.uploads.on_read(response);
            return Ok(());
        }
        self.downloads.on_read_complete(response)
    }

    fn on_query_directory_complete(&mut self, response: &ClientDriveQueryDirectoryResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply.device_id) {
            self.uploads.on_directory(response);
            return Ok(());
        }
        self.downloads.on_query_directory_complete(response)
    }

    fn on_write_complete(&mut self, response: &DeviceWriteResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply.device_id) {
            self.uploads.on_write(response);
            return Ok(());
        }
        self.downloads.on_write_complete(response)
    }

    fn on_set_information_complete(&mut self, response: &ClientDriveSetInformationResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply().device_id) {
            tracing::warn!("Unexpected upload completion");
            return Ok(());
        }
        self.downloads.on_set_information_complete(response)
    }

    download_completions! {
        on_flush_buffers_complete(DeviceFlushBuffersResponse) => device_io_response,
        on_device_control_complete(DeviceControlResponse) => device_io_reply,
        on_query_information_complete(ClientDriveQueryInformationResponse) => device_io_response,
        on_notify_change_directory_complete(ClientDriveNotifyChangeDirectoryResponse) => device_io_reply,
        on_query_volume_information_complete(ClientDriveQueryVolumeInformationResponse) => device_io_reply,
        on_lock_control_complete(ClientDriveLockControlResponse) => device_io_reply,
        on_query_security_complete(ClientDriveQuerySecurityResponse) => device_io_response,
        on_set_security_complete(ClientDriveSetSecurityResponse) => device_io_response,
    }

    fn close(&mut self) {
        self.downloads.close();
    }
}
