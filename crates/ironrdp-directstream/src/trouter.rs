//! Trouter, the push channel through which the calling service reaches the client.
//!
//! The client opens a WebSocket to the Trouter connect URL; frames use the Socket.IO 0.9 text encoding.
//! The service first emits a `trouter.connected` event whose single argument describes the connection, including the
//! `surl` under which the client publishes callback URLs.
//! The calling service then delivers HTTP requests sent to those URLs as JSON messages (`3:::{...}`), and the client
//! answers each with a JSON message carrying the same `id`.
//! See `PROTOCOL.md` for the evidence from the Windows App client.

use core::fmt;
use core::fmt::Write as _;
use core::time::Duration;

use serde_json::{Map, Value};

/// Default Trouter connect URL of the Windows App client.
pub const DEFAULT_CONNECT_URL: &str = "https://go.trouter.teams.microsoft.com/v3/c";

/// Event carrying the connection description.
pub const CONNECTED_EVENT: &str = "trouter.connected";

/// Event telling the client to reconnect; [`ReconnectTarget`] reads its argument.
pub const RECONNECT_EVENT: &str = "trouter.reconnect";

/// How long a connection attempt may take to receive [`CONNECTED_EVENT`].
///
/// The Windows App client fails an attempt once a second has passed beyond its `ConnectionTimeoutMilliseconds`
/// setting, 30000 ms by default; see [Trouter push channel].
///
/// [Trouter push channel]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#trouter-push-channel
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(31_000);

/// How long the client waits for the token it asked for after the service refused the previous one, as the Windows App
/// client does; see [Trouter push channel].
///
/// [Trouter push channel]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#trouter-push-channel
pub const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Largest registration description the client sends.
pub const MAX_REGISTRATION_LEN: usize = 1500;

/// Error raised by the Trouter codecs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrouterError {
    /// A frame does not follow the Socket.IO 0.9 layout.
    MalformedFrame,
    /// A JSON payload could not be parsed.
    InvalidJson,
    /// A required property is missing or has the wrong type.
    MissingProperty(&'static str),
    /// The registration description is empty, blank or too long.
    InvalidRegistration(&'static str),
}

impl fmt::Display for TrouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedFrame => f.write_str("malformed Socket.IO frame"),
            Self::InvalidJson => f.write_str("invalid JSON payload"),
            Self::MissingProperty(name) => write!(f, "missing or invalid property `{name}`"),
            Self::InvalidRegistration(reason) => write!(f, "invalid Trouter registration: {reason}"),
        }
    }
}

impl core::error::Error for TrouterError {}

/// How the connect request authenticates.
#[derive(Clone, PartialEq, Eq)]
pub enum TrouterAuth {
    /// `X-Skypetoken: <token>`.
    SkypeToken(String),
    /// `Authorization: Bearer <token>`.
    Bearer(String),
}

impl fmt::Debug for TrouterAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SkypeToken(_) => "SkypeToken([redacted])",
            Self::Bearer(_) => "Bearer([redacted])",
        })
    }
}

/// Parameters of the WebSocket connect request.
#[derive(Debug, Clone)]
pub struct ConnectRequest<'a> {
    /// Connect URL, by default [`DEFAULT_CONNECT_URL`].
    pub url: &'a str,
    pub auth: TrouterAuth,
    pub user_agent: &'a str,
    /// `Trouter-Client` header value.
    pub trouter_client: &'a str,
    /// `X-ClientCorrelationId` header value.
    pub correlation_id: &'a str,
    /// Connection attempt number, counted from 1.
    pub attempt: u32,
    /// The `ccid` of the previous connection, when reconnecting.
    pub ccid: Option<&'a str>,
    /// Push registration, sent in `X-Trouter-RegistrationInfo`.
    pub registration: Option<&'a SsrRegistration>,
}

impl ConnectRequest<'_> {
    /// The WebSocket URL: the connect URL with `wss` scheme and the `ccid` query parameter when reconnecting.
    ///
    /// A URL that already names a `ccid` keeps it.
    pub fn websocket_url(&self) -> String {
        let mut url = if let Some(rest) = self.url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else {
            self.url.to_owned()
        };
        if let Some(ccid) = self.ccid
            && !url.contains("ccid=")
        {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str("ccid=");
            url.push_str(ccid);
        }
        url
    }

    /// Request headers, in the order the Windows App client sets them.
    pub fn headers(&self) -> Result<Vec<(&'static str, String)>, TrouterError> {
        let mut headers = Vec::with_capacity(8);
        match &self.auth {
            TrouterAuth::SkypeToken(token) => headers.push(("X-Skypetoken", token.clone())),
            TrouterAuth::Bearer(token) => headers.push(("Authorization", format!("Bearer {token}"))),
        }
        headers.push(("User-Agent", self.user_agent.to_owned()));
        headers.push(("Trouter-Client", self.trouter_client.to_owned()));
        headers.push(("X-ClientCorrelationId", self.correlation_id.to_owned()));
        headers.push(("X-ConnectionAttempts", self.attempt.to_string()));
        if let Some(registration) = self.registration {
            headers.push(("X-Trouter-RegistrationInfo", registration.to_json()?));
        }
        Ok(headers)
    }
}

/// Push registration sent with the connect request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsrRegistration {
    pub registration_id: String,
    pub pnh_app_id: String,
    pub platform: String,
    pub platform_ui_version: String,
    pub pnh_template_key: String,
    pub product_context: String,
    pub context: String,
    pub version: u64,
}

impl SsrRegistration {
    /// Serializes the registration with the Windows App client's key order and limits.
    pub fn to_json(&self) -> Result<String, TrouterError> {
        let required = [
            &self.registration_id,
            &self.pnh_app_id,
            &self.platform,
            &self.platform_ui_version,
            &self.pnh_template_key,
            &self.product_context,
        ];
        if required.iter().any(|value| value.is_empty()) {
            return Err(TrouterError::InvalidRegistration("a required value is empty"));
        }
        if !self.context.is_empty() && self.context.trim().is_empty() {
            return Err(TrouterError::InvalidRegistration("context is only whitespace"));
        }
        let mut out = String::from("{");
        for (index, (key, value)) in [
            ("RegistrationId", &self.registration_id),
            ("PnhAppId", &self.pnh_app_id),
            ("Platform", &self.platform),
            ("PlatformUiVersion", &self.platform_ui_version),
            ("PnhTemplateKey", &self.pnh_template_key),
            ("ProductContext", &self.product_context),
            ("Context", &self.context),
        ]
        .into_iter()
        .enumerate()
        {
            if index != 0 {
                out.push(',');
            }
            let _ = write!(out, "\"{key}\":{}", Value::String(value.clone()));
        }
        let _ = write!(out, ",\"Version\":{}}}", self.version);
        if MAX_REGISTRATION_LEN < out.len() {
            return Err(TrouterError::InvalidRegistration("payload exceeds 1500 bytes"));
        }
        Ok(out)
    }
}

/// A Socket.IO 0.9 frame: `type:id:endpoint[:data]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    /// Message ID; `ack_requested` is the `+` suffix.
    pub id: Option<u64>,
    pub ack_requested: bool,
    pub endpoint: String,
    pub data: String,
}

/// Socket.IO 0.9 frame types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Disconnect,
    Connect,
    Heartbeat,
    Message,
    Json,
    Event,
    Ack,
    Error,
    Noop,
}

impl FrameKind {
    fn from_digit(digit: u8) -> Option<Self> {
        Some(match digit {
            b'0' => Self::Disconnect,
            b'1' => Self::Connect,
            b'2' => Self::Heartbeat,
            b'3' => Self::Message,
            b'4' => Self::Json,
            b'5' => Self::Event,
            b'6' => Self::Ack,
            b'7' => Self::Error,
            b'8' => Self::Noop,
            _ => return None,
        })
    }

    fn digit(self) -> char {
        match self {
            Self::Disconnect => '0',
            Self::Connect => '1',
            Self::Heartbeat => '2',
            Self::Message => '3',
            Self::Json => '4',
            Self::Event => '5',
            Self::Ack => '6',
            Self::Error => '7',
            Self::Noop => '8',
        }
    }
}

impl Frame {
    /// Parses a text frame.
    pub fn parse(text: &str) -> Result<Self, TrouterError> {
        let mut parts = text.splitn(4, ':');
        let kind = parts
            .next()
            .and_then(|kind| match kind.as_bytes() {
                [digit] => FrameKind::from_digit(*digit),
                _ => None,
            })
            .ok_or(TrouterError::MalformedFrame)?;
        let id = parts.next().unwrap_or_default();
        let (id, ack_requested) = match id.strip_suffix('+') {
            Some(id) => (id, true),
            None => (id, false),
        };
        let id = if id.is_empty() {
            // The `+` asks for an acknowledgement of a message ID, so it never stands alone.
            if ack_requested {
                return Err(TrouterError::MalformedFrame);
            }
            None
        } else {
            Some(id.parse().map_err(|_| TrouterError::MalformedFrame)?)
        };
        Ok(Self {
            kind,
            id,
            ack_requested,
            endpoint: parts.next().unwrap_or_default().to_owned(),
            data: parts.next().unwrap_or_default().to_owned(),
        })
    }

    /// Formats the frame.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        out.push(self.kind.digit());
        out.push(':');
        if let Some(id) = self.id {
            let _ = write!(out, "{id}");
            if self.ack_requested {
                out.push('+');
            }
        }
        out.push(':');
        out.push_str(&self.endpoint);
        if !self.data.is_empty() || matches!(self.kind, FrameKind::Message | FrameKind::Json | FrameKind::Event) {
            out.push(':');
            out.push_str(&self.data);
        }
        out
    }

    /// A heartbeat answer.
    pub fn heartbeat() -> Self {
        Self {
            kind: FrameKind::Heartbeat,
            id: None,
            ack_requested: false,
            endpoint: String::new(),
            data: String::new(),
        }
    }

    /// The close frame the client sends (`0::`).
    pub fn close() -> Self {
        Self {
            kind: FrameKind::Disconnect,
            ..Self::heartbeat()
        }
    }

    /// An event as the client emits it: `5:<id>+::{"name":"…","args":[…]}`.
    pub fn event(id: Option<u64>, name: &str, args: &[Value]) -> Self {
        let mut data = format!("{{\"name\":{}", Value::String(name.to_owned()));
        if !args.is_empty() {
            data.push_str(",\"args\":[");
            for (index, arg) in args.iter().enumerate() {
                if index != 0 {
                    data.push(',');
                }
                let _ = write!(data, "{arg}");
            }
            data.push(']');
        }
        data.push('}');
        Self {
            kind: FrameKind::Event,
            id,
            ack_requested: id.is_some(),
            endpoint: String::new(),
            data,
        }
    }

    /// Name and arguments of an event frame.
    pub fn as_event(&self) -> Result<(String, Vec<Value>), TrouterError> {
        if self.kind != FrameKind::Event {
            return Err(TrouterError::MalformedFrame);
        }
        let value: Value = serde_json::from_str(&self.data).map_err(|_| TrouterError::InvalidJson)?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .ok_or(TrouterError::MissingProperty("name"))?
            .to_owned();
        let args = match value.get("args") {
            Some(Value::Array(args)) => args.clone(),
            Some(_) => return Err(TrouterError::MissingProperty("args")),
            None => Vec::new(),
        };
        Ok((name, args))
    }
}

/// The argument of the `trouter.connected` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionInfo {
    /// Connection ID.
    pub id: String,
    /// Base of the callback URLs the client publishes.
    pub surl: String,
    pub reconnect_url: String,
    /// Connection cache ID, sent back as `ccid` when reconnecting.
    pub ccid: String,
    pub curlb: Option<String>,
    /// Session expiry in milliseconds since the Unix epoch.
    pub se: Option<u64>,
    /// Lifetime in seconds; -1 when absent.
    pub ttl: i64,
    pub dur: Option<String>,
    pub poll: Option<String>,
    /// Long-poll interval in seconds; 40 when absent.
    pub poll_interval: i64,
}

impl ConnectionInfo {
    /// Reads the description; `id`, `surl`, `reconnectUrl` and `ccid` are required.
    pub fn from_json(value: &Value) -> Result<Self, TrouterError> {
        let required = |name: &'static str| {
            value
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(TrouterError::MissingProperty(name))
        };
        let optional = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
        Ok(Self {
            id: required("id")?,
            surl: required("surl")?,
            reconnect_url: required("reconnectUrl")?,
            ccid: required("ccid")?,
            curlb: optional("curlb"),
            se: value.get("se").and_then(Value::as_u64),
            ttl: value.get("ttl").and_then(Value::as_i64).unwrap_or(-1),
            dur: optional("dur"),
            poll: optional("poll"),
            poll_interval: value.get("pollInterval").and_then(Value::as_i64).unwrap_or(40),
        })
    }

    /// A callback URL under `surl`.
    pub fn callback_url(&self, path: &str) -> String {
        let mut url = self.surl.clone();
        if !url.ends_with('/') {
            url.push('/');
        }
        url.push_str(path.trim_start_matches('/'));
        url
    }
}

/// Schedules the connection attempts that follow a dropped Trouter connection, as the Windows App client does.
///
/// A connection or connection attempt that ends less than [`Self::QUICK_FAILURE`] after it started counts as a
/// failure, and the next attempt waits for a delay that doubles with each failure in a row, from one second up to two
/// minutes, moved by up to half of itself either way.
/// One that ends later clears the failures, and the next attempt starts at once.
/// An attempt the service refuses with HTTP 401 waits for a new token and then starts at once, with the failures
/// cleared, unless the attempt before it was refused with 401 too.
/// The schedule never gives up.
/// See [Trouter push channel].
///
/// [Trouter push channel]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#trouter-push-channel
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconnect {
    failures: u32,
    /// Whether the last attempt was refused with HTTP 401.
    unauthorized: bool,
}

impl Reconnect {
    /// How long a connection must last for its end not to count as a failure.
    pub const QUICK_FAILURE: Duration = Duration::from_secs(120);

    /// Failures in a row from which an attempt drops the query of its URL.
    pub const QUERY_FAILURES: u32 = 3;

    /// How much longer than now the service must keep the previous connection for an attempt to return to its
    /// `reconnectUrl`, in milliseconds.
    pub const REUSE_MARGIN_MS: u64 = 3_600_000;

    /// Failures in a row so far.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// The delay after `failures` failures in a row: `1000 << failures` ms, and 120000 ms from seven failures on,
    /// moved by `random`.
    ///
    /// Only the low 10 bits of `random` count: they move the delay from half of it (0) to just under one and a half
    /// times it (`0x3FF`).
    /// The client spaces its token requests the same way, counting the requests since it last received a token.
    pub fn backoff(failures: u32, random: u16) -> Duration {
        let base: i64 = match failures {
            failures @ 0..7 => 1000 << failures,
            _ => 120_000,
        };
        let delay = base + base * (i64::from(random & 0x3FF) - 512) / 1024;
        Duration::from_millis(u64::try_from(delay).unwrap_or(0))
    }

    /// Records the end of a connection or connection attempt that started `lasted` ago, and returns how long to wait
    /// before the next attempt.
    pub fn next_delay(&mut self, lasted: Duration, random: u16) -> Duration {
        self.unauthorized = false;
        self.failure_delay(lasted, random)
    }

    /// Records a connection attempt that started `lasted` ago and that the service refused with HTTP 401, and returns
    /// how long to wait, once a new token arrived, before the next attempt.
    pub fn next_delay_unauthorized(&mut self, lasted: Duration, random: u16) -> Duration {
        if core::mem::replace(&mut self.unauthorized, true) {
            self.failure_delay(lasted, random)
        } else {
            self.failures = 0;
            Duration::ZERO
        }
    }

    fn failure_delay(&mut self, lasted: Duration, random: u16) -> Duration {
        if Self::QUICK_FAILURE <= lasted {
            self.failures = 0;
            return Duration::ZERO;
        }
        let delay = Self::backoff(self.failures, random);
        self.failures = self.failures.saturating_add(1);
        delay
    }

    /// The URL of the next attempt, to which [`ConnectRequest::websocket_url`] adds the previous connection's `ccid`.
    ///
    /// The attempt returns to the previous connection's `reconnectUrl` when its `se` is more than
    /// [`Self::REUSE_MARGIN_MS`] after `now_unix_ms` and its `ttl` is not between 1 and 3599 seconds, and to
    /// `connect_url` otherwise.
    /// From [`Self::QUERY_FAILURES`] failures in a row on, the URL loses its query.
    pub fn url<'a>(&self, connect_url: &'a str, previous: &'a ConnectionInfo, now_unix_ms: u64) -> &'a str {
        // The client keeps `se` in whole seconds.
        let reusable = previous
            .se
            .is_some_and(|se| now_unix_ms.saturating_add(Self::REUSE_MARGIN_MS) < se / 1000 * 1000)
            && !(1..3600).contains(&previous.ttl);
        let url = if reusable {
            previous.reconnect_url.as_str()
        } else {
            connect_url
        };
        self.fresh_url(url)
    }

    /// The URL of the next attempt of a client that has no previous connection to return to, such as the new client a
    /// [`RECONNECT_EVENT`] starts: `connect_url`, which loses its query from [`Self::QUERY_FAILURES`] failures in a row
    /// on.
    pub fn fresh_url<'a>(&self, connect_url: &'a str) -> &'a str {
        if Self::QUERY_FAILURES <= self.failures {
            connect_url.split('?').next().unwrap_or(connect_url)
        } else {
            connect_url
        }
    }
}

/// Where a [`RECONNECT_EVENT`] sends the client, which then replaces its connection with a new one, as the Windows App
/// client does; see [Trouter push channel].
///
/// [Trouter push channel]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#trouter-push-channel
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconnectTarget {
    /// `self`: the URL of the current connection.
    Current,
    /// `global`: the configured connect URL.
    Configured,
    /// `host`: the URL the event names in `url`.
    Url(String),
}

impl ReconnectTarget {
    /// Reads the arguments of a [`RECONNECT_EVENT`].
    ///
    /// The event carries one object whose `target` names where to go.
    /// Anything but a single argument is an error, for which the Windows App client drops the connection.
    /// An argument that is not an object, another target, or a `host` target without a string `url` asks for
    /// nothing.
    pub fn from_event_args(args: &[Value]) -> Result<Option<Self>, TrouterError> {
        let [argument] = args else {
            return Err(TrouterError::MissingProperty("args"));
        };
        let target = argument.get("target").and_then(Value::as_str);
        Ok(match target {
            Some("self") => Some(Self::Current),
            Some("global") => Some(Self::Configured),
            Some("host") => argument
                .get("url")
                .and_then(Value::as_str)
                .map(|url| Self::Url(url.to_owned())),
            _ => None,
        })
    }
}

/// An HTTP request the service delivers through Trouter.
#[derive(Debug, Clone, PartialEq)]
pub struct TrouterRequest {
    pub id: i64,
    pub method: String,
    pub url: String,
    pub headers: Map<String, Value>,
    pub body: String,
}

impl TrouterRequest {
    /// Reads a request from a message frame payload.
    pub fn from_json(text: &str) -> Result<Self, TrouterError> {
        let value: Value = serde_json::from_str(text).map_err(|_| TrouterError::InvalidJson)?;
        Ok(Self {
            id: value
                .get("id")
                .and_then(Value::as_i64)
                .ok_or(TrouterError::MissingProperty("id"))?,
            method: value
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            url: value
                .get("url")
                .and_then(Value::as_str)
                .ok_or(TrouterError::MissingProperty("url"))?
                .to_owned(),
            headers: value
                .get("headers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            body: value.get("body").and_then(Value::as_str).unwrap_or_default().to_owned(),
        })
    }

    /// The response message frame for this request.
    pub fn respond(&self, status: u16, body: &str) -> Frame {
        let response = serde_json::json!({
            "id": self.id,
            "status": status,
            "headers": {},
            "body": body,
        });
        Frame {
            kind: FrameKind::Message,
            id: None,
            ack_requested: false,
            endpoint: String::new(),
            data: response.to_string(),
        }
    }
}
