//! Server side of the text input channels.
//!
//! The server sends on [`SERVER_TO_CLIENT_CHANNEL_NAME`] and receives on
//! [`CLIENT_TO_SERVER_CHANNEL_NAME`], so both processors share one [`TextInputServer`]:
//! [`ClientToServerChannel`] hands it client PDUs, and the PDUs it queues leave through
//! [`ServerToClientChannel`], when that channel opens and then whenever the server drains
//! [`ServerToClientChannel::pending_messages`] or [`TextInputServer::pending_messages`].
//!
//! A server that keeps one [`TextInputServer`] across connections makes the processors of each
//! connection with [`channels`]: the processors of an earlier connection then no longer change the
//! shared state, and [`OpenChannel`] tells one opening of the channel from a later one, as when
//! the next connection reuses its channel ID.
//!
//! The application behind the text input objects, which acknowledges operations and reports
//! focus and text changes, is the [`TextInputServerHandler`].

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DvcMessage, DvcProcessor, DvcServerProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use crate::channel::{lock, process_frames, versioned_messages};
use crate::pdu::{ClientPdu, Framing, Guid, NotifyServerVersionPdu, PduLayout, ServerPdu};
use crate::{
    CLIENT_TO_SERVER_CHANNEL_NAME, MAX_MESSAGE_SIZE, MAX_PENDING_PDUS, QueueFull, SERVER_TO_CLIENT_CHANNEL_NAME,
};

/// Application side of the text input objects.
pub trait TextInputServerHandler: Send {
    /// Handles a PDU from the client and returns the PDUs to send back.
    fn client_pdu(&mut self, pdu: ClientPdu) -> Vec<ServerPdu>;
}

/// Server state shared by both text input channel processors.
pub type SharedTextInputServer = Arc<Mutex<TextInputServer>>;

/// One opening of the server-to-client channel.
///
/// Channel IDs start over with each connection, so the ID alone does not tell whether a batch
/// encoded for the channel still belongs to it.
#[derive(Debug, Clone)]
pub struct OpenChannel {
    channel_id: u32,
    /// The value of `openings` while this opening lasts.
    opening: u64,
    openings: Arc<AtomicU64>,
}

impl OpenChannel {
    pub fn channel_id(&self) -> u32 {
        self.channel_id
    }

    /// True while this opening lasts: the channel has not closed or opened again, the client has
    /// not turned integration off, and no other connection has started since.
    ///
    /// Reads an atomic counter, so it never waits on the [`SharedTextInputServer`] lock.
    pub fn is_current(&self) -> bool {
        self.openings.load(Ordering::Acquire) == self.opening
    }
}

/// Server protocol state for MS-RDPETXT.
pub struct TextInputServer {
    version_major: u32,
    version_minor: u32,
    client_version: Option<(u32, u32)>,
    /// The framing to send PDUs in, whatever the client's framing; see [`Self::with_framing`].
    framing: Option<Framing>,
    /// The framing the client's messages last showed on this connection.
    client_framing: Option<Framing>,
    /// False once the client turned remote text input integration off, until it turns it on again
    /// (`RDPTXT_REMOTE_INTEGRATION_STATUS_PDU`, [2.2.2.62]).
    ///
    /// [2.2.2.62]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpetxt/
    integration_enabled: bool,
    /// The connection whose processors change this state; see [`channels`].
    connection: u64,
    /// The open server-to-client channel of that connection.
    channel_id: Option<u32>,
    /// Advances whenever the channel opens or closes and when another connection starts, so that
    /// [`OpenChannel::is_current`] tells openings apart without the lock.
    openings: Arc<AtomicU64>,
    handler: Box<dyn TextInputServerHandler>,
    /// INVARIANT: `pending.len() <= MAX_PENDING_PDUS`.
    pending: Vec<ServerPdu>,
}

impl TextInputServer {
    /// Creates a server announcing version 1 with the **bcpTag** of `CoreInputProfile`
    /// (minor bit 0x00000002), the only update the specification documents.
    pub fn new(handler: Box<dyn TextInputServerHandler>) -> Self {
        Self {
            version_major: 1,
            version_minor: 0x0000_0002,
            client_version: None,
            framing: None,
            client_framing: None,
            integration_enabled: true,
            connection: 0,
            channel_id: None,
            openings: Arc::new(AtomicU64::new(0)),
            handler,
            pending: Vec::new(),
        }
    }

    /// Announces `major` and `minor` instead of the default version.
    #[must_use]
    pub fn with_version(mut self, major: u32, minor: u32) -> Self {
        self.version_major = major;
        self.version_minor = minor;
        self
    }

    /// Frames the PDUs sent to the client as `framing`, instead of following the client's framing.
    #[must_use]
    pub fn with_framing(mut self, framing: Framing) -> Self {
        self.framing = Some(framing);
        self
    }

    /// Wraps the server for sharing between [`ServerToClientChannel`] and [`ClientToServerChannel`].
    pub fn into_shared(self) -> SharedTextInputServer {
        Arc::new(Mutex::new(self))
    }

    /// Major and minor version announced by the client, once received.
    pub fn client_version(&self) -> Option<(u32, u32)> {
        self.client_version
    }

    /// The fields both peers support, or the base layout until the client announced its version.
    pub fn layout(&self) -> PduLayout {
        self.client_version.map_or(PduLayout::BASE, |client_version| {
            PduLayout::negotiated((self.version_major, self.version_minor), client_version)
        })
    }

    /// The framing the client's messages last showed on this connection, once one did; see
    /// [`ClientPdu::detect_framing`].
    pub fn client_framing(&self) -> Option<Framing> {
        self.client_framing
    }

    /// The framing of the PDUs sent to the client: the one [`Self::with_framing`] set, otherwise
    /// the client's once it sent a message, otherwise [`Framing::Specified`].
    pub fn framing(&self) -> Framing {
        self.framing.or(self.client_framing).unwrap_or_default()
    }

    /// False while the client keeps remote text input integration off.
    ///
    /// The server then sends nothing, and hands the handler only the PDUs that turn integration on
    /// or off ([2.2.2.62] RDPTXT_REMOTE_INTEGRATION_STATUS_PDU).
    ///
    /// [2.2.2.62]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpetxt/
    pub fn is_integration_enabled(&self) -> bool {
        self.integration_enabled
    }

    /// Identifier of the server-to-client channel, while it is open.
    pub fn channel_id(&self) -> Option<u32> {
        self.channel_id
    }

    /// The current opening of the server-to-client channel, while it is open.
    pub fn open_channel(&self) -> Option<OpenChannel> {
        self.channel_id.map(|channel_id| OpenChannel {
            channel_id,
            opening: self.openings.load(Ordering::Acquire),
            openings: Arc::clone(&self.openings),
        })
    }

    /// Sets the open channel, which ends any opening before it.
    fn set_channel(&mut self, channel_id: Option<u32>) {
        self.channel_id = channel_id;
        self.openings.fetch_add(1, Ordering::AcqRel);
    }

    /// Encodes the PDUs queued for the client, for the channel [`Self::channel_id`] names, or
    /// nothing while that channel is closed.
    ///
    /// Lets an embedder that no longer holds [`ServerToClientChannel`], as when the server owns
    /// the processor, send the PDUs it queues with [`Self::send`].
    pub fn pending_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let Some(channel_id) = self.channel_id else {
            return Ok(Vec::new());
        };
        let messages = take_dvc_messages(self);
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        encode_dvc_messages(channel_id, messages, ChannelFlags::empty()).map_err(|error| encode_err!(error))
    }

    /// Queues `pdu` for the client, unless [`MAX_PENDING_PDUS`] PDUs are queued already.
    ///
    /// Discards `pdu` while the client keeps integration off; see [`Self::is_integration_enabled`].
    pub fn send(&mut self, pdu: impl Into<ServerPdu>) -> Result<(), QueueFull> {
        if !self.integration_enabled {
            return Ok(());
        }
        if self.pending.len() == MAX_PENDING_PDUS {
            return Err(QueueFull);
        }
        self.pending.push(pdu.into());
        Ok(())
    }

    /// Removes and returns the PDUs queued for the client.
    pub fn take_pending(&mut self) -> Vec<ServerPdu> {
        core::mem::take(&mut self.pending)
    }

    /// Applies a client PDU and queues the handler's replies.
    ///
    /// While the client keeps integration off, only its version is recorded, so that the layout
    /// is right once it turns integration on again; other PDUs do not reach the handler.
    ///
    /// Fails when a reply cannot be queued; the replies queued before it stay queued.
    pub fn process(&mut self, pdu: ClientPdu) -> Result<(), QueueFull> {
        match &pdu {
            ClientPdu::NotifyClientVersion(version) => {
                debug!(
                    major = version.version_major,
                    minor = version.version_minor,
                    "Text input client version received"
                );
                self.client_version = Some((version.version_major, version.version_minor));
            }
            ClientPdu::RemoteIntegrationStatus(status) => {
                debug!(is_enabled = status.is_enabled, "Text input integration status received");
                let was_enabled = core::mem::replace(&mut self.integration_enabled, status.is_enabled);
                if was_enabled && !status.is_enabled {
                    self.pending.clear();
                    // Batches already taken from the queue must not reach the client either.
                    self.openings.fetch_add(1, Ordering::AcqRel);
                } else if !was_enabled && status.is_enabled && self.channel_id.is_some() {
                    // The client may not know the version, which the server announces first: the
                    // channel may have opened while integration was off, when nothing was sent.
                    self.pending.insert(0, self.version_pdu());
                }
            }
            _ => {}
        }
        if !self.integration_enabled && !matches!(pdu, ClientPdu::RemoteIntegrationStatus(_)) {
            debug!(
                pdu_id = pdu.pdu_id(),
                "Ignoring a text input PDU while the client keeps integration off"
            );
            return Ok(());
        }
        self.handler
            .client_pdu(pdu)
            .into_iter()
            .try_for_each(|reply| self.send(reply))
    }

    /// Follows the framing of the client's messages, when a message tells it.
    ///
    /// The server announced its version in the framing it used until then, so it announces it
    /// again when following the client changes that framing: the client may not have read the
    /// first announcement.
    fn detect_client_framing(&mut self, message: &[u8]) {
        let Some(framing) = ClientPdu::detect_framing(message) else {
            return;
        };
        if self.client_framing == Some(framing) {
            return;
        }
        let previous = self.framing();
        self.client_framing = Some(framing);
        debug!(?framing, "Text input client framing detected");
        if self.framing() != previous
            && self.integration_enabled
            && self.channel_id.is_some()
            && self.pending.len() < MAX_PENDING_PDUS
        {
            self.pending.insert(0, self.version_pdu());
        }
    }

    /// Starts the state of another connection: what the client of the previous one announced and
    /// the PDUs still queued for it are dropped.
    fn begin_connection(&mut self) -> u64 {
        self.connection = self.connection.wrapping_add(1);
        self.set_channel(None);
        self.client_version = None;
        self.client_framing = None;
        self.integration_enabled = true;
        self.pending.clear();
        self.connection
    }

    fn version_pdu(&self) -> ServerPdu {
        ServerPdu::NotifyServerVersion(NotifyServerVersionPdu {
            container_id: Guid::default(),
            version_major: self.version_major,
            version_minor: self.version_minor,
        })
    }
}

impl core::fmt::Debug for TextInputServer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TextInputServer")
            .field("version_major", &self.version_major)
            .field("version_minor", &self.version_minor)
            .field("client_version", &self.client_version)
            .field("framing", &self.framing)
            .field("client_framing", &self.client_framing)
            .field("integration_enabled", &self.integration_enabled)
            .field("connection", &self.connection)
            .field("channel_id", &self.channel_id)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

/// Makes the processors of both channels for a new connection.
///
/// The state of the previous connection is dropped, and its processors no longer change `server`,
/// even when they start, receive or close late.
pub fn channels(server: &SharedTextInputServer) -> (ServerToClientChannel, ClientToServerChannel) {
    let connection = lock(server).begin_connection();
    (
        ServerToClientChannel {
            server: Arc::clone(server),
            connection,
        },
        ClientToServerChannel {
            server: Arc::clone(server),
            connection,
        },
    )
}

/// Server processor for [`SERVER_TO_CLIENT_CHANNEL_NAME`].
#[derive(Debug)]
pub struct ServerToClientChannel {
    server: SharedTextInputServer,
    /// The connection this processor serves.
    connection: u64,
}

impl ServerToClientChannel {
    /// Makes a processor for the connection `server` serves now; [`channels`] starts another.
    pub fn new(server: SharedTextInputServer) -> Self {
        let connection = lock(&server).connection;
        Self { server, connection }
    }

    pub fn server(&self) -> &SharedTextInputServer {
        &self.server
    }

    /// Encodes the PDUs queued for the client, or nothing while the channel is closed or the
    /// server serves a later connection.
    pub fn pending_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let mut server = lock(&self.server);
        if server.connection != self.connection {
            return Ok(Vec::new());
        }
        server.pending_messages()
    }
}

impl_as_any!(ServerToClientChannel);

impl DvcProcessor for ServerToClientChannel {
    fn channel_name(&self) -> &str {
        SERVER_TO_CLIENT_CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let mut server = lock(&self.server);
        if server.connection != self.connection {
            debug!(channel_id, "Ignoring the text input channel of a previous connection");
            return Ok(Vec::new());
        }
        debug!(channel_id, "Text input server-to-client channel started");
        server.set_channel(Some(channel_id));
        // The client may have announced its version already, on the other channel; a new
        // connection forgets it.
        if !server.integration_enabled {
            return Ok(Vec::new());
        }
        // The server announces its version first ([1.7] Versioning and Capability Negotiation).
        let mut messages = versioned_messages(vec![server.version_pdu()], server.layout(), server.framing());
        messages.extend(take_dvc_messages(&mut server));
        Ok(messages)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        warn!(
            channel_id,
            size = payload.len(),
            "Ignoring data received on the text input server-to-client channel"
        );
        Ok(Vec::new())
    }

    fn close(&mut self, channel_id: u32) {
        let mut server = lock(&self.server);
        if server.connection != self.connection || server.channel_id != Some(channel_id) {
            debug!(channel_id, "Ignoring the close of a text input channel no longer open");
            return;
        }
        server.set_channel(None);
        server.take_pending();
        debug!(channel_id, "Text input server-to-client channel closed");
    }
}

impl DvcServerProcessor for ServerToClientChannel {}

/// Server processor for [`CLIENT_TO_SERVER_CHANNEL_NAME`].
#[derive(Debug)]
pub struct ClientToServerChannel {
    server: SharedTextInputServer,
    /// The connection this processor serves.
    connection: u64,
}

impl ClientToServerChannel {
    /// Makes a processor for the connection `server` serves now; [`channels`] starts another.
    pub fn new(server: SharedTextInputServer) -> Self {
        let connection = lock(&server).connection;
        Self { server, connection }
    }

    pub fn server(&self) -> &SharedTextInputServer {
        &self.server
    }
}

impl_as_any!(ClientToServerChannel);

impl DvcProcessor for ClientToServerChannel {
    fn channel_name(&self) -> &str {
        CLIENT_TO_SERVER_CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "Text input client-to-server channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let mut server = lock(&self.server);
        if server.connection != self.connection {
            debug!(channel_id, "Ignoring text input PDUs of a previous connection");
            return Ok(Vec::new());
        }
        server.detect_client_framing(payload);
        let framing = server.client_framing.unwrap_or_default();
        process_frames(
            &mut *server,
            payload,
            framing,
            TextInputServer::layout,
            ClientPdu::decode_body,
            TextInputServer::process,
        );
        Ok(Vec::new())
    }
}

impl DvcServerProcessor for ClientToServerChannel {}

fn take_dvc_messages(server: &mut TextInputServer) -> Vec<DvcMessage> {
    let layout = server.layout();
    let framing = server.framing();
    versioned_messages(server.take_pending(), layout, framing)
}
