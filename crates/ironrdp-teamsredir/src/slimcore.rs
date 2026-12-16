//! SlimCore channel, which the new Teams client uses to load its own media engine on the endpoint.
//!
//! The Teams client in the session greets the endpoint plugin with `VMHello`, the plugin loads SlimCore (the Teams media
//! engine, which Microsoft distributes as MSIX packages) and answers `ClientHello`, and from then on the channel carries
//! SlimCore's own traffic, which the plugin forwards unchanged.
//! The crate handles the plugin's own messages; loading SlimCore and relaying its traffic is up to the integrator's
//! [`SlimCoreHandler`].
//! See [`PROTOCOL.md`] for the message shapes and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-teamsredir/PROTOCOL.md#slimcore

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, decode, ensure_size, impl_as_any,
    invalid_field_err,
};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use serde_json::{Map, Value};
use tracing::{debug, warn};

use crate::json::{ObjectWriter, dvc_message, parse_object, read_text, wrong_type};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "com.microsoft.rdc.dvc.cpc.1";

/// `contentType` of every message the plugin itself handles or sends.
pub const CONTENT_TYPE: &str = "scpie";

// Windows App recognizes its messages by these literal prefixes, so a sender must put `contentType` and `messageName`
// first, without whitespace.
const VM_HELLO_PREFIX: &[u8] = br#"{"contentType":"scpie","messageName":"VMHello""#;
const PING_PREFIX: &[u8] = br#"{"contentType":"scpie","messageName":"Ping""#;
const VM_GOODBYE_PREFIX: &[u8] = br#"{"contentType":"scpie","messageName":"VMGoodbye""#;

/// Starts a message object with the `contentType` and `messageName` members the receiver matches on.
fn message_writer(message_name: &str) -> ObjectWriter {
    let mut writer = ObjectWriter::new();
    writer
        .string("contentType", CONTENT_TYPE)
        .string("messageName", message_name);
    writer
}

/// The session's greeting, which asks the plugin to load SlimCore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmHello {
    /// Echoed in `ClientHello` and `ClientDownloadingSlimCore`.
    pub request_id: u32,
    /// SlimCore version the session wants.
    pub version: String,
    /// The optional members, such as `loadTimeoutMs`, `cloudId`, and the package URL lists; `PROTOCOL.md` lists them.
    pub other: Map<String, Value>,
}

/// Server to client message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMessage {
    VmHello(VmHello),
    /// Keep-alive; answered with `Pong`.
    Ping {
        timestamp: i64,
    },
    /// The session is done with SlimCore; the plugin unloads it.
    VmGoodbye,
    /// Any other message, which belongs to SlimCore and passes through unchanged.
    ///
    /// Windows App also treats a `VMHello` it cannot parse this way.
    SlimCore(Vec<u8>),
}

impl ServerMessage {
    const NAME: &'static str = "SLIMCORE_SERVER_MESSAGE";

    fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::VmHello(hello) => {
                let mut writer = message_writer("VMHello");
                writer
                    .unsigned("requestId", u64::from(hello.request_id))
                    .string("version", &hello.version)
                    .members(&hello.other);
                writer.finish().into_bytes()
            }
            Self::Ping { timestamp } => {
                let mut writer = message_writer("Ping");
                writer.signed("timestamp", *timestamp);
                writer.finish().into_bytes()
            }
            Self::VmGoodbye => message_writer("VMGoodbye").finish().into_bytes(),
            Self::SlimCore(message) => message.clone(),
        }
    }
}

impl Encode for ServerMessage {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        let bytes = self.to_bytes();
        ensure_size!(in: dst, size: bytes.len());
        dst.write_slice(&bytes);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    /// Serializes the message to measure it.
    fn size(&self) -> usize {
        self.to_bytes().len()
    }
}

impl<'de> Decode<'de> for ServerMessage {
    /// Classifies a message the way Windows App does, by its literal prefix.
    ///
    /// Fails only for a `Ping` without a valid integer `timestamp`, which Windows App ignores.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let bytes = src.remaining();
        if bytes.starts_with(VM_HELLO_PREFIX) {
            if let Some(hello) = parse_vm_hello(&mut ReadCursor::new(bytes)) {
                src.advance(bytes.len());
                return Ok(Self::VmHello(hello));
            }
        } else if bytes.starts_with(PING_PREFIX) {
            let text = read_text(src, Self::NAME)?;
            let object = parse_object(src, text, Self::NAME)?;
            if object.get("messageName").and_then(Value::as_str) != Some("Ping") {
                return Err(invalid_field_err!(Self::NAME, "messageName", "wrong message name", in: src));
            }
            // Windows App (Boost.JSON) also accepts a double holding an integral value, such as 5.0; this accepts only
            // integer literals, which is what JavaScript senders produce.
            let timestamp = object
                .get("timestamp")
                .and_then(Value::as_i64)
                .ok_or_else(|| wrong_type(src, Self::NAME, "timestamp"))?;
            return Ok(Self::Ping { timestamp });
        } else if bytes.starts_with(VM_GOODBYE_PREFIX) {
            src.advance(bytes.len());
            return Ok(Self::VmGoodbye);
        }
        src.advance(bytes.len());
        Ok(Self::SlimCore(bytes.to_vec()))
    }
}

/// Parses `VMHello`, which needs a matching `messageName`, a 32-bit `requestId`, and a string `version`.
fn parse_vm_hello(src: &mut ReadCursor<'_>) -> Option<VmHello> {
    let text = read_text(src, ServerMessage::NAME).ok()?;
    let mut object = parse_object(src, text, ServerMessage::NAME).ok()?;
    if object.remove("messageName")?.as_str() != Some("VMHello") {
        return None;
    }
    object.remove("contentType");
    let request_id = u32::try_from(object.remove("requestId")?.as_u64()?).ok()?;
    let Value::String(version) = object.remove("version")? else {
        return None;
    };
    Some(VmHello {
        request_id,
        version,
        other: object,
    })
}

/// SlimCore load state the client reports in `Pong`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PongState(pub u32);

impl PongState {
    /// SlimCore is not loaded and no load is in progress.
    pub const NOT_LOADED: Self = Self(0);
    /// SlimCore is loaded.
    pub const LOADED: Self = Self(1);
    /// A load is in progress and a check on the client's loader object (not identified) returned true.
    pub const LOADING_CHECKED: Self = Self(2);
    /// A load is in progress.
    pub const LOADING: Self = Self(3);
}

/// The plugin's answer to `VMHello`, describing the endpoint and the outcome of loading SlimCore.
///
/// Members Windows App omits when empty, zero, or false are omitted the same way, as each field notes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientHello {
    pub request_id: u32,
    pub platform: String,
    pub vdi_vendor: i32,
    /// `load_errc`, omitted when `None`. The error codes pack `(code << 3) | category`.
    pub load_errc: Option<i32>,
    /// `install_errc`, omitted when `None`.
    pub install_errc: Option<i32>,
    /// `rdClientVersion`, omitted when empty.
    pub rd_client_version: String,
    /// `rdClientProcuctName` (sic), omitted when empty.
    pub rd_client_product_name: String,
    /// `rdClientProcessName`, omitted when empty.
    pub rd_client_process_name: String,
    pub rd_client_sandboxed: bool,
    /// `clientOsVersion`, omitted when empty.
    pub client_os_version: String,
    /// `node_id`, omitted when zero.
    pub node_id: u64,
    /// SlimCore version, omitted when empty.
    pub version: String,
    /// `caps.screenShareFallback`, written only as `false`, when this is false.
    pub screen_share_fallback: bool,
    /// `caps.contentProtection`, written only when true.
    pub content_protection: bool,
    /// `caps.contentProtectionEvents`, written only when true.
    pub content_protection_events: bool,
    /// `pluginVersion`, omitted when empty.
    pub plugin_version: String,
    /// `telemetry`, omitted when empty.
    pub telemetry: String,
    /// `diagnosticsCorrelationId`, omitted when empty.
    pub diagnostics_correlation_id: String,
    /// `scPlatform`, omitted when empty.
    pub sc_platform: String,
    /// `scHostDeploy_errc`, omitted when `None`.
    pub sc_host_deploy_errc: Option<i32>,
    /// `scHostVersion`, omitted when empty.
    pub sc_host_version: String,
    /// `systemFamily`, omitted when empty.
    pub system_family: String,
    /// `systemManufacturer`, omitted when empty.
    pub system_manufacturer: String,
    /// `systemProductName`, omitted when empty.
    pub system_product_name: String,
    /// `systemSku`, omitted when empty.
    pub system_sku: String,
    pub is_seamless: bool,
    /// `browser_errc`, omitted when `None`.
    pub browser_errc: Option<i32>,
    /// `browserUserAgent`, omitted when empty.
    pub browser_user_agent: String,
    /// `browserVersion`, omitted when empty.
    pub browser_version: String,
    /// `dsEngaged`, written only when true.
    pub ds_engaged: bool,
}

impl ClientHello {
    fn write(&self, writer: &mut ObjectWriter) {
        writer
            .unsigned("requestId", u64::from(self.request_id))
            .string("platform", &self.platform)
            .signed("vdiVendor", i64::from(self.vdi_vendor));
        error_code(writer, "load_errc", self.load_errc);
        error_code(writer, "install_errc", self.install_errc);
        non_empty(writer, "rdClientVersion", &self.rd_client_version);
        non_empty(writer, "rdClientProcuctName", &self.rd_client_product_name);
        non_empty(writer, "rdClientProcessName", &self.rd_client_process_name);
        writer.boolean("rdClientSandboxed", self.rd_client_sandboxed);
        non_empty(writer, "clientOsVersion", &self.client_os_version);
        if self.node_id != 0 {
            writer.unsigned("node_id", self.node_id);
        }
        non_empty(writer, "version", &self.version);

        // Windows App creates `caps` with its first member.
        if !self.screen_share_fallback || self.content_protection || self.content_protection_events {
            let mut caps = ObjectWriter::new();
            if !self.screen_share_fallback {
                caps.boolean("screenShareFallback", false);
            }
            if self.content_protection {
                caps.boolean("contentProtection", true);
            }
            if self.content_protection_events {
                caps.boolean("contentProtectionEvents", true);
            }
            writer.nested("caps", caps);
        }

        non_empty(writer, "pluginVersion", &self.plugin_version);
        non_empty(writer, "telemetry", &self.telemetry);
        non_empty(writer, "diagnosticsCorrelationId", &self.diagnostics_correlation_id);
        non_empty(writer, "scPlatform", &self.sc_platform);
        error_code(writer, "scHostDeploy_errc", self.sc_host_deploy_errc);
        non_empty(writer, "scHostVersion", &self.sc_host_version);
        non_empty(writer, "systemFamily", &self.system_family);
        non_empty(writer, "systemManufacturer", &self.system_manufacturer);
        non_empty(writer, "systemProductName", &self.system_product_name);
        non_empty(writer, "systemSku", &self.system_sku);
        writer.boolean("isSeamless", self.is_seamless);
        error_code(writer, "browser_errc", self.browser_errc);
        non_empty(writer, "browserUserAgent", &self.browser_user_agent);
        non_empty(writer, "browserVersion", &self.browser_version);
        if self.ds_engaged {
            writer.boolean("dsEngaged", true);
        }
        return;

        fn non_empty(writer: &mut ObjectWriter, key: &str, value: &str) {
            if !value.is_empty() {
                writer.string(key, value);
            }
        }

        fn error_code(writer: &mut ObjectWriter, key: &str, value: Option<i32>) {
            if let Some(value) = value {
                writer.signed(key, i64::from(value));
            }
        }
    }
}

/// Client to server message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMessage {
    Hello(Box<ClientHello>),
    /// SlimCore is being downloaded for the `VMHello` with this request ID.
    DownloadingSlimCore {
        request_id: u32,
    },
    /// A plugin log line for the session's diagnostics.
    Log {
        level: i32,
        line: String,
    },
    /// The answer to `Ping`, echoing its timestamp.
    Pong {
        timestamp: i64,
        state: PongState,
    },
    /// A message from SlimCore, sent unchanged.
    SlimCore(Vec<u8>),
}

impl ClientMessage {
    const NAME: &'static str = "SLIMCORE_CLIENT_MESSAGE";

    fn to_bytes(&self) -> Vec<u8> {
        let writer = match self {
            Self::Hello(hello) => {
                let mut writer = message_writer("ClientHello");
                hello.write(&mut writer);
                writer
            }
            Self::DownloadingSlimCore { request_id } => {
                let mut writer = message_writer("ClientDownloadingSlimCore");
                writer.unsigned("requestId", u64::from(*request_id));
                writer
            }
            Self::Log { level, line } => {
                let mut writer = message_writer("ClientLog");
                writer.signed("level", i64::from(*level)).string("line", line);
                writer
            }
            Self::Pong { timestamp, state } => {
                let mut writer = message_writer("Pong");
                writer
                    .signed("timestamp", *timestamp)
                    .signed("state", i64::from(state.0));
                writer
            }
            Self::SlimCore(message) => return message.clone(),
        };
        writer.finish().into_bytes()
    }

    /// Serializes the message once for sending on the channel, moving SlimCore's own traffic instead of copying it.
    pub fn into_dvc_message(self) -> DvcMessage {
        let bytes = match self {
            Self::SlimCore(message) => message,
            other => other.to_bytes(),
        };
        dvc_message(Self::NAME, bytes)
    }
}

impl Encode for ClientMessage {
    /// Encodes the message without a NUL terminator, as Windows App sends it.
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        let bytes = self.to_bytes();
        ensure_size!(in: dst, size: bytes.len());
        dst.write_slice(&bytes);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    /// Serializes the message to measure it; [`Self::into_dvc_message`] serializes it once for sending.
    fn size(&self) -> usize {
        self.to_bytes().len()
    }
}

/// The SlimCore loader and media engine behind the channel.
///
/// The processor calls these methods from the session loop, so they must return promptly; loading SlimCore happens in
/// the background, and the integrator sends `ClientHello` through [`SlimCoreClient::send`] once it is done.
pub trait SlimCoreHandler: Send {
    /// The session asked for SlimCore; start loading the requested version.
    fn vm_hello(&mut self, hello: VmHello);

    /// Returns the load state to report in `Pong`.
    fn load_state(&mut self) -> PongState;

    /// The session is done with SlimCore; unload it.
    fn vm_goodbye(&mut self);

    /// Delivers a SlimCore message to the loaded media engine.
    fn slimcore_message(&mut self, message: Vec<u8>);

    /// The channel closed.
    fn channel_closed(&mut self) {}
}

/// Client processor for `com.microsoft.rdc.dvc.cpc.1`.
pub struct SlimCoreClient {
    handler: Box<dyn SlimCoreHandler>,
    channel_id: Option<u32>,
}

impl core::fmt::Debug for SlimCoreClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SlimCoreClient")
            .field("channel_id", &self.channel_id)
            .finish_non_exhaustive()
    }
}

impl SlimCoreClient {
    pub fn new(handler: Box<dyn SlimCoreHandler>) -> Self {
        Self {
            handler,
            channel_id: None,
        }
    }

    /// Encodes a message to the session, such as `ClientHello` once SlimCore has loaded, or SlimCore's own traffic.
    pub fn send(&self, message: ClientMessage) -> PduResult<Vec<SvcMessage>> {
        // UNTESTED: sending before the channel opens fails.
        let Some(channel_id) = self.channel_id else {
            return Err(pdu_other_err!("SlimCoreClient::send", "SlimCore channel is not open"));
        };
        encode_dvc_messages(channel_id, vec![message.into_dvc_message()], ChannelFlags::empty())
            .map_err(|error| encode_err!(error))
    }
}

impl_as_any!(SlimCoreClient);

impl DvcProcessor for SlimCoreClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    /// Opens the channel; the session speaks first with `VMHello`.
    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = Some(channel_id);
        debug!(channel_id, "SlimCore channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let message: ServerMessage = match decode(payload) {
            Ok(message) => message,
            Err(error) => {
                warn!(%error, "Ignoring malformed SlimCore ping");
                return Ok(Vec::new());
            }
        };

        match message {
            ServerMessage::VmHello(hello) => {
                debug!(request_id = hello.request_id, version = %hello.version, "SlimCore requested");
                self.handler.vm_hello(hello);
                Ok(Vec::new())
            }
            ServerMessage::Ping { timestamp } => {
                let state = self.handler.load_state();
                Ok(vec![ClientMessage::Pong { timestamp, state }.into_dvc_message()])
            }
            ServerMessage::VmGoodbye => {
                debug!("SlimCore released");
                self.handler.vm_goodbye();
                Ok(Vec::new())
            }
            ServerMessage::SlimCore(message) => {
                self.handler.slimcore_message(message);
                Ok(Vec::new())
            }
        }
    }

    fn close(&mut self, _channel_id: u32) {
        // UNTESTED: closing forgets the channel and notifies the handler.
        self.channel_id = None;
        self.handler.channel_closed();
        debug!("SlimCore channel closed");
    }
}

impl DvcClientProcessor for SlimCoreClient {}
