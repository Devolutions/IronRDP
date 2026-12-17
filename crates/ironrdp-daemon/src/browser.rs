//! Client end of NOW-BROWSER, the "Devolutions::Now::Browser" channel of a remote browser.
//!
//! A browser that runs on the RDP server asks the user questions it cannot show in its own
//! windowless interface, such as permission prompts and JavaScript dialogs, through this channel.
//! The daemon keeps the open questions so that `ironrdp-agent browser prompts` lists them and
//! `ironrdp-agent browser answer` answers them.
//! A daemon started without the channel leaves the browser to draw them in the remote desktop.

use core::time::Duration;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};

use ironrdp_client::config::DvcProxyInfo;
use now_browser_pdu::now_proto_pdu::ironrdp_core::{Decode as _, ReadCursor, encode_vec};
use now_browser_pdu::{
    DEFAULT_MAX_MESSAGE_SIZE, NowBrowserCapsetMsg, NowBrowserDecision, NowBrowserJsDialog, NowBrowserMessage,
    NowBrowserPromptAnswer, NowBrowserPromptCaps, NowBrowserPromptKind, NowBrowserPromptPayload,
    NowBrowserPromptReqMsg, NowBrowserPromptRspMsg, NowBrowserScope,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::ipc::{BrowserDecision, BrowserPrompt, BrowserPrompts, BrowserScope};

/// Pause between connection attempts while the proxy has not exposed its endpoint.
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// The NOW header: size, class, type and flags.
const HEADER_SIZE: usize = 8;

/// The prompts this client answers.
const PROMPT_CAPS: NowBrowserPromptCaps = NowBrowserPromptCaps::PERMISSION.union(NowBrowserPromptCaps::JS_DIALOG);

/// Per-RDP-session endpoint of the browser channel and the questions it carries.
pub struct BrowserEndpoint {
    pipe_name: String,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Queues encoded messages for the browser while a connection is up.
    writer: Option<mpsc::UnboundedSender<Vec<u8>>>,
    /// Whether the browser's capability reply routes prompts to this client.
    client_ui: bool,
    prompts: BTreeMap<u32, NowBrowserPromptReqMsg>,
}

impl fmt::Debug for BrowserEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserEndpoint")
            .field("pipe_name", &self.pipe_name)
            .finish_non_exhaustive()
    }
}

/// Why an answer was not sent.
#[derive(Debug)]
pub enum AnswerError {
    /// No open prompt has this identifier.
    UnknownPrompt(u32),
    /// The browser channel is not open.
    Disconnected,
    /// The answer does not fit the prompt, such as a scope it does not offer.
    Invalid(String),
}

impl fmt::Display for AnswerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPrompt(id) => write!(f, "no open browser prompt {id}"),
            Self::Disconnected => f.write_str("the browser channel is not open"),
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

impl core::error::Error for AnswerError {}

impl BrowserEndpoint {
    /// Allocates a unique endpoint for one RDP session.
    pub fn new() -> std::io::Result<Self> {
        let id = Uuid::new_v4();
        #[cfg(unix)]
        let pipe_name = crate::now::private_runtime_directory()?
            .join(format!("now-browser-{id}.sock"))
            .to_string_lossy()
            .into_owned();
        #[cfg(windows)]
        let pipe_name = format!("ironrdp-now-browser-{id}");
        Ok(Self {
            pipe_name,
            state: Mutex::new(State::default()),
        })
    }

    /// Returns the DVC proxy mapping for this endpoint.
    pub fn dvc_proxy_info(&self) -> DvcProxyInfo {
        DvcProxyInfo {
            channel_name: now_browser_pdu::CHANNEL_NAME.to_owned(),
            pipe_name: self.pipe_name.clone(),
        }
    }

    /// Serves the channel whenever the browser opens it, until the returned future is dropped.
    #[expect(clippy::infinite_loop, reason = "the endpoint runs until the session drops it")]
    pub async fn keep_connected(&self) {
        loop {
            match self.connect().await {
                Ok(()) => {
                    debug!("Browser channel closed");
                    self.reset();
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    debug!(%error, "Browser channel failed");
                    self.reset();
                }
            }
            sleep(RETRY_DELAY).await;
        }
    }

    #[cfg(unix)]
    async fn connect(&self) -> std::io::Result<()> {
        let stream = tokio::net::UnixStream::connect(&self.pipe_name).await?;
        self.serve(stream).await
    }

    #[cfg(windows)]
    async fn connect(&self) -> std::io::Result<()> {
        let path = format!(r"\\.\pipe\{}", self.pipe_name);
        let stream = tokio::net::windows::named_pipe::ClientOptions::new().open(path)?;
        self.serve(stream).await
    }

    /// Forgets the closed connection: the browser resolves the prompts it sent on it.
    fn reset(&self) {
        *self.lock() = State::default();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn serve<S>(&self, stream: S) -> std::io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (sender, mut queue) = mpsc::unbounded_channel::<Vec<u8>>();
        let capset = NowBrowserCapsetMsg::new(concat!("ironrdp-agent ", env!("CARGO_PKG_VERSION")))
            .with_prompt_caps(PROMPT_CAPS);
        sender
            .send(encode(&NowBrowserMessage::Capset(capset))?)
            .map_err(|_| std::io::Error::other("browser channel queue closed"))?;
        self.lock().writer = Some(sender);
        info!("Browser channel opened");

        let write = async {
            while let Some(message) = queue.recv().await {
                writer.write_all(&message).await?;
                writer.flush().await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let read = async {
            let mut buffer = Vec::new();
            let mut chunk = vec![0; 16 * 1024];
            loop {
                let read = reader.read(&mut chunk).await?;
                if read == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                buffer.extend_from_slice(&chunk[..read]);
                while let Some(message) = take_message(&mut buffer)? {
                    if !self.handle(message) {
                        return Ok(());
                    }
                }
            }
        };
        tokio::select! {
            result = write => result,
            result = read => result,
        }
    }

    /// Applies one message from the browser; `false` ends the connection.
    fn handle(&self, message: NowBrowserMessage) -> bool {
        let mut state = self.lock();
        match message {
            NowBrowserMessage::Capset(reply) => {
                state.client_ui = !reply.prompt_caps().is_empty();
                info!(prompts = ?reply.prompt_caps(), "Browser channel negotiated");
            }
            NowBrowserMessage::PromptReq(request) => {
                info!(
                    id = request.request_id,
                    kind = request.kind().0,
                    "Browser prompt opened"
                );
                state.prompts.insert(request.request_id, request);
            }
            NowBrowserMessage::PromptCancel(cancel) => {
                info!(
                    id = cancel.request_id,
                    reason = cancel.reason.0,
                    "Browser prompt withdrawn"
                );
                state.prompts.remove(&cancel.request_id);
            }
            NowBrowserMessage::Close(close) => {
                debug!(result = ?close.to_result(), "Browser closed the channel");
                return false;
            }
            NowBrowserMessage::Heartbeat(_) => {}
            other => debug!(message = ?other, "Ignored browser channel message"),
        }
        true
    }

    /// The open prompts, oldest first.
    pub fn prompts(&self) -> BrowserPrompts {
        let state = self.lock();
        BrowserPrompts {
            connected: state.writer.is_some(),
            client_ui: state.client_ui,
            prompts: state.prompts.values().map(describe).collect(),
        }
    }

    /// Answers prompt `id`.
    ///
    /// A permission answer applies `decision` to every permission the prompt asks for, for `scope`
    /// or else the shortest scope it offers. A JavaScript prompt allowed without `text` returns
    /// its default text.
    pub fn answer(
        &self,
        id: u32,
        decision: BrowserDecision,
        scope: Option<BrowserScope>,
        text: Option<String>,
    ) -> Result<(), AnswerError> {
        let mut state = self.lock();
        let writer = state.writer.clone().ok_or(AnswerError::Disconnected)?;
        let request = state.prompts.get(&id).ok_or(AnswerError::UnknownPrompt(id))?;
        let decision = match decision {
            BrowserDecision::Allow => NowBrowserDecision::Allow,
            BrowserDecision::Deny => NowBrowserDecision::Deny,
            BrowserDecision::Dismiss => NowBrowserDecision::Dismiss,
        };
        let answer = match &request.payload {
            NowBrowserPromptPayload::Permission { scopes, permissions } => {
                let scope = match scope {
                    Some(scope) => {
                        let wanted = to_scope(scope);
                        if !scopes.contains(wanted) {
                            return Err(AnswerError::Invalid(format!(
                                "browser prompt {id} does not offer scope {}",
                                scope.name()
                            )));
                        }
                        wanted
                    }
                    None => offered_scopes(*scopes)
                        .first()
                        .map_or(NowBrowserScope::ONCE, |&s| to_scope(s)),
                };
                NowBrowserPromptAnswer::Permission {
                    scope,
                    answers: vec![decision; permissions.len()],
                }
            }
            NowBrowserPromptPayload::JsDialog {
                dialog: NowBrowserJsDialog::Prompt,
                default_value,
                ..
            } if decision == NowBrowserDecision::Allow => {
                NowBrowserPromptAnswer::Text(text.unwrap_or_else(|| default_value.clone()))
            }
            _ if text.is_some() => {
                return Err(AnswerError::Invalid(format!(
                    "browser prompt {id} takes no text with this answer"
                )));
            }
            _ => NowBrowserPromptAnswer::None,
        };
        let response = NowBrowserPromptRspMsg::new(id, decision, &answer)
            .map_err(|error| AnswerError::Invalid(error.to_string()))?;
        let message =
            encode(&NowBrowserMessage::PromptRsp(response)).map_err(|error| AnswerError::Invalid(error.to_string()))?;
        writer.send(message).map_err(|_| AnswerError::Disconnected)?;
        state.prompts.remove(&id);
        info!(id, ?decision, "Answered browser prompt");
        Ok(())
    }
}

fn encode(message: &NowBrowserMessage) -> std::io::Result<Vec<u8>> {
    encode_vec(message).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))
}

/// Removes and decodes the first whole message of `buffer`, if it holds one.
fn take_message(buffer: &mut Vec<u8>) -> std::io::Result<Option<NowBrowserMessage>> {
    let Some(size) = buffer.get(..4) else {
        return Ok(None);
    };
    let size = u32::from_le_bytes(size.try_into().expect("four bytes"));
    if size > DEFAULT_MAX_MESSAGE_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "browser channel message too large",
        ));
    }
    let total = HEADER_SIZE + usize::try_from(size).expect("bounded size");
    if buffer.len() < total {
        return Ok(None);
    }
    let message = NowBrowserMessage::decode(&mut ReadCursor::new(&buffer[..total]));
    buffer.drain(..total);
    match message {
        Ok(message) => Ok(Some(message)),
        Err(error) => {
            warn!(%error, "Malformed browser channel message");
            Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))
        }
    }
}

fn to_scope(scope: BrowserScope) -> NowBrowserScope {
    match scope {
        BrowserScope::Once => NowBrowserScope::ONCE,
        BrowserScope::Session => NowBrowserScope::SESSION,
        BrowserScope::Persistent => NowBrowserScope::PERSISTENT,
    }
}

/// The scopes in `scopes`, shortest first.
fn offered_scopes(scopes: NowBrowserScope) -> Vec<BrowserScope> {
    [BrowserScope::Once, BrowserScope::Session, BrowserScope::Persistent]
        .into_iter()
        .filter(|&scope| scopes.contains(to_scope(scope)))
        .collect()
}

fn describe(request: &NowBrowserPromptReqMsg) -> BrowserPrompt {
    let kind = request.kind();
    let kind_name = match kind {
        NowBrowserPromptKind::PERMISSION => "permission",
        NowBrowserPromptKind::JS_ALERT => "alert",
        NowBrowserPromptKind::JS_CONFIRM => "confirm",
        NowBrowserPromptKind::JS_PROMPT => "prompt",
        NowBrowserPromptKind::LEAVE_PAGE => "leave-page",
        NowBrowserPromptKind::HTTP_AUTH => "http-auth",
        NowBrowserPromptKind::CONFIRMATION => "confirmation",
        _ => "other",
    };
    let mut prompt = BrowserPrompt {
        id: request.request_id,
        tab: request.context.tab_id,
        kind: kind_name.to_owned(),
        origin: request.origin.display.clone(),
        title: request.title.clone(),
        message: String::new(),
        default_value: String::new(),
        permissions: Vec::new(),
        scopes: Vec::new(),
    };
    match &request.payload {
        NowBrowserPromptPayload::Permission { scopes, permissions } => {
            prompt.permissions = permissions.iter().map(|permission| permission.label.clone()).collect();
            prompt.scopes = offered_scopes(*scopes);
        }
        NowBrowserPromptPayload::JsDialog {
            message, default_value, ..
        } => {
            prompt.message = message.clone();
            prompt.default_value = default_value.clone();
        }
        NowBrowserPromptPayload::HttpAuth { realm, .. } => prompt.message = realm.clone(),
        NowBrowserPromptPayload::Confirmation { message, .. } => prompt.message = message.clone(),
        NowBrowserPromptPayload::Other { .. } => {}
    }
    prompt
}

#[cfg(test)]
mod tests {
    use now_browser_pdu::{NowBrowserCancelReason, NowBrowserContext, NowBrowserOrigin, NowBrowserPromptCancelMsg};

    use super::*;

    fn endpoint_with(request: NowBrowserPromptReqMsg) -> (BrowserEndpoint, mpsc::UnboundedReceiver<Vec<u8>>) {
        let endpoint = BrowserEndpoint {
            pipe_name: String::new(),
            state: Mutex::new(State::default()),
        };
        let (sender, receiver) = mpsc::unbounded_channel();
        endpoint.lock().writer = Some(sender);
        assert!(endpoint.handle(NowBrowserMessage::PromptReq(request)));
        (endpoint, receiver)
    }

    fn sent(receiver: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> NowBrowserPromptRspMsg {
        let mut bytes = receiver.try_recv().expect("an answer was queued");
        match take_message(&mut bytes).expect("decodes").expect("whole") {
            NowBrowserMessage::PromptRsp(response) => response,
            other => panic!("expected a prompt response, got {other:?}"),
        }
    }

    fn permission_prompt() -> NowBrowserPromptReqMsg {
        NowBrowserPromptReqMsg::new(
            5,
            NowBrowserContext::default(),
            NowBrowserOrigin::new("http://localhost:1", "localhost:1"),
            "Allow?",
            NowBrowserPromptPayload::Permission {
                scopes: NowBrowserScope::SESSION | NowBrowserScope::PERSISTENT,
                permissions: vec![now_browser_pdu::NowBrowserPermissionRequest {
                    permission: now_browser_pdu::NowBrowserPermission::CLIPBOARD,
                    optional: false,
                    label: "Read your clipboard".to_owned(),
                    detail: String::new(),
                }],
            },
        )
    }

    // oracle: NOW-BROWSER spec, permission prompts: the answer carries a scope the request offered and one decision per permission
    // mutant: an answer that sends no scope, a scope never offered, or no per-permission decisions
    #[test]
    fn permission_answer_uses_the_shortest_offered_scope() {
        let (endpoint, mut receiver) = endpoint_with(permission_prompt());
        let listed = endpoint.prompts();
        assert_eq!(listed.prompts[0].permissions, ["Read your clipboard"]);
        assert_eq!(
            listed.prompts[0].scopes,
            [BrowserScope::Session, BrowserScope::Persistent]
        );

        endpoint
            .answer(5, BrowserDecision::Allow, None, None)
            .expect("answered");
        let response = sent(&mut receiver);
        assert_eq!(
            response.answer(NowBrowserPromptKind::PERMISSION).expect("answer"),
            NowBrowserPromptAnswer::Permission {
                scope: NowBrowserScope::SESSION,
                answers: vec![NowBrowserDecision::Allow],
            }
        );
        assert!(endpoint.prompts().prompts.is_empty());
    }

    // oracle: an answer must not choose a scope the browser did not offer
    // mutant: accepting any scope
    #[test]
    fn permission_answer_refuses_a_scope_not_offered() {
        let (endpoint, mut receiver) = endpoint_with(permission_prompt());
        let error = endpoint
            .answer(5, BrowserDecision::Allow, Some(BrowserScope::Once), None)
            .expect_err("refused");
        assert!(matches!(error, AnswerError::Invalid(_)));
        assert!(receiver.try_recv().is_err());
        assert_eq!(endpoint.prompts().prompts.len(), 1);
    }

    // oracle: HTML `window.prompt()`: OK returns the entered text, or the default text when none was entered
    // mutant: an allowed prompt answered without text, or with the default ignored
    #[test]
    fn js_prompt_answer_carries_text_or_the_default() {
        let request = NowBrowserPromptReqMsg::new(
            6,
            NowBrowserContext::default(),
            NowBrowserOrigin::default(),
            "",
            NowBrowserPromptPayload::JsDialog {
                dialog: NowBrowserJsDialog::Prompt,
                message: "Name?".to_owned(),
                default_value: "Ada".to_owned(),
            },
        );
        let (endpoint, mut receiver) = endpoint_with(request.clone());
        endpoint
            .answer(6, BrowserDecision::Allow, None, None)
            .expect("answered");
        assert_eq!(
            sent(&mut receiver)
                .answer(NowBrowserPromptKind::JS_PROMPT)
                .expect("answer"),
            NowBrowserPromptAnswer::Text("Ada".to_owned())
        );

        let (endpoint, mut receiver) = endpoint_with(request);
        endpoint
            .answer(6, BrowserDecision::Allow, None, Some("Grace".to_owned()))
            .expect("answered");
        assert_eq!(
            sent(&mut receiver)
                .answer(NowBrowserPromptKind::JS_PROMPT)
                .expect("answer"),
            NowBrowserPromptAnswer::Text("Grace".to_owned())
        );
    }

    // oracle: NOW-BROWSER request life cycle: after a cancel the client sends nothing for the request
    // mutant: keeping a withdrawn prompt answerable
    #[test]
    fn withdrawn_prompt_cannot_be_answered() {
        let (endpoint, mut receiver) = endpoint_with(permission_prompt());
        assert!(
            endpoint.handle(NowBrowserMessage::PromptCancel(NowBrowserPromptCancelMsg {
                request_id: 5,
                reason: NowBrowserCancelReason::NAVIGATION,
            }))
        );
        let error = endpoint
            .answer(5, BrowserDecision::Deny, None, None)
            .expect_err("withdrawn");
        assert!(matches!(error, AnswerError::UnknownPrompt(5)));
        assert!(receiver.try_recv().is_err());
    }

    // oracle: the byte-mode pipe may split or join messages, so framing follows the NOW header's size
    // mutant: decoding each read as one message
    #[test]
    fn messages_split_across_reads_are_reassembled() {
        let mut bytes = encode(&NowBrowserMessage::PromptReq(permission_prompt())).expect("encode");
        bytes.extend(encode(&NowBrowserMessage::Resync(now_browser_pdu::NowBrowserResyncMsg)).expect("encode"));
        let mut buffer = bytes[..5].to_vec();
        assert!(take_message(&mut buffer).expect("partial").is_none());
        buffer.extend_from_slice(&bytes[5..]);
        assert!(matches!(
            take_message(&mut buffer).expect("first"),
            Some(NowBrowserMessage::PromptReq(_))
        ));
        assert!(matches!(
            take_message(&mut buffer).expect("second"),
            Some(NowBrowserMessage::Resync(_))
        ));
        assert!(buffer.is_empty());
    }
}
