//! WebView call remoting channel, which runs a Microsoft-hosted calling page in a hidden browser view on the endpoint.
//!
//! The session tells the client which page to load, then relays messages between the session and that page.
//! The page itself, an Azure Communication Services calling client, does the media work.
//! The crate validates page URLs and routes messages; the integrator's [`WebViewHandler`] owns the browser view.
//! See [`PROTOCOL.md`] for the message shapes and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-teamsredir/PROTOCOL.md#webview-call-remoting

use alloc::borrow::ToOwned as _;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use serde_json::Value;
use tracing::{debug, warn};

use crate::json::{ObjectWriter, dvc_text_message, encode_text};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "com.microsoft.rdc.dvc.wvr.1";

/// Top-level member that marks a message for the client rather than for the page.
pub const CONTROL_MEMBER: &str = "WebViewRemotingControlChannel";

/// Domains whose pages the client loads and grants camera and microphone access, with their subdomains.
pub const ALLOWED_DOMAINS: &[&str] = &[
    "microsoft.com",
    "office.com",
    "office.net",
    "skype.com",
    "turn.azure.com",
    "static.microsoft",
    "acs-rp.azurewebsites.net",
];

/// Message the client posts to the page when the channel closes, before it waits two seconds and destroys the view.
pub const CLOSING_MESSAGE: &str = r#"{"WebViewRemotingControlChannel":{"state":"closing"}}"#;

/// Returns whether the client may load `url` or grant it camera and microphone access.
///
/// The URL must use `https`, and its host must be one of [`ALLOWED_DOMAINS`] or a subdomain of one, compared without
/// regard to ASCII case.
///
/// The URL must also be printable ASCII without a backslash, and its authority must have no percent sign. A browser
/// reads a backslash as a path separator, drops tabs and line breaks, and decodes or maps the host, so such a URL can
/// name a host other than the one this check reads.
pub fn is_allowed_url(url: &str) -> bool {
    const SCHEME: &str = "https://";

    if !url.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'\\') {
        return false;
    }
    let Some(rest) = url
        .get(..SCHEME.len())
        .filter(|scheme| scheme.eq_ignore_ascii_case(SCHEME))
        .and_then(|_| url.get(SCHEME.len()..))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('%') {
        return false;
    }
    // User information before the last `@` is skipped, as URL parsers do.
    let host_and_port = authority.rsplit('@').next().unwrap_or_default();
    let host = host_and_port.split(':').next().unwrap_or_default().as_bytes();

    ALLOWED_DOMAINS.iter().any(|domain| {
        let domain = domain.as_bytes();
        if host.eq_ignore_ascii_case(domain) {
            return true;
        }
        let Some(dot) = host.len().checked_sub(domain.len() + 1) else {
            return false;
        };
        host[dot] == b'.' && host[dot + 1..].eq_ignore_ascii_case(domain)
    })
}

/// Decodes channel text the way Windows App converts it for the page: invalid UTF-8 becomes U+FFFD, and trailing NUL
/// terminators are dropped.
///
/// UNTESTED: the replacement of invalid UTF-8.
fn lossy_text(src: &mut ReadCursor<'_>) -> String {
    let bytes = src.read_slice(src.len());
    let end = bytes.iter().rposition(|&byte| byte != 0).map_or(0, |last| last + 1);
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Server to client message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMessage {
    /// A message with a top-level [`CONTROL_MEMBER`], which names the page to load in its `url` member.
    Control {
        /// The `url` member, empty when it is missing or not a string.
        url: String,
        /// The whole message, which the client forwards to an already loaded page.
        text: String,
    },
    /// Any other message, for the page.
    Page(String),
}

impl ServerMessage {
    const NAME: &'static str = "WEBVIEW_SERVER_MESSAGE";

    fn text(&self) -> &str {
        match self {
            Self::Control { text, .. } | Self::Page(text) => text,
        }
    }
}

impl Encode for ServerMessage {
    /// Encodes the message text without a NUL terminator, which the client does not require.
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        encode_text(dst, self.text(), false)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        self.text().len()
    }
}

impl<'de> Decode<'de> for ServerMessage {
    /// Classifies a message; anything that is not a JSON object with a [`CONTROL_MEMBER`] is for the page.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let text = lossy_text(src);
        let control = match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(mut object)) => object.remove(CONTROL_MEMBER),
            _ => None,
        };
        Ok(match control {
            Some(control) => Self::Control {
                url: control
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                text,
            },
            None => Self::Page(text),
        })
    }
}

/// The client's report on loading the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitMessage {
    /// HRESULT of creating the view and loading the page; negative on failure.
    pub status: i32,
    /// `rdpActivityId`, the connection's activity GUID in lowercase without braces; omitted when `None`.
    pub rdp_activity_id: Option<String>,
}

/// Client to server message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMessage {
    Init(InitMessage),
    /// A message the page posted, sent unchanged.
    Page(String),
}

impl ClientMessage {
    const NAME: &'static str = "WEBVIEW_CLIENT_MESSAGE";

    fn to_text(&self) -> String {
        match self {
            Self::Init(init) => {
                let mut control = ObjectWriter::new();
                control
                    .boolean("initSuccessful", 0 <= init.status)
                    .signed("initStatus", i64::from(init.status));
                if let Some(activity_id) = &init.rdp_activity_id {
                    control.string("rdpActivityId", activity_id);
                }
                let mut writer = ObjectWriter::new();
                writer.nested(CONTROL_MEMBER, control);
                writer.finish()
            }
            Self::Page(text) => text.clone(),
        }
    }

    /// Serializes the message once for sending on the channel, moving a page message instead of copying it.
    pub fn into_dvc_message(self) -> DvcMessage {
        let text = match self {
            Self::Page(text) => text,
            other => other.to_text(),
        };
        dvc_text_message(Self::NAME, text, true)
    }
}

impl Encode for ClientMessage {
    /// Encodes the message followed by the NUL terminator Windows App sends.
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        encode_text(dst, &self.to_text(), true)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    /// Serializes the message to measure it; [`Self::into_dvc_message`] serializes it once for sending.
    fn size(&self) -> usize {
        self.to_text().len() + 1 /* NUL terminator */
    }
}

/// Returns whether a page message is a log line for the client, which Windows App logs instead of sending.
pub fn is_page_log(text: &str) -> bool {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => value
            .get(CONTROL_MEMBER)
            .and_then(|control| control.get("log"))
            .is_some(),
        Err(_) => false,
    }
}

/// The hidden browser view behind the channel.
///
/// The processor calls these methods from the session loop, so they must return promptly.
pub trait WebViewHandler: Send {
    /// The channel opened; create the hidden view, and call [`WebViewClient::view_created`] once it exists.
    fn channel_opened(&mut self) {}

    /// Load `url`, which passed [`is_allowed_url`], then report the outcome with [`WebViewClient::send`] and
    /// [`ClientMessage::Init`].
    ///
    /// When the view does not exist yet, ignore the call: [`WebViewClient::view_created`] returns the URL to load.
    fn navigate(&mut self, url: &str);

    /// Deliver a session message to the page as a string web message.
    fn post_to_page(&mut self, message: &str);

    /// Whether the view, once it existed, loaded a URL that [`Self::navigate`] gave before it did, since the last call.
    ///
    /// For a handler that loads such a URL itself instead of ignoring the call; the client then sends later control
    /// messages to the page, as after [`WebViewClient::view_created`].
    fn take_loaded_on_creation(&mut self) -> bool {
        false
    }

    /// The channel closed; Windows App posts [`CLOSING_MESSAGE`] to the page, waits two seconds, and destroys the view.
    fn channel_closed(&mut self) {}
}

/// Client processor for `com.microsoft.rdc.dvc.wvr.1`.
pub struct WebViewClient {
    handler: Box<dyn WebViewHandler>,
    channel_id: Option<u32>,
    /// The last allowed URL the server sent, cleared by a rejected one.
    url: String,
    /// Whether the view loaded a URL when it was created; later control messages then go to the page.
    loaded_on_creation: bool,
}

impl core::fmt::Debug for WebViewClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebViewClient")
            .field("channel_id", &self.channel_id)
            .field("url", &self.url)
            .field("loaded_on_creation", &self.loaded_on_creation)
            .finish_non_exhaustive()
    }
}

impl WebViewClient {
    pub fn new(handler: Box<dyn WebViewHandler>) -> Self {
        Self {
            handler,
            channel_id: None,
            url: String::new(),
            loaded_on_creation: false,
        }
    }

    /// Reports that the view now exists, and returns the URL it must load, if the server already sent one.
    pub fn view_created(&mut self) -> Option<String> {
        if self.url.is_empty() {
            return None;
        }
        self.loaded_on_creation = true;
        Some(self.url.clone())
    }

    /// Encodes a message to the session, applying Windows App's filter: a page message with a
    /// `WebViewRemotingControlChannel.log` member is logged here instead of being sent.
    pub fn send(&self, message: ClientMessage) -> PduResult<Vec<SvcMessage>> {
        let Some(channel_id) = self.channel_id else {
            return Err(pdu_other_err!("WebViewClient::send", "WebView channel is not open"));
        };
        if let ClientMessage::Page(text) = &message {
            if is_page_log(text) {
                debug!(message = %text, "WebView page log");
                return Ok(Vec::new());
            }
        }
        encode_dvc_messages(channel_id, vec![message.into_dvc_message()], ChannelFlags::empty())
            .map_err(|error| encode_err!(error))
    }
}

impl_as_any!(WebViewClient);

impl DvcProcessor for WebViewClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    /// Opens the channel; the client sends nothing until the page has loaded.
    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = Some(channel_id);
        self.url.clear();
        self.loaded_on_creation = false;
        debug!(channel_id, "WebView channel started");
        self.handler.channel_opened();
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let message: ServerMessage = match decode(payload) {
            Ok(message) => message,
            Err(error) => {
                warn!(%error, "Ignoring malformed WebView message");
                return Ok(Vec::new());
            }
        };

        if self.handler.take_loaded_on_creation() {
            self.loaded_on_creation = true;
        }
        match message {
            ServerMessage::Control { url, text } => {
                if !is_allowed_url(&url) {
                    warn!(%url, "Ignoring a WebView control message with a disallowed URL");
                    self.url.clear();
                } else if self.loaded_on_creation {
                    self.url = url;
                    self.handler.post_to_page(&text);
                } else {
                    debug!(%url, "Loading the WebView page");
                    self.handler.navigate(&url);
                    self.url = url;
                }
            }
            ServerMessage::Page(text) => self.handler.post_to_page(&text),
        }
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        self.channel_id = None;
        self.handler.channel_closed();
        debug!("WebView channel closed");
    }
}

impl DvcClientProcessor for WebViewClient {}
