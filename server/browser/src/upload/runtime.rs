//! The RDPDR side of uploads: lists the client's redirected drives, copies the files a chooser picks, and routes the
//! channel's devices between uploads and downloads.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::Write as _;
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

/// What an upload job came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A folder's entries, and whether it had more than [`MAX_ENTRIES`], or why it could not be listed.
    Listed {
        job: u64,
        result: Result<(Vec<Entry>, bool), String>,
    },
    /// The staged copies of the picked files, in order, or why they could not be copied.
    Uploaded {
        job: u64,
        result: Result<Vec<PathBuf>, String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Create,
    Directory,
    Read,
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
    Upload {
        picks: Vec<Pick>,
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
    job: Option<Job>,
    next_job: u64,
    outcomes: VecDeque<Outcome>,
}

/// Uploads from the client's redirected drives, shared by the browser and its RDP connection.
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
            next_job: 1,
            outcomes: VecDeque::new(),
        }))))
    }

    pub fn enabled(&self) -> bool {
        self.lock().enabled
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

    /// Lists the folder at `path` of drive `drive`, in place of any running job, and returns the job's identifier.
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

    /// Copies `picks`, in place of any running job, and returns the job's identifier.
    pub fn upload(&self, picks: Vec<Pick>) -> u64 {
        let total = picks.iter().map(|pick| pick.size).sum();
        self.start(|directory| Work::Upload {
            picks,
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

    /// Stops the running job, if any, without an outcome.
    pub fn cancel(&self) {
        let mut state = self.lock();
        stop_job(&mut state);
        advance(&mut state);
    }

    /// Takes what finished jobs came to. A request the client left unanswered too long ends its job, and the drives
    /// with it, as the channel's state is then unknown.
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
            tracing::warn!(?device, "Client drive stopped answering upload requests");
            state.drives.clear();
            state.stale.clear();
            if let Some(job) = state.job.as_mut() {
                job.open = None;
                job.error
                    .get_or_insert_with(|| "The client stopped answering.".to_owned());
            }
            advance(&mut state);
        }
        state.outcomes.drain(..).collect()
    }

    /// Forgets the client that disconnected: its drives, the running job and every file staged from it.
    pub fn disconnected(&self) {
        let mut state = self.lock();
        state.drives.clear();
        state.pending = None;
        state.stale.clear();
        state.client.clear();
        if let Some(job) = state.job.take() {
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
        if let Some(job) = state.job.as_mut() {
            job.open = None;
            job.error.get_or_insert_with(|| "The client reconnected.".to_owned());
        }
        advance(&mut state);
        Connection {
            uploads: self.clone(),
            epoch: state.epoch,
        }
    }

    /// Starts the job `work` makes from the directory it may stage files in.
    fn start(&self, work: impl FnOnce(PathBuf) -> Work) -> u64 {
        let mut state = self.lock();
        stop_job(&mut state);
        let id = state.next_job;
        state.next_job += 1;
        let work = work(state.root.join(id.to_string()));
        let error = match &work {
            Work::List { device, .. } if !state.drives.contains_key(device) => {
                Some("The drive was disconnected.".to_owned())
            }
            Work::List { .. } => None,
            Work::Upload { picks, .. } if picks.is_empty() => Some("No file was picked.".to_owned()),
            Work::Upload { picks, .. } if state.limits.files < picks.len() => {
                Some(format!("Pick at most {} files.", state.limits.files))
            }
            Work::Upload { picks, .. } if picks.iter().any(|pick| !state.drives.contains_key(&pick.drive)) => {
                Some("The drive was disconnected.".to_owned())
            }
            Work::Upload { .. } => None,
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

/// Stops the running job, keeping its client handle to close.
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
    if let Work::Upload { directory, .. } = &job.work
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
        Work::Upload { staged, .. } => Outcome::Uploaded {
            job: id,
            result: error.map(|()| staged.clone()),
        },
    }
}

/// Sends the next request, unless one awaits its completion; finishes the job once nothing is left to send for it.
fn advance(state: &mut State) {
    if state.pending.is_some() {
        return;
    }
    if let Some((device, file_id)) = state.stale.pop() {
        send(
            state,
            device,
            Kind::Close,
            None,
            RdpdrServerMessage::Close {
                device_id: device,
                file_id,
            },
        );
        return;
    }
    let Some(job) = state.job.as_mut() else {
        return;
    };
    let id = job.id;
    let closing = job.error.is_some()
        || matches!(
            job.work,
            Work::List { done: true, .. } | Work::Upload { read: true, .. }
        );
    if closing && let Some((device, file_id)) = job.open {
        send(
            state,
            device,
            Kind::Close,
            Some(id),
            RdpdrServerMessage::Close {
                device_id: device,
                file_id,
            },
        );
        return;
    }
    let next = match &mut job.work {
        _ if job.error.is_some() => None,
        Work::List { done: true, .. } => None,
        Work::List {
            device, path, queried, ..
        } => Some(if job.open.is_none() {
            (
                *device,
                Kind::Create,
                RdpdrServerMessage::Create {
                    device_id: *device,
                    path: wire_path(path),
                    desired_access: DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY
                        | DesiredAccess::FILE_READ_ATTRIBUTES
                        | DesiredAccess::SYNCHRONIZE,
                    create_disposition: CreateDisposition::FILE_OPEN,
                    create_options: CreateOptions::FILE_DIRECTORY_FILE | CreateOptions::FILE_SYNCHRONOUS_IO_NONALERT,
                },
            )
        } else {
            let initial_query = !*queried;
            *queried = true;
            let file_id = job.open.map_or(0, |(_, file_id)| file_id);
            (
                *device,
                Kind::Directory,
                RdpdrServerMessage::QueryDirectory {
                    device_id: *device,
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
        }),
        Work::Upload { picks, index, .. } if picks.len() <= *index => None,
        Work::Upload {
            picks,
            index,
            offset,
            file,
            directory,
            ..
        } => {
            let pick = &picks[*index];
            match job.open {
                Some((device, file_id)) => Some((
                    device,
                    Kind::Read,
                    RdpdrServerMessage::Read {
                        device_id: device,
                        file_id,
                        length: CHUNK,
                        offset: *offset,
                    },
                )),
                None => {
                    let name = staging_name(pick.path.last().map_or("", String::as_str));
                    let path = directory.join(index.to_string()).join(name);
                    let created = path
                        .parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|()| File::create_new(&path));
                    match created {
                        Ok(created) => {
                            *file = Some((created, path));
                            *offset = 0;
                            Some((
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
                            ))
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Could not stage an upload");
                            job.error = Some("The browser could not store the file.".to_owned());
                            None
                        }
                    }
                }
            }
        }
    };
    match next {
        Some((device, kind, message)) => send(state, device, kind, Some(id), message),
        None => {
            let job = state.job.take().expect("the running job");
            let error = job.error.clone().map_or(Ok(()), Err);
            if error.is_err() {
                discard(&job);
            }
            state.outcomes.push_back(finished(job.id, &job.work, error));
        }
    }
}

fn send(state: &mut State, device: u32, kind: Kind, job: Option<u64>, message: RdpdrServerMessage) {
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
        return;
    }
    tracing::warn!("RDPDR channel unavailable for uploads");
    state.stale.clear();
    if let Some(job) = state.job.as_mut() {
        job.open = None;
        job.error
            .get_or_insert_with(|| "The client's drives are unavailable.".to_owned());
    }
    if state.job.is_some() {
        advance(state);
    }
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
        if let Some(job) = state.job.as_mut() {
            let used = match &job.work {
                Work::List { device, .. } => ids.contains(device),
                Work::Upload { picks, .. } => picks.iter().any(|pick| ids.contains(&pick.drive)),
            };
            if job.open.is_some_and(|(device, _)| ids.contains(&device)) {
                job.open = None;
            }
            if used {
                job.error
                    .get_or_insert_with(|| "The drive was disconnected.".to_owned());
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
                job.error = Some(open_error(response.device_io_reply.io_status));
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
        if let Some(job) = current(&mut state, job)
            && let Work::List {
                entries,
                truncated,
                done,
                ..
            } = &mut job.work
        {
            match (response.device_io_reply.io_status, &response.buffer) {
                (NtStatus::SUCCESS, Some(FileInformationClass::Directory(info))) => {
                    let attributes = &info.file_attributes;
                    let hidden = attributes
                        .intersects(FileAttributes::FILE_ATTRIBUTE_HIDDEN | FileAttributes::FILE_ATTRIBUTE_SYSTEM);
                    if listed_name(&info.file_name) && !hidden {
                        entries.push(Entry {
                            name: info.file_name.clone(),
                            directory: attributes.contains(FileAttributes::FILE_ATTRIBUTE_DIRECTORY),
                            size: u64::try_from(info.end_of_file).unwrap_or(0),
                        });
                        if MAX_ENTRIES <= entries.len() {
                            *truncated = true;
                            *done = true;
                        }
                    }
                }
                (NtStatus::NO_MORE_FILES | NtStatus::NO_SUCH_FILE, _) => *done = true,
                (NtStatus::SUCCESS, _) => {
                    job.error = Some("The client sent a folder listing the browser cannot read.".to_owned());
                }
                (status, _) => job.error = Some(open_error(status)),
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

    fn on_close(&self, response: &DeviceCloseResponse) {
        let device = response.device_io_response.device_id;
        let Some((mut state, job)) = self.complete(device, Kind::Close) else {
            return;
        };
        if let Some(job) = current(&mut state, job) {
            job.open = None;
            if let Work::Upload { index, read, .. } = &mut job.work
                && *read
            {
                *read = false;
                *index += 1;
            }
        }
        advance(&mut state);
    }

    fn reinitialize(&self) {
        if let Some(mut state) = self.state() {
            state.drives.clear();
            state.pending = None;
            state.stale.clear();
            if let Some(job) = state.job.as_mut() {
                job.open = None;
                job.error
                    .get_or_insert_with(|| "The client's drives were reset.".to_owned());
            }
            advance(&mut state);
        }
    }
}

/// The running job, if it is the one `job` names.
fn current(state: &mut State, job: Option<u64>) -> Option<&mut Job> {
    state.job.as_mut().filter(|running| Some(running.id) == job)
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

    fn on_set_information_complete(&mut self, response: &ClientDriveSetInformationResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply().device_id) {
            tracing::warn!("Unexpected upload completion");
            return Ok(());
        }
        self.downloads.on_set_information_complete(response)
    }

    download_completions! {
        on_write_complete(DeviceWriteResponse) => device_io_reply,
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
