use core::fmt;
use core::pin::Pin;
use core::time::Duration;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Instant, SystemTime};

use futures_util::{SinkExt as _, StreamExt as _};
use ironrdp_directstream::ngc::{self, CallEnd, ConversationRequest};
use ironrdp_directstream::session::{CloseReason, TokenPurpose};
use ironrdp_directstream::trouter::{
    self, CONNECTED_EVENT, ConnectRequest, ConnectionInfo, Frame, FrameKind, RECONNECT_EVENT, Reconnect,
    ReconnectTarget, TrouterAuth, TrouterRequest,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::{self as tungstenite, Message};
use tracing::{debug, trace, warn};

use crate::connect::{ConnectFailure, SessionAnswer, Signaling, StartSessionRequest};
use crate::termination::{SessionTermination, SessionTerminator, session_termination};

/// A byte stream a WebSocket runs over, usually TLS over TCP.
pub trait WebSocketStreamIo: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> WebSocketStreamIo for T {}

/// Boxed future returned by the transport hooks.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opens the TLS stream to `host:port` that the Trouter WebSocket runs over.
pub type StreamConnector =
    Box<dyn Fn(String, u16) -> BoxFuture<'static, io::Result<Box<dyn WebSocketStreamIo>>> + Send + Sync>;

/// Acquires the Entra ID token for the calling service.
pub type TokenSource = Box<dyn FnMut(TokenPurpose) -> BoxFuture<'static, io::Result<String>> + Send + Sync>;

/// Endpoints and identity of the calling service client.
#[derive(Debug, Clone)]
pub struct Ic3Config {
    /// Trouter connect URL.
    pub trouter_url: String,
    /// Conversation endpoint the conversation request is posted to.
    pub conversation_url: String,
    /// `User-Agent` and `X-Microsoft-Skype-Client` value.
    pub user_agent: String,
    /// `Trouter-Client` value.
    pub trouter_client: String,
    /// Endpoint ID of this client.
    pub endpoint_id: String,
    /// How long to wait for the session host's answer once the conversation request is accepted.
    pub answer_timeout: Duration,
    /// How long a Trouter connection attempt may take to receive its connection description.
    pub trouter_attempt_timeout: Duration,
    /// How long a request for a new token may take before it is asked again, after the service refused a token.
    pub token_request_timeout: Duration,
}

impl Ic3Config {
    /// The Windows App client's endpoints, with a fresh endpoint ID.
    pub fn windows_app_defaults(user_agent: impl Into<String>) -> Self {
        let user_agent = user_agent.into();
        Self {
            trouter_url: trouter::DEFAULT_CONNECT_URL.to_owned(),
            conversation_url: ngc::DEFAULT_CONVERSATION_URL.to_owned(),
            trouter_client: user_agent.clone(),
            user_agent,
            endpoint_id: uuid::Uuid::new_v4().to_string(),
            answer_timeout: Duration::from_secs(15),
            trouter_attempt_timeout: trouter::ATTEMPT_TIMEOUT,
            token_request_timeout: trouter::TOKEN_REQUEST_TIMEOUT,
        }
    }
}

/// Calling service signalling: Trouter push channel plus conversation requests.
///
/// Login opens the Trouter WebSocket and waits for its connection description; starting the session posts a
/// conversation request carrying the SDP offer and waits for the session host's answer on a Trouter callback.
/// The call leg's `end` callback and the conversation's `conversationEnd` callback report the end of the session
/// through [`Signaling::termination`], whose terminations keep the Trouter connection open after this value is
/// dropped.
/// A dropped Trouter connection is reconnected on the schedule of [`Reconnect`], with the login's token until the
/// service refuses it, and a `trouter.reconnect` event replaces the connection with one to the URL it names.
/// A token the service refuses, at login or later, is replaced by a new one, which the conversation request uses too.
// UNTESTED: against the Microsoft calling service. Which authentication header the service expects from a
// DirectStream client (an Entra ID bearer token or a Skype token from a token exchange) is not recovered; this driver
// sends the Entra ID token as a bearer token.
pub struct Ic3Signaling {
    config: Ic3Config,
    http: reqwest::Client,
    connector: Arc<StreamConnector>,
    /// Shared with the Trouter connection, which asks for a new token when the service refuses its own.
    tokens: Arc<Mutex<TokenSource>>,
    client_mri: Option<String>,
    /// The current token, which the Trouter connection replaces when the service refuses it.
    token: SharedToken,
    trouter: Option<TrouterSession>,
    /// The call the Trouter connection reports the end of.
    call_id: Arc<Mutex<Option<String>>>,
    terminator: SessionTerminator,
    termination: SessionTermination,
}

impl fmt::Debug for Ic3Signaling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ic3Signaling")
            .field("config", &self.config)
            .field("logged_in", &self.trouter.is_some())
            .finish_non_exhaustive()
    }
}

struct TrouterSession {
    /// The description of the current connection, which a reconnection replaces.
    info: Arc<Mutex<ConnectionInfo>>,
    requests: mpsc::Receiver<TrouterRequest>,
    task: Arc<TrouterTask>,
}

type TrouterSocket = WebSocketStream<Box<dyn WebSocketStreamIo>>;

/// The token the conversation request and every Trouter connection use, shared so that both use a new one.
type SharedToken = Arc<Mutex<String>>;

/// What a Trouter connection attempt needs.
struct TrouterDialer {
    config: Ic3Config,
    connector: Arc<StreamConnector>,
    token: SharedToken,
}

/// How a Trouter connection or connection attempt ended.
enum TrouterEnd {
    Failed,
    /// The service refused the token with HTTP 401.
    Unauthorized,
    /// The service asked for a new connection with a `trouter.reconnect` event.
    Reconnect(ReconnectTarget),
}

/// The Trouter connection's state that outlives each connection.
struct TrouterLink {
    dialer: TrouterDialer,
    tokens: Arc<Mutex<TokenSource>>,
    info: Arc<Mutex<ConnectionInfo>>,
    /// The call the Trouter connection reports the end of.
    call_id: Arc<Mutex<Option<String>>>,
    terminator: SessionTerminator,
    requests: mpsc::Sender<TrouterRequest>,
}

/// Serves the Trouter connection until the last holder drops it.
struct TrouterTask(JoinHandle<()>);

impl Drop for TrouterTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Ic3Signaling {
    pub fn new(config: Ic3Config, http: reqwest::Client, connector: StreamConnector, tokens: TokenSource) -> Self {
        let (terminator, termination) = session_termination();
        Self {
            config,
            http,
            connector: Arc::new(connector),
            tokens: Arc::new(Mutex::new(tokens)),
            client_mri: None,
            token: SharedToken::default(),
            trouter: None,
            call_id: Arc::new(Mutex::new(None)),
            terminator,
            termination,
        }
    }

    /// Opens the Trouter connection with `token`, or with a new one once when the service refuses `token`.
    async fn open_trouter(&self, token: &str) -> io::Result<TrouterSession> {
        *self.token.lock().unwrap_or_else(PoisonError::into_inner) = token.to_owned();
        let dialer = TrouterDialer {
            config: self.config.clone(),
            connector: Arc::clone(&self.connector),
            token: Arc::clone(&self.token),
        };
        let url = &self.config.trouter_url;
        let (socket, info) = match dialer.connect(url, 1, None).await {
            Ok(connection) => connection,
            Err((TrouterEnd::Unauthorized, error)) => {
                // As when it refuses a token later, the service is asked again at once with a new token.
                debug!(%error, "Trouter refused the login token; asking for a new one");
                let request = (self.tokens.lock().unwrap_or_else(PoisonError::into_inner))(TokenPurpose::Refresh);
                let token = tokio::time::timeout(self.config.token_request_timeout, request)
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no new token for Trouter in time"))??;
                *self.token.lock().unwrap_or_else(PoisonError::into_inner) = token;
                dialer.connect(url, 2, None).await.map_err(|(_, error)| error)?
            }
            Err((_, error)) => return Err(error),
        };
        let info = Arc::new(Mutex::new(info));
        let (requests_tx, requests_rx) = mpsc::channel(32);
        let link = TrouterLink {
            dialer,
            tokens: Arc::clone(&self.tokens),
            info: Arc::clone(&info),
            call_id: Arc::clone(&self.call_id),
            terminator: self.terminator.clone(),
            requests: requests_tx,
        };
        let task = tokio::spawn(link.run(socket));
        Ok(TrouterSession {
            info,
            requests: requests_rx,
            task: Arc::new(TrouterTask(task)),
        })
    }
}

impl TrouterDialer {
    /// Opens a Trouter connection to `url` and waits for its description, for no longer than the attempt timeout.
    async fn connect(
        &self,
        url: &str,
        attempt: u32,
        ccid: Option<&str>,
    ) -> Result<(TrouterSocket, ConnectionInfo), (TrouterEnd, io::Error)> {
        match tokio::time::timeout(self.config.trouter_attempt_timeout, self.attempt(url, attempt, ccid)).await {
            Ok(Ok(connection)) => Ok(connection),
            Ok(Err(tungstenite::Error::Http(response))) if response.status() == StatusCode::UNAUTHORIZED => Err((
                TrouterEnd::Unauthorized,
                io::Error::new(io::ErrorKind::PermissionDenied, "Trouter refused the token"),
            )),
            Ok(Err(tungstenite::Error::Io(error))) => Err((TrouterEnd::Failed, error)),
            Ok(Err(error)) => Err((TrouterEnd::Failed, io::Error::other(error))),
            Err(_) => Err((
                TrouterEnd::Failed,
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Trouter did not describe the connection in time",
                ),
            )),
        }
    }

    async fn attempt(
        &self,
        url: &str,
        attempt: u32,
        ccid: Option<&str>,
    ) -> Result<(TrouterSocket, ConnectionInfo), tungstenite::Error> {
        let correlation_id = uuid::Uuid::new_v4().to_string();
        let request = ConnectRequest {
            url,
            auth: TrouterAuth::Bearer(self.token.lock().unwrap_or_else(PoisonError::into_inner).clone()),
            user_agent: &self.config.user_agent,
            trouter_client: &self.config.trouter_client,
            correlation_id: &correlation_id,
            attempt,
            ccid,
            registration: None,
        };
        let url = request.websocket_url();
        let parsed = url::Url::parse(&url).map_err(io::Error::other)?;
        let host = parsed
            .host_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Trouter URL has no host"))?
            .to_owned();
        let port = parsed.port_or_known_default().unwrap_or(443);

        let mut ws_request = url.as_str().into_client_request().map_err(io::Error::other)?;
        for (name, value) in request.headers().map_err(io::Error::other)? {
            let value = HeaderValue::from_str(&value).map_err(io::Error::other)?;
            ws_request.headers_mut().insert(name, value);
        }
        let stream = (self.connector)(host, port).await?;
        let (mut socket, _) = tokio_tungstenite::client_async(ws_request, stream).await?;

        // The service describes the connection in its first event.
        let info = loop {
            let message = socket
                .next()
                .await
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Trouter closed before connecting"))??;
            let Message::Text(text) = message else {
                continue;
            };
            let frame = Frame::parse(text.as_str()).map_err(io::Error::other)?;
            match frame.kind {
                FrameKind::Heartbeat => {
                    socket.send(Message::text(Frame::heartbeat().encode())).await?;
                }
                FrameKind::Event => {
                    let (name, args) = frame.as_event().map_err(io::Error::other)?;
                    if name == CONNECTED_EVENT {
                        let first = args.first().ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "trouter.connected has no argument")
                        })?;
                        break ConnectionInfo::from_json(first).map_err(io::Error::other)?;
                    }
                    trace!(%name, "Ignoring a Trouter event before the connection description");
                }
                _ => {}
            }
        };
        debug!(surl = %info.surl, attempt, "Trouter connected");
        Ok((socket, info))
    }
}

/// A random value to move a delay of [`Reconnect`] by, which uses its low ten bits.
fn jitter() -> u16 {
    let [low, high, ..] = uuid::Uuid::new_v4().into_bytes();
    u16::from_le_bytes([low, high])
}

impl TrouterLink {
    /// Serves the Trouter connection, and reconnects it whenever it ends.
    #[expect(
        clippy::infinite_loop,
        reason = "the task serves the connection until the last holder of its handle aborts it"
    )]
    async fn run(mut self, mut socket: TrouterSocket) {
        let mut reconnect = Reconnect::default();
        let mut attempt = 1;
        let mut started = Instant::now();
        // The configured connect URL; a `trouter.reconnect` event replaces it.
        let mut connect_url = self.dialer.config.trouter_url.clone();
        // The URL of the connection being served.
        let mut current_url = connect_url.clone();
        loop {
            let mut end = self.serve(&mut socket).await;
            // The close is best effort, and a connection that takes no more writes must not hold the next one back.
            // UNTESTED: a connection that takes no more writes; the loopback service always reads.
            let close = socket.send(Message::text(Frame::close().encode()));
            let _ = tokio::time::timeout(self.dialer.config.trouter_attempt_timeout, close).await;
            // Whether the next attempt is the first of a new connection, as after a `trouter.reconnect` event.
            let mut fresh = false;
            socket = loop {
                let random = jitter();
                let delay = match end {
                    TrouterEnd::Failed => reconnect.next_delay(started.elapsed(), random),
                    TrouterEnd::Unauthorized => {
                        let delay = reconnect.next_delay_unauthorized(started.elapsed(), random);
                        self.refresh_token().await;
                        delay
                    }
                    TrouterEnd::Reconnect(target) => {
                        // The client replaces its connection with a new one, which starts from the first attempt.
                        connect_url = match target {
                            ReconnectTarget::Current => current_url.clone(),
                            ReconnectTarget::Configured => self.dialer.config.trouter_url.clone(),
                            ReconnectTarget::Url(url) => url,
                        };
                        reconnect = Reconnect::default();
                        attempt = 0;
                        fresh = true;
                        Duration::ZERO
                    }
                };
                trace!(
                    ?delay,
                    failures = reconnect.failures(),
                    "Trouter connection ended; reconnecting"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
                started = Instant::now();
                let previous = self.info.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let now = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX));
                // The client a `trouter.reconnect` event starts has no previous connection to return to until one is
                // described.
                let (url, ccid) = if fresh {
                    (reconnect.fresh_url(&connect_url), None)
                } else {
                    (
                        reconnect.url(&connect_url, &previous, now),
                        Some(previous.ccid.as_str()),
                    )
                };
                // UNTESTED: that the service delivers the call's callbacks to the new connection when it gives that
                // connection another `surl`.
                match self.dialer.connect(url, attempt, ccid).await {
                    Ok((socket, info)) => {
                        if info.surl != previous.surl {
                            // The call's callback links still name the previous `surl`.
                            warn!(previous = %previous.surl, surl = %info.surl, "Trouter reconnected under another surl");
                        }
                        current_url = url.to_owned();
                        *self.info.lock().unwrap_or_else(PoisonError::into_inner) = info;
                        break socket;
                    }
                    Err((attempt_end, error)) => {
                        trace!(%error, attempt, "Trouter connection attempt failed");
                        end = attempt_end;
                    }
                }
            };
        }
    }

    /// Asks the token source for a new token until it gives one, spacing the requests as the Windows App client does.
    // UNTESTED: the longer spacing after later failures.
    async fn refresh_token(&mut self) {
        let mut requests = 0;
        loop {
            let requested = Instant::now();
            let token = (self.tokens.lock().unwrap_or_else(PoisonError::into_inner))(TokenPurpose::Refresh);
            match tokio::time::timeout(self.dialer.config.token_request_timeout, token).await {
                Ok(Ok(token)) => {
                    if requests > 0 {
                        debug!(requests, "Trouter has a new token again");
                    }
                    *self.dialer.token.lock().unwrap_or_else(PoisonError::into_inner) = token;
                    return;
                }
                // The first failure is a warning, since Trouter cannot reconnect, nor report the end of the call, until a
                // token comes; the repeats are traces.
                Ok(Err(error)) if requests == 0 => {
                    warn!(%error, "No new token for Trouter; asking again until one comes");
                }
                Ok(Err(error)) => trace!(%error, "No new token for Trouter"),
                Err(_) if requests == 0 => warn!("No new token for Trouter in time; asking again until one comes"),
                Err(_) => trace!("No new token for Trouter in time"),
            }
            let spacing = Reconnect::backoff(requests, jitter());
            requests = requests.saturating_add(1);
            tokio::time::sleep(spacing.saturating_sub(requested.elapsed())).await;
        }
    }

    /// Answers the requests of one Trouter connection until it ends, reporting the end of the call.
    async fn serve(&self, socket: &mut TrouterSocket) -> TrouterEnd {
        while let Some(message) = socket.next().await {
            let text = match message {
                Ok(Message::Text(text)) => text,
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => continue,
            };
            let Ok(frame) = Frame::parse(text.as_str()) else {
                continue;
            };
            let reply = match frame.kind {
                FrameKind::Heartbeat => Some(Frame::heartbeat()),
                FrameKind::Event => {
                    let Ok((name, args)) = frame.as_event() else {
                        continue;
                    };
                    if name != RECONNECT_EVENT {
                        trace!(%name, "Ignoring a Trouter event");
                        continue;
                    }
                    match ReconnectTarget::from_event_args(&args) {
                        Ok(Some(target)) => {
                            debug!(?target, "Trouter asked for a new connection");
                            return TrouterEnd::Reconnect(target);
                        }
                        Ok(None) => {
                            trace!(?args, "Ignoring a Trouter reconnection to another target");
                            continue;
                        }
                        Err(error) => {
                            debug!(%error, "Malformed Trouter reconnection");
                            break;
                        }
                    }
                }
                FrameKind::Message | FrameKind::Json => match TrouterRequest::from_json(&frame.data) {
                    Ok(request) => {
                        let reply = request.respond(200, "");
                        let (call_end, carries_answer) = {
                            let call_id = self.call_id.lock().unwrap_or_else(PoisonError::into_inner);
                            match call_id.as_deref() {
                                Some(call_id) => (
                                    CallEnd::from_callback(&request.url, call_id, &request.body),
                                    ngc::callback_name(&request.url, call_id).is_some()
                                        && serde_json::from_str::<serde_json::Value>(&request.body)
                                            .is_ok_and(|body| ngc::find_sdp_answer(&body).is_some()),
                                ),
                                None => (None, false),
                            }
                        };
                        if let Some(call_end) = call_end {
                            let code = call_end.result_code();
                            debug!(
                                url = %request.url,
                                end_code = call_end.code,
                                sub_code = call_end.sub_code,
                                phrase = ?call_end.phrase,
                                name = ?call_end.name(),
                                code = format_args!("{code:#010x}"),
                                "Calling service ended the call"
                            );
                            self.terminator.terminate(code);
                        }
                        // The answer wait reads only a callback of the call that carries its answer, so only such a
                        // request is passed on, and other callbacks cannot fill the queue ahead of the answer.
                        // Nothing reads the queue once the session started, so a full or closed queue drops the request
                        // rather than stopping the connection.
                        if !carries_answer {
                            trace!(url = %request.url, "Not passing on a Trouter request without the call's answer");
                        } else if let Err(error) = self.requests.try_send(request) {
                            trace!(%error, "Dropping a Trouter request");
                        }
                        Some(reply)
                    }
                    Err(error) => {
                        trace!(%error, "Ignoring a Trouter message that is not a request");
                        None
                    }
                },
                FrameKind::Disconnect => break,
                _ => None,
            };
            if let Some(reply) = reply
                && socket.send(Message::text(reply.encode())).await.is_err()
            {
                break;
            }
        }
        TrouterEnd::Failed
    }
}

impl Signaling for Ic3Signaling {
    fn acquire_token(&mut self, purpose: TokenPurpose) -> impl Future<Output = io::Result<String>> + Send {
        (self.tokens.lock().unwrap_or_else(PoisonError::into_inner))(purpose)
    }

    async fn login(&mut self, client_mri: Option<&str>, token: &str, _ic3_ring: &str) -> io::Result<()> {
        let session = self.open_trouter(token).await?;
        self.trouter = Some(session);
        self.client_mri = client_mri.map(str::to_owned);
        Ok(())
    }

    fn termination(&self) -> SessionTermination {
        match &self.trouter {
            Some(session) => self.termination.clone().keeping_alive(Arc::clone(&session.task)),
            None => self.termination.clone(),
        }
    }

    async fn start_session(&mut self, request: StartSessionRequest<'_>) -> io::Result<SessionAnswer> {
        let session = self
            .trouter
            .as_mut()
            .ok_or_else(|| io::Error::other("start_session before login"))?;
        let token = self.token.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let from_id = self
            .client_mri
            .as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "orchestration gave no client MRI"))?;
        let call_id = uuid::Uuid::new_v4().to_string();
        *self.call_id.lock().unwrap_or_else(PoisonError::into_inner) = Some(call_id.clone());
        let surl = session.info.lock().unwrap_or_else(PoisonError::into_inner).surl.clone();
        let body = ConversationRequest {
            from_id,
            endpoint_id: &self.config.endpoint_id,
            to_id: request.target_id,
            call_id: &call_id,
            offer: request.offer,
            surl: &surl,
            avd_properties: request.avd_properties,
        }
        .to_json();

        let response = self
            .http
            .post(&self.config.conversation_url)
            .bearer_auth(token)
            .header("Content-Type", "application/json; charset=utf-8")
            .header("X-Microsoft-Skype-Chain-ID", &call_id)
            .header("X-Microsoft-Skype-Message-ID", uuid::Uuid::new_v4().to_string())
            .header("X-Microsoft-Skype-Client", &self.config.user_agent)
            .body(body.to_string())
            .send()
            .await
            .map_err(io::Error::other)?;
        let status = response.status();
        if !status.is_success() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("conversation request returned HTTP {status}"),
            ));
        }
        // An immediate answer may come back in the response body.
        if let Ok(value) = response.json::<serde_json::Value>().await
            && let Some(sdp) = ngc::find_sdp_answer(&value)
        {
            return Ok(SessionAnswer { sdp: sdp.to_owned() });
        }

        // The Trouter connection reports the call's end through the termination before it passes the request on.
        let mut termination = self.termination.clone();
        let wait = async {
            loop {
                let request = tokio::select! {
                    biased;
                    code = termination.wait() => {
                        return Err(ConnectFailure::Closed(CloseReason::SessionTerminated(code)).into());
                    }
                    request = session.requests.recv() => request,
                };
                let Some(request) = request else {
                    break;
                };
                let Some(name) = ngc::callback_name(&request.url, &call_id) else {
                    trace!(url = %request.url, "Ignoring a Trouter request for another callback");
                    continue;
                };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&request.body) else {
                    continue;
                };
                if let Some(sdp) = ngc::find_sdp_answer(&value) {
                    return Ok(SessionAnswer { sdp: sdp.to_owned() });
                }
                debug!(%name, "Calling service callback without an answer");
            }
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Trouter closed before the answer",
            ))
        };
        match tokio::time::timeout(self.config.answer_timeout, wait).await {
            Ok(answer) => answer,
            Err(_) => {
                warn!("No answer from the session host");
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no answer from the session host",
                ))
            }
        }
    }
}
