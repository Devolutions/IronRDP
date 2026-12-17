//! The server end of NOW-BROWSER: hands the questions pages ask, and the tab strip and toolbar, to a client that draws
//! them itself.
//!
//! The client opens the conversation with its capability set; prompts go to it only for the classes both sides
//! support. Everything else, and every prompt still open when the channel closes, is shown in the remote desktop.
//!
//! A client that negotiates the tab class follows every tab's state; one that also negotiates
//! NOW_BROWSER_CAP_TAB_CLIENT_CHROME draws the tab strip and toolbar and acts on tabs with tab commands, and the
//! remote desktop is then the page alone. A client without the channel, or without that capability, keeps the
//! server's chrome. A client may also take the status text, find in page and tabs' history, each with its own
//! capability, and the downloads, which the bottom bar then leaves out.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{
    DrdynvcServer, DvcEncode, DvcMessage, DvcMessageBatch, DvcProcessor, DvcServerProcessor, encode_dvc_messages,
};
use ironrdp_pdu::PduResult;
use ironrdp_server::{DynamicChannelFactory, ServerEvent, ServerEventSender};
use ironrdp_svc::ChannelFlags;
use now_browser_pdu::now_proto_pdu::NowChannelCloseMsg;
use now_browser_pdu::now_proto_pdu::ironrdp_core as now_core;
use now_browser_pdu::{
    CLIENT_ALLOCATED_ID, NowBrowserCancelReason, NowBrowserCapsetMsg, NowBrowserContext, NowBrowserDecision,
    NowBrowserDownloadAction, NowBrowserDownloadCaps, NowBrowserDownloadRemovedMsg, NowBrowserDownloadState,
    NowBrowserDownloadStateMsg, NowBrowserFullscreenFlags, NowBrowserJsDialog, NowBrowserMessage, NowBrowserOrigin,
    NowBrowserPermission, NowBrowserPermissionRequest, NowBrowserPromptAnswer, NowBrowserPromptCancelMsg,
    NowBrowserPromptCaps, NowBrowserPromptKind, NowBrowserPromptPayload, NowBrowserPromptReqMsg,
    NowBrowserPromptRspMsg, NowBrowserResyncMsg, NowBrowserScope, NowBrowserTabCaps, NowBrowserTabChanged,
    NowBrowserTabClosedMsg, NowBrowserTabCommand, NowBrowserTabCommandMsg, NowBrowserTabFindResultMsg,
    NowBrowserTabFullscreenMsg, NowBrowserTabHistoryReqMsg, NowBrowserTabHistoryRspMsg, NowBrowserTabStateMsg,
    NowBrowserTabStatusTextMsg,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Semaphore, oneshot};

use crate::download::{Listed, Progress};
use crate::prompt::{Answer, Kind, Permission, Request, display_origin};
use crate::pump::Pump;

/// The NOW header: size, class, type and flags.
const HEADER_SIZE: usize = 8;
/// The most messages to the client awaiting their transport write.
const QUEUED_WRITES: usize = 32;

/// The tab capabilities the server offers besides drawing the chrome: what the client may show of the tabs itself.
const TAB_EXTRAS: NowBrowserTabCaps = NowBrowserTabCaps::STATE
    .union(NowBrowserTabCaps::FULLSCREEN)
    .union(NowBrowserTabCaps::STATUS_TEXT)
    .union(NowBrowserTabCaps::FIND)
    .union(NowBrowserTabCaps::HISTORY);

/// What the client asked to do with a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadAction {
    Cancel,
    /// Pause it, or resume it when `false`.
    Pause(bool),
}

/// What became of a prompt handed to the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Answered(Answer),
    /// The client did not answer and never will, as the channel closed or the client could not show it: the browser
    /// shows it itself.
    Returned,
}

/// The browser's end of the channel, shared by the CEF thread, which offers prompts, and the RDP thread, which
/// carries them.
#[derive(Clone)]
pub(crate) struct PromptChannel {
    shared: Arc<Mutex<Shared>>,
    /// The generation of the open channel, or 0, which the RDP server checks before a write.
    current: Arc<AtomicU64>,
    permits: Arc<Semaphore>,
    /// The writes the RDP server has not finished; it discards a write nobody awaits.
    writes: Arc<Mutex<Vec<oneshot::Receiver<()>>>>,
    pump: Arc<Pump>,
}

struct Shared {
    /// Whether prompts may go to the client at all.
    client_prompts: bool,
    /// Whether the client may draw the tab strip and toolbar.
    client_chrome: bool,
    /// Tab commands from a client that draws the chrome, not yet applied.
    tab_commands: Vec<NowBrowserTabCommandMsg>,
    /// History requests from a client that shows tabs' history, not yet answered.
    history_requests: Vec<NowBrowserTabHistoryReqMsg>,
    /// Downloads a client that shows downloads asked to cancel, not yet cancelled.
    download_actions: Vec<(u32, DownloadAction)>,
    sender: Option<UnboundedSender<ServerEvent>>,
    generation: u64,
    open: Option<Open>,
    outcomes: Vec<(u64, Outcome)>,
    next_request: u32,
}

struct Open {
    generation: u64,
    channel_id: u32,
    /// The prompt classes both sides support, empty until the client sent its capabilities.
    caps: NowBrowserPromptCaps,
    /// The prompts the client holds, by request identifier.
    sent: BTreeMap<u32, Sent>,
    /// The tab classes both sides support, empty until the client sent its capabilities.
    tab_caps: NowBrowserTabCaps,
    /// The tab states the client holds, by tab.
    tabs: BTreeMap<u32, NowBrowserTabStateMsg>,
    /// The client asked for every tab state again.
    resync: bool,
    /// The status text the client shows for each tab.
    status: BTreeMap<u32, String>,
    /// The download classes both sides support, empty until the client sent its capabilities.
    download_caps: NowBrowserDownloadCaps,
    /// The download states the client holds, by download.
    downloads: BTreeMap<u32, NowBrowserDownloadStateMsg>,
    /// The finished downloads the client took off its list, which stay off it.
    removed: BTreeSet<u32>,
    /// Bytes of a message the client has not finished sending.
    buffer: Vec<u8>,
}

struct Sent {
    id: u64,
    kind: NowBrowserPromptKind,
}

impl PromptChannel {
    /// A channel that hands prompts to clients when `client_prompts`, and otherwise tells clients it has none for
    /// them, and lets clients draw the tab strip and toolbar when `client_chrome`.
    pub(crate) fn new(client_prompts: bool, client_chrome: bool, pump: Arc<Pump>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared {
                client_prompts,
                client_chrome,
                tab_commands: Vec::new(),
                history_requests: Vec::new(),
                download_actions: Vec::new(),
                sender: None,
                generation: 0,
                open: None,
                outcomes: Vec::new(),
                next_request: 0,
            })),
            current: Arc::new(AtomicU64::new(0)),
            permits: Arc::new(Semaphore::new(QUEUED_WRITES)),
            writes: Arc::new(Mutex::new(Vec::new())),
            pump,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().expect("prompt channel poisoned")
    }

    /// Hands `request` to the client, or returns `false` when the browser must show it itself.
    pub(crate) fn offer(&self, request: &Request) -> bool {
        let mut shared = self.lock();
        let Shared {
            client_prompts,
            sender,
            open,
            next_request,
            ..
        } = &mut *shared;
        let (true, Some(sender), Some(open)) = (*client_prompts, sender.as_ref(), open.as_mut()) else {
            return false;
        };
        let class = match request.kind {
            Kind::Permission { .. } => NowBrowserPromptCaps::PERMISSION,
            Kind::HttpAuth { .. } => NowBrowserPromptCaps::HTTP_AUTH,
            _ => NowBrowserPromptCaps::JS_DIALOG,
        };
        if !open.caps.contains(class) {
            return false;
        }
        *next_request = next_request.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if *next_request == 0 {
            *next_request = 1;
        }
        let message = request_message(*next_request, request);
        let kind = message.kind();
        match self.send(sender, open, NowBrowserMessage::PromptReq(message)) {
            Ok(true) => {
                tracing::info!(id = request.id, request = *next_request, "Prompt handed to the client");
                open.sent.insert(*next_request, Sent { id: request.id, kind });
                true
            }
            Ok(false) => false,
            Err(error) => {
                tracing::warn!(%error, "Prompt could not be sent to the client");
                false
            }
        }
    }

    /// Takes prompt `id` back from the client because the page no longer asks it.
    pub(crate) fn withdraw(&self, id: u64, reason: NowBrowserCancelReason) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        let Some(request_id) = open
            .sent
            .iter()
            .find(|(_, sent)| sent.id == id)
            .map(|(&request, _)| request)
        else {
            return;
        };
        open.sent.remove(&request_id);
        let cancel = NowBrowserPromptCancelMsg { request_id, reason };
        if let Err(error) = self.send(sender, open, NowBrowserMessage::PromptCancel(cancel)) {
            tracing::debug!(%error, "Prompt cancellation could not be sent to the client");
        }
    }

    /// The prompts the client answered or gave back since the last call.
    pub(crate) fn take_outcomes(&self) -> Vec<(u64, Outcome)> {
        core::mem::take(&mut self.lock().outcomes)
    }

    /// Whether the client draws the tab strip and toolbar.
    pub(crate) fn client_chrome(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.tab_caps.contains(NowBrowserTabCaps::CLIENT_CHROME))
    }

    /// Whether the client follows tab states.
    pub(crate) fn follows_tabs(&self) -> bool {
        self.lock().open.as_ref().is_some_and(|open| !open.tab_caps.is_empty())
    }

    /// The tab commands the client sent since the last call.
    pub(crate) fn take_tab_commands(&self) -> Vec<NowBrowserTabCommandMsg> {
        core::mem::take(&mut self.lock().tab_commands)
    }

    /// Whether the client shows the downloads.
    pub(crate) fn shows_downloads(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.download_caps.contains(NowBrowserDownloadCaps::STATE))
    }

    /// The downloads the client asked to cancel since the last call.
    pub(crate) fn take_download_actions(&self) -> Vec<(u32, DownloadAction)> {
        core::mem::take(&mut self.lock().download_actions)
    }

    /// Brings the client's downloads up to `downloads`, every download the browser lists: those gone go as removed,
    /// and the others whenever they change. What cannot be sent now goes at a later call.
    pub(crate) fn publish_downloads(&self, downloads: &[Listed]) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.download_caps.contains(NowBrowserDownloadCaps::STATE) {
            return;
        }
        let send = |open: &Open, message: NowBrowserMessage| match self.send(sender, open, message) {
            Ok(sent) => sent,
            Err(error) => {
                tracing::warn!(%error, "Download state could not be sent to the client");
                false
            }
        };
        let gone: Vec<u32> = open
            .downloads
            .keys()
            .copied()
            .filter(|id| !downloads.iter().any(|download| download.id == *id) || open.removed.contains(id))
            .collect();
        for download_id in gone {
            if !send(
                open,
                NowBrowserMessage::DownloadRemoved(NowBrowserDownloadRemovedMsg { download_id }),
            ) {
                return;
            }
            open.downloads.remove(&download_id);
        }
        for download in downloads.iter().filter(|download| !open.removed.contains(&download.id)) {
            let message = download_message(download);
            if open.downloads.get(&download.id) == Some(&message) {
                continue;
            }
            if !send(open, NowBrowserMessage::DownloadState(message.clone())) {
                return;
            }
            open.downloads.insert(download.id, message);
        }
    }

    /// The history requests the client sent since the last call.
    pub(crate) fn take_history_requests(&self) -> Vec<NowBrowserTabHistoryReqMsg> {
        core::mem::take(&mut self.lock().history_requests)
    }

    /// Answers a history request.
    pub(crate) fn answer_history(&self, response: NowBrowserTabHistoryRspMsg) {
        self.send_tab(NowBrowserTabCaps::HISTORY, NowBrowserMessage::TabHistoryRsp(response));
    }

    /// Shows `text` as tab `tab`'s status text on the client, such as a hovered link's target; empty hides it.
    pub(crate) fn status_text(&self, tab: u32, text: &str) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.tab_caps.contains(NowBrowserTabCaps::STATUS_TEXT)
            || open.status.get(&tab).map_or(text.is_empty(), |shown| shown == text)
        {
            return;
        }
        match self.send(
            sender,
            open,
            NowBrowserMessage::TabStatusText(NowBrowserTabStatusTextMsg::new(tab, text)),
        ) {
            Ok(true) => {
                open.status.insert(tab, text.to_owned());
            }
            Ok(false) => {}
            Err(error) => tracing::debug!(%error, "Status text could not be sent to the client"),
        }
    }

    /// Reports how find in page goes for the client's last Find command.
    pub(crate) fn find_result(&self, result: NowBrowserTabFindResultMsg) {
        self.send_tab(NowBrowserTabCaps::FIND, NowBrowserMessage::TabFindResult(result));
    }

    /// Sends `message` when the client negotiated `capability` of the tab class.
    /// Tells the client that tab `tab`'s page entered or left fullscreen.
    pub(crate) fn fullscreen(&self, tab: u32, entered: bool, origin: NowBrowserOrigin) {
        let flags = if entered {
            NowBrowserFullscreenFlags::ENTERED
        } else {
            NowBrowserFullscreenFlags::empty()
        };
        self.send_tab(
            NowBrowserTabCaps::FULLSCREEN,
            NowBrowserMessage::TabFullscreen(NowBrowserTabFullscreenMsg::new(
                NowBrowserContext {
                    tab_id: tab,
                    // UNTESTED: documents are not numbered.
                    document_id: 0,
                },
                flags,
                origin,
            )),
        );
    }

    fn send_tab(&self, capability: NowBrowserTabCaps, message: NowBrowserMessage) {
        let shared = self.lock();
        let (Some(sender), Some(open)) = (shared.sender.as_ref(), shared.open.as_ref()) else {
            return;
        };
        if !open.tab_caps.contains(capability) {
            return;
        }
        if let Err(error) = self.send(sender, open, message) {
            tracing::debug!(%error, "Tab message could not be sent to the client");
        }
    }

    /// Brings the client's tabs up to `tabs`, the state of every tab: closed tabs go as closed, new ones whole, and
    /// the others with the fields that changed. What cannot be sent now goes at a later call.
    pub(crate) fn publish_tabs(&self, tabs: &[NowBrowserTabStateMsg]) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if open.tab_caps.is_empty() {
            return;
        }
        let send = |open: &Open, message: NowBrowserMessage| match self.send(sender, open, message) {
            Ok(sent) => sent,
            Err(error) => {
                tracing::warn!(%error, "Tab state could not be sent to the client");
                false
            }
        };
        if open.resync {
            if !send(open, NowBrowserMessage::Resync(NowBrowserResyncMsg)) {
                return;
            }
            open.resync = false;
            open.tabs.clear();
        }
        let closed: Vec<u32> = open
            .tabs
            .keys()
            .copied()
            .filter(|id| !tabs.iter().any(|tab| tab.context.tab_id == *id))
            .collect();
        for tab_id in closed {
            if !send(open, NowBrowserMessage::TabClosed(NowBrowserTabClosedMsg { tab_id })) {
                return;
            }
            open.tabs.remove(&tab_id);
        }
        for tab in tabs {
            let changed = match open.tabs.get(&tab.context.tab_id) {
                Some(previous) => tab.changes_since(previous),
                None => NowBrowserTabChanged::all(),
            };
            if changed.is_empty() {
                continue;
            }
            let mut message = tab.clone();
            message.changed = changed;
            if !send(open, NowBrowserMessage::TabState(message)) {
                return;
            }
            open.tabs.insert(tab.context.tab_id, tab.clone());
        }
    }

    /// Gives every prompt back to the browser, as the client is gone.
    pub(crate) fn disconnected(&self) {
        let mut shared = self.lock();
        if let Some(open) = shared.open.take() {
            self.current.store(0, Ordering::Release);
            return_all(&mut shared.outcomes, open);
            drop(shared);
            self.pump.wake();
        }
    }

    /// Queues `message` for the client; `false` when too many writes are pending.
    fn send(
        &self,
        sender: &UnboundedSender<ServerEvent>,
        open: &Open,
        message: NowBrowserMessage,
    ) -> anyhow::Result<bool> {
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            return Ok(false);
        };
        let bytes = now_core::encode_vec(&message).map_err(|error| anyhow::anyhow!("{error}"))?;
        let messages = encode_dvc_messages(open.channel_id, vec![Box::new(Raw(bytes))], ChannelFlags::SHOW_PROTOCOL)?;
        let batch = DvcMessageBatch::try_new(open.channel_id, messages)?;
        let (completion, written) = oneshot::channel();
        let current = Arc::clone(&self.current);
        let generation = open.generation;
        sender
            .send(ServerEvent::DynamicChannelWithCompletion {
                batch,
                completion,
                permit,
                is_current: Box::new(move || current.load(Ordering::Acquire) == generation),
            })
            .map_err(|_| anyhow::anyhow!("the RDP server stopped"))?;
        let mut writes = self.writes.lock().expect("prompt writes poisoned");
        writes.retain_mut(|write| matches!(write.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        writes.push(written);
        Ok(true)
    }
}

/// The state message of `download`.
fn download_message(download: &Listed) -> NowBrowserDownloadStateMsg {
    let mut message = NowBrowserDownloadStateMsg::new(
        download.id,
        download.name.as_str(),
        // UNTESTED: the browser does not keep where a download comes from, so the client cannot name the site.
        NowBrowserOrigin::new(NowBrowserOrigin::OPAQUE, ""),
    );
    message.state = match download.progress {
        Progress::Waiting => NowBrowserDownloadState::WAITING,
        Progress::Running => NowBrowserDownloadState::IN_PROGRESS,
        Progress::Paused => NowBrowserDownloadState::PAUSED,
        Progress::Complete => NowBrowserDownloadState::COMPLETE,
        Progress::Failed => NowBrowserDownloadState::FAILED,
        Progress::Cancelled => NowBrowserDownloadState::CANCELLED,
    };
    message.received = download.received;
    message.total = download.total.unwrap_or(NowBrowserDownloadStateMsg::UNKNOWN_TOTAL);
    message
}

fn return_all(outcomes: &mut Vec<(u64, Outcome)>, open: Open) {
    for sent in open.sent.into_values() {
        outcomes.push((sent.id, Outcome::Returned));
    }
}

impl ServerEventSender for PromptChannel {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.lock().sender = Some(sender);
    }
}

impl DynamicChannelFactory for PromptChannel {
    fn attach(&self, channels: DrdynvcServer) -> DrdynvcServer {
        let generation = {
            let mut shared = self.lock();
            shared.generation = shared.generation.wrapping_add(1).max(1);
            shared.generation
        };
        channels.with_dynamic_channel(Processor {
            channel: self.clone(),
            generation,
        })
    }
}

struct Processor {
    channel: PromptChannel,
    generation: u64,
}

impl_as_any!(Processor);

impl Processor {
    /// Applies one message from the client and returns the replies.
    fn handle(&self, open: &mut Open, shared: Handling<'_>, message: NowBrowserMessage) -> Vec<NowBrowserMessage> {
        let Handling {
            outcomes,
            tab_commands,
            history_requests,
            download_actions,
            client_prompts,
            client_chrome,
        } = shared;
        match message {
            NowBrowserMessage::Capset(client) => {
                let caps = if client_prompts {
                    NowBrowserPromptCaps::PERMISSION | NowBrowserPromptCaps::JS_DIALOG | NowBrowserPromptCaps::HTTP_AUTH
                } else {
                    NowBrowserPromptCaps::empty()
                };
                let tab_caps = if client_chrome {
                    NowBrowserTabCaps::CLIENT_CHROME | TAB_EXTRAS
                } else {
                    TAB_EXTRAS
                };
                let server = NowBrowserCapsetMsg::new(concat!("ironrdp-browser ", env!("CARGO_PKG_VERSION")))
                    .with_prompt_caps(caps)
                    .with_tab_caps(tab_caps)
                    .with_download_caps(NowBrowserDownloadCaps::STATE);
                let reply = match client.negotiate(&server) {
                    Ok(reply) => reply,
                    Err(error) => {
                        // The client speaks another major version: close instead of replying, so its
                        // prompts stay in the bottom bar.
                        tracing::warn!(
                            client = %client.client_name,
                            version = client.version_major,
                            "Client speaks an incompatible browser channel version"
                        );
                        open.caps = NowBrowserPromptCaps::empty();
                        open.tab_caps = NowBrowserTabCaps::empty();
                        open.download_caps = NowBrowserDownloadCaps::empty();
                        return NowChannelCloseMsg::from_error(error)
                            .map(|close| vec![NowBrowserMessage::Close(close)])
                            .unwrap_or_default();
                    }
                };
                open.caps = reply.prompt_caps();
                open.tab_caps = reply.tab_caps();
                open.tabs.clear();
                open.status.clear();
                open.download_caps = reply.download_caps();
                open.downloads.clear();
                tracing::info!(
                    client = %client.client_name,
                    prompts = ?open.caps,
                    tabs = ?open.tab_caps,
                    downloads = ?open.download_caps,
                    "Client joined the browser channel"
                );
                if open.tab_caps.contains(NowBrowserTabCaps::CLIENT_CHROME) {
                    tracing::info!("Client draws the chrome");
                } else if client.tab_caps().contains(NowBrowserTabCaps::CLIENT_CHROME) {
                    tracing::info!("Server draws the chrome: --client-chrome=false");
                }
                vec![NowBrowserMessage::Capset(reply)]
            }
            NowBrowserMessage::PromptRsp(response) => {
                if let Some(sent) = open.sent.remove(&response.request_id()) {
                    let outcome = outcome(&response, sent.kind);
                    tracing::info!(id = sent.id, ?outcome, "Client answered a prompt");
                    outcomes.push((sent.id, outcome));
                }
                Vec::new()
            }
            NowBrowserMessage::TabCommand(command) => {
                // Without client chrome, find and fullscreen exit are the only commands that apply, and the browser
                // has no fullscreen to exit.
                let finding = matches!(
                    command.command,
                    NowBrowserTabCommand::FIND | NowBrowserTabCommand::STOP_FINDING
                ) && open.tab_caps.contains(NowBrowserTabCaps::FIND);
                if finding || open.tab_caps.contains(NowBrowserTabCaps::CLIENT_CHROME) {
                    tab_commands.push(command);
                }
                Vec::new()
            }
            NowBrowserMessage::DownloadAction(action) => {
                let listed = open.downloads.get(&action.download_id).map(|download| download.state);
                match (action.action, listed) {
                    (NowBrowserDownloadAction::CANCEL, Some(state))
                        if state == NowBrowserDownloadState::IN_PROGRESS
                            || state == NowBrowserDownloadState::PAUSED
                            || state == NowBrowserDownloadState::WAITING =>
                    {
                        download_actions.push((action.download_id, DownloadAction::Cancel));
                    }
                    (NowBrowserDownloadAction::PAUSE, Some(NowBrowserDownloadState::IN_PROGRESS)) => {
                        download_actions.push((action.download_id, DownloadAction::Pause(true)));
                    }
                    (NowBrowserDownloadAction::RESUME, Some(NowBrowserDownloadState::PAUSED)) => {
                        download_actions.push((action.download_id, DownloadAction::Pause(false)));
                    }
                    (NowBrowserDownloadAction::REMOVE, Some(state))
                        if state != NowBrowserDownloadState::IN_PROGRESS
                            && state != NowBrowserDownloadState::PAUSED
                            && state != NowBrowserDownloadState::WAITING =>
                    {
                        // The next publication sends it as removed.
                        open.removed.insert(action.download_id);
                    }
                    _ => tracing::debug!(
                        download = action.download_id,
                        action = action.action.0,
                        "Ignored download action"
                    ),
                }
                Vec::new()
            }
            NowBrowserMessage::TabHistoryReq(request) => {
                if open.tab_caps.contains(NowBrowserTabCaps::HISTORY) {
                    history_requests.push(request);
                }
                Vec::new()
            }
            NowBrowserMessage::Resync(_) => {
                open.resync = true;
                Vec::new()
            }
            NowBrowserMessage::Close(_) => {
                open.caps = NowBrowserPromptCaps::empty();
                open.tab_caps = NowBrowserTabCaps::empty();
                open.tabs.clear();
                for (_, sent) in core::mem::take(&mut open.sent) {
                    outcomes.push((sent.id, Outcome::Returned));
                }
                Vec::new()
            }
            other => {
                tracing::debug!(message = ?other, "Ignored browser channel message");
                Vec::new()
            }
        }
    }
}

/// What handling a client message may change beyond the open channel.
struct Handling<'a> {
    outcomes: &'a mut Vec<(u64, Outcome)>,
    tab_commands: &'a mut Vec<NowBrowserTabCommandMsg>,
    history_requests: &'a mut Vec<NowBrowserTabHistoryReqMsg>,
    download_actions: &'a mut Vec<(u32, DownloadAction)>,
    client_prompts: bool,
    client_chrome: bool,
}

impl DvcProcessor for Processor {
    fn channel_name(&self) -> &str {
        now_browser_pdu::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let mut shared = self.channel.lock();
        if let Some(previous) = shared.open.take() {
            return_all(&mut shared.outcomes, previous);
        }
        shared.open = Some(Open {
            generation: self.generation,
            channel_id,
            caps: NowBrowserPromptCaps::empty(),
            sent: BTreeMap::new(),
            tab_caps: NowBrowserTabCaps::empty(),
            tabs: BTreeMap::new(),
            resync: false,
            status: BTreeMap::new(),
            download_caps: NowBrowserDownloadCaps::empty(),
            downloads: BTreeMap::new(),
            removed: BTreeSet::new(),
            buffer: Vec::new(),
        });
        self.channel.current.store(self.generation, Ordering::Release);
        tracing::debug!(channel_id, "Browser channel opened");
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let mut replies = Vec::new();
        let answered = {
            let mut shared = self.channel.lock();
            let Shared {
                client_prompts,
                client_chrome,
                open,
                outcomes,
                tab_commands,
                history_requests,
                download_actions,
                ..
            } = &mut *shared;
            let Some(open) = open
                .as_mut()
                .filter(|open| open.generation == self.generation && open.channel_id == channel_id)
            else {
                return Ok(Vec::new());
            };
            let before = (
                outcomes.len(),
                tab_commands.len() + history_requests.len() + download_actions.len(),
                open.tab_caps,
                open.resync,
                open.removed.len(),
            );
            open.buffer.extend_from_slice(payload);
            loop {
                match take_message(&mut open.buffer) {
                    Ok(Some(message)) => {
                        let handling = Handling {
                            outcomes: &mut *outcomes,
                            tab_commands: &mut *tab_commands,
                            history_requests: &mut *history_requests,
                            download_actions: &mut *download_actions,
                            client_prompts: *client_prompts,
                            client_chrome: *client_chrome,
                        };
                        let replies_now = self.handle(open, handling, message);
                        replies.extend(replies_now);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        // A client that sends what it cannot frame loses its prompts to the remote desktop.
                        tracing::warn!(%error, "Malformed browser channel message");
                        open.buffer.clear();
                        open.caps = NowBrowserPromptCaps::empty();
                        open.tab_caps = NowBrowserTabCaps::empty();
                        open.tabs.clear();
                        open.status.clear();
                        open.download_caps = NowBrowserDownloadCaps::empty();
                        open.downloads.clear();
                        for (_, sent) in core::mem::take(&mut open.sent) {
                            outcomes.push((sent.id, Outcome::Returned));
                        }
                        break;
                    }
                }
            }
            // The browser applies answers and commands, and switches chrome, at its next turn.
            (
                outcomes.len(),
                tab_commands.len() + history_requests.len() + download_actions.len(),
                open.tab_caps,
                open.resync,
                open.removed.len(),
            ) != before
        };
        if answered {
            self.channel.pump.wake();
        }
        replies
            .into_iter()
            .map(|message| {
                now_core::encode_vec(&message)
                    .map(|bytes| Box::new(Raw(bytes)) as DvcMessage)
                    .map_err(|error| ironrdp_pdu::pdu_other_err!("NowBrowserMessage", source: std::io::Error::other(error.to_string())))
            })
            .collect()
    }

    fn close(&mut self, _channel_id: u32) {
        let mut shared = self.channel.lock();
        if shared
            .open
            .as_ref()
            .is_some_and(|open| open.generation == self.generation)
        {
            let open = shared.open.take().expect("checked");
            self.channel.current.store(0, Ordering::Release);
            return_all(&mut shared.outcomes, open);
            drop(shared);
            self.channel.pump.wake();
        }
    }
}

impl DvcServerProcessor for Processor {}

/// Removes and decodes the first whole message of `buffer`, if it holds one.
fn take_message(buffer: &mut Vec<u8>) -> anyhow::Result<Option<NowBrowserMessage>> {
    use now_core::Decode as _;

    let Some(size) = buffer.get(..4) else {
        return Ok(None);
    };
    let size = u32::from_le_bytes(size.try_into().expect("four bytes"));
    anyhow::ensure!(
        size <= now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE,
        "message of {size} bytes is too large"
    );
    let total = HEADER_SIZE + usize::try_from(size)?;
    if buffer.len() < total {
        return Ok(None);
    }
    let message = NowBrowserMessage::decode(&mut now_core::ReadCursor::new(&buffer[..total]));
    buffer.drain(..total);
    message.map(Some).map_err(|error| anyhow::anyhow!("{error}"))
}

fn request_message(request_id: u32, request: &Request) -> NowBrowserPromptReqMsg {
    let payload = match &request.kind {
        Kind::Alert { message } => js_dialog(NowBrowserJsDialog::Alert, message, ""),
        Kind::Confirm { message } => js_dialog(NowBrowserJsDialog::Confirm, message, ""),
        Kind::Prompt { message, default } => js_dialog(NowBrowserJsDialog::Prompt, message, default),
        Kind::LeavePage { .. } => js_dialog(NowBrowserJsDialog::LeavePage, "", ""),
        Kind::Permission { permissions } => NowBrowserPromptPayload::Permission {
            // The browser keeps no grant beyond the request.
            scopes: NowBrowserScope::ONCE,
            permissions: permissions
                .iter()
                .map(|&permission| NowBrowserPermissionRequest {
                    permission: match permission {
                        Permission::Location => NowBrowserPermission::LOCATION,
                        Permission::Notifications => NowBrowserPermission::NOTIFICATIONS,
                        Permission::AutomaticDownloads => NowBrowserPermission::AUTOMATIC_DOWNLOADS,
                        Permission::StorageAccess => NowBrowserPermission::STORAGE_ACCESS,
                    },
                    optional: false,
                    label: permission.label().to_owned(),
                    detail: String::new(),
                })
                .collect(),
        },
        Kind::HttpAuth {
            realm,
            scheme,
            proxy,
            failed,
            insecure,
        } => NowBrowserPromptPayload::HttpAuth {
            flags: u8::from(*proxy) | (u8::from(*failed) << 1) | (u8::from(*insecure) << 2),
            realm: realm.clone(),
            scheme: scheme.clone(),
        },
    };
    NowBrowserPromptReqMsg::new(
        request_id,
        NowBrowserContext {
            tab_id: u32::try_from(request.tab).unwrap_or(0),
            // UNTESTED: documents are not numbered, so a client cannot tell a stale request by it.
            document_id: 0,
        },
        NowBrowserOrigin::new(request.origin.clone(), display_origin(&request.origin)),
        request.choice().text,
        payload,
    )
}

fn js_dialog(dialog: NowBrowserJsDialog, message: &str, default: &str) -> NowBrowserPromptPayload {
    NowBrowserPromptPayload::JsDialog {
        dialog,
        message: message.to_owned(),
        default_value: default.to_owned(),
    }
}

/// The answer in `response` to a prompt of `kind`.
fn outcome(response: &NowBrowserPromptRspMsg, kind: NowBrowserPromptKind) -> Outcome {
    if let Err(error) = response.to_result() {
        tracing::info!(%error, "Client could not show a prompt");
        return Outcome::Returned;
    }
    let answer = match response.decision() {
        NowBrowserDecision::Deny => Answer::Deny,
        NowBrowserDecision::Dismiss => Answer::Dismiss,
        NowBrowserDecision::Allow => match response.answer(kind) {
            Ok(NowBrowserPromptAnswer::Text(text)) => Answer::Allow(Some(text)),
            Ok(NowBrowserPromptAnswer::Credentials { username, password }) => {
                Answer::Credentials { username, password }
            }
            // Signing in takes a user name and password.
            Ok(_) if kind == NowBrowserPromptKind::HTTP_AUTH => {
                tracing::warn!("Client signed in without credentials");
                return Outcome::Returned;
            }
            // The browser grants all the permissions of a request or none of them.
            Ok(NowBrowserPromptAnswer::Permission { answers, .. })
                if answers.iter().any(|answer| *answer != NowBrowserDecision::Allow) =>
            {
                Answer::Deny
            }
            Ok(_) => Answer::Allow(None),
            Err(error) => {
                tracing::warn!(%error, "Client sent a malformed prompt answer");
                return Outcome::Returned;
            }
        },
    };
    Outcome::Answered(answer)
}

/// One NOW-BROWSER message, encoded.
struct Raw(Vec<u8>);

impl Encode for Raw {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "NowBrowserMessage"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for Raw {}

#[cfg(test)]
mod tests {
    use now_browser_pdu::NowBrowserDownloadActionMsg;

    use super::*;

    fn notification_request() -> Request {
        Request {
            id: 42,
            tab: 3,
            origin: "http://127.0.0.1:9000".to_owned(),
            kind: Kind::Permission {
                permissions: vec![Permission::Notifications],
            },
        }
    }

    fn open_channel(
        client_prompts: bool,
    ) -> (
        PromptChannel,
        Processor,
        tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        open_channel_with(client_prompts, true)
    }

    fn open_channel_with(
        client_prompts: bool,
        client_chrome: bool,
    ) -> (
        PromptChannel,
        Processor,
        tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        let mut channel = PromptChannel::new(client_prompts, client_chrome, Arc::new(Pump::default()));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        channel.set_sender(sender);
        let generation = {
            let mut shared = channel.lock();
            shared.generation += 1;
            shared.generation
        };
        let mut processor = Processor {
            channel: channel.clone(),
            generation,
        };
        processor.start(7).expect("start");
        (channel, processor, receiver)
    }

    fn client_capset() -> Vec<u8> {
        let capset = NowBrowserCapsetMsg::new("test client")
            .with_prompt_caps(NowBrowserPromptCaps::PERMISSION | NowBrowserPromptCaps::JS_DIALOG);
        now_core::encode_vec(&NowBrowserMessage::Capset(capset)).expect("encode")
    }

    fn reply_caps(replies: &[DvcMessage]) -> NowBrowserPromptCaps {
        let [reply] = replies else { panic!("expected one reply") };
        let mut bytes = vec![0; reply.size()];
        reply.encode(&mut WriteCursor::new(&mut bytes)).expect("encode");
        match take_message(&mut bytes).expect("decode").expect("whole") {
            NowBrowserMessage::Capset(capset) => capset.prompt_caps(),
            other => panic!("expected a capset, got {other:?}"),
        }
    }

    // oracle: NOW-BROWSER capset: differing major versions close the channel with NOW_CODE_PROTOCOL_VERSION instead of
    // a reply
    // mutant: an incompatible client negotiated anyway and handed prompts it cannot read
    #[test]
    fn a_client_of_another_major_version_is_closed() {
        let (channel, mut processor, _events) = open_channel(true);
        let mut capset = NowBrowserCapsetMsg::new("future client").with_prompt_caps(NowBrowserPromptCaps::JS_DIALOG);
        capset.version_major = 2;
        let bytes = now_core::encode_vec(&NowBrowserMessage::Capset(capset)).expect("encode");

        let replies = processor.process(7, &bytes).expect("process");

        let [reply] = replies.as_slice() else {
            panic!("expected one reply")
        };
        let mut encoded = vec![0; reply.size()];
        reply.encode(&mut WriteCursor::new(&mut encoded)).expect("encode");
        let NowBrowserMessage::Close(close) = take_message(&mut encoded).expect("decode").expect("whole") else {
            panic!("expected a close");
        };
        assert!(close.to_result().is_err());
        assert!(!channel.offer(&notification_request()));
    }

    // oracle: NOW-BROWSER capability negotiation: the server's reply holds the classes both sides support, and only those
    // receive prompts
    // mutant: prompts sent before the client's capabilities arrive, despite --client-prompts=false, or as a write the
    // server discards
    #[test]
    fn prompts_reach_the_client_only_after_negotiation() {
        let (channel, mut processor, mut events) = open_channel(true);
        assert!(
            !channel.offer(&notification_request()),
            "nothing goes out before the capabilities"
        );

        let replies = processor.process(7, &client_capset()).expect("process");
        assert_eq!(
            reply_caps(&replies),
            NowBrowserPromptCaps::PERMISSION | NowBrowserPromptCaps::JS_DIALOG
        );
        assert!(channel.offer(&notification_request()));
        // The RDP server discards a write whose completion nobody awaits.
        let Ok(ServerEvent::DynamicChannelWithCompletion {
            completion, is_current, ..
        }) = events.try_recv()
        else {
            panic!("expected a dynamic channel write");
        };
        assert!(!completion.is_closed() && is_current());

        let (channel, mut processor, _events) = open_channel(false);
        let replies = processor.process(7, &client_capset()).expect("process");
        assert!(reply_caps(&replies).is_empty());
        assert!(!channel.offer(&notification_request()));
    }

    // oracle: NOW-BROWSER prompt responses: the decision, and for a permission one decision per permission
    // mutant: a deny ignored, or a partly denied permission granted
    #[test]
    fn answers_and_a_closed_channel_come_back_to_the_browser() {
        let (channel, mut processor, _events) = open_channel(true);
        processor.process(7, &client_capset()).expect("process");
        assert!(channel.offer(&notification_request()));
        let request_id = channel
            .lock()
            .open
            .as_ref()
            .expect("open")
            .sent
            .keys()
            .copied()
            .next()
            .expect("sent");

        let answer = NowBrowserPromptAnswer::Permission {
            scope: NowBrowserScope::ONCE,
            answers: vec![NowBrowserDecision::Allow],
        };
        let response = NowBrowserPromptRspMsg::new(request_id, NowBrowserDecision::Allow, &answer).expect("response");
        let bytes = now_core::encode_vec(&NowBrowserMessage::PromptRsp(response)).expect("encode");
        // The pipe proxy may split a message across DVC messages.
        processor.process(7, &bytes[..5]).expect("first part");
        assert!(channel.take_outcomes().is_empty());
        processor.process(7, &bytes[5..]).expect("second part");
        assert_eq!(channel.take_outcomes(), [(42, Outcome::Answered(Answer::Allow(None)))]);

        let mut request = notification_request();
        request.id = 43;
        assert!(channel.offer(&request));
        processor.close(7);
        assert_eq!(channel.take_outcomes(), [(43, Outcome::Returned)]);
        assert!(!channel.offer(&request), "a closed channel takes no prompts");
    }

    // oracle: NOW-BROWSER prompt responses: a JavaScript prompt allowed returns the client's text
    // mutant: the text dropped
    #[test]
    fn javascript_prompt_answers_carry_their_text() {
        let response = NowBrowserPromptRspMsg::new(
            1,
            NowBrowserDecision::Allow,
            &NowBrowserPromptAnswer::Text("Grace".to_owned()),
        )
        .expect("response");
        assert_eq!(
            outcome(&response, NowBrowserPromptKind::JS_PROMPT),
            Outcome::Answered(Answer::Allow(Some("Grace".to_owned())))
        );
        let denied =
            NowBrowserPromptRspMsg::new(1, NowBrowserDecision::Deny, &NowBrowserPromptAnswer::None).expect("response");
        assert_eq!(
            outcome(&denied, NowBrowserPromptKind::JS_CONFIRM),
            Outcome::Answered(Answer::Deny)
        );
    }

    // oracle: NOW-BROWSER HTTP sign-in: flags 0x01 proxy, 0x02 failed, 0x04 not secure; the answer to ALLOW is a user
    // name and password, which the browser signs in with
    // mutant: flag bits swapped, the password dropped, or a sign-in allowed without credentials accepted
    #[test]
    fn sign_in_requests_carry_their_flags_and_answers_their_credentials() {
        let request = Request {
            id: 3,
            tab: 2,
            origin: "http://127.0.0.1:9139".to_owned(),
            kind: Kind::HttpAuth {
                realm: "Test realm".to_owned(),
                scheme: "basic".to_owned(),
                proxy: false,
                failed: true,
                insecure: true,
            },
        };
        let message = request_message(5, &request);
        assert_eq!(message.kind(), NowBrowserPromptKind::HTTP_AUTH);
        assert!(
            matches!(&message.payload, NowBrowserPromptPayload::HttpAuth { flags: 0x06, realm, scheme }
                if realm == "Test realm" && scheme == "basic"),
            "{:?}",
            message.payload
        );
        let response = NowBrowserPromptRspMsg::new(
            5,
            NowBrowserDecision::Allow,
            &NowBrowserPromptAnswer::Credentials {
                username: "user".to_owned(),
                password: "pass".to_owned(),
            },
        )
        .expect("response");
        assert_eq!(
            outcome(&response, NowBrowserPromptKind::HTTP_AUTH),
            Outcome::Answered(Answer::Credentials {
                username: "user".to_owned(),
                password: "pass".to_owned(),
            })
        );
        let empty =
            NowBrowserPromptRspMsg::new(5, NowBrowserDecision::Allow, &NowBrowserPromptAnswer::None).expect("response");
        assert_eq!(outcome(&empty, NowBrowserPromptKind::HTTP_AUTH), Outcome::Returned);
    }

    fn encoded(message: NowBrowserMessage) -> Vec<u8> {
        now_core::encode_vec(&message).expect("encode")
    }

    fn chrome_capset() -> Vec<u8> {
        let capset = NowBrowserCapsetMsg::new("Devolutions Browser")
            .with_tab_caps(NowBrowserTabCaps::CLIENT_CHROME | NowBrowserTabCaps::STATE);
        encoded(NowBrowserMessage::Capset(capset))
    }

    fn decode_reply(replies: &[DvcMessage]) -> NowBrowserCapsetMsg {
        let [reply] = replies else { panic!("expected one reply") };
        let mut bytes = vec![0; reply.size()];
        reply.encode(&mut WriteCursor::new(&mut bytes)).expect("encode");
        match take_message(&mut bytes).expect("decode").expect("whole") {
            NowBrowserMessage::Capset(capset) => capset,
            other => panic!("expected a capset, got {other:?}"),
        }
    }

    /// The messages the server queued for the client, decoded.
    fn written(events: &mut tokio::sync::mpsc::UnboundedReceiver<ServerEvent>) -> Vec<NowBrowserMessage> {
        let mut messages = Vec::new();
        while let Ok(event) = events.try_recv() {
            let ServerEvent::DynamicChannelWithCompletion { batch, .. } = event else {
                continue;
            };
            for message in batch.into_messages() {
                let bytes = message.encode_unframed_pdu().expect("encode");
                // Skip the DVC data PDU header in front of the NOW-BROWSER message.
                let start = bytes.len() - message_len(&bytes);
                let mut body = bytes[start..].to_vec();
                messages.push(take_message(&mut body).expect("decode").expect("whole"));
            }
        }
        messages
    }

    /// The length of the NOW-BROWSER message that ends `bytes`, found by its size field.
    fn message_len(bytes: &[u8]) -> usize {
        (0..bytes.len())
            .find(|&start| {
                bytes.get(start..start + 4).is_some_and(|size| {
                    let size = u32::from_le_bytes(size.try_into().expect("four bytes")) as usize;
                    start + HEADER_SIZE + size == bytes.len()
                })
            })
            .map(|start| bytes.len() - start)
            .expect("a NOW-BROWSER message")
    }

    fn tab(id: u32, title: &str) -> NowBrowserTabStateMsg {
        let mut tab = NowBrowserTabStateMsg::new(NowBrowserContext {
            tab_id: id,
            document_id: 0,
        });
        title.clone_into(&mut tab.title);
        tab
    }

    // oracle: NOW-BROWSER Tab class: NOW_BROWSER_CAP_TAB_CLIENT_CHROME is granted only when both sides set it, and a
    // client without it keeps the server's chrome
    // mutant: client chrome granted despite --client-chrome=false, or kept after the channel closed
    #[test]
    fn the_client_draws_the_chrome_only_when_both_sides_agree() {
        let (channel, mut processor, _events) = open_channel_with(true, true);
        assert!(!channel.client_chrome(), "nothing before the capabilities");
        let reply = decode_reply(&processor.process(7, &chrome_capset()).expect("process"));
        assert_eq!(
            reply.tab_caps(),
            NowBrowserTabCaps::CLIENT_CHROME | NowBrowserTabCaps::STATE
        );
        assert!(channel.client_chrome());
        processor.close(7);
        assert!(!channel.client_chrome(), "a closed channel gives the chrome back");

        let (channel, mut processor, _events) = open_channel_with(true, false);
        let reply = decode_reply(&processor.process(7, &chrome_capset()).expect("process"));
        assert_eq!(reply.tab_caps(), NowBrowserTabCaps::STATE);
        assert!(!channel.client_chrome() && channel.follows_tabs());

        // A client that asks for prompts only, as ironrdp-agent does, follows no tabs.
        let (channel, mut processor, _events) = open_channel_with(true, true);
        let reply = decode_reply(&processor.process(7, &client_capset()).expect("process"));
        assert!(reply.tab_caps().is_empty());
        assert!(!channel.client_chrome() && !channel.follows_tabs());
    }

    // oracle: NOW-BROWSER Tab class: without NOW_BROWSER_CAP_TAB_CLIENT_CHROME the server ignores tab commands other
    // than find and fullscreen exit
    // mutant: commands applied for a client that does not draw the chrome
    #[test]
    fn tab_commands_reach_the_browser_only_from_a_client_that_draws_the_chrome() {
        let command = encoded(NowBrowserMessage::TabCommand(NowBrowserTabCommandMsg::new(
            3,
            now_browser_pdu::NowBrowserTabCommand::RELOAD,
        )));

        let (channel, mut processor, _events) = open_channel_with(true, false);
        processor.process(7, &chrome_capset()).expect("capset");
        processor.process(7, &command).expect("command");
        assert!(channel.take_tab_commands().is_empty());

        let (channel, mut processor, _events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        processor.process(7, &command).expect("command");
        let commands = channel.take_tab_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].tab_id, 3);
        assert_eq!(commands[0].command, now_browser_pdu::NowBrowserTabCommand::RELOAD);
        assert!(channel.take_tab_commands().is_empty(), "a command is applied once");
    }

    // oracle: NOW_BROWSER_TAB_STATE_MSG: changedFields names the fields that changed since the last message for the
    // tab, every field for a tab the client has not seen; NOW_BROWSER_TAB_CLOSED_MSG ends a tab
    // mutant: every field resent each turn, a closed tab never reported, or a resync ignored
    #[test]
    fn tab_states_go_out_as_differences() {
        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        let _ = written(&mut events);

        channel.publish_tabs(&[tab(1, "One"), tab(2, "Two")]);
        let sent = written(&mut events);
        assert_eq!(sent.len(), 2);
        for message in &sent {
            let NowBrowserMessage::TabState(state) = message else {
                panic!("expected tab states, got {message:?}");
            };
            assert_eq!(state.changed, NowBrowserTabChanged::all());
        }

        channel.publish_tabs(&[tab(1, "One"), tab(2, "Two")]);
        assert!(written(&mut events).is_empty(), "nothing changed, nothing sent");

        channel.publish_tabs(&[tab(1, "Uno")]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::TabClosed(closed), NowBrowserMessage::TabState(state)]
                if closed.tab_id == 2 && state.changed == NowBrowserTabChanged::TITLE && state.title == "Uno"),
            "{sent:?}"
        );

        processor
            .process(7, &encoded(NowBrowserMessage::Resync(NowBrowserResyncMsg)))
            .expect("resync");
        channel.publish_tabs(&[tab(1, "Uno")]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::Resync(_), NowBrowserMessage::TabState(state)]
                if state.changed == NowBrowserTabChanged::all()),
            "{sent:?}"
        );
    }

    fn full_capset() -> Vec<u8> {
        let capset = NowBrowserCapsetMsg::new("Devolutions Browser")
            .with_tab_caps(
                NowBrowserTabCaps::CLIENT_CHROME
                    | NowBrowserTabCaps::STATE
                    | NowBrowserTabCaps::FULLSCREEN
                    | NowBrowserTabCaps::STATUS_TEXT
                    | NowBrowserTabCaps::FIND
                    | NowBrowserTabCaps::HISTORY,
            )
            .with_download_caps(NowBrowserDownloadCaps::STATE | NowBrowserDownloadCaps::DANGER);
        encoded(NowBrowserMessage::Capset(capset))
    }

    fn listed(id: u32, progress: Progress, received: u64) -> Listed {
        Listed {
            id,
            name: format!("file-{id}.bin"),
            progress,
            received,
            total: Some(100),
        }
    }

    // oracle: NOW-BROWSER capability negotiation: the reply holds the intersection, so status text, find, history and
    // download states are granted without client chrome, and DANGER, which the server never sends, is not
    // mutant: an extra capability granted that the browser does not serve, or the extras tied to client chrome
    #[test]
    fn status_text_find_history_and_downloads_are_offered_with_or_without_client_chrome() {
        for client_chrome in [true, false] {
            let (channel, mut processor, _events) = open_channel_with(true, client_chrome);
            let reply = decode_reply(&processor.process(7, &full_capset()).expect("process"));
            assert_eq!(
                reply.tab_caps() - NowBrowserTabCaps::CLIENT_CHROME,
                TAB_EXTRAS,
                "client chrome {client_chrome}"
            );
            assert_eq!(
                reply.tab_caps().contains(NowBrowserTabCaps::CLIENT_CHROME),
                client_chrome
            );
            assert_eq!(reply.download_caps(), NowBrowserDownloadCaps::STATE);
            assert!(channel.shows_downloads());
        }

        // A client that asks for none of them, as ironrdp-agent does, gets none.
        let (channel, mut processor, _events) = open_channel_with(true, true);
        let reply = decode_reply(&processor.process(7, &client_capset()).expect("process"));
        assert!(reply.download_caps().is_empty());
        assert!(!channel.shows_downloads());
    }

    // oracle: NOW_BROWSER_TAB_STATUS_TEXT_MSG: sent when a tab's status text changes, an empty text clearing it
    // mutant: the same text sent on every hover event, a clear sent for a tab that shows none, or text sent to a
    // client without NOW_BROWSER_CAP_TAB_STATUS_TEXT
    #[test]
    fn status_text_goes_out_when_it_changes() {
        let (channel, mut processor, mut events) = open_channel_with(true, false);
        channel.status_text(1, "http://before.test/");
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        channel.status_text(1, "");
        channel.status_text(1, "http://a.test/");
        channel.status_text(1, "http://a.test/");
        channel.status_text(2, "http://b.test/");
        channel.status_text(1, "");
        let sent = written(&mut events);
        let texts: Vec<(u32, &str)> = sent
            .iter()
            .map(|message| match message {
                NowBrowserMessage::TabStatusText(status) => (status.tab_id, status.text.as_str()),
                other => panic!("expected status text, got {other:?}"),
            })
            .collect();
        assert_eq!(texts, [(1, "http://a.test/"), (2, "http://b.test/"), (1, "")]);

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        let _ = written(&mut events);
        channel.status_text(1, "http://a.test/");
        assert!(written(&mut events).is_empty());
    }

    // oracle: NOW-BROWSER Tab class: without NOW_BROWSER_CAP_TAB_CLIENT_CHROME the server still applies find commands
    // when NOW_BROWSER_CAP_TAB_FIND was negotiated; NOW_BROWSER_TAB_HISTORY_REQ_MSG needs NOW_BROWSER_CAP_TAB_HISTORY
    // mutant: find dropped for a client that leaves the chrome to the server, or history requests taken from a client
    // that did not negotiate them
    #[test]
    fn find_and_history_reach_the_browser_when_negotiated() {
        let find = encoded(NowBrowserMessage::TabCommand(NowBrowserTabCommandMsg {
            tab_id: 3,
            command: NowBrowserTabCommand::FIND,
            value: NowBrowserTabCommandMsg::FIND_FORWARD,
            text: "needle".to_owned(),
        }));
        let reload = encoded(NowBrowserMessage::TabCommand(NowBrowserTabCommandMsg::new(
            3,
            NowBrowserTabCommand::RELOAD,
        )));
        let history = encoded(NowBrowserMessage::TabHistoryReq(NowBrowserTabHistoryReqMsg::new(9, 3)));

        let (channel, mut processor, _events) = open_channel_with(true, false);
        processor.process(7, &full_capset()).expect("capset");
        for message in [&find, &reload, &history] {
            processor.process(7, message).expect("message");
        }
        let commands = channel.take_tab_commands();
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert_eq!(commands[0].command, NowBrowserTabCommand::FIND);
        let requests = channel.take_history_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!((requests[0].request_id, requests[0].tab_id), (9, 3));

        let (channel, mut processor, _events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        processor.process(7, &history).expect("history");
        assert!(channel.take_history_requests().is_empty());
    }

    // oracle: NOW_BROWSER_DOWNLOAD_STATE_MSG goes out when a download is new or changed and
    // NOW_BROWSER_DOWNLOAD_REMOVED_MSG when it leaves the list; NOW_BROWSER_DOWNLOAD_ACTION_MSG cancel applies to a
    // running, paused or waiting download, remove to a finished one, pause to a running one and resume to a paused one
    // mutant: unchanged states resent every turn, a removed download listed again, a finished download cancelled, a
    // running one removed, a paused download paused again, or a running one resumed
    #[test]
    fn downloads_go_out_as_differences_and_follow_the_clients_actions() {
        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        channel.publish_downloads(&[listed(1, Progress::Running, 10), listed(2, Progress::Waiting, 0)]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::DownloadState(one), NowBrowserMessage::DownloadState(two)]
                if one.download_id == 1 && one.state == NowBrowserDownloadState::IN_PROGRESS && one.received == 10
                    && one.total == 100 && one.file_name == "file-1.bin"
                    && two.state == NowBrowserDownloadState::WAITING),
            "{sent:?}"
        );
        channel.publish_downloads(&[listed(1, Progress::Running, 10), listed(2, Progress::Waiting, 0)]);
        assert!(written(&mut events).is_empty(), "nothing changed, nothing sent");

        let action = |id, action| {
            encoded(NowBrowserMessage::DownloadAction(NowBrowserDownloadActionMsg::new(
                id, action,
            )))
        };
        processor
            .process(7, &action(1, NowBrowserDownloadAction::REMOVE))
            .expect("remove");
        processor
            .process(7, &action(2, NowBrowserDownloadAction::CANCEL))
            .expect("cancel");
        processor
            .process(7, &action(5, NowBrowserDownloadAction::CANCEL))
            .expect("unknown");
        assert_eq!(channel.take_download_actions(), [(2, DownloadAction::Cancel)]);

        channel.publish_downloads(&[listed(1, Progress::Complete, 100), listed(2, Progress::Cancelled, 0)]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::DownloadState(one), NowBrowserMessage::DownloadState(two)]
                if one.state == NowBrowserDownloadState::COMPLETE && two.state == NowBrowserDownloadState::CANCELLED),
            "{sent:?}"
        );

        processor
            .process(7, &action(1, NowBrowserDownloadAction::REMOVE))
            .expect("remove");
        processor
            .process(7, &action(2, NowBrowserDownloadAction::CANCEL))
            .expect("cancel");
        assert!(channel.take_download_actions().is_empty());
        channel.publish_downloads(&[listed(1, Progress::Complete, 100), listed(2, Progress::Cancelled, 0)]);
        channel.publish_downloads(&[listed(1, Progress::Complete, 100)]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::DownloadRemoved(one), NowBrowserMessage::DownloadRemoved(two)]
                if one.download_id == 1 && two.download_id == 2),
            "{sent:?}"
        );
        channel.publish_downloads(&[listed(1, Progress::Complete, 100)]);
        assert!(written(&mut events).is_empty(), "a removed download stays off the list");

        // PAUSE applies to a running download and RESUME to a paused one.
        channel.publish_downloads(&[listed(3, Progress::Running, 5), listed(4, Progress::Paused, 7)]);
        let sent = written(&mut events);
        assert!(
            sent.iter()
                .any(|message| matches!(message, NowBrowserMessage::DownloadState(state)
                if state.download_id == 4 && state.state == NowBrowserDownloadState::PAUSED)),
            "{sent:?}"
        );
        for (id, what) in [
            (3, NowBrowserDownloadAction::PAUSE),
            (3, NowBrowserDownloadAction::RESUME),
            (4, NowBrowserDownloadAction::RESUME),
            (4, NowBrowserDownloadAction::PAUSE),
        ] {
            processor.process(7, &action(id, what)).expect("action");
        }
        assert_eq!(
            channel.take_download_actions(),
            [(3, DownloadAction::Pause(true)), (4, DownloadAction::Pause(false))]
        );
    }
}
