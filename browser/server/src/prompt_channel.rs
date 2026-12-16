//! The server end of NOW-BROWSER's prompt class: hands the questions pages ask to a client that draws them itself.
//!
//! The client opens the conversation with its capability set; prompts go to it only for the classes both sides
//! support. Everything else, and every prompt still open when the channel closes, is shown in the remote desktop.

use std::collections::BTreeMap;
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
    NowBrowserJsDialog, NowBrowserMessage, NowBrowserOrigin, NowBrowserPermission, NowBrowserPermissionRequest,
    NowBrowserPromptAnswer, NowBrowserPromptCancelMsg, NowBrowserPromptCaps, NowBrowserPromptKind,
    NowBrowserPromptPayload, NowBrowserPromptReqMsg, NowBrowserPromptRspMsg, NowBrowserScope,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Semaphore, oneshot};

use crate::prompt::{Answer, Kind, Permission, Request, display_origin};
use crate::pump::Pump;

/// The NOW header: size, class, type and flags.
const HEADER_SIZE: usize = 8;
/// The most messages to the client awaiting their transport write.
const QUEUED_WRITES: usize = 32;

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
    /// Bytes of a message the client has not finished sending.
    buffer: Vec<u8>,
}

struct Sent {
    id: u64,
    kind: NowBrowserPromptKind,
}

impl PromptChannel {
    /// A channel that hands prompts to clients when `client_prompts`, and otherwise tells clients it has none for
    /// them.
    pub(crate) fn new(client_prompts: bool, pump: Arc<Pump>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared {
                client_prompts,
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
    fn handle(
        &self,
        open: &mut Open,
        outcomes: &mut Vec<(u64, Outcome)>,
        client_prompts: bool,
        message: NowBrowserMessage,
    ) -> Vec<NowBrowserMessage> {
        match message {
            NowBrowserMessage::Capset(client) => {
                let caps = if client_prompts {
                    NowBrowserPromptCaps::PERMISSION | NowBrowserPromptCaps::JS_DIALOG
                } else {
                    NowBrowserPromptCaps::empty()
                };
                let server = NowBrowserCapsetMsg::new(concat!("ironrdp-browser ", env!("CARGO_PKG_VERSION")))
                    .with_prompt_caps(caps);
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
                        return NowChannelCloseMsg::from_error(error)
                            .map(|close| vec![NowBrowserMessage::Close(close)])
                            .unwrap_or_default();
                    }
                };
                open.caps = reply.prompt_caps();
                tracing::info!(client = %client.client_name, prompts = ?open.caps, "Client joined the browser channel");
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
            NowBrowserMessage::Close(_) => {
                open.caps = NowBrowserPromptCaps::empty();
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
                open,
                outcomes,
                ..
            } = &mut *shared;
            let Some(open) = open
                .as_mut()
                .filter(|open| open.generation == self.generation && open.channel_id == channel_id)
            else {
                return Ok(Vec::new());
            };
            let before = outcomes.len();
            open.buffer.extend_from_slice(payload);
            loop {
                match take_message(&mut open.buffer) {
                    Ok(Some(message)) => {
                        let replies_now = self.handle(open, outcomes, *client_prompts, message);
                        replies.extend(replies_now);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        // A client that sends what it cannot frame loses its prompts to the remote desktop.
                        tracing::warn!(%error, "Malformed browser channel message");
                        open.buffer.clear();
                        open.caps = NowBrowserPromptCaps::empty();
                        for (_, sent) in core::mem::take(&mut open.sent) {
                            outcomes.push((sent.id, Outcome::Returned));
                        }
                        break;
                    }
                }
            }
            outcomes.len() != before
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
        let mut channel = PromptChannel::new(client_prompts, Arc::new(Pump::default()));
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
}
