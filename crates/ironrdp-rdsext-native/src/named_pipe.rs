//! Bridges the pipes shared over named pipe redirection to local pipe servers.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use ironrdp_rdsext::named_pipe::client::NamedPipeHandler;
use ironrdp_rdsext::named_pipe::pdu::{PipeId, PipeName};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// How long Windows App waits for the server to answer an open pipe request before it forgets the pipe.
pub const OPEN_PIPE_TIMEOUT: Duration = Duration::from_secs(20);

/// How many bytes from the session a pipe may hold while its local end is not reading; a pipe past it is closed.
pub const MAX_QUEUED_BYTES: usize = 1024 * 1024;

/// Tells apart successive pipes that reuse a [`PipeId`].
///
/// An event about a pipe that is gone, still queued when the processor reuses its identifier, carries the old
/// generation, and [`PipeBridgeHandle::is_current`] turns it away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeGeneration(u64);

/// A local pipe to share with the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedPipe {
    /// The pipe name, without the `\\.\pipe\` prefix.
    pub name: String,
    /// The value of the open pipe request's `targetProcessId` field; Windows App passes the one its caller supplies.
    pub target_process_id: u32,
}

/// What the session loop must do on the named pipe channel's processor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeEvent {
    /// Share a pipe with `NamedPipeClient::share_pipe`, then report its identifier with
    /// [`PipeBridgeHandle::pipe_shared`].
    Share { name: PipeName, target_process_id: u32 },
    /// Send a message read from the local end of a pipe with `NamedPipeClient::send_message`.
    Message {
        pipe_id: PipeId,
        generation: PipeGeneration,
        data: Vec<u8>,
    },
    /// The local end of a pipe broke, could not be opened, or fell [`MAX_QUEUED_BYTES`] behind: close it with
    /// `NamedPipeClient::close_pipe`, then report it with [`PipeBridgeHandle::pipe_removed`].
    Close {
        pipe_id: PipeId,
        generation: PipeGeneration,
    },
    /// The server did not answer the open pipe request in time: forget the pipe with `NamedPipeClient::abandon_pipe`,
    /// then report it with [`PipeBridgeHandle::pipe_removed`].
    OpenTimedOut {
        pipe_id: PipeId,
        generation: PipeGeneration,
    },
}

/// The [`NamedPipeHandler`] that connects shared pipes to local pipe servers.
///
/// When the channel is ready, the bridge asks the session loop to share each configured pipe.
/// When a session process connects to a shared pipe, the bridge opens `\\.\pipe\<name>` as a client of the local
/// pipe server and moves messages both ways until either end goes away.
/// Outside Windows there are no such pipes, so the bridge asks to close each pipe the session connects to.
///
/// The bridge runs its I/O on `runtime` and reports what the session loop must send as [`PipeEvent`]s.
/// The session loop applies only the events [`PipeBridgeHandle::is_current`] accepts.
pub struct PipeBridge {
    pipes: Vec<SharedPipe>,
    handle: PipeBridgeHandle,
}

impl core::fmt::Debug for PipeBridge {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PipeBridge")
            .field("pipes", &self.pipes)
            .finish_non_exhaustive()
    }
}

/// The session loop's side of a [`PipeBridge`], which tracks the identifiers the processor assigns.
#[derive(Clone)]
pub struct PipeBridgeHandle {
    state: Arc<Mutex<State>>,
    events: mpsc::Sender<PipeEvent>,
    runtime: Handle,
}

impl core::fmt::Debug for PipeBridgeHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PipeBridgeHandle").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    pipes: BTreeMap<PipeId, Entry>,
    /// Tells apart successive pipes that reuse an identifier.
    next_serial: u64,
}

struct Entry {
    name: String,
    serial: u64,
    /// Whether the open pipe result is still outstanding.
    open_pending: bool,
    connection: Option<Connection>,
}

struct Connection {
    writes: mpsc::UnboundedSender<Vec<u8>>,
    /// Bytes in `writes` that the local end has not taken yet.
    queued: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl PipeBridge {
    /// Creates a bridge that shares `pipes`, runs its I/O on `runtime`, and sends its events to `events`.
    pub fn new(pipes: Vec<SharedPipe>, events: mpsc::Sender<PipeEvent>, runtime: Handle) -> (Self, PipeBridgeHandle) {
        let handle = PipeBridgeHandle {
            state: Arc::default(),
            events,
            runtime,
        };
        (
            Self {
                pipes,
                handle: handle.clone(),
            },
            handle,
        )
    }
}

impl PipeBridgeHandle {
    /// The processor shared the pipe `name` as `pipe_id`; the open pipe result is due within [`OPEN_PIPE_TIMEOUT`].
    pub fn pipe_shared(&self, pipe_id: PipeId, name: &str) {
        let serial = {
            let mut state = self.lock();
            let serial = state.next_serial;
            state.next_serial += 1;
            state.pipes.insert(
                pipe_id,
                Entry {
                    name: name.to_owned(),
                    serial,
                    open_pending: true,
                    connection: None,
                },
            );
            serial
        };

        let state = Arc::clone(&self.state);
        let events = self.events.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(OPEN_PIPE_TIMEOUT).await;
            let timed_out = state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pipes
                .get(&pipe_id)
                .is_some_and(|entry| entry.serial == serial && entry.open_pending);
            if timed_out {
                warn!(
                    pipe_id = pipe_id.0,
                    "The server did not answer an open pipe request in time"
                );
                let _ = events
                    .send(PipeEvent::OpenTimedOut {
                        pipe_id,
                        generation: PipeGeneration(serial),
                    })
                    .await;
            }
        });
    }

    /// The processor no longer shares `pipe_id`; its local connection, if any, closes.
    pub fn pipe_removed(&self, pipe_id: PipeId) {
        self.lock().pipes.remove(&pipe_id);
    }

    /// Whether `event` is about a pipe the bridge still shares, rather than an earlier pipe that had its identifier.
    ///
    /// A share request is always current.
    pub fn is_current(&self, event: &PipeEvent) -> bool {
        let (pipe_id, generation) = match event {
            PipeEvent::Share { .. } => return true,
            PipeEvent::Message {
                pipe_id, generation, ..
            }
            | PipeEvent::Close { pipe_id, generation }
            | PipeEvent::OpenTimedOut { pipe_id, generation } => (*pipe_id, *generation),
        };
        self.lock()
            .pipes
            .get(&pipe_id)
            .is_some_and(|entry| PipeGeneration(entry.serial) == generation)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues an event from a synchronous callback, waiting on the runtime if the queue is full.
    fn post(&self, event: PipeEvent) {
        match self.events.try_send(event) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(event)) => {
                let events = self.events.clone();
                self.runtime.spawn(async move {
                    let _ = events.send(event).await;
                });
            }
        }
    }
}

impl NamedPipeHandler for PipeBridge {
    fn ready(&mut self, version: u32) {
        debug!(
            version,
            pipes = self.pipes.len(),
            "Sharing local pipes with the session"
        );
        for pipe in &self.pipes {
            match PipeName::new(pipe.name.clone()) {
                Ok(name) => self.handle.post(PipeEvent::Share {
                    name,
                    target_process_id: pipe.target_process_id,
                }),
                Err(error) => warn!(%error, name = pipe.name, "Not sharing a pipe with an invalid name"),
            }
        }
    }

    fn open_pipe_result(&mut self, pipe_id: PipeId, hresult: u32) {
        let mut state = self.handle.lock();
        if hresult & 0x8000_0000 != 0 {
            warn!(
                pipe_id = pipe_id.0,
                hresult = format_args!("{hresult:#010X}"),
                "The server refused to share a pipe"
            );
            state.pipes.remove(&pipe_id);
        } else if let Some(entry) = state.pipes.get_mut(&pipe_id) {
            entry.open_pending = false;
        }
    }

    fn pipe_connected(&mut self, pipe_id: PipeId) {
        let mut state = self.handle.lock();
        let Some(entry) = state.pipes.get_mut(&pipe_id) else {
            warn!(
                pipe_id = pipe_id.0,
                "A session process connected to a pipe the bridge does not know"
            );
            return;
        };
        if entry.connection.is_some() {
            debug!(pipe_id = pipe_id.0, "Ignoring a second connection to a shared pipe");
            return;
        }

        let (writes, pending_writes) = mpsc::unbounded_channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let task = self.handle.runtime.spawn(connect_local_pipe(
            pipe_id,
            PipeGeneration(entry.serial),
            entry.name.clone(),
            Outgoing {
                writes: pending_writes,
                queued: Arc::clone(&queued),
            },
            self.handle.events.clone(),
        ));
        entry.connection = Some(Connection { writes, queued, task });
    }

    fn pipe_disconnected(&mut self, pipe_id: PipeId) {
        self.handle.pipe_removed(pipe_id);
    }

    fn message_received(&mut self, pipe_id: PipeId, data: &[u8]) {
        let mut state = self.handle.lock();
        let Some(entry) = state.pipes.get_mut(&pipe_id) else {
            warn!(
                pipe_id = pipe_id.0,
                "Dropping a message for a pipe the bridge does not know"
            );
            return;
        };
        let Some(connection) = entry.connection.as_ref() else {
            warn!(
                pipe_id = pipe_id.0,
                "Dropping a message for a pipe with no local connection"
            );
            return;
        };

        let queued = connection.queued.load(Ordering::Acquire);
        if queued.saturating_add(data.len()) > MAX_QUEUED_BYTES {
            warn!(
                pipe_id = pipe_id.0,
                queued, "The local end of a shared pipe fell too far behind; closing the pipe"
            );
            // Dropping the connection stops its task, so the close below is the pipe's last event.
            entry.connection = None;
            let generation = PipeGeneration(entry.serial);
            drop(state);
            self.handle.post(PipeEvent::Close { pipe_id, generation });
            return;
        }

        connection.queued.fetch_add(data.len(), Ordering::AcqRel);
        // The connection task ended if the receiver is gone, and it asks the session loop to close the pipe then.
        if connection.writes.send(data.to_vec()).is_err() {
            connection.queued.fetch_sub(data.len(), Ordering::AcqRel);
        }
    }

    fn channel_closed(&mut self) {
        self.handle.lock().pipes.clear();
    }
}

/// The messages from the session waiting for the local end of a pipe.
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "outside Windows there is no local end to take the messages")
)]
struct Outgoing {
    writes: mpsc::UnboundedReceiver<Vec<u8>>,
    queued: Arc<AtomicUsize>,
}

impl Outgoing {
    /// Takes the next message off the queue.
    #[cfg(windows)]
    async fn next(&mut self) -> Option<Vec<u8>> {
        let data = self.writes.recv().await?;
        self.queued.fetch_sub(data.len(), Ordering::AcqRel);
        Some(data)
    }
}

/// Opens the local end of a pipe and moves messages both ways, then asks the session loop to close the pipe when the
/// local end goes away.
#[cfg(windows)]
async fn connect_local_pipe(
    pipe_id: PipeId,
    generation: PipeGeneration,
    name: String,
    mut outgoing: Outgoing,
    events: mpsc::Sender<PipeEvent>,
) {
    use ironrdp_rdsext::named_pipe::pdu::MAX_MESSAGE_SIZE;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let path = format!(r"\\.\pipe\{name}");
    let pipe = match open_local_pipe(&path).await {
        Ok(pipe) => pipe,
        Err(error) => {
            warn!(%error, pipe_id = pipe_id.0, "Unable to open the local end of a shared pipe");
            let _ = events.send(PipeEvent::Close { pipe_id, generation }).await;
            return;
        }
    };
    debug!(pipe_id = pipe_id.0, "Opened the local end of a shared pipe");
    let (mut pipe_reader, mut pipe_writer) = tokio::io::split(pipe);

    let inbound = async {
        // UNTESTED: a local message longer than the 65,535 bytes a message PDU carries arrives in several PDUs.
        // Check that the session end reassembles it when changing the buffer size or the pipe read mode.
        let mut buffer = vec![0u8; MAX_MESSAGE_SIZE];
        loop {
            match pipe_reader.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    let data = buffer.get(..read).unwrap_or_default().to_vec();
                    let event = PipeEvent::Message {
                        pipe_id,
                        generation,
                        data,
                    };
                    if events.send(event).await.is_err() {
                        break;
                    }
                }
                Err(error) => {
                    debug!(%error, pipe_id = pipe_id.0, "Local end of a shared pipe stopped reading");
                    break;
                }
            }
        }
    };
    let outbound = async {
        while let Some(data) = outgoing.next().await {
            if let Err(error) = pipe_writer.write_all(&data).await {
                debug!(%error, pipe_id = pipe_id.0, "Local end of a shared pipe stopped writing");
                break;
            }
        }
    };
    tokio::select! {
        () = inbound => {}
        () = outbound => {}
    }

    // Windows App closes a pipe whose local end breaks.
    let _ = events.send(PipeEvent::Close { pipe_id, generation }).await;
}

#[cfg(not(windows))]
async fn connect_local_pipe(
    pipe_id: PipeId,
    generation: PipeGeneration,
    name: String,
    outgoing: Outgoing,
    events: mpsc::Sender<PipeEvent>,
) {
    drop(outgoing);
    warn!(
        pipe_id = pipe_id.0,
        name, "Named pipe redirection is only supported on Windows; closing the pipe"
    );
    let _ = events.send(PipeEvent::Close { pipe_id, generation }).await;
}

/// Opens `path` as a pipe client, in message read mode when the server's pipe allows it, waiting while every
/// instance is busy.
#[cfg(windows)]
async fn open_local_pipe(path: &str) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::{ClientOptions, PipeMode};

    /// `ERROR_PIPE_BUSY`: every instance of the pipe is in use.
    const ERROR_PIPE_BUSY: i32 = 231;
    /// `ERROR_INVALID_PARAMETER`, returned when a byte-type pipe refuses message read mode.
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const BUSY_RETRY_DELAY: Duration = Duration::from_millis(50);

    let deadline = tokio::time::Instant::now() + OPEN_PIPE_TIMEOUT;
    let mut mode = PipeMode::Message;
    loop {
        match ClientOptions::new().pipe_mode(mode).open(path) {
            Ok(pipe) => return Ok(pipe),
            Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) && mode == PipeMode::Message => {
                mode = PipeMode::Byte;
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(BUSY_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
}
