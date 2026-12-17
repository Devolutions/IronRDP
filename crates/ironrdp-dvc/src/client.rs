use alloc::boxed::Box;
use alloc::collections::btree_map::BTreeMap;
use alloc::collections::{BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::any::TypeId;
use core::fmt;

use ironrdp_core::{Decode as _, DecodeResult, ReadCursor, impl_as_any};
use ironrdp_pdu::{self as pdu, decode_err, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};
use pdu::PduResult;
use pdu::gcc::ChannelName;
use tracing::{debug, trace, warn};

use crate::alloc::borrow::ToOwned as _;
use crate::complete_data::{CompleteData, Reassembly};
use crate::pdu::{
    CapabilitiesResponsePdu, CapsVersion, ClosePdu, CreateResponsePdu, CreationStatus, DrdynvcClientPdu,
    DrdynvcDataPdu, DrdynvcServerPdu, SoftSyncResponsePdu, SoftSyncTunnelType,
};
use crate::{
    DEFAULT_MAX_MESSAGE_SIZE, DvcMessage, DvcMessageBatch, DvcProcessor, DynamicChannelId, DynamicChannelMut,
    DynamicChannelName, DynamicChannelRef, encode_dvc_messages,
};

pub trait DvcClientProcessor: DvcProcessor {}

pub trait DvcChannelListener: Send {
    fn channel_name(&self) -> &str;

    /// Called for each incoming DYNVC_CREATE_REQ matching this name.
    /// Return `None` to reject (NO_LISTENER).
    fn create(&mut self, channel_id: DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>>;

    /// Returns whether this listener can still create a channel.
    fn is_available(&self) -> bool {
        true
    }
}

pub type DynamicChannelListener = Box<dyn DvcChannelListener>;

/// Listener creating a new processor for every channel opened with its name.
struct FactoryListener<F> {
    channel_name: DynamicChannelName,
    factory: F,
}

impl<T, F> DvcChannelListener for FactoryListener<F>
where
    T: DvcClientProcessor + 'static,
    F: FnMut() -> T + Send,
{
    fn channel_name(&self) -> &str {
        &self.channel_name
    }

    fn create(&mut self, _channel_id: DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        Some(Box::new((self.factory)()))
    }
}

/// For pre-registered DVC
struct OnceListener {
    inner: Option<Box<dyn DvcClientProcessor>>,
}

impl OnceListener {
    fn new(dvc_processor: impl DvcClientProcessor + 'static) -> Self {
        Self {
            inner: Some(Box::new(dvc_processor)),
        }
    }
}

impl DvcChannelListener for OnceListener {
    fn channel_name(&self) -> &str {
        self.inner
            .as_ref()
            .expect("channel name called after created")
            .channel_name()
    }

    fn create(&mut self, _channel_id: DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        self.inner.take()
    }

    fn is_available(&self) -> bool {
        self.inner.is_some()
    }
}

struct DynamicVirtualChannel {
    channel_processor: Box<dyn DvcClientProcessor + Send>,
    complete_data: CompleteData,
    /// The channel's message limit, resolved when the channel is created.
    max_message_size: usize,
    /// The channel ID assigned by the server.
    ///
    /// `Some` only after [`DynamicVirtualChannel::start`] has succeeded.
    channel_id: Option<DynamicChannelId>,
}

impl Drop for DynamicVirtualChannel {
    fn drop(&mut self) {
        if let Some(id) = self.channel_id {
            self.channel_processor.close(id);
        }
    }
}

impl DynamicVirtualChannel {
    /// `max_message_size` applies only when the processor sets no limit of its own.
    fn from_boxed(processor: Box<dyn DvcClientProcessor + Send>, max_message_size: Option<usize>) -> Self {
        let max_message_size = processor
            .max_message_size()
            .or(max_message_size)
            .unwrap_or(DEFAULT_MAX_MESSAGE_SIZE);
        Self {
            channel_processor: processor,
            complete_data: CompleteData::new(),
            max_message_size,
            channel_id: None,
        }
    }

    fn processor_type_id(&self) -> TypeId {
        self.channel_processor.as_any().type_id()
    }

    fn start(&mut self, channel_id: DynamicChannelId) -> PduResult<Vec<DvcMessage>> {
        let messages = self.channel_processor.start(channel_id)?;
        self.channel_id = Some(channel_id);
        Ok(messages)
    }

    /// Returns `None` for a message over the channel's limit, which the caller answers by closing the channel.
    fn process(&mut self, pdu: DrdynvcDataPdu) -> PduResult<Option<Vec<DvcMessage>>> {
        let channel_id = pdu.channel_id();
        match self
            .complete_data
            .process_data(self.max_message_size, pdu)
            .map_err(|e| decode_err!(e))?
        {
            Reassembly::Pending => Ok(Some(Vec::new())),
            Reassembly::Complete(message) => self.channel_processor.process(channel_id, &message).map(Some),
            Reassembly::TooLarge(size) => {
                warn!(
                    channel_id,
                    size,
                    limit = self.max_message_size,
                    channel_name = self.channel_name(),
                    "Closing dynamic channel because its message limit was exceeded"
                );
                Ok(None)
            }
        }
    }

    fn channel_name(&self) -> &str {
        self.channel_processor.channel_name()
    }
}

/// Recent channels the client closed or declined, remembered to tolerate data the server sent before it saw
/// the close or the decline.
const MAX_CLIENT_CLOSED_CHANNELS: usize = 64;

/// DRDYNVC Static Virtual Channel (the Remote Desktop Protocol: Dynamic Virtual Channel Extension)
///
/// It adds support for dynamic virtual channels (DVC).
pub struct DrdynvcClient {
    dynamic_channels: DynamicChannelSet,
    max_transport_message_size: Option<usize>,
    /// Indicates whether the capability request/response handshake has been completed.
    cap_handshake_done: bool,
    available_tunnels: BTreeSet<SoftSyncTunnelType>,
    /// Tunnels the server was told are ready but that the client is still setting up.
    pending_tunnels: BTreeSet<SoftSyncTunnelType>,
    /// A Soft-Sync request that selected a pending tunnel, answered once that tunnel is settled.
    deferred_soft_sync: Option<crate::pdu::SoftSyncRequestPdu>,
    tunnel_channels: BTreeMap<DynamicChannelId, SoftSyncTunnelType>,
    switched_tunnels: BTreeSet<SoftSyncTunnelType>,
    soft_sync_complete: bool,
    /// Recent channels the client closed or declined, and their tunnels, ordered from oldest to newest.
    client_closed: VecDeque<(DynamicChannelId, Option<SoftSyncTunnelType>)>,
}

impl fmt::Debug for DrdynvcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DrdynvcClient([")?;

        for (i, channel) in self.dynamic_channels.values().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", channel.channel_name())?;
        }

        write!(f, "])")
    }
}

impl DrdynvcClient {
    pub const NAME: ChannelName = ChannelName::from_static(b"drdynvc\0");

    pub fn new() -> Self {
        Self {
            dynamic_channels: DynamicChannelSet::new(),
            max_transport_message_size: None,
            cap_handshake_done: false,
            available_tunnels: BTreeSet::new(),
            pending_tunnels: BTreeSet::new(),
            deferred_soft_sync: None,
            tunnel_channels: BTreeMap::new(),
            switched_tunnels: BTreeSet::new(),
            soft_sync_complete: false,
            client_closed: VecDeque::new(),
        }
    }

    /// Bounds inbound static-channel reassembly before any dynamic-channel dispatch.
    ///
    /// This limit covers each DRDYNVC carrier message, excluding its SVC header.
    /// Configure it before constructing the static channel.
    /// Per-DVC message limits remain independent because a dynamic message can span carriers.
    #[must_use]
    pub fn with_max_transport_message_size(mut self, max_message_size: usize) -> Self {
        self.max_transport_message_size = Some(max_message_size);
        self
    }

    /// Bounds the messages of each dynamic channel whose processor sets no limit of its own.
    ///
    /// Without this, [`DEFAULT_MAX_MESSAGE_SIZE`] applies.
    /// Pass a larger value to accept bigger messages, including on channels whose processor the caller cannot change.
    /// A message over the limit, declared or received, closes its channel, and the session goes on without it.
    /// It applies to channels opened after the call.
    #[must_use]
    pub fn with_max_message_size(mut self, max_message_size: usize) -> Self {
        self.dynamic_channels.max_message_size = Some(max_message_size);
        self
    }

    /// Checks for a registered listener or active channel, including untyped listeners.
    pub fn has_channel_name(&self, name: &str) -> bool {
        self.dynamic_channels.listeners.contains_key(name)
            || self
                .dynamic_channels
                .active_channels
                .values()
                .any(|channel| channel.channel_name() == name)
    }

    /// Checks whether a registered listener has the given name and processor type.
    pub fn has_channel_name_of_type<T: DvcClientProcessor + 'static>(&self, name: &str) -> bool {
        self.dynamic_channels
            .listeners
            .get(name)
            .is_some_and(|entry| entry.type_id == Some(TypeId::of::<T>()))
    }

    /// Registers a pre-initialized dynamic virtual channel with the [`DrdynvcClient`],
    /// making it available for immediate use when the session starts.
    ///
    /// A channel that closes, whether the server or the client closes it, is kept and started
    /// again on the server's next Create Request (xrdp reopens every channel after a
    /// Deactivation-Reactivation Sequence), so the processor must accept
    /// [`DvcProcessor::start`] after [`DvcProcessor::close`].
    ///
    /// # Note
    ///
    /// If a listener or a pre-registered channel with the same name already exists,
    /// it will be silently overwritten.
    #[must_use]
    pub fn with_dynamic_channel<T>(mut self, channel: T) -> Self
    where
        T: DvcClientProcessor + 'static,
    {
        self.dynamic_channels.register_once(channel);
        self
    }

    /// Attaches a pre-initialized dynamic virtual channel with the [`DrdynvcClient`],
    /// making it available for immediate use when the session starts.
    ///
    /// A channel that closes is kept and started again on the server's next Create Request,
    /// as with [`DrdynvcClient::with_dynamic_channel`].
    ///
    /// # Note
    ///
    /// If a listener or a pre-registered channel with the same name already exists,
    /// it will be silently overwritten.
    pub fn attach_dynamic_channel<T>(&mut self, channel: T)
    where
        T: DvcClientProcessor + 'static,
    {
        self.dynamic_channels.register_once(channel);
    }

    /// Registers a dynamic virtual channel whose processor is recreated by `factory` each time
    /// the server opens the channel, for channels that start over from a fresh processor.
    ///
    /// Like [`DrdynvcClient::with_dynamic_channel`], the active processor can be looked up by type
    /// with [`DrdynvcClient::get_dvc`].
    ///
    /// # Note
    ///
    /// If a listener or a pre-registered channel with the same name already exists,
    /// it will be silently overwritten.
    #[must_use]
    pub fn with_dynamic_channel_factory<T, F>(mut self, channel_name: impl Into<DynamicChannelName>, factory: F) -> Self
    where
        T: DvcClientProcessor + 'static,
        F: FnMut() -> T + Send + 'static,
    {
        self.attach_dynamic_channel_factory(channel_name, factory);
        self
    }

    /// Attaches a factory that creates a fresh processor for each opening.
    ///
    /// If a listener or a pre-registered channel with the same name already exists, it will be silently overwritten.
    pub fn attach_dynamic_channel_factory<T, F>(&mut self, channel_name: impl Into<DynamicChannelName>, factory: F)
    where
        T: DvcClientProcessor + 'static,
        F: FnMut() -> T + Send + 'static,
    {
        self.dynamic_channels.register_factory(channel_name.into(), factory);
    }

    pub fn attach_established_dynamic_channel<T>(&mut self, channel_id: DynamicChannelId, channel: T) -> PduResult<()>
    where
        T: DvcClientProcessor + 'static,
    {
        self.dynamic_channels
            .attach_established_channel(channel_id, Box::new(channel))?;
        self.client_closed.retain(|(closed_id, _)| *closed_id != channel_id);
        Ok(())
    }

    /// Bind a listener.
    ///
    /// # Note
    ///
    /// * Doesn't support [TypeId] lookup via [DrdynvcClient::get_dvc].
    /// * If a listener or a pre-registered channel with the same name already exists,
    ///   it will be silently overwritten.
    #[must_use]
    pub fn with_listener<T>(mut self, listener: T) -> Self
    where
        T: DvcChannelListener + 'static,
    {
        self.dynamic_channels.register_listener(listener);
        self
    }

    /// Attaches a listener.
    ///
    /// # Note
    ///
    /// * Doesn't support [TypeId] lookup via [DrdynvcClient::get_dvc].
    /// * If a listener or a pre-registered channel with the same name already exists,
    ///   it will be silently overwritten.
    pub fn attach_listener<T>(&mut self, listener: T)
    where
        T: DvcChannelListener + 'static,
    {
        self.dynamic_channels.register_listener(listener);
    }

    /// Returns a typed accessor for a pre-registered client DVC.
    ///
    /// Type lookup is available only for channels registered with
    /// [`DrdynvcClient::with_dynamic_channel`] or [`DrdynvcClient::attach_dynamic_channel`].
    /// Listener-created channels can be retrieved with [`DrdynvcClient::get_dvc_by_channel_id`].
    ///
    /// Returns `None` until the server has created the channel and the processor has started.
    pub fn get_dvc<T>(&self) -> Option<DynamicChannelRef<'_, T>>
    where
        T: DvcClientProcessor,
    {
        let dvc_channel = self.dynamic_channels.get_by_type_id(TypeId::of::<T>())?;
        let channel_id = dvc_channel.channel_id?;
        dvc_channel
            .channel_processor
            .as_any()
            .downcast_ref()
            .map(|p| DynamicChannelRef::new(channel_id, p))
    }

    /// Returns a mutable typed accessor for a pre-registered active client DVC.
    ///
    /// Returns `None` until the server has created the channel and the processor has started.
    pub fn get_dvc_mut<T>(&mut self) -> Option<DynamicChannelMut<'_, T>>
    where
        T: DvcClientProcessor,
    {
        let dvc_channel = self.dynamic_channels.get_by_type_id_mut(TypeId::of::<T>())?;
        let channel_id = dvc_channel.channel_id?;
        dvc_channel
            .channel_processor
            .as_any_mut()
            .downcast_mut()
            .map(|processor| DynamicChannelMut::new(channel_id, processor))
    }

    /// Returns whether a dynamic channel of type `T` was pre-registered with this client.
    pub fn has_registered_dvc<T>(&self) -> bool
    where
        T: DvcClientProcessor,
    {
        self.dynamic_channels.has_listener_by_type_id(TypeId::of::<T>())
    }

    /// Returns a typed accessor for an active client DVC by channel ID.
    ///
    /// Returns `None` when the channel ID is unknown or the processor has a different type.
    pub fn get_dvc_by_channel_id<T>(&self, channel_id: u32) -> Option<DynamicChannelRef<'_, T>>
    where
        T: DvcClientProcessor,
    {
        self.dynamic_channels
            .get_by_channel_id(channel_id)
            .and_then(|dvc| dvc.channel_processor.as_any().downcast_ref())
            .map(|p| DynamicChannelRef::new(channel_id, p))
    }

    /// Returns a mutable typed accessor for an active client DVC by channel ID.
    ///
    /// Returns `None` when the channel ID is unknown or the processor has a different type.
    pub fn get_dvc_by_channel_id_mut<T>(&mut self, channel_id: u32) -> Option<DynamicChannelMut<'_, T>>
    where
        T: DvcClientProcessor,
    {
        self.dynamic_channels
            .get_by_channel_id_mut(channel_id)
            .and_then(|dvc| dvc.channel_processor.as_any_mut().downcast_mut())
            .map(|p| DynamicChannelMut::new(channel_id, p))
    }

    fn create_capabilities_response(&mut self, server_version: CapsVersion) -> SvcMessage {
        let caps_response = DrdynvcClientPdu::Capabilities(CapabilitiesResponsePdu::new(server_version));
        debug!("Send DVC Capabilities Response PDU: {caps_response:?}");
        self.cap_handshake_done = true;
        SvcMessage::from(caps_response)
    }

    /// Closes a dynamic channel on the client's initiative and returns the Close PDU to send.
    ///
    /// Recent closes are remembered to discard data the server sent before receiving the Close PDU.
    /// The server does not acknowledge a client-initiated close.
    pub fn close_channel(&mut self, channel_id: u32) -> Option<SvcMessage> {
        self.client_close(channel_id).map(|(message, _)| message)
    }

    /// Closes a dynamic channel like [`Self::close_channel`], returning the Close PDU as a batch with
    /// the Soft-Sync tunnel the channel was bound to.
    ///
    /// Once Soft-Sync moved a channel to a multitransport tunnel, its PDUs travel on that tunnel, so
    /// the caller sends the batch there when a tunnel is returned, and over DRDYNVC otherwise.
    pub fn close_channel_batch(
        &mut self,
        channel_id: DynamicChannelId,
    ) -> Option<(DvcMessageBatch, Option<SoftSyncTunnelType>)> {
        let (message, tunnel) = self.client_close(channel_id)?;
        Some((DvcMessageBatch::new(channel_id, alloc::vec![message]), tunnel))
    }

    /// Closes a channel on the client's initiative and returns its Close PDU and previous tunnel.
    fn client_close(&mut self, channel_id: DynamicChannelId) -> Option<(SvcMessage, Option<SoftSyncTunnelType>)> {
        let tunnel = self.tunnel_channels.get(&channel_id).copied();
        let message = self.remove_channel(channel_id)?;
        self.remember_client_close(channel_id, tunnel);
        Some((message, tunnel))
    }

    /// Remember a channel the client closed or declined, so that data the server sent before seeing the
    /// close or the decline is dropped instead of failing the connection.
    ///
    /// A channel remembered again on the same transport (a server can offer the same channel after every
    /// reactivation) moves to the newest end of the history instead of taking another entry.
    fn remember_client_close(&mut self, channel_id: DynamicChannelId, tunnel: Option<SoftSyncTunnelType>) {
        self.client_closed.retain(|closed| *closed != (channel_id, tunnel));
        self.client_closed.push_back((channel_id, tunnel));
        // MS-RDPEDYC 3.2.5.2 specifies no server acknowledgement of a client-initiated close.
        // Bound the history by forgetting the oldest close, regardless of the server's ID order.
        if MAX_CLIENT_CLOSED_CHANNELS < self.client_closed.len() {
            self.client_closed.pop_front();
        }
    }

    fn remove_channel(&mut self, channel_id: u32) -> Option<SvcMessage> {
        self.tunnel_channels.remove(&channel_id);
        if !self.dynamic_channels.remove_by_channel_id(channel_id) {
            return None;
        }
        Some(SvcMessage::from(DrdynvcClientPdu::Close(ClosePdu::new(channel_id))))
    }

    /// Marks a multitransport tunnel as ready for a future Soft-Sync request.
    ///
    /// Call this only after the tunnel's Initiate Multitransport Response has
    /// been sent successfully.
    pub fn enable_soft_sync_tunnel(&mut self, tunnel_type: SoftSyncTunnelType) {
        self.available_tunnels.insert(tunnel_type);
    }

    /// Marks a multitransport tunnel as unavailable, e.g. after it failed or was torn down.
    ///
    /// A future Soft-Sync request that selects this tunnel is rejected; channels already routed
    /// to it by a prior Soft-Sync exchange are unaffected.
    pub fn disable_soft_sync_tunnel(&mut self, tunnel_type: SoftSyncTunnelType) {
        self.available_tunnels.remove(&tunnel_type);
    }

    /// Marks a multitransport tunnel as being set up after its Initiate Multitransport Response was sent.
    ///
    /// The server may send a Soft-Sync request that selects the tunnel before the client has it.
    /// Such a request is held, and answered by [`Self::settle_soft_sync_tunnel`].
    pub fn expect_soft_sync_tunnel(&mut self, tunnel_type: SoftSyncTunnelType) {
        self.pending_tunnels.insert(tunnel_type);
    }

    /// Ends the setup of a tunnel passed to [`Self::expect_soft_sync_tunnel`]: it is ready when `ready` is true, and
    /// unavailable otherwise.
    ///
    /// Returns the Soft-Sync response of a held request once no tunnel it selects is still being set up.
    ///
    /// A held request that selects `tunnel_type` when it is not ready is dropped without a response, which leaves every
    /// dynamic channel on DRDYNVC (MS-RDPEDYC 3.2.5.3.1); data the server already sent on that tunnel is lost.
    ///
    /// # Errors
    ///
    /// Fails when the held request selects another tunnel that is not ready, as [`Self::process`] does.
    pub fn settle_soft_sync_tunnel(
        &mut self,
        tunnel_type: SoftSyncTunnelType,
        ready: bool,
    ) -> PduResult<Option<SvcMessage>> {
        self.pending_tunnels.remove(&tunnel_type);
        if ready {
            self.available_tunnels.insert(tunnel_type);
        } else {
            self.available_tunnels.remove(&tunnel_type);
        }
        match self.deferred_soft_sync.take() {
            Some(request) if self.waits_on_pending_tunnel(&request) => {
                self.deferred_soft_sync = Some(request);
                Ok(None)
            }
            Some(request)
                if !ready
                    && request
                        .channel_lists()
                        .iter()
                        .any(|list| list.tunnel_type() == tunnel_type) =>
            {
                warn!(
                    ?tunnel_type,
                    "A Soft-Sync request selects a tunnel that failed; leaving every dynamic channel on DRDYNVC"
                );
                Ok(None)
            }
            Some(request) => self.process_soft_sync_request(request).map(Some),
            None => Ok(None),
        }
    }

    /// Whether `request` selects a tunnel still being set up and not otherwise ready.
    fn waits_on_pending_tunnel(&self, request: &crate::pdu::SoftSyncRequestPdu) -> bool {
        request.channel_lists().iter().any(|list| {
            self.pending_tunnels.contains(&list.tunnel_type()) && !self.available_tunnels.contains(&list.tunnel_type())
        })
    }

    /// Returns whether the client has produced its Soft-Sync response and activated
    /// its local routing state.
    pub const fn soft_sync_complete(&self) -> bool {
        self.soft_sync_complete
    }

    /// Returns the tunnel selected for client-to-server messages on `channel_id`.
    pub fn tunnel_for_channel(&self, channel_id: DynamicChannelId) -> Option<SoftSyncTunnelType> {
        self.tunnel_channels.get(&channel_id).copied()
    }

    /// Returns whether Soft-Sync routed any dynamic channel to `tunnel_type`.
    pub fn has_channels_on_tunnel(&self, tunnel_type: SoftSyncTunnelType) -> bool {
        self.tunnel_channels.values().any(|selected| *selected == tunnel_type)
    }

    /// Returns whether the Soft-Sync response switched DVC traffic to `tunnel_type`.
    ///
    /// The tunnel stays in use after every channel bound to it has closed, because the server
    /// can open new channels on it at any time.
    pub fn switched_to_tunnel(&self, tunnel_type: SoftSyncTunnelType) -> bool {
        self.switched_tunnels.contains(&tunnel_type)
    }

    /// Processes raw DRDYNVC data received through `tunnel_type`.
    ///
    /// The channel's Soft-Sync-selected route is validated before the dynamic channel sees the
    /// data, so data arriving on the wrong tunnel is rejected (MS-RDPEDYC 3.1.5.4.3, 3.2.5.3.2).
    /// The returned batch carries the channel ID so response messages can be routed back onto
    /// the same tunnel.
    ///
    /// Once the Soft-Sync response has switched to a tunnel, the server may also open and close
    /// dynamic channels directly on it: Windows creates `AUDIO_PLAYBACK_DVC` and `RDS::Input`
    /// on the reliable UDP tunnel. A channel created on a tunnel is bound to that tunnel for the
    /// rest of its life, and every response in the returned batch belongs on the tunnel the
    /// request arrived on, including the response to a Create Request this client declines.
    pub fn process_tunnel(&mut self, tunnel_type: SoftSyncTunnelType, payload: &[u8]) -> PduResult<DvcMessageBatch> {
        if !self.switched_tunnels.contains(&tunnel_type) {
            return Err(pdu_other_err!(
                "received tunneled DVC traffic on a tunnel Soft-Sync did not switch to"
            ));
        }
        let pdu = decode_dvc_message(payload).map_err(|e| decode_err!(e))?;
        match pdu {
            DrdynvcServerPdu::Data(data) => {
                let channel_id = data.channel_id();
                if self.client_closed.contains(&(channel_id, Some(tunnel_type))) {
                    trace!(
                        channel_id,
                        "Dropping tunneled DVC data for a channel the client closed or declined"
                    );
                    return Ok(DvcMessageBatch::new(channel_id, Vec::new()));
                }
                let selected_tunnel =
                    self.tunnel_channels.get(&channel_id).copied().ok_or_else(|| {
                        pdu_other_err!("received tunneled data for a channel not selected by Soft-Sync")
                    })?;
                if tunnel_type != selected_tunnel {
                    return Err(pdu_other_err!(
                        "received tunneled data on a tunnel not selected for the dynamic channel"
                    ));
                }
                let messages = self.process_data(data)?;
                Ok(DvcMessageBatch::new(channel_id, messages))
            }
            DrdynvcServerPdu::Create(create_request) => {
                debug!(
                    ?tunnel_type,
                    "Got DVC Create Request PDU on a multitransport tunnel: {create_request:?}"
                );
                // The TCP path answers a Create Request that arrives before the capabilities
                // exchange with a Capabilities Response first. Capabilities PDUs are not exchanged
                // on a tunnel, so a tunnel refuses the out-of-order request instead.
                if !self.cap_handshake_done {
                    return Err(pdu_other_err!(
                        "received a DVC Create Request on a multitransport tunnel before the capabilities exchange"
                    ));
                }
                let channel_id = create_request.channel_id();
                let (created, messages) = self.process_create(create_request, Some(tunnel_type))?;
                if created {
                    self.tunnel_channels.insert(channel_id, tunnel_type);
                }
                Ok(DvcMessageBatch::new(channel_id, messages))
            }
            DrdynvcServerPdu::Close(close) => {
                debug!(?tunnel_type, "Got DVC Close PDU on a multitransport tunnel: {close:?}");
                let channel_id = close.channel_id();
                let messages = self.process_close(channel_id);
                Ok(DvcMessageBatch::new(channel_id, messages))
            }
            DrdynvcServerPdu::Capabilities(_) | DrdynvcServerPdu::SoftSyncRequest(_) => Err(pdu_other_err!(
                "only DVC data, create and close PDUs are permitted on a multitransport tunnel"
            )),
        }
    }

    /// Opens the requested dynamic channel and builds its Create Response, followed by any
    /// start messages. Also returns whether the channel was opened. `tunnel` is the Soft-Sync
    /// tunnel the request arrived on, or `None` for the static channel.
    fn process_create(
        &mut self,
        create_request: crate::pdu::CreateRequestPdu,
        tunnel: Option<SoftSyncTunnelType>,
    ) -> PduResult<(bool, Vec<SvcMessage>)> {
        let channel_id = create_request.channel_id();
        let channel_name = create_request.into_channel_name();
        let mut responses = Vec::new();

        let (creation_status, start_messages) =
            if let Some(dvc) = self.dynamic_channels.try_create_channel(&channel_name, channel_id) {
                match dvc.start(channel_id) {
                    Ok(messages) => (CreationStatus::OK, messages),
                    Err(e) => {
                        debug!(
                            ?channel_id, error = %e,
                            "DVC start failed; removing channel and reporting NO_LISTENER"
                        );
                        self.dynamic_channels.remove_by_channel_id(channel_id);
                        (CreationStatus::NO_LISTENER, Vec::new())
                    }
                }
            } else {
                (CreationStatus::NO_LISTENER, Vec::new())
            };

        if creation_status == CreationStatus::OK {
            // The server reused the ID of a channel the client closed or declined, which settles that.
            self.client_closed.retain(|(closed_id, _)| *closed_id != channel_id);
        } else if self.dynamic_channels.get_by_channel_id(channel_id).is_none() {
            // A server can send data on a channel before it sees the client decline it in the Create
            // Response: GNOME Remote Desktop does this for AUDIO_PLAYBACK_DVC right after its Create
            // Request. Declining closes the channel from this side, so that data, on the transport the
            // request came on, is dropped as for a channel the client closed, rather than ending the
            // session. (FreeRDP's client ignores data for any channel it doesn't know.) A channel
            // already attached under the ID, as a recorded session's is, stays open and keeps its data.
            self.remember_client_close(channel_id, tunnel);
        }

        let create_response = DrdynvcClientPdu::Create(CreateResponsePdu::new(channel_id, creation_status));
        debug!("Send DVC Create Response PDU: {create_response:?}");
        responses.push(SvcMessage::from(create_response));

        // If this DVC has start messages, send them.
        if !start_messages.is_empty() {
            responses.extend(
                encode_dvc_messages(channel_id, start_messages, ChannelFlags::empty()).map_err(|e| encode_err!(e))?,
            );
        }

        Ok((creation_status == CreationStatus::OK, responses))
    }

    /// Closes a dynamic channel at the server's request. The Close response is only sent for a
    /// channel that was open.
    fn process_close(&mut self, channel_id: DynamicChannelId) -> Vec<SvcMessage> {
        self.client_closed.retain(|(closed_id, _)| *closed_id != channel_id);
        let Some(close_response) = self.remove_channel(channel_id) else {
            return Vec::new();
        };
        debug!(channel_id, "Send DVC Close Response PDU");
        alloc::vec![close_response]
    }

    fn process_data(&mut self, data: DrdynvcDataPdu) -> PduResult<Vec<SvcMessage>> {
        let channel_id = data.channel_id();
        let processed = self
            .dynamic_channels
            .get_by_channel_id_mut(channel_id)
            .ok_or_else(|| pdu_other_err!("access to non existing DVC channel"))?
            .process(data)?;
        let Some(messages) = processed else {
            // An oversized message closes only its channel, as on the server. The peer still sends the rest of the
            // message, which is then dropped as data for a channel the client closed.
            return Ok(self
                .client_close(channel_id)
                .map(|(close, _)| close)
                .into_iter()
                .collect());
        };

        encode_dvc_messages(channel_id, messages, ChannelFlags::empty()).map_err(|e| encode_err!(e))
    }

    fn process_soft_sync_request(&mut self, request: crate::pdu::SoftSyncRequestPdu) -> PduResult<SvcMessage> {
        if self.soft_sync_complete {
            return Err(pdu_other_err!("received duplicate Soft-Sync request"));
        }

        let mut tunnel_channels = BTreeMap::new();
        let mut closed_on_tunnels = Vec::new();
        let mut tunnels_to_switch = Vec::new();
        for list in request.channel_lists() {
            // MS-RDPEDYC 3.2.5.3.1: the server manager starts sending data for these channels
            // on the tunnel as soon as it sends the request, before it sees our response, so an
            // unavailable tunnel cannot be silently skipped without losing that inbound data.
            if !self.available_tunnels.contains(&list.tunnel_type()) {
                return Err(pdu_other_err!("soft-sync request selected an unavailable tunnel"));
            }

            // The server lists every channel it intends to move, including channels this client
            // declined with NO_LISTENER: Windows lists CoreInput, MouseCursor, Video and Geometry
            // next to the graphics pipeline. Those channels are not bound to the tunnel, and data the
            // server already sent for them there is dropped. Refusing the whole tunnel because of them
            // would leave the channels this client did open stranded on TCP while the server already
            // sends on the tunnel.
            for channel_id in list.channel_ids() {
                if self.dynamic_channels.get_by_channel_id(*channel_id).is_some() {
                    tunnel_channels.insert(*channel_id, list.tunnel_type());
                } else if self.client_closed.contains(&(*channel_id, None)) {
                    // Closed or declined by this client while the server was choosing tunnels: the
                    // server may already send its data on the tunnel, and that data is dropped as well.
                    closed_on_tunnels.push((*channel_id, list.tunnel_type()));
                } else {
                    debug!(
                        channel_id,
                        tunnel_type = ?list.tunnel_type(),
                        "Soft-Sync lists a dynamic channel this client did not open; ignoring it"
                    );
                }
            }
            tunnels_to_switch.push(list.tunnel_type());
        }

        // Remembered only once every listed channel was checked: remembering one can forget the
        // oldest entry of the history, which may be a channel listed after it.
        for (channel_id, tunnel_type) in closed_on_tunnels {
            self.remember_client_close(channel_id, Some(tunnel_type));
        }

        self.switched_tunnels = tunnels_to_switch.iter().copied().collect();
        let response = SvcMessage::from(DrdynvcClientPdu::SoftSyncResponse(SoftSyncResponsePdu::new(
            tunnels_to_switch,
        )));
        self.tunnel_channels = tunnel_channels;
        self.soft_sync_complete = true;
        Ok(response)
    }
}

impl_as_any!(DrdynvcClient);

impl Default for DrdynvcClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SvcProcessor for DrdynvcClient {
    fn channel_name(&self) -> ChannelName {
        DrdynvcClient::NAME
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::WhenRdpDataIsCompressed
    }

    fn max_message_size(&self) -> Option<usize> {
        self.max_transport_message_size
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        if self
            .max_transport_message_size
            .is_some_and(|limit| limit < payload.len())
        {
            return Err(pdu_other_err!(
                "DRDYNVC carrier message exceeds configured maximum size"
            ));
        }
        let pdu = decode_dvc_message(payload).map_err(|e| decode_err!(e))?;
        let mut responses = Vec::new();

        match pdu {
            DrdynvcServerPdu::Capabilities(caps_request) => {
                debug!("Got DVC Capabilities Request PDU: {caps_request:?}");
                responses.push(self.create_capabilities_response(caps_request.version()));
            }
            DrdynvcServerPdu::Create(create_request) => {
                debug!("Got DVC Create Request PDU: {create_request:?}");

                if !self.cap_handshake_done {
                    debug!(
                        "Got DVC Create Request PDU before a Capabilities Request PDU. \
                        Sending Capabilities Response PDU before the Create Response PDU."
                    );
                    responses.push(self.create_capabilities_response(CapsVersion::V2));
                }

                let (_, messages) = self.process_create(create_request, None)?;
                responses.extend(messages);
            }
            DrdynvcServerPdu::Close(close) => {
                debug!("Got DVC Close PDU: {close:?}");
                responses.extend(self.process_close(close.channel_id()));
            }
            DrdynvcServerPdu::Data(data) => {
                if self.client_closed.contains(&(data.channel_id(), None)) {
                    trace!(
                        channel_id = data.channel_id(),
                        "Dropping DVC data for a channel the client closed or declined"
                    );
                    return Ok(responses);
                }
                if self.tunnel_channels.contains_key(&data.channel_id()) {
                    return Err(pdu_other_err!("received TCP data for a channel selected by Soft-Sync"));
                }
                responses.extend(self.process_data(data)?);
            }
            DrdynvcServerPdu::SoftSyncRequest(request) => {
                debug!("Got DVC Soft-Sync Request PDU: {request:?}");
                if self.deferred_soft_sync.is_some() {
                    // A retransmission of the held request must not end the session; the held one is answered once
                    // its tunnel is settled. Without a held request, `process_soft_sync_request` refuses a duplicate.
                    debug!("Ignoring a Soft-Sync request received while another is held");
                } else if self.waits_on_pending_tunnel(&request) {
                    debug!(
                        "Soft-Sync request selects a tunnel still being set up; answering it once the tunnel is settled"
                    );
                    self.deferred_soft_sync = Some(request);
                } else {
                    responses.push(self.process_soft_sync_request(request)?);
                }
            }
        }

        Ok(responses)
    }
}

struct ListenerEntry {
    listener: DynamicChannelListener,
    /// `Some` only for channels registered via `with_dynamic_channel<T>()`.
    type_id: Option<TypeId>,
    /// Whether the listener's single processor is kept on close for the server to reopen;
    /// set only for channels registered via `with_dynamic_channel<T>()`.
    reopens: bool,
    /// A pre-registered channel the server closed, kept for it to open again under this
    /// name (xrdp closes and reopens every channel after a Deactivation-Reactivation
    /// Sequence). `None` while the listener still holds its processor or the channel is open.
    closed: Option<DynamicVirtualChannel>,
}

struct DynamicChannelSet {
    listeners: BTreeMap<DynamicChannelName, ListenerEntry>,
    active_channels: BTreeMap<DynamicChannelId, DynamicVirtualChannel>,
    type_id_to_channel_id: BTreeMap<TypeId, DynamicChannelId>,
    /// Message limit for channels whose processor sets none.
    /// `None` leaves them at [`DEFAULT_MAX_MESSAGE_SIZE`].
    max_message_size: Option<usize>,
}

impl DynamicChannelSet {
    #[inline]
    fn new() -> Self {
        Self {
            listeners: BTreeMap::new(),
            active_channels: BTreeMap::new(),
            type_id_to_channel_id: BTreeMap::new(),
            max_message_size: None,
        }
    }

    fn register_listener<T: DvcChannelListener + 'static>(&mut self, listener: T) {
        let name = listener.channel_name().to_owned();
        self.listeners.insert(
            name,
            ListenerEntry {
                listener: Box::new(listener),
                type_id: None,
                reopens: false,
                closed: None,
            },
        );
    }

    fn register_once<T: DvcClientProcessor + 'static>(&mut self, channel: T) {
        let name = channel.channel_name().to_owned();
        self.listeners.insert(
            name,
            ListenerEntry {
                listener: Box::new(OnceListener::new(channel)),
                type_id: Some(TypeId::of::<T>()),
                reopens: true,
                closed: None,
            },
        );
    }

    fn register_factory<T, F>(&mut self, channel_name: DynamicChannelName, factory: F)
    where
        T: DvcClientProcessor + 'static,
        F: FnMut() -> T + Send + 'static,
    {
        self.listeners.insert(
            channel_name.clone(),
            ListenerEntry {
                listener: Box::new(FactoryListener { channel_name, factory }),
                type_id: Some(TypeId::of::<T>()),
                reopens: false,
                closed: None,
            },
        );
    }

    fn attach_established_channel(
        &mut self,
        channel_id: DynamicChannelId,
        channel: Box<dyn DvcClientProcessor>,
    ) -> PduResult<()> {
        if self.active_channels.contains_key(&channel_id) {
            return Err(pdu_other_err!("dynamic channel ID is already attached"));
        }

        let mut channel = DynamicVirtualChannel::from_boxed(channel, self.max_message_size);
        let _messages = channel.start(channel_id)?;
        self.active_channels.insert(channel_id, channel);
        Ok(())
    }

    fn try_create_channel(
        &mut self,
        name: &DynamicChannelName,
        channel_id: DynamicChannelId,
    ) -> Option<&mut DynamicVirtualChannel> {
        let entry = self.listeners.get_mut(name)?;
        let dvc = match entry.listener.create(channel_id) {
            Some(processor) => DynamicVirtualChannel::from_boxed(processor, self.max_message_size),
            None => entry.closed.take()?,
        };

        if let Some(type_id) = entry.type_id {
            self.type_id_to_channel_id.insert(type_id, channel_id);
        }

        // `dvc.channel_id` stays `None` here — it is set by `DynamicVirtualChannel::start`
        // on success, so `Drop` only invokes `close` for channels that were actually opened.
        let dvc = match self.active_channels.entry(channel_id) {
            alloc::collections::btree_map::Entry::Occupied(mut e) => {
                e.insert(dvc);
                e.into_mut()
            }
            alloc::collections::btree_map::Entry::Vacant(e) => e.insert(dvc),
        };
        Some(dvc)
    }

    fn get_by_type_id(&self, type_id: TypeId) -> Option<&DynamicVirtualChannel> {
        self.type_id_to_channel_id
            .get(&type_id)
            .and_then(|id| self.active_channels.get(id))
    }

    fn get_by_type_id_mut(&mut self, type_id: TypeId) -> Option<&mut DynamicVirtualChannel> {
        let id = *self.type_id_to_channel_id.get(&type_id)?;
        self.active_channels.get_mut(&id)
    }

    fn has_listener_by_type_id(&self, type_id: TypeId) -> bool {
        self.listeners
            .values()
            .any(|entry| entry.type_id == Some(type_id) && (entry.listener.is_available() || entry.closed.is_some()))
    }

    fn get_by_channel_id(&self, id: DynamicChannelId) -> Option<&DynamicVirtualChannel> {
        self.active_channels.get(&id)
    }

    fn get_by_channel_id_mut(&mut self, id: DynamicChannelId) -> Option<&mut DynamicVirtualChannel> {
        self.active_channels.get_mut(&id)
    }

    /// Closes and removes a channel, returning whether it was active.
    fn remove_by_channel_id(&mut self, id: DynamicChannelId) -> bool {
        let Some(mut dvc) = self.active_channels.remove(&id) else {
            return false;
        };
        let type_id = dvc.processor_type_id();

        // Only matters for pre-registered channels.
        if self.type_id_to_channel_id.get(&type_id) == Some(&id) {
            self.type_id_to_channel_id.remove(&type_id);
        }

        // A pre-registered channel gets its only processor back for the next Create Request
        // under that name. Other listeners decide each open themselves, so theirs is dropped.
        if let Some(entry) = self.listeners.get_mut(dvc.channel_name())
            && entry.reopens
            && entry.closed.is_none()
        {
            if let Some(id) = dvc.channel_id.take() {
                dvc.channel_processor.close(id);
            }
            dvc.complete_data = CompleteData::new();
            entry.closed = Some(dvc);
        }
        true
    }

    #[inline]
    fn values(&self) -> impl Iterator<Item = &DynamicVirtualChannel> {
        self.active_channels.values()
    }
}
impl SvcClientProcessor for DrdynvcClient {}

fn decode_dvc_message(user_data: &[u8]) -> DecodeResult<DrdynvcServerPdu> {
    DrdynvcServerPdu::decode(&mut ReadCursor::new(user_data))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDvc;

    impl_as_any!(TestDvc);

    impl DvcProcessor for TestDvc {
        fn channel_name(&self) -> &str {
            "test"
        }

        fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
            Ok(Vec::new())
        }

        fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
            Ok(Vec::new())
        }
    }

    impl DvcClientProcessor for TestDvc {}

    #[test]
    fn factory_channel_is_recreated_and_found_by_type() {
        let mut client = DrdynvcClient::new().with_dynamic_channel_factory("test", || TestDvc);
        assert!(client.has_registered_dvc::<TestDvc>());
        for channel_id in [3, 4] {
            let dvc = client
                .dynamic_channels
                .try_create_channel(&"test".to_owned(), channel_id)
                .expect("factory creates a processor each time");
            dvc.start(channel_id).unwrap();
            assert_eq!(
                client.get_dvc::<TestDvc>().map(|dvc| dvc.channel_id()),
                Some(channel_id)
            );
            client.close_channel(channel_id);
        }
        assert!(client.has_registered_dvc::<TestDvc>());
    }

    #[test]
    fn consumed_typed_listener_is_not_registered() {
        let mut channels = DynamicChannelSet::new();
        channels.register_once(TestDvc);

        assert!(channels.has_listener_by_type_id(TypeId::of::<TestDvc>()));
        assert!(channels.try_create_channel(&"test".to_owned(), 1).is_some());
        assert!(!channels.has_listener_by_type_id(TypeId::of::<TestDvc>()));
    }

    fn add_active_channel(client: &mut DrdynvcClient, channel_id: DynamicChannelId) {
        client
            .dynamic_channels
            .active_channels
            .insert(channel_id, DynamicVirtualChannel::from_boxed(Box::new(TestDvc), None));
    }

    #[test]
    fn soft_sync_rejects_tunnel_data_until_a_response_is_generated() {
        let mut client = DrdynvcClient::new();
        add_active_channel(&mut client, 1);
        client.enable_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP);

        let tunnel_data = ironrdp_core::encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(
            crate::pdu::DataPdu::new(1, Vec::new()),
        )))
        .unwrap();
        assert!(
            client
                .process_tunnel(SoftSyncTunnelType::RELIABLE_UDP, &tunnel_data)
                .is_err()
        );

        let request = crate::pdu::SoftSyncRequestPdu::new(alloc::vec![crate::pdu::SoftSyncChannelList::new(
            SoftSyncTunnelType::RELIABLE_UDP,
            alloc::vec![1],
        )]);
        client.process_soft_sync_request(request).unwrap();

        assert!(client.soft_sync_complete());
        assert_eq!(client.tunnel_for_channel(1), Some(SoftSyncTunnelType::RELIABLE_UDP));
        assert!(client.has_channels_on_tunnel(SoftSyncTunnelType::RELIABLE_UDP));

        assert!(
            client
                .process_tunnel(SoftSyncTunnelType::LOSSY_UDP, &tunnel_data)
                .is_err()
        );
        let batch = client
            .process_tunnel(SoftSyncTunnelType::RELIABLE_UDP, &tunnel_data)
            .unwrap();
        assert_eq!(batch.channel_id(), 1);
        assert!(batch.messages().is_empty());

        assert!(client.process(&tunnel_data).is_err());

        client.close_channel(1).unwrap();
        assert_eq!(client.tunnel_for_channel(1), None);
        assert!(!client.has_channels_on_tunnel(SoftSyncTunnelType::RELIABLE_UDP));
    }

    #[test]
    fn soft_sync_rejects_an_unavailable_tunnel() {
        let mut client = DrdynvcClient::new();
        add_active_channel(&mut client, 1);
        client.enable_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP);
        client.disable_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP);

        let request = crate::pdu::SoftSyncRequestPdu::new(alloc::vec![crate::pdu::SoftSyncChannelList::new(
            SoftSyncTunnelType::RELIABLE_UDP,
            alloc::vec![1],
        )]);

        assert!(client.process_soft_sync_request(request).is_err());
        assert!(!client.soft_sync_complete());
        assert!(!client.has_channels_on_tunnel(SoftSyncTunnelType::RELIABLE_UDP));
    }

    #[test]
    fn message_batch_rejects_a_mismatched_channel_id() {
        let message = SvcMessage::from(DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(crate::pdu::DataPdu::new(
            7,
            Vec::new(),
        ))));
        assert!(DvcMessageBatch::try_new(8, alloc::vec![message]).is_err());
    }
}
