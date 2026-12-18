//! Client processor for the DirectStream graphics channel.
//!
//! The channel only signals: the video of each stream arrives over a DirectStream media channel, which the rest of this crate implements.
//! The processor turns the server's PDUs into presentation requests for a [`DsGfxHandler`],
//! and the embedder reports media channels that DirectStream makes available through [`DsGfxClient::media_channel_available`].
//! See [`PROTOCOL.md`] for the client behavior this follows.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#dsgfx-channel

use std::collections::BTreeMap;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use tracing::{debug, warn};

use super::CHANNEL_NAME;
use super::pdu::{
    CapabilitySet, CapsAdvertisePdu, DsGfxPdu, Rect, Size, StreamCreatePdu, StreamId, StreamStartPdu, UpdateRectPdu,
};

/// Largest initial media timeout Windows App accepts, in milliseconds; larger values are clamped to it.
pub const MAX_INITIAL_TIMEOUT_MS: u32 = 50_000;

/// Largest disconnect grace period Windows App accepts, in milliseconds; larger values are clamped to it.
pub const MAX_DISCONNECT_GRACE_PERIOD_MS: u32 = 25_000;

/// What the server's confirmed capability set enables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedCapabilities {
    pub version: u32,
    /// Version 3 and later: stream starts wait for a virtual desktop update, which sizes the output.
    pub multi_mon_support: bool,
    /// Version 4 and later: the server may send update rect PDUs.
    pub rect_updates_support: bool,
    /// Version 5 and later, when the set carries the timeouts and the initial timeout is not 0.
    pub stream_timeouts: Option<StreamTimeouts>,
}

impl NegotiatedCapabilities {
    /// Interprets the capability set the server confirmed.
    pub fn from_confirmed_set(set: &CapabilitySet) -> Self {
        let version = set.version;
        let stream_timeouts = if 5 <= version {
            StreamTimeouts::from_v5_data(&set.data)
        } else {
            None
        };
        Self {
            version,
            multi_mon_support: 3 <= version,
            rect_updates_support: 4 <= version,
            stream_timeouts,
        }
    }
}

/// How long the client waits for the first video frame of a stream, and what it does when none arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTimeouts {
    /// Time from a stream create PDU to the stream's first frame, at most [`MAX_INITIAL_TIMEOUT_MS`], never 0.
    pub initial_timeout_ms: u32,
    /// Delay between submitting a report and disconnecting, at most [`MAX_DISCONNECT_GRACE_PERIOD_MS`].
    pub disconnect_grace_period_ms: u32,
    /// When a stream times out, submit a DirectStream report first instead of disconnecting at once.
    pub report_before_disconnect: bool,
}

impl StreamTimeouts {
    /// Size of the version 5 data: `InitialTimeout`, `DisconnectGracePeriod`, and the report flag.
    const V5_DATA_SIZE: usize = 4 /* InitialTimeout */ + 4 /* DisconnectGracePeriod */ + 4 /* ReportBeforeDisconnect */;

    fn from_v5_data(data: &[u8]) -> Option<Self> {
        let data = data.get(..Self::V5_DATA_SIZE)?;
        let field = |offset: usize| {
            let mut bytes = [0; 4];
            bytes.copy_from_slice(&data[offset..offset + 4]);
            u32::from_le_bytes(bytes)
        };
        let initial_timeout_ms = field(0).min(MAX_INITIAL_TIMEOUT_MS);
        if initial_timeout_ms == 0 {
            return None;
        }
        Some(Self {
            initial_timeout_ms,
            disconnect_grace_period_ms: field(4).min(MAX_DISCONNECT_GRACE_PERIOD_MS),
            report_before_disconnect: field(8) == 1,
        })
    }
}

/// Where a stream is presented, relative to the virtual desktop origin, with exclusive right and bottom edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TargetRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Host behavior for the DirectStream graphics channel.
///
/// The processor calls it from the session loop, so it must return promptly.
pub trait DsGfxHandler: Send {
    /// The server confirmed a capability set.
    fn capabilities_confirmed(&mut self, capabilities: &NegotiatedCapabilities);

    /// The server announced a stream.
    ///
    /// With [`NegotiatedCapabilities::stream_timeouts`], Windows App starts the initial media timeout here and
    /// cancels it on the stream's first frame or when the stream stops or is destroyed.
    fn stream_announced(&mut self, stream: &StreamCreatePdu);

    /// The first stream start for a stream: create what presents its video in `target`.
    ///
    /// The video arrives over the DirectStream media channel `media_channel_name` once [`DsGfxHandler::start_stream`] asks for it.
    fn present_stream(&mut self, stream_id: StreamId, media_channel_name: &[u8], target: TargetRect);

    /// A presented stream moved.
    fn move_stream(&mut self, stream_id: StreamId, target: TargetRect);

    /// Open the stream's DirectStream media channel and present its frames.
    ///
    /// The processor calls this once the stream is presented, its media channel is available, and no virtual desktop update is pending.
    /// It can call it again for a stream that already runs.
    fn start_stream(&mut self, stream_id: StreamId);

    /// The server stopped a stream it announced.
    fn stop_stream(&mut self, stream_id: StreamId);

    /// The server destroyed a stream, or the channel closed; release everything kept for it.
    fn destroy_stream(&mut self, stream_id: StreamId);

    /// Resize the output that the streams are presented in.
    fn resize_output(&mut self, size: Size);
}

/// A stream the server announced.
#[derive(Debug)]
struct StreamEntry {
    media_channel_name: Vec<u8>,
    /// Whether DirectStream reported the media channel available.
    available: bool,
    /// Whether a stream start created what presents the stream.
    presented: bool,
    /// The stream's last position in server desktop coordinates.
    position: TargetRect,
}

/// Client processor for `Microsoft::Windows::RDS::DsGfx`.
pub struct DsGfxClient {
    handler: Box<dyn DsGfxHandler>,
    capabilities: Option<NegotiatedCapabilities>,
    virtual_desktop: Rect,
    /// With multi-monitor support, the confirmation or a stream create PDU came after the last virtual desktop update,
    /// so stream starts wait for the next one.
    awaiting_virtual_desktop_update: bool,
    /// Media channels DirectStream made available before a stream with that name started.
    early_media_channels: Vec<Vec<u8>>,
    streams: BTreeMap<StreamId, StreamEntry>,
}

impl core::fmt::Debug for DsGfxClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DsGfxClient")
            .field("capabilities", &self.capabilities)
            .field("streams", &self.streams.len())
            .finish_non_exhaustive()
    }
}

impl DsGfxClient {
    pub fn new(handler: Box<dyn DsGfxHandler>) -> Self {
        Self {
            handler,
            capabilities: None,
            virtual_desktop: Rect::default(),
            awaiting_virtual_desktop_update: false,
            early_media_channels: Vec::new(),
            streams: BTreeMap::new(),
        }
    }

    /// The capabilities the server confirmed, if it did.
    pub fn capabilities(&self) -> Option<&NegotiatedCapabilities> {
        self.capabilities.as_ref()
    }

    /// Reports that DirectStream made the media channel `name` available.
    ///
    /// The embedder calls this from its DirectStream media control callback.
    /// A presented stream on that channel starts unless a virtual desktop update is pending;
    /// a name no stream uses yet is remembered for the next stream start that names it.
    /// When several streams use the channel, the first one not yet marked available is marked, so reporting the
    /// channel once per stream makes every one of them available.
    pub fn media_channel_available(&mut self, name: &[u8]) {
        let awaiting = self.awaiting_virtual_desktop_update;
        let index = self
            .streams
            .values()
            .position(|entry| entry.media_channel_name == name && !entry.available)
            .or_else(|| self.streams.values().position(|entry| entry.media_channel_name == name));
        let Some((stream_id, entry)) = index.and_then(|index| self.streams.iter_mut().nth(index)) else {
            debug!("Media channel available before its stream, remembering it");
            self.early_media_channels.push(name.to_vec());
            return;
        };
        entry.available = true;
        if entry.presented && !awaiting {
            self.handler.start_stream(*stream_id);
        }
    }

    fn handle_caps_confirm(&mut self, set: &CapabilitySet) {
        if self.capabilities.is_some() {
            warn!("Ignoring a second capability confirmation");
            return;
        }
        let advertised = CapsAdvertisePdu::windows_app()
            .capability_sets
            .iter()
            .any(|offered| offered.version == set.version && offered.data.len() <= set.data.len());
        if !advertised {
            warn!(
                version = set.version,
                "Ignoring a confirmation of a capability set the client did not advertise"
            );
            return;
        }
        let capabilities = NegotiatedCapabilities::from_confirmed_set(set);
        debug!(?capabilities, "DsGfx capabilities confirmed");
        // With multi-monitor support, no stream starts before the first virtual desktop update.
        self.awaiting_virtual_desktop_update = capabilities.multi_mon_support;
        self.handler.capabilities_confirmed(&capabilities);
        self.capabilities = Some(capabilities);
    }

    fn handle_stream_create(&mut self, pdu: &StreamCreatePdu) {
        if self.streams.contains_key(&pdu.stream_id) {
            warn!(stream_id = ?pdu.stream_id, "Ignoring a stream create for a known stream");
            return;
        }
        self.streams.insert(
            pdu.stream_id,
            StreamEntry {
                media_channel_name: pdu.media_channel_name().to_vec(),
                available: false,
                presented: false,
                position: TargetRect::default(),
            },
        );
        if self.multi_mon_support() {
            self.awaiting_virtual_desktop_update = true;
        }
        self.handler.stream_announced(pdu);
    }

    fn handle_stream_start(&mut self, pdu: &StreamStartPdu) {
        let multi_mon = self.multi_mon_support();
        let awaiting = self.awaiting_virtual_desktop_update;
        let origin = self.virtual_desktop.origin;
        let Some(entry) = self.streams.get_mut(&pdu.stream_id) else {
            warn!(stream_id = ?pdu.stream_id, "Ignoring a stream start for an unknown stream");
            return;
        };

        let position = position(pdu.rect.origin.x, pdu.rect.origin.y, pdu.size);
        let target = relative_to(position, origin.x, origin.y);
        if entry.presented {
            self.handler.move_stream(pdu.stream_id, target);
        } else {
            self.handler
                .present_stream(pdu.stream_id, &entry.media_channel_name, target);
            entry.presented = true;
        }
        if !entry.available
            && let Some(index) = self
                .early_media_channels
                .iter()
                .position(|name| *name == entry.media_channel_name)
        {
            self.early_media_channels.remove(index);
            entry.available = true;
        }
        entry.position = position;

        if entry.available && !awaiting {
            self.handler.start_stream(pdu.stream_id);
        }
        if !multi_mon {
            self.handler.resize_output(pdu.size);
        }
    }

    fn handle_update_rect(&mut self, pdu: &UpdateRectPdu) {
        if !self.capabilities.is_some_and(|caps| caps.rect_updates_support) {
            debug!("Update rect received although rect updates were not negotiated");
        }
        let Some(entry) = self.streams.get_mut(&pdu.stream_id) else {
            warn!(stream_id = ?pdu.stream_id, "Ignoring an update rect for an unknown stream");
            return;
        };
        // Windows App only records the position; the next virtual desktop update moves the stream there.
        entry.position = position(pdu.rect.origin.x, pdu.rect.origin.y, pdu.size);
    }

    fn handle_virtual_desktop_update(&mut self, rect: Rect) {
        self.virtual_desktop = rect;
        self.handler.resize_output(rect.size);
        for (stream_id, entry) in self.streams.iter().filter(|(_, entry)| entry.presented) {
            self.handler
                .move_stream(*stream_id, relative_to(entry.position, rect.origin.x, rect.origin.y));
        }
        self.awaiting_virtual_desktop_update = false;
        for (stream_id, _) in self
            .streams
            .iter()
            .filter(|(_, entry)| entry.presented && entry.available)
        {
            self.handler.start_stream(*stream_id);
        }
    }

    fn handle_stream_stop(&mut self, stream_id: StreamId) {
        if self.streams.contains_key(&stream_id) {
            self.handler.stop_stream(stream_id);
        } else {
            warn!(?stream_id, "Ignoring a stream stop for an unknown stream");
        }
    }

    fn handle_stream_destroy(&mut self, stream_id: StreamId) {
        if self.streams.remove(&stream_id).is_some() {
            self.handler.destroy_stream(stream_id);
        } else {
            warn!(?stream_id, "Ignoring a stream destroy for an unknown stream");
        }
    }

    fn multi_mon_support(&self) -> bool {
        self.capabilities.is_some_and(|caps| caps.multi_mon_support)
    }
}

/// A stream's rectangle in server desktop coordinates: the origin, and the origin plus the stream size.
///
/// Like Windows App, the right and bottom edges come from the stream size, not the rectangle size, and wrap on overflow.
fn position(x: i32, y: i32, size: Size) -> TargetRect {
    TargetRect {
        left: x,
        top: y,
        right: x.wrapping_add_unsigned(size.cx),
        bottom: y.wrapping_add_unsigned(size.cy),
    }
}

fn relative_to(position: TargetRect, origin_x: i32, origin_y: i32) -> TargetRect {
    TargetRect {
        left: position.left.wrapping_sub(origin_x),
        top: position.top.wrapping_sub(origin_y),
        right: position.right.wrapping_sub(origin_x),
        bottom: position.bottom.wrapping_sub(origin_y),
    }
}

impl_as_any!(DsGfxClient);

impl DvcProcessor for DsGfxClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "DsGfx channel started");
        Ok(vec![Box::new(DsGfxPdu::CapsAdvertise(CapsAdvertisePdu::windows_app()))])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu: DsGfxPdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed or unknown DsGfx PDU");
                return Ok(Vec::new());
            }
        };

        match pdu {
            DsGfxPdu::CapsConfirm(pdu) => self.handle_caps_confirm(&pdu.capability_set),
            DsGfxPdu::StreamCreate(pdu) => self.handle_stream_create(&pdu),
            DsGfxPdu::StreamStart(pdu) => self.handle_stream_start(&pdu),
            DsGfxPdu::StreamStop(stream_id) => self.handle_stream_stop(stream_id),
            DsGfxPdu::StreamDestroy(stream_id) => self.handle_stream_destroy(stream_id),
            DsGfxPdu::VirtualDesktopUpdate(pdu) => self.handle_virtual_desktop_update(pdu.rect),
            DsGfxPdu::UpdateRect(pdu) => self.handle_update_rect(&pdu),
            DsGfxPdu::CapsAdvertise(_) => warn!("Ignoring a client-originated DsGfx PDU received from the server"),
        }
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        debug!("DsGfx channel closed");
        for stream_id in core::mem::take(&mut self.streams).into_keys() {
            self.handler.destroy_stream(stream_id);
        }
        // UNTESTED: a reopened channel negotiates afresh, because start may follow close on the same processor.
        self.capabilities = None;
        self.virtual_desktop = Rect::default();
        self.awaiting_virtual_desktop_update = false;
        self.early_media_channels.clear();
    }
}

impl DvcClientProcessor for DsGfxClient {}
