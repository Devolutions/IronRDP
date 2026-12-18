use core::fmt;
use core::pin::Pin;
use core::time::Duration;
use std::io;

use futures_util::{SinkExt as _, StreamExt as _};
use ironrdp_directstream::ngc::{self, ConversationRequest};
use ironrdp_directstream::session::TokenPurpose;
use ironrdp_directstream::trouter::{
    CONNECTED_EVENT, ConnectRequest, ConnectionInfo, Frame, FrameKind, TrouterAuth, TrouterRequest,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tracing::{debug, trace, warn};

use crate::connect::{SessionAnswer, Signaling, StartSessionRequest};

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
}

impl Ic3Config {
    /// The Windows App client's endpoints, with a fresh endpoint ID.
    pub fn windows_app_defaults(user_agent: impl Into<String>) -> Self {
        let user_agent = user_agent.into();
        Self {
            trouter_url: ironrdp_directstream::trouter::DEFAULT_CONNECT_URL.to_owned(),
            conversation_url: ngc::DEFAULT_CONVERSATION_URL.to_owned(),
            trouter_client: user_agent.clone(),
            user_agent,
            endpoint_id: uuid::Uuid::new_v4().to_string(),
            answer_timeout: Duration::from_secs(15),
        }
    }
}

/// Calling service signalling: Trouter push channel plus conversation requests.
///
/// Login opens the Trouter WebSocket and waits for its connection description; starting the session posts a
/// conversation request carrying the SDP offer and waits for the session host's answer on a Trouter callback.
// UNTESTED: against the Microsoft calling service. Which authentication header the service expects from a
// DirectStream client (an Entra ID bearer token or a Skype token from a token exchange) is not recovered; this driver
// sends the Entra ID token as a bearer token.
pub struct Ic3Signaling {
    config: Ic3Config,
    http: reqwest::Client,
    connector: StreamConnector,
    tokens: TokenSource,
    client_mri: Option<String>,
    token: Option<String>,
    trouter: Option<TrouterSession>,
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
    info: ConnectionInfo,
    requests: mpsc::Receiver<TrouterRequest>,
    task: JoinHandle<()>,
}

impl Drop for TrouterSession {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Ic3Signaling {
    pub fn new(config: Ic3Config, http: reqwest::Client, connector: StreamConnector, tokens: TokenSource) -> Self {
        Self {
            config,
            http,
            connector,
            tokens,
            client_mri: None,
            token: None,
            trouter: None,
        }
    }

    /// The Trouter connection description, once logged in.
    pub fn connection_info(&self) -> Option<&ConnectionInfo> {
        self.trouter.as_ref().map(|session| &session.info)
    }

    async fn open_trouter(&self, token: &str) -> io::Result<TrouterSession> {
        let correlation_id = uuid::Uuid::new_v4().to_string();
        let request = ConnectRequest {
            url: &self.config.trouter_url,
            auth: TrouterAuth::Bearer(token.to_owned()),
            user_agent: &self.config.user_agent,
            trouter_client: &self.config.trouter_client,
            correlation_id: &correlation_id,
            attempt: 1,
            ccid: None,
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
        let (mut socket, _) = tokio_tungstenite::client_async(ws_request, stream)
            .await
            .map_err(io::Error::other)?;

        // The service describes the connection in its first event.
        let info = loop {
            let message = socket
                .next()
                .await
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Trouter closed before connecting"))?
                .map_err(io::Error::other)?;
            let Message::Text(text) = message else {
                continue;
            };
            let frame = Frame::parse(text.as_str()).map_err(io::Error::other)?;
            match frame.kind {
                FrameKind::Heartbeat => {
                    socket
                        .send(Message::text(Frame::heartbeat().encode()))
                        .await
                        .map_err(io::Error::other)?;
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
        debug!(surl = %info.surl, "Trouter connected");

        let (requests_tx, requests_rx) = mpsc::channel(32);
        let task = tokio::spawn(async move {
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
                    FrameKind::Message | FrameKind::Json => match TrouterRequest::from_json(&frame.data) {
                        Ok(request) => {
                            let reply = request.respond(200, "");
                            if requests_tx.send(request).await.is_err() {
                                break;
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
            let _ = socket.send(Message::text(Frame::close().encode())).await;
        });

        Ok(TrouterSession {
            info,
            requests: requests_rx,
            task,
        })
    }
}

impl Signaling for Ic3Signaling {
    fn acquire_token(&mut self, purpose: TokenPurpose) -> impl Future<Output = io::Result<String>> + Send {
        (self.tokens)(purpose)
    }

    async fn login(&mut self, client_mri: Option<&str>, token: &str, _ic3_ring: &str) -> io::Result<()> {
        let session = self.open_trouter(token).await?;
        self.trouter = Some(session);
        self.client_mri = client_mri.map(str::to_owned);
        self.token = Some(token.to_owned());
        Ok(())
    }

    async fn start_session(&mut self, request: StartSessionRequest<'_>) -> io::Result<SessionAnswer> {
        let session = self
            .trouter
            .as_mut()
            .ok_or_else(|| io::Error::other("start_session before login"))?;
        let token = self.token.as_deref().unwrap_or_default();
        let from_id = self
            .client_mri
            .as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "orchestration gave no client MRI"))?;
        let call_id = uuid::Uuid::new_v4().to_string();
        let body = ConversationRequest {
            from_id,
            endpoint_id: &self.config.endpoint_id,
            to_id: request.target_id,
            call_id: &call_id,
            offer: request.offer,
            surl: &session.info.surl,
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

        let wait = async {
            while let Some(request) = session.requests.recv().await {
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
                if name == "end" || name == "conversationEnd" {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "calling service ended the call before answering",
                    ));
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
