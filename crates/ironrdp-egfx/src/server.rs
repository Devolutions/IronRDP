//! Server-side EGFX implementation
//!
//! This module provides complete server-side support for the Graphics Pipeline Extension
//! (MS-RDPEGFX), enabling H.264 AVC420/AVC444 video streaming to RDP clients.
//!
//! # Protocol Compliance
//!
//! This implementation follows MS-RDPEGFX specification requirements:
//!
//! - **Capability Negotiation**: Supports V8, V8.1, V10, V10.1-V10.7
//! - **Surface Management**: Multi-surface support with proper lifecycle
//! - **Frame Flow Control**: Tracks unacknowledged frames per spec
//! - **Codec Support**: AVC420, AVC444, with extensibility for others
//!
//! # Architecture
//!
//! The server follows this message flow:
//!
//! ```text
//! Client                                  Server
//!    |                                       |
//!    |--- CapabilitiesAdvertise ------------>|
//!    |                                       | (negotiate capabilities)
//!    |<----------- CapabilitiesConfirm ------|
//!    |<----------- ResetGraphics ------------|
//!    |<----------- CreateSurface ------------|
//!    |<----------- MapSurfaceToOutput -------|
//!    |                                       |
//!    |  (For each frame:)                    |
//!    |<----------- StartFrame ---------------|
//!    |<----------- WireToSurface1/2 ---------|  (H.264 data)
//!    |<----------- EndFrame -----------------|
//!    |                                       |
//!    |--- FrameAcknowledge ----------------->|  (flow control)
//!    |--- QoeFrameAcknowledge -------------->|  (optional, V10+)
//! ```
//!
//! # Usage
//!
//! ```ignore
//! use ironrdp_egfx::server::{GraphicsPipelineServer, GraphicsPipelineHandler};
//!
//! struct MyHandler;
//!
//! impl GraphicsPipelineHandler for MyHandler {
//!     fn capabilities_advertise(&mut self, caps: &CapabilitiesAdvertisePdu) {
//!         // Client sent capabilities
//!     }
//!
//!     fn on_ready(&mut self, negotiated: &CapabilitySet) {
//!         // Server is ready to send frames
//!     }
//! }
//!
//! let server = GraphicsPipelineServer::new(Box::new(MyHandler));
//! ```

use core::num::NonZeroU32;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use ironrdp_core::{Encode, EncodeResult, WriteCursor, decode, impl_as_any};
use ironrdp_dvc::{DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_graphics::zgfx::{
    CompressionMode, Compressor, compress_and_wrap_egfx_within, wrap_uncompressed, wrap_uncompressed_recorded,
};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::{PduResult, decode_err};
use tracing::{debug, trace, warn};

use crate::CHANNEL_NAME;
use crate::cache::{CACHE_BYTES, CACHE_SLOTS, SMALL_CACHE_BYTES, SMALL_CACHE_SLOTS};
use crate::pdu::{
    Avc420BitmapStream, Avc420Region, Avc444BitmapStream, CacheImportOfferPdu, CacheImportReplyPdu, CacheToSurfacePdu,
    CapabilitiesAdvertisePdu, CapabilitiesConfirmPdu, CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV11Flags,
    CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet,
    Codec1Type, Codec2Type, Color, CreateSurfacePdu, DeleteEncodingContextPdu, DeleteSurfacePdu, Encoding, EndFramePdu,
    EvictCacheEntryPdu, FrameAcknowledgePdu, GfxPdu, MapSurfaceToOutputPdu, MapSurfaceToScaledWindowPdu,
    MapSurfaceToWindowPdu, PixelFormat, Point, QoeFrameAcknowledgePdu, ResetGraphicsPdu, SolidFillPdu, StartFramePdu,
    SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp, WireToSurface1Pdu, WireToSurface2Pdu,
    encode_avc420_bitmap_stream, encode_hevc_bitmap_stream,
};

// ============================================================================
// Constants
// ============================================================================

/// Default maximum frames in flight before applying backpressure
const DEFAULT_MAX_FRAMES_IN_FLIGHT: u32 = 3;

/// Special queue depth value indicating client has disabled acknowledgments
const SUSPEND_FRAME_ACK_QUEUE_DEPTH: u32 = 0xFFFFFFFF;

/// Highest QP in the H.264 range that MS-RDPEGFX [2.2.4.4.2]
/// (`RDPGFX_AVC420_QUANT_QUALITY`) requires for the `qp` field of an AVC420
/// region, for 8-bit video.
///
/// [2.2.4.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/bc54993f-2e3c-4285-b32b-58a4bf4cb02e
const MAX_AVC_QP: u8 = 51;

/// Highest `qualityVal` of an AVC420 region (MS-RDPEGFX [2.2.4.4.2]).
///
/// [2.2.4.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/bc54993f-2e3c-4285-b32b-58a4bf4cb02e
const MAX_AVC_QUALITY: u8 = 100;

/// Bytes a pixel takes in an uncompressed `WireToSurface1` bitmap. Both surface
/// pixel formats, `XRGB_8888` and `ARGB_8888`, are 32 bits wide.
const UNCOMPRESSED_BYTES_PER_PIXEL: usize = 4;

/// Bytes a pixel of a bitmap cache entry takes.
/// An entry is a copy of surface pixels, and both surface pixel formats (MS-RDPEGFX 2.2.1.4) are 32 bits wide.
/// 3.3.1.4 doesn't say how the size of an entry is counted, so this is the size the entry has once decoded.
const BITMAP_CACHE_BYTES_PER_PIXEL: u64 = 4;

/// Pre-encoded ZGFX-wrapped bytes for DVC transmission.
///
/// `Encode::encode()` takes `&self`, but ZGFX wrapping is done in `drain_output()`
/// where `&mut self` is available. This type holds the already-wrapped bytes.
struct ZgfxWrappedBytes {
    bytes: Vec<u8>,
    pdu_name: &'static str,
}

impl Encode for ZgfxWrappedBytes {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_slice(&self.bytes);
        Ok(())
    }

    fn name(&self) -> &'static str {
        self.pdu_name
    }

    fn size(&self) -> usize {
        self.bytes.len()
    }
}

impl DvcEncode for ZgfxWrappedBytes {}

// ============================================================================
// Surface Management
// ============================================================================

/// Surface state tracked by server
///
/// Per MS-RDPEGFX, the server maintains an "Offscreen Surfaces ADM element"
/// which is a list of surfaces created on the client.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Surface {
    /// Surface identifier (unique per session)
    pub id: u16,
    /// Surface width in pixels
    pub width: u16,
    /// Surface height in pixels
    pub height: u16,
    /// Pixel format
    pub pixel_format: PixelFormat,
    /// Whether this surface is mapped to an output
    pub is_mapped: bool,
    /// Output X origin (if mapped)
    pub output_origin_x: u32,
    /// Output Y origin (if mapped)
    pub output_origin_y: u32,
}

impl Surface {
    fn new(id: u16, width: u16, height: u16, pixel_format: PixelFormat) -> Self {
        Self {
            id,
            width,
            height,
            pixel_format,
            is_mapped: false,
            output_origin_x: 0,
            output_origin_y: 0,
        }
    }
}

/// Multi-surface management
///
/// Implements the "Offscreen Surfaces ADM element" from MS-RDPEGFX.
#[derive(Debug, Default)]
pub struct Surfaces {
    surfaces: HashMap<u16, Surface>,
    next_surface_id: u16,
}

impl Surfaces {
    /// Create a new surface manager
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate a new surface ID
    pub fn allocate_id(&mut self) -> u16 {
        let id = self.next_surface_id;
        debug_assert!(!self.surfaces.contains_key(&id), "surface ID {id} already in use");
        self.next_surface_id = self.next_surface_id.wrapping_add(1);
        id
    }

    /// Register a surface
    pub fn insert(&mut self, surface: Surface) {
        self.surfaces.insert(surface.id, surface);
    }

    /// Remove a surface
    pub fn remove(&mut self, surface_id: u16) -> Option<Surface> {
        self.surfaces.remove(&surface_id)
    }

    /// Get a surface by ID
    pub fn get(&self, surface_id: u16) -> Option<&Surface> {
        self.surfaces.get(&surface_id)
    }

    /// Get a mutable surface by ID
    pub fn get_mut(&mut self, surface_id: u16) -> Option<&mut Surface> {
        self.surfaces.get_mut(&surface_id)
    }

    /// Check if a surface exists
    pub fn contains(&self, surface_id: u16) -> bool {
        self.surfaces.contains_key(&surface_id)
    }

    /// Get all surface IDs
    pub fn surface_ids(&self) -> impl Iterator<Item = u16> + '_ {
        self.surfaces.keys().copied()
    }

    /// Clear all surfaces
    pub fn clear(&mut self) {
        self.surfaces.clear();
    }

    /// Clear all surfaces AND reset the surface ID allocator to 0.
    ///
    /// Used by the server when the client emits a mid-session
    /// CapsAdvertise (a decoder-recovery sequence): the client has
    /// already cleared its own surface state and expects new surface
    /// IDs to start from 0. Distinct from [`clear`] which preserves the
    /// counter.
    pub fn reset_for_reinit(&mut self) {
        self.surfaces.clear();
        self.next_surface_id = 0;
    }

    /// Number of surfaces
    pub fn len(&self) -> usize {
        self.surfaces.len()
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }
}

// ============================================================================
// Bitmap Cache Map
// ============================================================================

/// A filled slot of the client's bitmap cache, as the server records it.
///
/// MS-RDPEGFX [3.2.1.1] has the server keep the keys and slot indices of the entries it put in the client's cache.
/// The server sends no command that depends on a key, so the record keeps what the commands are checked against.
///
/// [3.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/66c6535d-3a26-4d41-a2be-5d390794242b
#[derive(Debug, Clone, Copy)]
struct BitmapCacheEntry {
    /// Width and height of a bitmap that `SurfaceToCache` stored, or `None` for an entry the client imported, since a
    /// `CacheImportOffer` gives the size of an entry in bytes only.
    size: Option<(u16, u16)>,
    /// Bytes the entry takes against the size of the cache.
    bytes: u64,
}

/// The Bitmap Cache Map (MS-RDPEGFX 3.2.1.1): the filled slots of the client's bitmap cache, by one-based slot index.
#[derive(Debug, Default)]
struct BitmapCacheMap {
    entries: HashMap<u16, BitmapCacheEntry>,
    /// The bytes of all the entries, kept in step with them so a store doesn't add them up again.
    ///
    /// INVARIANT: equals the sum of the `bytes` of `entries`, which every method of the map keeps.
    bytes: u64,
}

impl BitmapCacheMap {
    fn get(&self, cache_slot: u16) -> Option<&BitmapCacheEntry> {
        self.entries.get(&cache_slot)
    }

    /// Fill a slot, replacing the entry it held.
    fn insert(&mut self, cache_slot: u16, entry: BitmapCacheEntry) {
        if let Some(replaced) = self.entries.insert(cache_slot, entry) {
            self.bytes = self.bytes.saturating_sub(replaced.bytes);
        }
        self.bytes = self.bytes.saturating_add(entry.bytes);
    }

    /// Empty a slot, and return whether it held an entry.
    fn remove(&mut self, cache_slot: u16) -> bool {
        let Some(removed) = self.entries.remove(&cache_slot) else {
            return false;
        };
        self.bytes = self.bytes.saturating_sub(removed.bytes);
        true
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    /// The bytes held by the slots other than `cache_slot`, which a store into `cache_slot` replaces.
    fn bytes_outside(&self, cache_slot: u16) -> u64 {
        self.bytes
            .saturating_sub(self.get(cache_slot).map_or(0, |entry| entry.bytes))
    }
}

/// The number of slots and the number of bytes of the client's bitmap cache under the confirmed capabilities
/// (MS-RDPEGFX [3.3.1.4]).
///
/// `THINCLIENT` and `SMALL_CACHE` constrain the cache to 16 MB and 4,096 slots, as does version 10.3, which has no flag
/// for it.
/// `THINCLIENT` is a flag of versions 8 and 8.1 only, because the 0x40 flag of the later versions is `AVC_THINCLIENT`.
/// That flag says nothing about the cache.
/// 3.3.1.4 names no flag for version 10.1, so it keeps the full cache, like any set without the flags.
///
/// The answer comes from the confirmed capability set, as 3.3.1.4 has it.
/// It does not come from [`CodecCapabilities::small_cache`].
///
/// [3.3.1.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/d1c1540f-9bc7-4344-81e0-3cce6b845f86
fn bitmap_cache_capacity(caps: &CapabilitySet) -> (u16, u64) {
    let small = match caps {
        CapabilitySet::V8 { flags } => {
            flags.intersects(CapabilitiesV8Flags::SMALL_CACHE | CapabilitiesV8Flags::THIN_CLIENT)
        }
        CapabilitySet::V8_1 { flags } => {
            flags.intersects(CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::THIN_CLIENT)
        }
        CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
            flags.contains(CapabilitiesV10Flags::SMALL_CACHE)
        }
        CapabilitySet::V10_1 => false,
        CapabilitySet::V10_3 { .. } => true,
        CapabilitySet::V10_4 { flags }
        | CapabilitySet::V10_5 { flags }
        | CapabilitySet::V10_6 { flags }
        | CapabilitySet::V10_6Err { flags } => flags.contains(CapabilitiesV104Flags::SMALL_CACHE),
        CapabilitySet::V10_7 { flags } => flags.contains(CapabilitiesV107Flags::SMALL_CACHE),
        CapabilitySet::V11_1 { flags }
        | CapabilitySet::V11_2 { flags }
        | CapabilitySet::V11_3 { flags }
        | CapabilitySet::V11_5 { flags } => flags.contains(CapabilitiesV11Flags::SMALL_CACHE),
        // No document describes the cache of these versions, so the server assumes the small one.
        CapabilitySet::V12_1 { .. } | CapabilitySet::V12_2 { .. } => true,
    };

    let (slots, bytes) = if small {
        (SMALL_CACHE_SLOTS, SMALL_CACHE_BYTES)
    } else {
        (CACHE_SLOTS, CACHE_BYTES)
    };

    (slots, u64::try_from(bytes).unwrap_or(u64::MAX))
}

// ============================================================================
// Frame Tracking
// ============================================================================

/// Information about a frame awaiting acknowledgment
///
/// Per MS-RDPEGFX, the server maintains an "Unacknowledged Frames ADM element"
/// which tracks frames sent but not yet acknowledged.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FrameInfo {
    /// Frame identifier
    pub frame_id: u32,
    /// Frame timestamp
    pub timestamp: Timestamp,
    /// When the frame was sent
    pub sent_at: Instant,
    /// Approximate size in bytes
    pub size_bytes: usize,
}

/// Quality of Experience metrics from client
///
/// The fields hold the values of a [2.2.2.21] `RDPGFX_QOE_FRAME_ACKNOWLEDGE_PDU` as the client sent them.
/// All three times are in milliseconds.
///
/// [2.2.2.21]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/17aaf205-23fe-467f-a629-447f428fdda0
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QoeMetrics {
    /// Frame ID this relates to
    pub frame_id: u32,
    /// Client time, in milliseconds, at which it started decoding the frame's `RDPGFX_START_FRAME_PDU`
    ///
    /// The first timestamp a client sends is the origin of all later ones.
    pub timestamp: u32,
    /// `timeDiffSE`: milliseconds between the client decoding the frame's `RDPGFX_START_FRAME_PDU` and its
    /// `RDPGFX_END_FRAME_PDU`
    ///
    /// A client should send zero when that took longer than 65 seconds.
    pub time_diff_se: u16,
    /// `timeDiffEDR`: milliseconds between the client decoding the frame's `RDPGFX_END_FRAME_PDU` and finishing
    /// the rendering of the frame
    ///
    /// A client should send zero when that took longer than 65 seconds.
    pub time_diff_dr: u16,
}

// ============================================================================
// QoE Statistics
// ============================================================================

/// Accumulated Quality of Experience statistics.
///
/// Tracks the client-reported time from the end of a frame's decoding to the end of its rendering
/// (`timeDiffEDR` of the [2.2.2.21] QoE Frame Acknowledge PDU) and server-measured round-trip latency
/// from [2.2.2.13] frame acknowledgments.
/// Statistics are accumulated over the lifetime of the EGFX channel.
///
/// Use [`GraphicsPipelineServer::qoe_snapshot()`] to query current values.
///
/// [2.2.2.13]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/40c1ada9-db39-407b-a760-fca4b3e9cc35
/// [2.2.2.21]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/17aaf205-23fe-467f-a629-447f428fdda0
#[derive(Debug)]
struct QoeCollector {
    /// Total QoE reports received from client.
    total_reports: u64,

    /// Most recent `timeDiffEDR` the client reported (milliseconds).
    latest_decode_render_us: u16,

    /// Exponential moving average of `timeDiffEDR` (milliseconds).
    avg_decode_render_us: f32,

    /// Minimum `timeDiffEDR` observed (milliseconds).
    min_decode_render_us: u16,

    /// Maximum `timeDiffEDR` observed (milliseconds).
    max_decode_render_us: u16,

    /// Total round-trip latency samples (frame send to ack receive).
    total_rtt_samples: u64,

    /// Exponential moving average of round-trip latency (milliseconds).
    avg_rtt_ms: f32,

    /// Minimum round-trip latency observed (milliseconds).
    min_rtt_ms: f32,

    /// Maximum round-trip latency observed (milliseconds).
    max_rtt_ms: f32,

    /// Total encoded bytes across all acknowledged frames.
    total_bytes_sent: u64,

    /// Total frames acknowledged (for average frame size calculation).
    total_frames_acked: u64,

    /// Number of times a frame send was blocked by backpressure.
    backpressure_count: u64,
}

/// EMA smoothing factor. Balances responsiveness to recent values against
/// stability. 0.1 means ~10-sample effective window.
const QOE_EMA_ALPHA: f32 = 0.1;

impl QoeCollector {
    fn new() -> Self {
        Self {
            total_reports: 0,
            latest_decode_render_us: 0,
            avg_decode_render_us: 0.0,
            min_decode_render_us: u16::MAX,
            max_decode_render_us: 0,
            total_rtt_samples: 0,
            avg_rtt_ms: 0.0,
            min_rtt_ms: f32::MAX,
            max_rtt_ms: 0.0,
            total_bytes_sent: 0,
            total_frames_acked: 0,
            backpressure_count: 0,
        }
    }

    /// Record a QoE report from the client.
    fn record_qoe(&mut self, metrics: &QoeMetrics) {
        let dr = metrics.time_diff_dr;

        self.latest_decode_render_us = dr;
        self.min_decode_render_us = self.min_decode_render_us.min(dr);
        self.max_decode_render_us = self.max_decode_render_us.max(dr);

        if self.total_reports == 0 {
            self.avg_decode_render_us = f32::from(dr);
        } else {
            self.avg_decode_render_us =
                self.avg_decode_render_us * (1.0 - QOE_EMA_ALPHA) + f32::from(dr) * QOE_EMA_ALPHA;
        }

        self.total_reports += 1;
    }

    /// Record an acknowledged frame's size for bandwidth tracking.
    #[expect(
        clippy::as_conversions,
        reason = "usize to u64 is lossless on all supported platforms (32/64-bit)"
    )]
    fn record_frame_ack(&mut self, size_bytes: usize) {
        self.total_bytes_sent += size_bytes as u64;
        self.total_frames_acked += 1;
    }

    /// Record a backpressure event (frame send blocked by full queue).
    fn record_backpressure(&mut self) {
        self.backpressure_count += 1;
    }

    /// Record a round-trip latency measurement from a frame acknowledgment.
    fn record_rtt(&mut self, rtt: core::time::Duration) {
        let rtt_ms = rtt.as_secs_f32() * 1000.0;

        self.min_rtt_ms = self.min_rtt_ms.min(rtt_ms);
        self.max_rtt_ms = self.max_rtt_ms.max(rtt_ms);

        if self.total_rtt_samples == 0 {
            self.avg_rtt_ms = rtt_ms;
        } else {
            self.avg_rtt_ms = self.avg_rtt_ms * (1.0 - QOE_EMA_ALPHA) + rtt_ms * QOE_EMA_ALPHA;
        }

        self.total_rtt_samples += 1;
    }

    /// Produce a point-in-time snapshot of accumulated statistics.
    fn snapshot(&self) -> QoeSnapshot {
        QoeSnapshot {
            total_qoe_reports: self.total_reports,
            latest_decode_render_us: self.latest_decode_render_us,
            avg_decode_render_us: self.avg_decode_render_us,
            min_decode_render_us: if self.total_reports == 0 {
                0
            } else {
                self.min_decode_render_us
            },
            max_decode_render_us: self.max_decode_render_us,
            total_rtt_samples: self.total_rtt_samples,
            avg_rtt_ms: self.avg_rtt_ms,
            min_rtt_ms: if self.total_rtt_samples == 0 {
                0.0
            } else {
                self.min_rtt_ms
            },
            max_rtt_ms: self.max_rtt_ms,
            total_bytes_sent: self.total_bytes_sent,
            avg_frame_size_bytes: if self.total_frames_acked == 0 {
                0
            } else {
                self.total_bytes_sent / self.total_frames_acked
            },
            backpressure_count: self.backpressure_count,
        }
    }

    /// Reset all accumulated statistics.
    fn clear(&mut self) {
        *self = Self::new();
    }
}

impl Default for QoeCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// Point-in-time snapshot of QoE statistics.
///
/// Returned by [`GraphicsPipelineServer::qoe_snapshot()`].
///
/// The four `*_decode_render_us` fields hold `timeDiffEDR` of the [2.2.2.21] QoE Frame Acknowledge PDU: the time
/// from the client decoding a frame's `RDPGFX_END_FRAME_PDU` to the end of its rendering, in milliseconds as the
/// client sent it.
/// The field names are kept as they are for compatibility until the next breaking release.
///
/// [2.2.2.21]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/17aaf205-23fe-467f-a629-447f428fdda0
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QoeSnapshot {
    /// Total QoE reports received from client.
    pub total_qoe_reports: u64,

    /// Most recent `timeDiffEDR` the client reported (milliseconds).
    pub latest_decode_render_us: u16,

    /// Exponential moving average of `timeDiffEDR` (milliseconds).
    pub avg_decode_render_us: f32,

    /// Minimum `timeDiffEDR` observed (milliseconds).
    pub min_decode_render_us: u16,

    /// Maximum `timeDiffEDR` observed (milliseconds).
    pub max_decode_render_us: u16,

    /// Total round-trip latency samples.
    pub total_rtt_samples: u64,

    /// Exponential moving average of round-trip latency (milliseconds).
    pub avg_rtt_ms: f32,

    /// Minimum round-trip latency observed (milliseconds).
    pub min_rtt_ms: f32,

    /// Maximum round-trip latency observed (milliseconds).
    pub max_rtt_ms: f32,

    /// Total encoded bytes across all acknowledged frames.
    pub total_bytes_sent: u64,

    /// Average frame size in bytes (total_bytes_sent / frames acknowledged).
    pub avg_frame_size_bytes: u64,

    /// Number of times a frame send was blocked by backpressure.
    ///
    /// High values indicate the client cannot keep up with the server's
    /// frame rate. Useful for adaptive encoding decisions and thin client
    /// detection.
    pub backpressure_count: u64,
}

// ============================================================================
// Frame Tracking
// ============================================================================

/// Frame tracking for flow control
///
/// Implements the "Unacknowledged Frames ADM element" from MS-RDPEGFX.
#[derive(Debug)]
pub struct FrameTracker {
    /// Frames sent but not yet acknowledged
    unacknowledged: HashMap<u32, FrameInfo>,
    /// Last reported client queue depth
    client_queue_depth: u32,
    /// Whether client has suspended acknowledgments
    ack_suspended: bool,
    /// Next frame ID to assign
    next_frame_id: u32,
    /// First frame ID issued in this generation, used to validate suspend ACKs.
    generation_first_frame_id: u32,
    /// Frames still outstanding when acknowledgements were suspended.
    suspension_outstanding: HashSet<u32>,
    /// First frame ID issued during the current suspension.
    suspension_first_frame_id: Option<u32>,
    /// Operator-configured maximum frames in flight (zero means unlimited).
    configured_max_in_flight: u32,
    /// Optional non-zero ceiling advertised by the active client.
    client_max_in_flight: Option<NonZeroU32>,
    /// Total frames sent
    total_sent: u64,
    /// Total frames acknowledged
    total_acked: u64,
    /// Tracks last-emitted backpressure state for edge-triggered transition
    /// logging. Without this, callers either log nothing (and the failure is
    /// invisible) or log every call (and the log floods at 30+/sec). Edge
    /// triggering gives one line on engage, one line on release.
    last_backpressure_state: bool,
    /// Tracks last-emitted ack_suspended state for the same reason.
    last_ack_suspended_state: bool,
}

impl Default for FrameTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTracker {
    /// Create a new frame tracker
    pub fn new() -> Self {
        Self {
            unacknowledged: HashMap::new(),
            client_queue_depth: 0,
            ack_suspended: false,
            next_frame_id: 0,
            generation_first_frame_id: 0,
            suspension_outstanding: HashSet::new(),
            suspension_first_frame_id: None,
            configured_max_in_flight: DEFAULT_MAX_FRAMES_IN_FLIGHT,
            client_max_in_flight: None,
            total_sent: 0,
            total_acked: 0,
            last_backpressure_state: false,
            last_ack_suspended_state: false,
        }
    }

    /// Emit edge-triggered diagnostic logs when backpressure or ack_suspended
    /// state changes. Called from begin_frame / acknowledge. Single source of
    /// truth so callers don't need to remember to log.
    ///
    /// MS-RDPEGFX § 2.2.4.3 RDPGFX_FRAME_ACKNOWLEDGE_PDU defines queue_depth=0xFFFFFFFF
    /// as SUSPEND_FRAME_ACKNOWLEDGEMENT. We surface that distinct state separately
    /// so operators can tell "we're saturated" from "client said stop ack'ing."
    fn emit_state_transitions(&mut self) {
        let in_flight = self.in_flight();
        let now_backpressure = self.should_backpressure();
        if now_backpressure != self.last_backpressure_state {
            if now_backpressure {
                debug!(
                    in_flight,
                    max_in_flight = self.max_in_flight(),
                    ack_suspended = self.ack_suspended,
                    client_queue_depth = self.client_queue_depth,
                    "EGFX backpressure ENGAGED, encoder must wait for FrameAcknowledge"
                );
            } else {
                debug!(
                    in_flight,
                    max_in_flight = self.max_in_flight(),
                    "EGFX backpressure RELEASED, encoder may proceed"
                );
            }
            self.last_backpressure_state = now_backpressure;
        }
        if self.ack_suspended != self.last_ack_suspended_state {
            if self.ack_suspended {
                debug!(
                    in_flight,
                    "EGFX ack_suspended ENGAGED, client requested no FrameAcknowledge (queue_depth=0xFFFFFFFF per MS-RDPEGFX 2.2.4.3)"
                );
            } else {
                debug!(
                    in_flight,
                    client_queue_depth = self.client_queue_depth,
                    "EGFX ack_suspended RELEASED"
                );
            }
            self.last_ack_suspended_state = self.ack_suspended;
        }
    }

    /// Set the operator-configured maximum frames in flight.
    ///
    /// Zero means unlimited, while a negotiated client ceiling still applies.
    pub fn set_max_in_flight(&mut self, max: u32) {
        self.configured_max_in_flight = max;
    }

    /// Effective maximum number of frames permitted in flight.
    ///
    /// Zero means unlimited only when no client ceiling is present.
    pub fn max_in_flight(&self) -> u32 {
        match (self.configured_max_in_flight, self.client_max_in_flight) {
            (0, None) => 0,
            (0, Some(client)) => client.get(),
            (configured, None) => configured,
            (configured, Some(client)) => configured.min(client.get()),
        }
    }

    /// Allocate a new frame ID and track it
    pub fn begin_frame(&mut self, timestamp: Timestamp) -> u32 {
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);

        // A suspended client sends no acknowledgement until it opts back in
        // ([MS-RDPEGFX] 2.2.2.13), so nothing would take this frame back out.
        // Backpressure is off while suspended, so the entry has no work to do.
        if !self.ack_suspended {
            self.unacknowledged.insert(
                frame_id,
                FrameInfo {
                    frame_id,
                    timestamp,
                    sent_at: Instant::now(),
                    size_bytes: 0,
                },
            );
        }

        self.total_sent += 1;
        // Edge-trigger after insert so a frame that pushes us to max_in_flight
        // logs the transition.
        self.emit_state_transitions();
        frame_id
    }

    /// Update frame size after encoding
    pub fn set_frame_size(&mut self, frame_id: u32, size_bytes: usize) {
        if let Some(info) = self.unacknowledged.get_mut(&frame_id) {
            info.size_bytes = size_bytes;
        }
    }

    /// Handle a tracked frame acknowledgment from the client.
    pub fn acknowledge(&mut self, frame_id: u32, queue_depth: u32) -> Option<FrameInfo> {
        // Validate the acknowledgement before it can alter flow-control state.
        // A stale acknowledgement must not suspend the current generation.
        let info = self.unacknowledged.remove(&frame_id)?;
        let suspending = queue_depth == SUSPEND_FRAME_ACK_QUEUE_DEPTH;
        if suspending {
            self.suspend_acknowledgements();
        } else {
            self.ack_suspended = false;
            self.client_queue_depth = queue_depth;
        }

        self.total_acked += 1;
        // Edge-trigger after the remove/clear so an ack that releases
        // backpressure logs.
        self.emit_state_transitions();
        Some(info)
    }

    /// Number of frames in flight
    #[expect(
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "frame count will never exceed u32::MAX"
    )]
    pub fn in_flight(&self) -> u32 {
        self.unacknowledged.len() as u32
    }

    /// Check if backpressure should be applied
    pub fn should_backpressure(&self) -> bool {
        let max_in_flight = self.max_in_flight();
        !self.ack_suspended && max_in_flight != 0 && self.in_flight() >= max_in_flight
    }

    /// Get client queue depth
    pub fn client_queue_depth(&self) -> u32 {
        self.client_queue_depth
    }

    /// Check if acknowledgments are suspended
    pub fn is_ack_suspended(&self) -> bool {
        self.ack_suspended
    }

    /// Get total frames sent
    pub fn total_sent(&self) -> u64 {
        self.total_sent
    }

    /// Get total frames acknowledged
    pub fn total_acked(&self) -> u64 {
        self.total_acked
    }

    fn suspend_acknowledgements(&mut self) {
        if !self.ack_suspended {
            self.suspension_outstanding = self.unacknowledged.keys().copied().collect();
            self.suspension_first_frame_id = Some(self.next_frame_id);
        }
        self.ack_suspended = true;
        self.client_queue_depth = 0;
        self.unacknowledged.clear();
    }

    /// A valid suspend request is independent of whether an RTT sample is tracked.
    fn suspend_from_untracked_ack(&mut self, frame_id: u32) -> bool {
        let issued = frame_id.wrapping_sub(self.generation_first_frame_id)
            < self.next_frame_id.wrapping_sub(self.generation_first_frame_id);
        if !issued {
            return false;
        }
        self.suspend_acknowledgements();
        self.emit_state_transitions();
        true
    }

    /// Resume only for a frame outstanding at suspension or issued during it.
    /// Already-acknowledged frames cannot change the current flow-control state.
    fn resume_from_untracked_ack(&mut self, frame_id: u32, queue_depth: u32) -> bool {
        if !self.ack_suspended || queue_depth == SUSPEND_FRAME_ACK_QUEUE_DEPTH {
            return false;
        }
        let issued_during_suspension = self
            .suspension_first_frame_id
            .is_some_and(|first| frame_id.wrapping_sub(first) < self.next_frame_id.wrapping_sub(first));
        if !self.suspension_outstanding.contains(&frame_id) && !issued_during_suspension {
            return false;
        }
        self.suspension_outstanding.clear();
        self.suspension_first_frame_id = None;
        self.ack_suspended = false;
        self.client_queue_depth = queue_depth;
        self.emit_state_transitions();
        true
    }

    fn expire(&mut self, sent_before: Instant) -> Vec<FrameInfo> {
        let mut expired = Vec::new();
        self.unacknowledged.retain(|_, info| {
            let waiting = sent_before <= info.sent_at;
            if !waiting {
                expired.push(info.clone());
            }
            waiting
        });
        self.emit_state_transitions();
        expired
    }

    /// Discard pending frames for a graphics reset without ending the DVC generation.
    /// Previously issued frames can still be named by delayed suspend ACKs.
    /// A suspension outlives the reset.
    /// The client does not repeat SUSPEND_FRAME_ACKNOWLEDGEMENT after RDPGFX_RESET_GRAPHICS_PDU.
    fn clear_pending_frames(&mut self) {
        self.unacknowledged.clear();
        self.client_queue_depth = 0;
        self.last_backpressure_state = false;
    }

    /// Discard pending frames and any suspension ahead of a new capability exchange.
    fn clear_acknowledgement_state(&mut self) {
        self.clear_pending_frames();
        self.ack_suspended = false;
        self.suspension_outstanding.clear();
        self.suspension_first_frame_id = None;
        self.last_ack_suspended_state = false;
    }

    /// Clear per-channel tracking while preserving operator config and the connection ceiling.
    pub fn clear(&mut self) {
        self.clear_acknowledgement_state();
        self.generation_first_frame_id = self.next_frame_id;
    }
}

/// Typed reason why an encoded frame could not be submitted to EGFX.
///
/// Backpressure is an expected transient flow-control condition. Callers must
/// not treat it as an encoder or channel failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameSubmissionError {
    /// EGFX capability negotiation has not completed or the channel is closed.
    NotReady,
    /// The negotiated client capability does not include AVC420.
    Avc420Unsupported,
    /// The negotiated client capability does not include AVC444.
    Avc444Unsupported,
    /// The negotiated client capability does not include HEVC420.
    Hevc420Unsupported,
    /// The negotiated client capability does not include HEVC444.
    Hevc444Unsupported,
    /// The acknowledgement window is full.
    Backpressured {
        frames_in_flight: u32,
        max_frames_in_flight: u32,
    },
    /// The requested surface does not exist.
    UnknownSurface { surface_id: u16 },
    /// The requested frame does not satisfy the EGFX framing rules.
    InvalidFrame,
    /// The requested bitmap cache slot holds no entry.
    UnknownCacheSlot { cache_slot: u16 },
}

impl core::fmt::Display for FrameSubmissionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotReady => f.write_str("EGFX channel is not ready"),
            Self::Avc420Unsupported => f.write_str("AVC420 is not supported by the client"),
            Self::Avc444Unsupported => f.write_str("AVC444 is not supported by the client"),
            Self::Hevc420Unsupported => f.write_str("HEVC420 is not supported by the client"),
            Self::Hevc444Unsupported => f.write_str("HEVC444 is not supported by the client"),
            Self::Backpressured {
                frames_in_flight,
                max_frames_in_flight,
            } => write!(
                f,
                "EGFX acknowledgement window is full ({frames_in_flight}/{max_frames_in_flight})"
            ),
            Self::UnknownSurface { surface_id } => write!(f, "unknown EGFX surface {surface_id}"),
            Self::InvalidFrame => f.write_str("EGFX frame does not satisfy the negotiated framing rules"),
            Self::UnknownCacheSlot { cache_slot } => write!(f, "EGFX bitmap cache slot {cache_slot} is empty"),
        }
    }
}

impl core::error::Error for FrameSubmissionError {}

// ============================================================================
// Capability Negotiation
// ============================================================================

/// Codec capabilities determined from negotiation
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct CodecCapabilities {
    /// AVC420 (H.264 4:2:0) is available
    pub avc420: bool,
    /// AVC444 (H.264 4:4:4) is available
    pub avc444: bool,
    /// The negotiated capability set promises AVC420 in the same frame as other codecs
    ///
    /// MS-RDPEGFX [2.2.3.7] (`RDPGFX_CAPSET_VERSION104`) requires that of a
    /// client that did not set `AVC_DISABLED` at capability version 10.4, and
    /// [2.2.3.8], [2.2.3.9] and [2.2.3.10] carry it to 10.5, 10.6 and 10.7.
    /// Earlier versions make no such promise.
    ///
    /// [2.2.3.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/be5ea8da-44db-478d-b55c-d42d82f11d26
    /// [2.2.3.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/8fc20f1e-e63e-4b13-a546-22fba213ad83
    /// [2.2.3.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/8d489900-e903-4778-bb83-691c5ab719d5
    /// [2.2.3.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/ba94595b-04de-4fbd-8ee4-89d8ff8f5cf1
    pub avc420_in_mixed_frames: bool,
    /// The bitmap cache is constrained to 16 MB and 4,096 slots, not 100 MB and 25,600 slots ([MS-RDPEGFX] 3.3.1.4).
    ///
    /// Set by `SMALL_CACHE`, by `THINCLIENT` in versions 8 and 8.1, and by version 10.3, which has no flag for it.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    pub small_cache: bool,
    /// The client's capability set has a thin client flag
    ///
    /// That is `THINCLIENT` in versions 8 and 8.1 ([2.2.3.1] `RDPGFX_CAPSET_VERSION8`, [2.2.3.2]
    /// `RDPGFX_CAPSET_VERSION81`) and `AVC_THINCLIENT` in 10.3 and later ([2.2.3.6] `RDPGFX_CAPSET_VERSION103`).
    /// Versions 10, 10.1 and 10.2 have no such flag, so this is false for them.
    /// The confirm carries the client's flag whether or not the server's own set has it, so this reports what the
    /// client sent.
    /// The one exception is AVC_THINCLIENT beside AVC_DISABLED, which [2.2.3.6] says MUST NOT happen, and the confirm
    /// then drops AVC_THINCLIENT.
    ///
    /// [2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/027dd8eb-a066-42e8-ad65-2e0314c4dce5
    /// [2.2.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/487e57cc-cd16-44c4-add8-60b84bf6d9e4
    /// [2.2.3.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/fef125c5-60be-43af-8ad1-2158761f4b32
    pub thin_client: bool,
    /// RemoteFX Progressive is available
    ///
    /// False when the negotiated capability set has `RDPGFX_CAPS_FLAG_THINCLIENT`.
    /// MS-RDPEGFX [2.2.3.1] (`RDPGFX_CAPSET_VERSION8`) defines the flag for version 8.0, and [2.2.3.2]
    /// (`RDPGFX_CAPSET_VERSION81`) gives it the same meaning for 8.1.
    /// For such a client the RemoteFX Codec "MUST be used in place of the RemoteFX Progressive Codec".
    /// `RDPGFX_CAPS_FLAG_AVC_THINCLIENT` of 10.3 and later ([2.2.3.6], `RDPGFX_CAPSET_VERSION103`) is a different flag,
    /// a preference for AVC in YUV444 mode, and doesn't clear this.
    ///
    /// [2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/027dd8eb-a066-42e8-ad65-2e0314c4dce5
    /// [2.2.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/487e57cc-cd16-44c4-add8-60b84bf6d9e4
    /// [2.2.3.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/fef125c5-60be-43af-8ad1-2158761f4b32
    pub remotefx_progressive: bool,
    /// HEVC420 (H.265 4:2:0) is available (`V11_2` and later with [`CapabilitiesV11Flags::HEVC_ENABLE`]).
    pub hevc420: bool,
    /// HEVC444 (H.265 4:4:4) is available (`V11_5` with `HEVC_ENABLE | HEVC_I444`).
    pub hevc444: bool,
    /// Whether `RDPGFX_HEVC_BITMAP_STREAM` includes the 1-byte `frameAttributes` field (`V11_3` and `V11_5`).
    pub hevc_frame_attributes: bool,
}

impl CodecCapabilities {
    /// Extract codec capabilities from a capability set
    fn from_capability_set(cap: &CapabilitySet) -> Self {
        match cap {
            // MS-RDPEGFX 3.3.1.4 caps the bitmap cache at 16 MB when the confirm holds THINCLIENT or SMALL_CACHE.
            CapabilitySet::V8 { flags } => Self {
                avc420: false,
                avc444: false,
                avc420_in_mixed_frames: false,
                small_cache: flags.intersects(CapabilitiesV8Flags::SMALL_CACHE | CapabilitiesV8Flags::THIN_CLIENT),
                thin_client: flags.contains(CapabilitiesV8Flags::THIN_CLIENT),
                remotefx_progressive: !flags.contains(CapabilitiesV8Flags::THIN_CLIENT),
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
            CapabilitySet::V8_1 { flags } => Self {
                avc420: flags.contains(CapabilitiesV81Flags::AVC420_ENABLED),
                avc444: false,
                avc420_in_mixed_frames: false,
                small_cache: flags.intersects(CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::THIN_CLIENT),
                thin_client: flags.contains(CapabilitiesV81Flags::THIN_CLIENT),
                remotefx_progressive: !flags.contains(CapabilitiesV81Flags::THIN_CLIENT),
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
            CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => Self {
                avc420: !flags.contains(CapabilitiesV10Flags::AVC_DISABLED),
                avc444: !flags.contains(CapabilitiesV10Flags::AVC_DISABLED),
                avc420_in_mixed_frames: false,
                small_cache: flags.contains(CapabilitiesV10Flags::SMALL_CACHE),
                thin_client: false,
                remotefx_progressive: true,
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
            CapabilitySet::V10_1 => Self {
                avc420: true,
                avc444: true,
                avc420_in_mixed_frames: false,
                small_cache: false,
                thin_client: false,
                remotefx_progressive: true,
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
            CapabilitySet::V10_3 { flags } => Self {
                avc420: !flags.contains(CapabilitiesV103Flags::AVC_DISABLED),
                avc444: !flags.contains(CapabilitiesV103Flags::AVC_DISABLED),
                avc420_in_mixed_frames: false,
                // MS-RDPEGFX 3.3.1.4: version 10.3 always constrains the cache to 16 MB, and it has no flag for it.
                small_cache: true,
                thin_client: flags.contains(CapabilitiesV103Flags::AVC_THIN_CLIENT),
                remotefx_progressive: true,
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
            CapabilitySet::V10_4 { flags }
            | CapabilitySet::V10_5 { flags }
            | CapabilitySet::V10_6 { flags }
            | CapabilitySet::V10_6Err { flags } => Self {
                avc420: !flags.contains(CapabilitiesV104Flags::AVC_DISABLED),
                avc444: !flags.contains(CapabilitiesV104Flags::AVC_DISABLED),
                avc420_in_mixed_frames: !flags.contains(CapabilitiesV104Flags::AVC_DISABLED),
                small_cache: flags.contains(CapabilitiesV104Flags::SMALL_CACHE),
                thin_client: flags.contains(CapabilitiesV104Flags::AVC_THIN_CLIENT),
                remotefx_progressive: true,
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
            CapabilitySet::V10_7 { flags } => Self {
                avc420: !flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
                avc444: !flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
                avc420_in_mixed_frames: !flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
                small_cache: flags.contains(CapabilitiesV107Flags::SMALL_CACHE),
                thin_client: flags.contains(CapabilitiesV107Flags::AVC_THIN_CLIENT),
                remotefx_progressive: true,
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
            CapabilitySet::V11_1 { flags } => {
                let avc = !flags.contains(CapabilitiesV11Flags::AVC_DISABLED);
                Self {
                    avc420: avc,
                    avc444: avc,
                    avc420_in_mixed_frames: avc,
                    small_cache: flags.contains(CapabilitiesV11Flags::SMALL_CACHE),
                    thin_client: flags.contains(CapabilitiesV11Flags::AVC_THIN_CLIENT),
                    remotefx_progressive: true,
                    hevc420: false,
                    hevc444: false,
                    hevc_frame_attributes: false,
                }
            }
            CapabilitySet::V11_2 { flags } => {
                let avc = !flags.contains(CapabilitiesV11Flags::AVC_DISABLED);
                Self {
                    avc420: avc,
                    avc444: avc,
                    avc420_in_mixed_frames: avc,
                    small_cache: flags.contains(CapabilitiesV11Flags::SMALL_CACHE),
                    thin_client: flags.contains(CapabilitiesV11Flags::AVC_THIN_CLIENT),
                    remotefx_progressive: true,
                    hevc420: flags.contains(CapabilitiesV11Flags::HEVC_ENABLE),
                    hevc444: false,
                    hevc_frame_attributes: false,
                }
            }
            CapabilitySet::V11_3 { flags } => {
                let avc = !flags.contains(CapabilitiesV11Flags::AVC_DISABLED);
                Self {
                    avc420: avc,
                    avc444: avc,
                    avc420_in_mixed_frames: avc,
                    small_cache: flags.contains(CapabilitiesV11Flags::SMALL_CACHE),
                    thin_client: flags.contains(CapabilitiesV11Flags::AVC_THIN_CLIENT),
                    remotefx_progressive: true,
                    hevc420: flags.contains(CapabilitiesV11Flags::HEVC_ENABLE),
                    hevc444: false,
                    hevc_frame_attributes: true,
                }
            }
            CapabilitySet::V11_5 { flags } => {
                let avc = !flags.contains(CapabilitiesV11Flags::AVC_DISABLED);
                let hevc = flags.contains(CapabilitiesV11Flags::HEVC_ENABLE);
                Self {
                    avc420: avc,
                    avc444: avc,
                    avc420_in_mixed_frames: avc,
                    small_cache: flags.contains(CapabilitiesV11Flags::SMALL_CACHE),
                    thin_client: flags.contains(CapabilitiesV11Flags::AVC_THIN_CLIENT),
                    remotefx_progressive: true,
                    hevc420: hevc,
                    hevc444: hevc && flags.contains(CapabilitiesV11Flags::HEVC_I444),
                    hevc_frame_attributes: true,
                }
            }
            // Windows App turns AVC on once a server confirms one of these versions (see "Confirmation" in
            // crates/ironrdp-egfx/PROTOCOL.md), which lets the server send AVC but does not require it, and reads no
            // other codec or cache flag from the set. The server therefore takes the choices that ask nothing of the
            // client: no AVC, no progressive RemoteFX, and the small cache.
            CapabilitySet::V12_1 { .. } | CapabilitySet::V12_2 { .. } => Self {
                avc420: false,
                avc444: false,
                avc420_in_mixed_frames: false,
                small_cache: true,
                thin_client: false,
                remotefx_progressive: false,
                hevc420: false,
                hevc444: false,
                hevc_frame_attributes: false,
            },
        }
    }
}

/// Priority order for capability negotiation (highest to lowest)
fn capability_priority(cap: &CapabilitySet) -> u32 {
    match cap {
        // This server does not implement them, so it picks them only when nothing else matches.
        CapabilitySet::V12_1 { .. } | CapabilitySet::V12_2 { .. } => 0,
        CapabilitySet::V11_5 { .. } => 16,
        CapabilitySet::V11_3 { .. } => 15,
        CapabilitySet::V11_2 { .. } => 14,
        CapabilitySet::V11_1 { .. } => 13,
        CapabilitySet::V10_7 { .. } => 12,
        CapabilitySet::V10_6Err { .. } => 11,
        CapabilitySet::V10_6 { .. } => 10,
        CapabilitySet::V10_5 { .. } => 9,
        CapabilitySet::V10_4 { .. } => 8,
        CapabilitySet::V10_3 { .. } => 7,
        CapabilitySet::V10_2 { .. } => 6,
        CapabilitySet::V10_1 => 5,
        CapabilitySet::V10 { .. } => 4,
        CapabilitySet::V8_1 { .. } => 3,
        CapabilitySet::V8 { .. } => 2,
    }
}

/// Negotiate the best capability set between client and server
fn negotiate_capabilities(client_caps: &[CapabilitySet], server_caps: &[CapabilitySet]) -> Option<CapabilitySet> {
    let mut server_sorted: Vec<_> = server_caps.iter().collect();
    server_sorted.sort_by_key(|cap| core::cmp::Reverse(capability_priority(cap)));

    for server_cap in server_sorted {
        for client_cap in client_caps {
            if core::mem::discriminant(client_cap) == core::mem::discriminant(server_cap) {
                return Some(sanitize_capabilities_for_confirm(intersect_flags(
                    client_cap, server_cap,
                )));
            }
        }
    }

    None
}

/// Intersect the client's flags with the server's, keeping the client's constraint flags whatever the server offered.
///
/// A flag that lets the server send more, such as AVC420_ENABLED, is confirmed only when both sets have it.
/// A constraint flag (see `retain_client_constraints`) is confirmed whenever the client sent it, since only the flags of
/// the selected capability set that the RDPGFX_CAPS_CONFIRM_PDU message sends apply to the connection ([1.7] Versioning
/// and Capability Negotiation), and dropping one would free the server from a limit the client asked for.
///
/// [1.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/31c6e2b1-335b-4a75-9454-bb2309958c21
fn intersect_flags(client: &CapabilitySet, server: &CapabilitySet) -> CapabilitySet {
    match (client, server, retain_client_constraints(client.clone())) {
        (CapabilitySet::V8 { flags: cf }, CapabilitySet::V8 { flags: sf }, CapabilitySet::V8 { flags: kept }) => {
            CapabilitySet::V8 {
                flags: (*cf & *sf) | kept,
            }
        }
        (CapabilitySet::V8_1 { flags: cf }, CapabilitySet::V8_1 { flags: sf }, CapabilitySet::V8_1 { flags: kept }) => {
            CapabilitySet::V8_1 {
                flags: (*cf & *sf) | kept,
            }
        }
        (CapabilitySet::V10 { flags: cf }, CapabilitySet::V10 { flags: sf }, CapabilitySet::V10 { flags: kept }) => {
            CapabilitySet::V10 {
                flags: (*cf & *sf) | kept,
            }
        }
        (
            CapabilitySet::V10_2 { flags: cf },
            CapabilitySet::V10_2 { flags: sf },
            CapabilitySet::V10_2 { flags: kept },
        ) => CapabilitySet::V10_2 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V10_3 { flags: cf },
            CapabilitySet::V10_3 { flags: sf },
            CapabilitySet::V10_3 { flags: kept },
        ) => CapabilitySet::V10_3 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V10_4 { flags: cf },
            CapabilitySet::V10_4 { flags: sf },
            CapabilitySet::V10_4 { flags: kept },
        ) => CapabilitySet::V10_4 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V10_5 { flags: cf },
            CapabilitySet::V10_5 { flags: sf },
            CapabilitySet::V10_5 { flags: kept },
        ) => CapabilitySet::V10_5 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V10_6 { flags: cf },
            CapabilitySet::V10_6 { flags: sf },
            CapabilitySet::V10_6 { flags: kept },
        ) => CapabilitySet::V10_6 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V10_6Err { flags: cf },
            CapabilitySet::V10_6Err { flags: sf },
            CapabilitySet::V10_6Err { flags: kept },
        ) => CapabilitySet::V10_6Err {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V10_7 { flags: cf },
            CapabilitySet::V10_7 { flags: sf },
            CapabilitySet::V10_7 { flags: kept },
        ) => CapabilitySet::V10_7 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V11_1 { flags: cf },
            CapabilitySet::V11_1 { flags: sf },
            CapabilitySet::V11_1 { flags: kept },
        ) => CapabilitySet::V11_1 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V11_2 { flags: cf },
            CapabilitySet::V11_2 { flags: sf },
            CapabilitySet::V11_2 { flags: kept },
        ) => CapabilitySet::V11_2 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V11_3 { flags: cf },
            CapabilitySet::V11_3 { flags: sf },
            CapabilitySet::V11_3 { flags: kept },
        ) => CapabilitySet::V11_3 {
            flags: (*cf & *sf) | kept,
        },
        (
            CapabilitySet::V11_5 { flags: cf },
            CapabilitySet::V11_5 { flags: sf },
            CapabilitySet::V11_5 { flags: kept },
        ) => CapabilitySet::V11_5 {
            flags: (*cf & *sf) | kept,
        },
        // V10_1 has no flags; mismatched variants return server as-is.
        _ => server.clone(),
    }
}

/// Ensure a capabilities confirm never combines incompatible AVC flags.
fn sanitize_capabilities_for_confirm(mut capabilities: CapabilitySet) -> CapabilitySet {
    match &mut capabilities {
        CapabilitySet::V10_3 { flags } => {
            if flags.contains(CapabilitiesV103Flags::AVC_DISABLED) {
                flags.remove(CapabilitiesV103Flags::AVC_THIN_CLIENT);
            }
        }
        CapabilitySet::V10_4 { flags }
        | CapabilitySet::V10_5 { flags }
        | CapabilitySet::V10_6 { flags }
        | CapabilitySet::V10_6Err { flags } => {
            if flags.contains(CapabilitiesV104Flags::AVC_DISABLED) {
                flags.remove(CapabilitiesV104Flags::AVC_THIN_CLIENT);
            }
        }
        CapabilitySet::V10_7 { flags } => {
            if flags.contains(CapabilitiesV107Flags::AVC_DISABLED) {
                flags.remove(CapabilitiesV107Flags::AVC_THIN_CLIENT);
            }
        }
        CapabilitySet::V11_1 { flags }
        | CapabilitySet::V11_2 { flags }
        | CapabilitySet::V11_3 { flags }
        | CapabilitySet::V11_5 { flags }
            if flags.contains(CapabilitiesV11Flags::AVC_DISABLED) =>
        {
            flags.remove(CapabilitiesV11Flags::AVC_THIN_CLIENT);
        }
        _ => {}
    }

    capabilities
}

/// Keep only the client's constraint flags, which a confirm carries whether or not the server offered them.
///
/// THINCLIENT, SMALL_CACHE, AVC_DISABLED and SCALEDMAP_DISABLE only limit what the server sends, so they're kept.
/// AVC_THINCLIENT is kept too: [2.2.3.6] RDPGFX_CAPSET_VERSION103 makes it a client preference that binds the server
/// to nothing.
/// AVC420_ENABLED, which would let the server send AVC420, is dropped.
/// So is a bit the version's capability set doesn't define, such as one beyond the four flags of [2.2.3.10]
/// RDPGFX_CAPSET_VERSION107.
/// When the server offered the version, `intersect_flags` adds the flags both sets have.
///
/// [2.2.3.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/fef125c5-60be-43af-8ad1-2158761f4b32
/// [2.2.3.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/ba94595b-04de-4fbd-8ee4-89d8ff8f5cf1
fn retain_client_constraints(mut capabilities: CapabilitySet) -> CapabilitySet {
    match &mut capabilities {
        CapabilitySet::V8 { flags } => *flags &= CapabilitiesV8Flags::THIN_CLIENT | CapabilitiesV8Flags::SMALL_CACHE,
        CapabilitySet::V8_1 { flags } => {
            *flags &= CapabilitiesV81Flags::THIN_CLIENT | CapabilitiesV81Flags::SMALL_CACHE;
        }
        CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
            *flags &= CapabilitiesV10Flags::SMALL_CACHE | CapabilitiesV10Flags::AVC_DISABLED;
        }
        CapabilitySet::V10_1 => {}
        CapabilitySet::V10_3 { flags } => {
            *flags &= CapabilitiesV103Flags::AVC_DISABLED | CapabilitiesV103Flags::AVC_THIN_CLIENT;
        }
        CapabilitySet::V10_4 { flags }
        | CapabilitySet::V10_5 { flags }
        | CapabilitySet::V10_6 { flags }
        | CapabilitySet::V10_6Err { flags } => {
            *flags &= CapabilitiesV104Flags::SMALL_CACHE
                | CapabilitiesV104Flags::AVC_DISABLED
                | CapabilitiesV104Flags::AVC_THIN_CLIENT;
        }
        CapabilitySet::V10_7 { flags } => {
            *flags &= CapabilitiesV107Flags::SMALL_CACHE
                | CapabilitiesV107Flags::AVC_DISABLED
                | CapabilitiesV107Flags::AVC_THIN_CLIENT
                | CapabilitiesV107Flags::SCALEDMAP_DISABLE;
        }
        CapabilitySet::V11_1 { flags }
        | CapabilitySet::V11_2 { flags }
        | CapabilitySet::V11_3 { flags }
        | CapabilitySet::V11_5 { flags } => {
            *flags &= CapabilitiesV11Flags::SMALL_CACHE
                | CapabilitiesV11Flags::AVC_DISABLED
                | CapabilitiesV11Flags::AVC_THIN_CLIENT
                | CapabilitiesV11Flags::SCALEDMAP_DISABLE;
        }
        // These versions carry encoder contexts rather than flags.
        CapabilitySet::V12_1 { .. } | CapabilitySet::V12_2 { .. } => {}
    }

    capabilities
}

// ============================================================================
// Handler Trait
// ============================================================================

/// Handler trait for server-side EGFX events
///
/// Implement this trait to receive callbacks when the EGFX channel state changes
/// or when client messages are received.
pub trait GraphicsPipelineHandler: Send {
    /// Called when the client advertises its capabilities
    ///
    /// This is informational - the server will automatically negotiate
    /// based on [`preferred_capabilities()`](Self::preferred_capabilities).
    fn capabilities_advertise(&mut self, pdu: &CapabilitiesAdvertisePdu);

    /// Called when the EGFX channel is ready to send frames
    ///
    /// At this point, capability negotiation is complete.
    /// The handler should create surfaces and start sending frames.
    fn on_ready(&mut self, negotiated: &CapabilitySet);

    /// Called with the capability set the server is about to confirm, before
    /// the CapabilitiesConfirm is queued.
    ///
    /// Return `false` to decline the graphics pipeline for this client: no
    /// CapabilitiesConfirm is sent, [`on_ready`](Self::on_ready) is not called,
    /// and the server stays waiting for capabilities. MS-RDPEGFX has no decline
    /// PDU; an unconfirmed pipeline is the state a client is in before the
    /// server answers, and clients render the session's other graphics output
    /// (bitmap updates) in it. Decline when the server can't produce anything
    /// the client can decode, for example a server that only encodes H.264 and
    /// a client that advertised `AVC_DISABLED` on every capability set.
    /// Confirming the pipeline and then sending bitmap updates instead is a
    /// protocol error some clients disconnect on (Windows App for Android
    /// does, about two seconds after activation).
    ///
    /// The default accepts every negotiated set.
    fn accept_capabilities(&mut self, negotiated: &CapabilitySet) -> bool {
        let _ = negotiated;
        true
    }

    /// Called when a frame has been acknowledged by the client
    ///
    /// `total_frames_decoded` is the client's running decoded-frame count
    /// (MS-RDPEGFX 2.2.2.13), for decode-backlog flow control.
    fn on_frame_ack(&mut self, frame_id: u32, queue_depth: u32, total_frames_decoded: u32) {
        let _ = frame_id;
        let _ = queue_depth;
        let _ = total_frames_decoded;
    }

    /// Called when QoE metrics are received from client (V10+)
    fn on_qoe_metrics(&mut self, _metrics: QoeMetrics) {}

    /// Called when a surface is created
    fn on_surface_created(&mut self, _surface: &Surface) {}

    /// Called when a surface is deleted
    fn on_surface_deleted(&mut self, _surface_id: u16) {}

    /// Called when the EGFX channel is closed
    fn on_close(&mut self) {}

    /// Returns the server's preferred capabilities
    ///
    /// Override this to customize codec support. The default declares every
    /// capability version this build can interpret, in priority order, with
    /// H.264 enabled from V8.1 up (V10 and later enable AVC by the absence
    /// of `AVC_DISABLED`). Declaring the complete ladder matters because
    /// negotiation matches exact versions: a client advertising only a
    /// mid-tier version (Windows App builds do) would otherwise fail to
    /// negotiate any V10-level set and lose H.264 or the channel entirely.
    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        vec![
            CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_6Err {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_6 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_5 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_4 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_3 {
                // V10.3 defines no SMALL_CACHE flag; empty means AVC enabled.
                flags: CapabilitiesV103Flags::empty(),
            },
            CapabilitySet::V10_2 {
                flags: CapabilitiesV10Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_1,
            CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::SMALL_CACHE,
            },
            CapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
            },
            CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            },
        ]
    }

    /// Returns the maximum frames in flight before backpressure
    fn max_frames_in_flight(&self) -> u32 {
        DEFAULT_MAX_FRAMES_IN_FLIGHT
    }

    /// Called when client offers to import cached bitmaps
    ///
    /// Return the list of cache slot IDs to accept.
    /// The Nth slot is assigned to the Nth entry of the offer, and the reply tells the client that the first N entries
    /// were imported (MS-RDPEGFX 2.2.2.17).
    /// Each slot must lie in the cache, which is 1 to 25,600, or 1 to 4,096 under a 16 MB cache (3.3.1.4).
    /// The server records each valid slot as filled, so [`GraphicsPipelineServer::try_send_cache_to_surface()`] and
    /// [`GraphicsPipelineServer::try_send_evict_cache_entry()`] can refer to it.
    /// The reply carries the list as returned, so a slot outside the cache reaches the client.
    /// That is the handler's error.
    /// IronRDP's client skips such a slot, and FreeRDP's client fails the reply for a slot above its slot table.
    /// The server records nothing for it.
    /// Default rejects all (returns empty).
    fn on_cache_import_offer(&mut self, _offer: &CacheImportOfferPdu) -> Vec<u16> {
        vec![]
    }
}

// ============================================================================
// Server State Machine
// ============================================================================

/// Server state machine states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerState {
    /// Waiting for client CapabilitiesAdvertise
    WaitingForCapabilities,
    /// Channel is ready, can send frames
    Ready,
    /// Performing a resize operation
    Resizing,
    /// Channel has been closed
    Closed,
}

// ============================================================================
// Graphics Pipeline Server
// ============================================================================

/// Server for the Graphics Pipeline Virtual Channel (EGFX)
///
/// This server handles capability negotiation, surface management,
/// and H.264 frame transmission to RDP clients per MS-RDPEGFX specification.
pub struct GraphicsPipelineServer {
    handler: Box<dyn GraphicsPipelineHandler>,

    state: ServerState,
    negotiated_caps: Option<CapabilitySet>,
    codec_caps: CodecCapabilities,

    surfaces: Surfaces,
    bitmap_cache: BitmapCacheMap,
    frames: FrameTracker,
    qoe: QoeCollector,

    output_width: u16,
    output_height: u16,
    /// MS-RDPEGFX requires ResetGraphics before any CreateSurface
    reset_graphics_sent: bool,
    output_queue: VecDeque<GfxPdu>,

    /// Stored from DvcProcessor::start() for proactive frame encoding
    channel_id: Option<u32>,

    /// ZGFX compressor state (history buffer shared across frames)
    zgfx_compressor: Compressor,
    /// Whether to compress EGFX output with ZGFX
    compression_mode: CompressionMode,
    /// How much compression one `drain_output()` call may do, in the unit of `set_compression_budget()`.
    /// `None` means no limit.
    compression_budget: Option<usize>,
}

/// Payload for a single tile within a mixed frame.
///
/// Each variant is one surface command, which is a tile in one EGFX codec, a copy from a surface, or a fill.
/// Used with [`GraphicsPipelineServer::send_mixed_frame()`] to pack them into a single `StartFrame`/`EndFrame` pair.
///
/// Marked `#[non_exhaustive]` so future additions can land without a SemVer break for downstream consumers that
/// pattern-match on this enum.
#[non_exhaustive]
pub enum MixedTilePayload {
    /// Lossless ClearCodec tile (text, UI elements, icons).
    /// `bitmap_data` is a pre-encoded ClearCodec bitmap stream.
    /// `destination` uses `ExclusiveRectangle` to match the spec-defined
    /// `WireToSurface1Pdu.destination_rectangle` field type (MS-RDPEGFX
    /// 2.2.1.4.1: right/bottom are exclusive).
    ClearCodec {
        destination: ExclusiveRectangle,
        bitmap_data: Vec<u8>,
    },
    /// RemoteFX Progressive tile (photos, gradients).
    /// `progressive_data` is a valid progressive block stream.
    RemoteFxProgressive {
        codec_context_id: u32,
        progressive_data: Vec<u8>,
    },
    /// H.264 AVC420 tile (video, high-motion content).
    Avc420 {
        regions: Vec<Avc420Region>,
        h264_data: Vec<u8>,
    },
    /// H.264 AVC444 tile (`RFX_AVC444_BITMAP_STREAM`, MS-RDPEGFX 2.2.4.5).
    Avc444(Avc444Tile),
    /// H.264 AVC444v2 tile (`RFX_AVC444V2_BITMAP_STREAM`, MS-RDPEGFX 2.2.4.6).
    ///
    /// Identical on the wire to [`MixedTilePayload::Avc444`] except for how
    /// the client combines the two views, so it takes the same [`Avc444Tile`].
    Avc444v2(Avc444Tile),
    /// A copy from a surface to the one the tile is for (`RDPGFX_SURFACE_TO_SURFACE_PDU`, MS-RDPEGFX [2.2.2.5]).
    ///
    /// It has no codec, so it never makes a frame a mix of codecs.
    /// `source_rectangle` and `destination_points` follow the rules of
    /// [`GraphicsPipelineServer::try_send_surface_to_surface()`].
    ///
    /// [2.2.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/0b19d058-fff0-43e5-8671-8c4186d60529
    SurfaceCopy {
        source_surface_id: u16,
        source_rectangle: ExclusiveRectangle,
        destination_points: Vec<Point>,
    },
    /// Rectangles of one color (`RDPGFX_SOLIDFILL_PDU`, MS-RDPEGFX [2.2.2.4]).
    ///
    /// Like a copy it has no codec, so it never makes a frame a mix of codecs.
    /// What MS-RDPEGFX 2.2.3.7 promises from capability version 10.4 on is AVC420 in an `RDPGFX_WIRE_TO_SURFACE_PDU_1`
    /// in the same frame as other codecs.
    /// A fill is a message of its own that names no codec, so a frame of AVC420 tiles and fills doesn't depend on it.
    /// `fill_pixel` and `rectangles` follow the rules of [`GraphicsPipelineServer::try_send_solid_fill()`].
    ///
    /// [2.2.2.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/d696ab07-fd47-42f6-a601-c8b6fae26577
    SolidFill {
        fill_pixel: Color,
        rectangles: Vec<ExclusiveRectangle>,
    },
}

/// The tiles for one surface in a frame that draws on several, see
/// [`GraphicsPipelineServer::send_mixed_frame_on_surfaces()`].
pub struct SurfaceTiles {
    pub surface_id: u16,
    pub tiles: Vec<MixedTilePayload>,
}

/// One H.264 sub-stream of an [`Avc444Tile`]: the regions it covers and its
/// data, which together are one `RFX_AVC420_BITMAP_STREAM`.
pub struct Avc444SubStream {
    pub regions: Vec<Avc420Region>,
    pub data: Vec<u8>,
}

/// The fields of an AVC444 or AVC444v2 tile in a mixed-codec frame.
///
/// They mirror [`GraphicsPipelineServer::send_avc444v2_frame()`]: `encoding` is
/// the LC value, and the second sub-stream, `stream2`, is present exactly when it
/// is `LUMA_AND_CHROMA`. The regions and the data of the second sub-stream travel
/// together in one [`Avc444SubStream`], so a tile can't hold one without the
/// other. Each sub-stream keeps its own regions because each is a full
/// `RFX_AVC420_BITMAP_STREAM`.
///
/// MS-RDPEGFX 2.2.3.7 guarantees same-frame mixing only for AVC in YUV420
/// mode, so no capability version promises that a client decodes AVC444 next to
/// other codecs. [`GraphicsPipelineServer::send_mixed_frame()`] still holds it
/// to the 10.4 floor that applies to AVC420, which you can check beforehand with
/// [`CodecCapabilities::avc420_in_mixed_frames`] from
/// [`GraphicsPipelineServer::codec_capabilities()`], and you should test the
/// clients you target. An LC `CHROMA` update is combined with previously decoded luma
/// (2.2.4.5), so it must not cover an area another codec has repainted since
/// that area's last luma update.
pub struct Avc444Tile {
    pub encoding: Encoding,
    pub stream1_regions: Vec<Avc420Region>,
    pub stream1_data: Vec<u8>,
    pub stream2: Option<Avc444SubStream>,
}

/// A pre-encoded RDP 6.0 Planar bitmap and its destination in a logical frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanarRegion {
    pub destination: ExclusiveRectangle,
    pub bitmap_data: Vec<u8>,
    /// One byte per pixel in row-major order, or `None` to preserve window opacity.
    ///
    /// INVARIANT: when `Some`, `alpha.len()` equals the pixel area of `destination`.
    pub alpha: Option<Vec<u8>>,
}

impl GraphicsPipelineServer {
    /// Create a new GraphicsPipelineServer
    pub fn new(handler: Box<dyn GraphicsPipelineHandler>) -> Self {
        let max_frames = handler.max_frames_in_flight();
        let mut frames = FrameTracker::new();
        frames.set_max_in_flight(max_frames);

        Self {
            handler,
            state: ServerState::WaitingForCapabilities,
            negotiated_caps: None,
            codec_caps: CodecCapabilities::default(),
            surfaces: Surfaces::new(),
            bitmap_cache: BitmapCacheMap::default(),
            frames,
            qoe: QoeCollector::new(),
            output_width: 0,
            output_height: 0,
            reset_graphics_sent: false,
            output_queue: VecDeque::new(),
            channel_id: None,
            zgfx_compressor: Compressor::new(),
            compression_mode: CompressionMode::Never,
            compression_budget: None,
        }
    }

    /// Reset all state owned by one DVC channel generation.
    fn reset_channel_state(&mut self) {
        self.negotiated_caps = None;
        self.codec_caps = CodecCapabilities::default();
        self.surfaces = Surfaces::new();
        self.bitmap_cache.clear();
        self.frames.clear();
        self.output_width = 0;
        self.output_height = 0;
        self.reset_graphics_sent = false;
        self.output_queue.clear();
        self.channel_id = None;
        self.zgfx_compressor = Compressor::new();
        self.qoe.clear();
    }

    /// Create a server with ZGFX compression enabled for output.
    ///
    /// When `compression_mode` is `Auto` or `Always`, `drain_output()` will
    /// compress PDUs before ZGFX wrapping, reducing bandwidth at the cost
    /// of CPU. The compressor maintains a sliding history window across
    /// frames for back-reference efficiency. `WireToSurface1` PDUs carrying
    /// AVC420, AVC444 or AVC444v2 are sent uncompressed in both modes, since
    /// H.264 is already entropy coded; their bytes still enter the history.
    /// The trade-off is that a byte-identical repeat of an earlier H.264 PDU,
    /// such as a periodic keyframe of an unchanged screen, is sent in full where
    /// ZGFX would have matched it against the history.
    pub fn with_compression(handler: Box<dyn GraphicsPipelineHandler>, compression_mode: CompressionMode) -> Self {
        let mut server = Self::new(handler);
        server.compression_mode = compression_mode;
        server
    }

    /// Limit how much one `drain_output()` call compresses, or lift the limit with `None`, the default.
    ///
    /// Compressing uses up one byte of `budget` for each byte of compressed output and one for each ten bytes of input.
    /// The time of the call follows that sum roughly, within a factor of about two between common kinds of data.
    /// The budget isn't a time limit.
    /// The segment that uses it up is still compressed whole, so a call can exceed the budget by about 80,000.
    ///
    /// The rest of the call's data goes out uncompressed.
    /// That costs bandwidth, and the most for data that would have shrunk the most.
    /// It also isn't matched against later, so sending the same data again soon doesn't get the saving back.
    ///
    /// Every call starts afresh, including the one `process()` makes for each message from the client.
    ///
    /// Applies in the `Auto` and `Always` compression modes.
    pub fn set_compression_budget(&mut self, budget: Option<usize>) {
        self.compression_budget = budget;
    }

    /// Set desktop output dimensions for ResetGraphics.
    ///
    /// Call before `create_surface()` when the desktop size differs from
    /// the surface size (e.g. 16-pixel alignment padding).
    pub fn set_output_dimensions(&mut self, width: u16, height: u16) {
        self.output_width = width;
        self.output_height = height;
    }

    /// DVC channel ID assigned by DRDYNVC.
    ///
    /// Returns `None` before the channel has been started.
    #[must_use]
    pub fn channel_id(&self) -> Option<u32> {
        self.channel_id
    }

    // ========================================================================
    // State Queries
    // ========================================================================

    /// Check if the server is ready to send frames
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.state == ServerState::Ready
    }

    /// Get the negotiated capability set
    #[must_use]
    pub fn negotiated_capabilities(&self) -> Option<&CapabilitySet> {
        self.negotiated_caps.as_ref()
    }

    /// Get codec capabilities determined from negotiation
    #[must_use]
    pub fn codec_capabilities(&self) -> &CodecCapabilities {
        &self.codec_caps
    }

    /// Check if AVC420 (H.264 4:2:0) is available
    #[must_use]
    pub fn supports_avc420(&self) -> bool {
        self.codec_caps.avc420
    }

    /// Check if AVC444 (H.264 4:4:4) is available
    #[must_use]
    pub fn supports_avc444(&self) -> bool {
        self.codec_caps.avc444
    }

    /// Check if HEVC420 (H.265 4:2:0) is available.
    #[must_use]
    pub fn supports_hevc420(&self) -> bool {
        self.codec_caps.hevc420
    }

    /// Check if HEVC444 (H.265 4:4:4) is available.
    #[must_use]
    pub fn supports_hevc444(&self) -> bool {
        self.codec_caps.hevc444
    }

    /// Check if RemoteFX Progressive is available
    ///
    /// See [`CodecCapabilities::remotefx_progressive`].
    #[must_use]
    pub fn supports_remotefx_progressive(&self) -> bool {
        self.codec_caps.remotefx_progressive
    }

    /// Get the graphics output buffer dimensions
    #[must_use]
    pub fn output_dimensions(&self) -> (u16, u16) {
        (self.output_width, self.output_height)
    }

    // ========================================================================
    // Surface Management
    // ========================================================================

    /// Create a new surface
    ///
    /// Queues CreateSurface PDU and returns the surface ID.
    /// Returns `None` if not ready.
    pub fn create_surface(&mut self, width: u16, height: u16) -> Option<u16> {
        self.create_surface_with_format(width, height, PixelFormat::XRgb)
    }

    /// Create a new surface with specific pixel format
    pub fn create_surface_with_format(&mut self, width: u16, height: u16, pixel_format: PixelFormat) -> Option<u16> {
        if self.state != ServerState::Ready && self.state != ServerState::Resizing {
            return None;
        }

        // MS-RDPEGFX: ResetGraphics MUST precede any CreateSurface.
        // Auto-send on first surface creation if not explicitly sent via resize().
        if !self.reset_graphics_sent {
            let desktop_width = if self.output_width > 0 {
                self.output_width
            } else {
                width
            };
            let desktop_height = if self.output_height > 0 {
                self.output_height
            } else {
                height
            };

            self.output_queue.push_back(GfxPdu::ResetGraphics(ResetGraphicsPdu {
                width: u32::from(desktop_width),
                height: u32::from(desktop_height),
                monitors: primary_monitor(desktop_width, desktop_height),
            }));

            self.output_width = desktop_width;
            self.output_height = desktop_height;
            self.reset_graphics_sent = true;
        }

        let surface_id = self.surfaces.allocate_id();
        let surface = Surface::new(surface_id, width, height, pixel_format);

        self.output_queue.push_back(GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id,
            width,
            height,
            pixel_format,
        }));

        self.handler.on_surface_created(&surface);
        self.surfaces.insert(surface);

        debug!(surface_id, width, height, ?pixel_format, "Created surface");
        Some(surface_id)
    }

    /// Delete a surface
    ///
    /// Queues DeleteSurface PDU. Returns `false` if surface doesn't exist.
    pub fn delete_surface(&mut self, surface_id: u16) -> bool {
        if self.surfaces.remove(surface_id).is_none() {
            return false;
        }

        self.output_queue
            .push_back(GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id }));

        self.handler.on_surface_deleted(surface_id);
        debug!(surface_id, "Deleted surface");
        true
    }

    /// Map a surface to the graphics output buffer
    pub fn map_surface_to_output(&mut self, surface_id: u16, origin_x: u32, origin_y: u32) -> bool {
        let Some(surface) = self.surfaces.get_mut(surface_id) else {
            return false;
        };

        surface.is_mapped = true;
        surface.output_origin_x = origin_x;
        surface.output_origin_y = origin_y;

        self.output_queue
            .push_back(GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
                surface_id,
                output_origin_x: origin_x,
                output_origin_y: origin_y,
            }));

        debug!(surface_id, origin_x, origin_y, "Mapped surface to output");
        true
    }

    /// Present a surface in a RemoteApp window instead of on the output, as Enhanced RemoteApp
    /// does ([MS-RDPEGFX] 2.2.2.20 RDPGFX_MAP_SURFACE_TO_WINDOW_PDU).
    ///
    /// `mapped_width` and `mapped_height` are the part of the surface the window shows. Returns
    /// `false`, and queues nothing, for an unknown surface or a mapped size that is zero or larger
    /// than the surface, which a client would reject.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/2ec1357c-ee65-4d9b-89f3-8fc49348c92a
    pub fn map_surface_to_window(
        &mut self,
        surface_id: u16,
        window_id: u64,
        mapped_width: u32,
        mapped_height: u32,
    ) -> bool {
        let Some(surface) = self.surfaces.get(surface_id) else {
            return false;
        };
        if !(1..=u32::from(surface.width)).contains(&mapped_width)
            || !(1..=u32::from(surface.height)).contains(&mapped_height)
        {
            return false;
        }

        self.output_queue
            .push_back(GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
                surface_id,
                window_id,
                mapped_width,
                mapped_height,
            }));

        debug!(
            surface_id,
            window_id, mapped_width, mapped_height, "Mapped surface to window"
        );
        true
    }

    /// Map a full surface to a RemoteApp window with client-side scaling
    /// ([MS-RDPEGFX 2.2.2.23], "RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU").
    ///
    /// Maps the full surface dimensions to `target_width` × `target_height`.
    /// Call [`Self::map_surface_region_to_scaled_window`] when only a leading sub-region of an aligned
    /// surface (such as a 16-aligned AVC420 surface) contains active pixels.
    ///
    /// [MS-RDPEGFX 2.2.2.23]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/22fc0ec7-38ce-4d9d-ad6d-93a0e9f3c38c
    pub fn map_surface_to_scaled_window(
        &mut self,
        surface_id: u16,
        window_id: u64,
        target_width: u32,
        target_height: u32,
    ) -> bool {
        let Some(surface) = self.surfaces.get(surface_id) else {
            return false;
        };
        let mapped_width = u32::from(surface.width);
        let mapped_height = u32::from(surface.height);
        self.map_surface_region_to_scaled_window(
            surface_id,
            window_id,
            mapped_width,
            mapped_height,
            target_width,
            target_height,
        )
    }

    /// Map a leading surface sub-region to a RAIL window with client-side scaling
    /// ([MS-RDPEGFX 2.2.2.23], "RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU").
    ///
    /// Unlike [`Self::map_surface_to_window`], which queues a bare mapping during initial setup, this wraps
    /// the mapping in `StartFrame..EndFrame` so clients flush and present the rescaled window before
    /// replacement pixels arrive and live resizes pace with frame backpressure.
    /// Sending a 1:1 `mapped_width == target_width` and `mapped_height == target_height` mapping also
    /// resets any prior scaled-window transform on the replacement surface.
    /// The synthetic frame uses a zero timestamp (`0`) because a mapping-only update has no capture time.
    /// Returns `false` when the channel is not ready, for an unknown surface, out-of-bounds mapped region,
    /// empty target, unsupported capability set, or a full frame queue.
    ///
    /// [MS-RDPEGFX 2.2.2.23]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/22fc0ec7-38ce-4d9d-ad6d-93a0e9f3c38c
    pub fn map_surface_region_to_scaled_window(
        &mut self,
        surface_id: u16,
        window_id: u64,
        mapped_width: u32,
        mapped_height: u32,
        target_width: u32,
        target_height: u32,
    ) -> bool {
        if !self.is_ready() || mapped_width == 0 || mapped_height == 0 || target_width == 0 || target_height == 0 {
            return false;
        }
        // MS-RDPEGFX 1.5.1 requires scaled mappings in 10.5 and 10.6, with an opt-out in 10.7.
        let supported = match self.negotiated_capabilities() {
            Some(CapabilitySet::V10_5 { .. } | CapabilitySet::V10_6 { .. } | CapabilitySet::V10_6Err { .. }) => true,
            Some(CapabilitySet::V10_7 { flags }) => !flags.contains(CapabilitiesV107Flags::SCALEDMAP_DISABLE),
            Some(
                CapabilitySet::V11_1 { flags }
                | CapabilitySet::V11_2 { flags }
                | CapabilitySet::V11_3 { flags }
                | CapabilitySet::V11_5 { flags },
            ) => !flags.contains(CapabilitiesV11Flags::SCALEDMAP_DISABLE),
            _ => false,
        };
        if !supported {
            return false;
        }
        let Some(surface) = self.surfaces.get(surface_id) else {
            return false;
        };
        if u32::from(surface.width) < mapped_width || u32::from(surface.height) < mapped_height {
            return false;
        }
        if self.should_backpressure() {
            self.qoe.record_backpressure();
            return false;
        }
        let timestamp = Self::make_timestamp(0);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue
            .push_back(GfxPdu::MapSurfaceToScaledWindow(MapSurfaceToScaledWindowPdu {
                surface_id,
                window_id,
                mapped_width,
                mapped_height,
                target_width,
                target_height,
            }));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));
        debug!(
            surface_id,
            window_id, mapped_width, mapped_height, target_width, target_height, "Mapped surface to scaled window"
        );
        true
    }

    /// Get a surface by ID
    #[must_use]
    pub fn get_surface(&self, surface_id: u16) -> Option<&Surface> {
        self.surfaces.get(surface_id)
    }

    /// Get all surface IDs
    pub fn surface_ids(&self) -> impl Iterator<Item = u16> + '_ {
        self.surfaces.surface_ids()
    }

    // ========================================================================
    // Resize Handling
    // ========================================================================

    /// Resize the graphics output buffer
    ///
    /// This initiates a resize sequence:
    /// 1. Sends ResetGraphics with new dimensions and one primary monitor covering them
    /// 2. Deletes existing surfaces
    /// 3. Transitions to Ready state
    ///
    /// After calling this, create new surfaces for the new dimensions.
    pub fn resize(&mut self, width: u16, height: u16) {
        self.resize_with_monitors(width, height, primary_monitor(width, height));
    }

    /// Resize with explicit monitor configuration
    pub fn resize_with_monitors(&mut self, width: u16, height: u16, monitors: Vec<Monitor>) {
        if self.state != ServerState::Ready {
            debug!("Cannot resize: not in Ready state");
            return;
        }

        // RDPGFX_RESET_GRAPHICS_PDU is fixed at 340 bytes, limiting to 16 monitors.
        if monitors.len() > 16 {
            warn!(
                count = monitors.len(),
                "Too many monitors for ResetGraphicsPdu (max 16)"
            );
            return;
        }

        debug!(width, height, monitors = monitors.len(), "Initiating resize");

        self.state = ServerState::Resizing;
        self.output_width = width;
        self.output_height = height;

        let surface_ids: Vec<_> = self.surfaces.surface_ids().collect();
        for id in surface_ids {
            self.delete_surface(id);
        }

        self.frames.clear_pending_frames();

        self.output_queue.push_back(GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: u32::from(width),
            height: u32::from(height),
            monitors,
        }));

        self.reset_graphics_sent = true;
        self.state = ServerState::Ready;
    }

    // ========================================================================
    // Flow Control
    // ========================================================================

    /// Check if backpressure should be applied
    ///
    /// Returns `true` if too many frames are in flight and the caller
    /// should drop or delay new frames.
    #[must_use]
    pub fn should_backpressure(&self) -> bool {
        self.frames.should_backpressure()
    }

    /// Get the number of frames currently in flight (awaiting ACK)
    #[must_use]
    pub fn frames_in_flight(&self) -> u32 {
        self.frames.in_flight()
    }

    /// Stops waiting for the acknowledgement of frames sent before `sent_before` and returns them,
    /// in no particular order.
    ///
    /// Each returned frame carries the ID its send method returned, which is how a caller finds the content to send
    /// again.
    /// A frame's time starts when it's queued, so one still in the output queue can expire and be delivered afterwards.
    ///
    /// A frame whose acknowledgement never arrives stays in the [Unacknowledged Frames][3.2.1.2] list,
    /// and enough of them keep [`Self::should_backpressure`] true.
    /// The specification sets no time limit, so the caller decides when to give up.
    /// Nothing is sent to the client, and queued output is kept.
    /// A later acknowledgement of an expired frame is ignored unless it suspends acknowledgements.
    ///
    /// [3.2.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/5bd8ea57-60b9-4488-a21d-b93671102bbe
    pub fn expire_frames(&mut self, sent_before: Instant) -> Vec<FrameInfo> {
        self.frames.expire(sent_before)
    }

    /// Get the last reported client queue depth
    #[must_use]
    pub fn client_queue_depth(&self) -> u32 {
        self.frames.client_queue_depth()
    }

    /// Set the maximum frames in flight before backpressure.
    pub fn set_max_frames_in_flight(&mut self, max: u32) {
        self.frames.set_max_in_flight(max);
    }

    /// Replace the current connection's core Frame Acknowledge ceiling.
    ///
    /// The ceiling survives DVC close/reopen and resize. Apply this for every
    /// capability exchange, including reactivation; `None` clears the constraint.
    pub fn set_client_frame_ack_limit(&mut self, client_max: Option<NonZeroU32>) -> u32 {
        self.frames.client_max_in_flight = client_max;
        self.frames.max_in_flight()
    }

    /// Effective maximum number of frames in flight.
    #[must_use]
    pub fn max_frames_in_flight(&self) -> u32 {
        self.frames.max_in_flight()
    }

    // ========================================================================
    // QoE Statistics
    // ========================================================================

    /// Get a snapshot of accumulated Quality of Experience statistics.
    ///
    /// Returns `None` if no QoE reports have been received and no
    /// round-trip latency samples have been measured.
    ///
    /// QoE reports are [2.2.2.21] QoE Frame Acknowledge PDUs, which are optional and which a client may
    /// send only under version 10 or versions 10.2 to 10.7.
    /// Round-trip latency is measured for all EGFX versions from frame send to acknowledgment.
    ///
    /// [2.2.2.21]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/17aaf205-23fe-467f-a629-447f428fdda0
    #[must_use]
    pub fn qoe_snapshot(&self) -> Option<QoeSnapshot> {
        if self.qoe.total_reports == 0 && self.qoe.total_rtt_samples == 0 {
            return None;
        }
        Some(self.qoe.snapshot())
    }

    /// Reset accumulated QoE statistics.
    ///
    /// Useful when starting a new measurement window (e.g., after a resize).
    pub fn reset_qoe(&mut self) {
        self.qoe.clear();
    }

    // ========================================================================
    // Frame Sending
    // ========================================================================

    /// Convert timestamp in milliseconds to Timestamp struct
    #[expect(
        clippy::as_conversions,
        reason = "arithmetic results bounded and fit in target types"
    )]
    fn make_timestamp(timestamp_ms: u32) -> Timestamp {
        Timestamp {
            milliseconds: (timestamp_ms % 1000) as u16,
            seconds: ((timestamp_ms / 1000) % 60) as u8,
            minutes: ((timestamp_ms / 60000) % 60) as u8,
            hours: ((timestamp_ms / 3600000) % 24) as u16,
        }
    }

    /// Compute bounding rectangle from regions.
    ///
    /// `Avc420Region` and the wire-format `RDPGFX_RECT16` both use exclusive
    /// right and bottom bounds.
    fn compute_dest_rect(regions: &[Avc420Region], default_width: u16, default_height: u16) -> ExclusiveRectangle {
        if let Some(first) = regions.first() {
            let mut left = first.left;
            let mut top = first.top;
            let mut right = first.right;
            let mut bottom = first.bottom;

            for r in regions.iter().skip(1) {
                left = left.min(r.left);
                top = top.min(r.top);
                right = right.max(r.right);
                bottom = bottom.max(r.bottom);
            }

            ExclusiveRectangle {
                left,
                top,
                right,
                bottom,
            }
        } else {
            ExclusiveRectangle {
                left: 0,
                top: 0,
                right: default_width,
                bottom: default_height,
            }
        }
    }

    /// Whether an exclusive rectangle is non-empty and lies inside the surface.
    fn rect_fits_surface(surface: &Surface, rect: &ExclusiveRectangle) -> bool {
        rect.left < rect.right && rect.top < rect.bottom && rect.right <= surface.width && rect.bottom <= surface.height
    }

    /// Readiness, codec support, backpressure and surface lookup, in that order.
    ///
    /// `require_codec` runs after the readiness check and before the backpressure
    /// check, so a sender that needs a codec capability reports it ahead of
    /// backpressure, and a sender that needs none passes a check that always succeeds.
    fn surface_for_submission(
        &self,
        surface_id: u16,
        require_codec: impl FnOnce(&Self) -> Result<(), FrameSubmissionError>,
    ) -> Result<&Surface, FrameSubmissionError> {
        if !self.is_ready() {
            return Err(FrameSubmissionError::NotReady);
        }
        require_codec(self)?;
        if self.should_backpressure() {
            return Err(FrameSubmissionError::Backpressured {
                frames_in_flight: self.frames.in_flight(),
                max_frames_in_flight: self.frames.max_in_flight(),
            });
        }
        self.surfaces
            .get(surface_id)
            .ok_or(FrameSubmissionError::UnknownSurface { surface_id })
    }

    fn require_avc(&self, avc444: bool) -> Result<(), FrameSubmissionError> {
        if avc444 && !self.supports_avc444() {
            Err(FrameSubmissionError::Avc444Unsupported)
        } else if !avc444 && !self.supports_avc420() {
            Err(FrameSubmissionError::Avc420Unsupported)
        } else {
            Ok(())
        }
    }

    fn submission_state(&self, surface_id: u16, avc444: bool) -> Result<&Surface, FrameSubmissionError> {
        self.surface_for_submission(surface_id, |server| server.require_avc(avc444))
    }

    /// Inspect AVC420 readiness without queueing a frame.
    pub fn avc420_submission_state(&self, surface_id: u16) -> Result<(), FrameSubmissionError> {
        self.submission_state(surface_id, false).map(|_| ())
    }

    fn prepare_submission(&mut self, surface_id: u16, avc444: bool) -> Result<Surface, FrameSubmissionError> {
        self.prepare_with(surface_id, |server| server.require_avc(avc444))
    }

    /// Run the shared submission checks with the caller's codec requirement, count a
    /// backpressure rejection in the QoE record, and return a copy of the surface.
    fn prepare_with(
        &mut self,
        surface_id: u16,
        require_codec: impl FnOnce(&Self) -> Result<(), FrameSubmissionError>,
    ) -> Result<Surface, FrameSubmissionError> {
        // Copy the small descriptor so validation and QoE accounting use one lookup.
        let result = self.surface_for_submission(surface_id, require_codec).cloned();
        if matches!(result, Err(FrameSubmissionError::Backpressured { .. })) {
            self.qoe.record_backpressure();
        }
        result
    }

    /// Queue an H.264 AVC420 frame for transmission with a typed rejection.
    ///
    /// Rejects empty, inverted, or out-of-bounds regions before queuing any PDUs.
    /// Rejects QP or quality values outside [MS-RDPEGFX 2.2.4.4.2] "RDPGFX_AVC420_QUANT_QUALITY".
    /// An empty `regions` slice falls back to the full surface bounds.
    ///
    /// [MS-RDPEGFX 2.2.4.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/bc54993f-2e3c-4285-b32b-58a4bf4cb02e
    pub fn try_send_avc420_frame(
        &mut self,
        surface_id: u16,
        h264_data: &[u8],
        regions: &[Avc420Region],
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        if !Self::avc_regions_args_valid(regions) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_submission(surface_id, false)?;
        if !Self::avc_regions_fit_surface(&surface, regions) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        Ok(self.queue_avc420_frame(&surface, h264_data, regions, None, timestamp_ms))
    }

    /// Queue an H.264 AVC420 frame and an opacity plane in the same logical frame.
    ///
    /// Bundling `RDPGFX_CODECID_ALPHA` after `RDPGFX_CODECID_AVC420` inside one `StartFrame..EndFrame`
    /// initializes a mapped [`PixelFormat::ARgb`] surface's opacity atomically without an extra frame slot;
    /// later `AVC420` frames preserve that alpha channel ([MS-RDPEGFX] 2.2.4.3 and [MS-RDPEGFX 3.3.5.1]
    /// "Processing an RDPGFX_WIRE_TO_SURFACE_PDU_1 Message").
    /// Requires a negotiated capability set that promises AVC420 alongside other codecs in one frame
    /// ([MS-RDPEGFX 2.2.3.7] "RDPGFX_CAPSET_VERSION104", V10.4 and later without `AVC_DISABLED`).
    /// Invalid rectangles, out-of-range AVC quantization parameters or quality values, mismatched alpha
    /// lengths, out-of-bounds regions, and non-`ARgb` surfaces reject the entire frame before queuing any
    /// PDUs.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    /// [MS-RDPEGFX 2.2.3.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/be5ea8da-44db-478d-b55c-d42d82f11d26
    /// [MS-RDPEGFX 3.3.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/3fdfcd8d-ec4f-4b7a-8e0d-0385a840ec81
    pub fn try_send_avc420_frame_with_alpha(
        &mut self,
        surface_id: u16,
        h264_data: &[u8],
        regions: &[Avc420Region],
        alpha: &[u8],
        alpha_region: ExclusiveRectangle,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        if !Self::alpha_args_valid(&alpha_region, alpha) || !Self::avc_regions_args_valid(regions) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_with(surface_id, |server| {
            server.require_avc(false)?;
            if !server.codec_caps.avc420_in_mixed_frames {
                return Err(FrameSubmissionError::InvalidFrame);
            }
            Ok(())
        })?;
        if surface.pixel_format != PixelFormat::ARgb
            || !Self::rect_fits_surface(&surface, &alpha_region)
            || !Self::avc_regions_fit_surface(&surface, regions)
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        Ok(self.queue_avc420_frame(&surface, h264_data, regions, Some((alpha, alpha_region)), timestamp_ms))
    }

    fn queue_avc420_frame(
        &mut self,
        surface: &Surface,
        h264_data: &[u8],
        regions: &[Avc420Region],
        alpha: Option<(&[u8], ExclusiveRectangle)>,
        timestamp_ms: u32,
    ) -> u32 {
        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        let encoded_stream = encode_avc420_bitmap_stream(regions, h264_data);
        let target_rect = Self::compute_dest_rect(regions, surface.width, surface.height);

        // MS-RDPEGFX requires StartFrame..EndFrame around WireToSurface1 commands.
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: surface.id,
            codec_id: Codec1Type::Avc420,
            pixel_format: surface.pixel_format,
            destination_rectangle: target_rect,
            bitmap_data: encoded_stream,
        }));
        if let Some((alpha, alpha_region)) = alpha {
            self.queue_alpha(surface, alpha, alpha_region);
        }
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        frame_id
    }

    /// Compatibility wrapper returning `None` for any submission rejection.
    pub fn send_avc420_frame(
        &mut self,
        surface_id: u16,
        h264_data: &[u8],
        regions: &[Avc420Region],
        timestamp_ms: u32,
    ) -> Option<u32> {
        self.try_send_avc420_frame(surface_id, h264_data, regions, timestamp_ms)
            .ok()
    }

    /// Inspect HEVC420 readiness without queueing a frame.
    pub fn hevc420_submission_state(&self, surface_id: u16) -> Result<(), FrameSubmissionError> {
        self.surface_for_submission(surface_id, |server| {
            if server.supports_hevc420() {
                Ok(())
            } else {
                Err(FrameSubmissionError::Hevc420Unsupported)
            }
        })
        .map(|_| ())
    }

    /// Inspect HEVC444 readiness without queueing a frame.
    pub fn hevc444_submission_state(&self, surface_id: u16) -> Result<(), FrameSubmissionError> {
        self.surface_for_submission(surface_id, |server| {
            if server.supports_hevc444() {
                Ok(())
            } else {
                Err(FrameSubmissionError::Hevc444Unsupported)
            }
        })
        .map(|_| ())
    }

    /// Queue an HEVC (H.265 4:2:0) frame for transmission (`Codec1Type::Hevc420`) with a typed rejection.
    ///
    /// Wraps `hevc_annex_b` with `RDPGFX_H264_METABLOCK`, the per-NAL size table, and (for `V11_3` and `V11_5`) the 1-byte `frameAttributes` flag (`0x01` on keyframes).
    /// Rejects invalid or out-of-bounds regions, out-of-range QP/quality values, and invalid Annex B bitstreams before queueing any PDUs.
    pub fn try_send_hevc420_frame(
        &mut self,
        surface_id: u16,
        hevc_annex_b: &[u8],
        regions: &[Avc420Region],
        is_keyframe: bool,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        self.try_send_hevc_frame(
            Codec1Type::Hevc420,
            surface_id,
            hevc_annex_b,
            regions,
            is_keyframe,
            timestamp_ms,
        )
    }

    /// Compatibility wrapper returning `None` for any HEVC420 submission rejection.
    pub fn send_hevc420_frame(
        &mut self,
        surface_id: u16,
        hevc_annex_b: &[u8],
        regions: &[Avc420Region],
        is_keyframe: bool,
        timestamp_ms: u32,
    ) -> Option<u32> {
        self.try_send_hevc420_frame(surface_id, hevc_annex_b, regions, is_keyframe, timestamp_ms)
            .ok()
    }

    /// Queue an HEVC (H.265 4:4:4) frame for transmission (`Codec1Type::Hevc444`) with a typed rejection.
    ///
    /// Requires negotiated `V11_5` with both `HEVC_ENABLE` and `HEVC_I444`.
    /// Wraps `hevc_annex_b` with `RDPGFX_H264_METABLOCK`, the per-NAL size table, and the 1-byte `frameAttributes` flag (`0x01` on keyframes).
    /// Rejects invalid or out-of-bounds regions, out-of-range QP/quality values, and invalid Annex B bitstreams before queueing any PDUs.
    pub fn try_send_hevc444_frame(
        &mut self,
        surface_id: u16,
        hevc_annex_b: &[u8],
        regions: &[Avc420Region],
        is_keyframe: bool,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        self.try_send_hevc_frame(
            Codec1Type::Hevc444,
            surface_id,
            hevc_annex_b,
            regions,
            is_keyframe,
            timestamp_ms,
        )
    }

    /// Compatibility wrapper returning `None` for any HEVC444 submission rejection.
    pub fn send_hevc444_frame(
        &mut self,
        surface_id: u16,
        hevc_annex_b: &[u8],
        regions: &[Avc420Region],
        is_keyframe: bool,
        timestamp_ms: u32,
    ) -> Option<u32> {
        self.try_send_hevc444_frame(surface_id, hevc_annex_b, regions, is_keyframe, timestamp_ms)
            .ok()
    }

    fn try_send_hevc_frame(
        &mut self,
        codec_id: Codec1Type,
        surface_id: u16,
        hevc_annex_b: &[u8],
        regions: &[Avc420Region],
        is_keyframe: bool,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        if !Self::avc_regions_args_valid(regions) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_with(surface_id, |server| match codec_id {
            Codec1Type::Hevc444 => {
                if server.supports_hevc444() {
                    Ok(())
                } else {
                    Err(FrameSubmissionError::Hevc444Unsupported)
                }
            }
            _ => {
                if server.supports_hevc420() {
                    Ok(())
                } else {
                    Err(FrameSubmissionError::Hevc420Unsupported)
                }
            }
        })?;
        if !Self::avc_regions_fit_surface(&surface, regions) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let encoded_stream = encode_hevc_bitmap_stream(
            regions,
            hevc_annex_b,
            self.codec_caps.hevc_frame_attributes,
            is_keyframe,
        )
        .ok_or(FrameSubmissionError::InvalidFrame)?;
        let target_rect = Self::compute_dest_rect(regions, surface.width, surface.height);
        let pixel_format = surface.pixel_format;

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);

        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id,
            pixel_format,
            destination_rectangle: target_rect,
            bitmap_data: encoded_stream,
        }));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// Inspect AVC444 readiness without queueing a frame.
    pub fn avc444_submission_state(&self, surface_id: u16) -> Result<(), FrameSubmissionError> {
        self.submission_state(surface_id, true).map(|_| ())
    }

    /// Queue an H.264 AVC444 frame for transmission with a typed rejection.
    ///
    /// AVC444 uses two streams: luma (Y) and chroma (UV).
    /// Pass both `chroma_data` and `chroma_regions` for luma-and-chroma,
    /// or `None` for both for luma-only transmission.
    /// Rejects half-specified chroma pairs, empty region lists, and empty, inverted, or out-of-bounds regions.
    /// Rejects QP or quality values outside [MS-RDPEGFX 2.2.4.4.2] "RDPGFX_AVC420_QUANT_QUALITY".
    ///
    /// [MS-RDPEGFX 2.2.4.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/bc54993f-2e3c-4285-b32b-58a4bf4cb02e
    pub fn try_send_avc444_frame(
        &mut self,
        surface_id: u16,
        luma_data: &[u8],
        luma_regions: &[Avc420Region],
        chroma_data: Option<&[u8]>,
        chroma_regions: Option<&[Avc420Region]>,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        let encoding = if chroma_data.is_some() || chroma_regions.is_some() {
            Encoding::LUMA_AND_CHROMA
        } else {
            Encoding::LUMA
        };

        self.try_send_avc444_frame_with_encoding(
            Codec1Type::Avc444,
            surface_id,
            encoding,
            luma_data,
            luma_regions,
            chroma_data,
            chroma_regions,
            timestamp_ms,
        )
    }

    /// Compatibility wrapper returning `None` for any submission rejection.
    pub fn send_avc444_frame(
        &mut self,
        surface_id: u16,
        luma_data: &[u8],
        luma_regions: &[Avc420Region],
        chroma_data: Option<&[u8]>,
        chroma_regions: Option<&[Avc420Region]>,
        timestamp_ms: u32,
    ) -> Option<u32> {
        self.try_send_avc444_frame(
            surface_id,
            luma_data,
            luma_regions,
            chroma_data,
            chroma_regions,
            timestamp_ms,
        )
        .ok()
    }

    /// Compatibility wrapper returning `None` for any AVC444v2 rejection.
    ///
    /// `encoding` selects the AVC444v2 stream layout: LC=0 carries luma in
    /// stream 1 and chroma in stream 2, LC=1 carries luma in stream 1, and LC=2
    /// carries chroma in stream 1.
    #[expect(
        clippy::too_many_arguments,
        reason = "the public API mirrors the two AVC444v2 streams"
    )]
    pub fn send_avc444v2_frame(
        &mut self,
        surface_id: u16,
        encoding: Encoding,
        stream1_data: &[u8],
        stream1_regions: &[Avc420Region],
        stream2_data: Option<&[u8]>,
        stream2_regions: Option<&[Avc420Region]>,
        timestamp_ms: u32,
    ) -> Option<u32> {
        self.try_send_avc444v2_frame(
            surface_id,
            encoding,
            stream1_data,
            stream1_regions,
            stream2_data,
            stream2_regions,
            timestamp_ms,
        )
        .ok()
    }

    /// Queue an AVC444v2 frame with a typed submission rejection.
    ///
    /// Rejects empty region lists and empty, inverted, or out-of-bounds regions before queuing any PDUs.
    /// Rejects QP or quality values outside [MS-RDPEGFX 2.2.4.4.2] "RDPGFX_AVC420_QUANT_QUALITY".
    ///
    /// [MS-RDPEGFX 2.2.4.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/bc54993f-2e3c-4285-b32b-58a4bf4cb02e
    #[expect(
        clippy::too_many_arguments,
        reason = "the public API mirrors the two AVC444v2 streams"
    )]
    pub fn try_send_avc444v2_frame(
        &mut self,
        surface_id: u16,
        encoding: Encoding,
        stream1_data: &[u8],
        stream1_regions: &[Avc420Region],
        stream2_data: Option<&[u8]>,
        stream2_regions: Option<&[Avc420Region]>,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        self.try_send_avc444_frame_with_encoding(
            Codec1Type::Avc444v2,
            surface_id,
            encoding,
            stream1_data,
            stream1_regions,
            stream2_data,
            stream2_regions,
            timestamp_ms,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the shared implementation receives both AVC444 streams"
    )]
    fn try_send_avc444_frame_with_encoding(
        &mut self,
        codec_id: Codec1Type,
        surface_id: u16,
        encoding: Encoding,
        stream1_data: &[u8],
        stream1_regions: &[Avc420Region],
        stream2_data: Option<&[u8]>,
        stream2_regions: Option<&[Avc420Region]>,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        // A second sub-stream is its regions and its data together; one without the
        // other is never valid.
        let stream2 = match (stream2_regions, stream2_data) {
            (Some(regions), Some(data)) => Some((regions, data)),
            (None, None) => None,
            _ => return Err(FrameSubmissionError::InvalidFrame),
        };
        if !Self::avc444_stream_shape_is_valid(encoding, stream2.is_some()) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        if stream1_regions.is_empty()
            || !Self::avc_regions_args_valid(stream1_regions)
            || stream2.is_some_and(|(regions, _)| regions.is_empty() || !Self::avc_regions_args_valid(regions))
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_submission(surface_id, true)?;
        if !Self::avc_regions_fit_surface(&surface, stream1_regions)
            || stream2.is_some_and(|(regions, _)| !Self::avc_regions_fit_surface(&surface, regions))
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        let wire_pdu = Self::avc444_wire_pdu(codec_id, &surface, encoding, (stream1_regions, stream1_data), stream2);

        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::WireToSurface1(wire_pdu));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// Whether the second AVC444 sub-stream is present exactly when the LC
    /// value calls for it; LC 3 is invalid (MS-RDPEGFX 2.2.4.5).
    fn avc444_stream_shape_is_valid(encoding: Encoding, has_stream2: bool) -> bool {
        if encoding == Encoding::LUMA_AND_CHROMA {
            has_stream2
        } else if encoding == Encoding::LUMA || encoding == Encoding::CHROMA {
            !has_stream2
        } else {
            false
        }
    }

    /// Build the `WireToSurface1` PDU for an AVC444 or AVC444v2 update whose
    /// stream shape has already been checked.
    fn avc444_wire_pdu<'a>(
        codec_id: Codec1Type,
        surface: &Surface,
        encoding: Encoding,
        stream1: (&[Avc420Region], &'a [u8]),
        stream2: Option<(&[Avc420Region], &'a [u8])>,
    ) -> WireToSurface1Pdu {
        let substream = |(regions, data): (&[Avc420Region], &'a [u8])| Avc420BitmapStream {
            rectangles: regions.iter().map(Avc420Region::to_rectangle).collect(),
            quant_qual_vals: regions.iter().map(Avc420Region::to_quant_quality).collect(),
            data,
        };

        let avc444_stream = Avc444BitmapStream {
            encoding,
            stream1: substream(stream1),
            stream2: stream2.map(substream),
        };

        // destRect is the bounding rectangle of both sub-streams (MS-RDPEGFX 2.2.2.1).
        let destination_rectangle = match stream2 {
            Some((stream2_regions, _)) => {
                Self::compute_dest_rect_for_streams(stream1.0, stream2_regions, surface.width, surface.height)
            }
            None => Self::compute_dest_rect(stream1.0, surface.width, surface.height),
        };

        WireToSurface1Pdu {
            surface_id: surface.id,
            codec_id,
            pixel_format: surface.pixel_format,
            destination_rectangle,
            bitmap_data: encode_avc444_bitmap_stream(&avc444_stream),
        }
    }

    /// Build the `WireToSurface1` PDU for an AVC444 or AVC444v2 mixed-frame tile
    /// whose shape has already been checked.
    fn avc444_tile_pdu(codec_id: Codec1Type, surface: &Surface, tile: &Avc444Tile) -> WireToSurface1Pdu {
        Self::avc444_wire_pdu(
            codec_id,
            surface,
            tile.encoding,
            (&tile.stream1_regions, &tile.stream1_data),
            tile.stream2
                .as_ref()
                .map(|stream2| (stream2.regions.as_slice(), stream2.data.as_slice())),
        )
    }

    /// Surface-independent validation of one AVC region (positive extents and MS-RDPEGFX 2.2.4.4.2
    /// QP/quality ranges).
    fn avc_region_args_refusal(region: &Avc420Region) -> Option<&'static str> {
        if !(region.left < region.right && region.top < region.bottom) {
            return Some("AVC region is empty or outside the surface");
        }
        if MAX_AVC_QP < region.quantization_parameter || MAX_AVC_QUALITY < region.quality {
            return Some("AVC QP or quality is out of range");
        }
        None
    }

    /// Returns whether every AVC region has positive extents and in-range QP and quality values.
    fn avc_regions_args_valid(regions: &[Avc420Region]) -> bool {
        regions
            .iter()
            .all(|region| Self::avc_region_args_refusal(region).is_none())
    }

    /// Returns whether every AVC region is non-empty and fits inside `surface`.
    fn avc_regions_fit_surface(surface: &Surface, regions: &[Avc420Region]) -> bool {
        regions
            .iter()
            .all(|region| Self::rect_fits_surface(surface, &region.to_rectangle()))
    }

    /// Why the regions of one AVC420 tile or one AVC444 sub-stream can't be sent
    /// in a mixed frame, if they can't: the list is empty, a region is empty or
    /// outside the surface, or a QP or quality is outside the ranges of
    /// MS-RDPEGFX 2.2.4.4.2.
    fn avc_regions_refusal(surface: &Surface, regions: &[Avc420Region]) -> Option<&'static str> {
        if regions.is_empty() {
            return Some("AVC tile has no regions");
        }
        if regions
            .iter()
            .any(|region| !Self::rect_fits_surface(surface, &region.to_rectangle()))
        {
            return Some("AVC region is empty or outside the surface");
        }
        regions.iter().find_map(Self::avc_region_args_refusal)
    }

    fn compute_dest_rect_for_streams(
        stream1_regions: &[Avc420Region],
        stream2_regions: &[Avc420Region],
        default_width: u16,
        default_height: u16,
    ) -> ExclusiveRectangle {
        let stream1 = Self::compute_dest_rect(stream1_regions, default_width, default_height);
        let stream2 = Self::compute_dest_rect(stream2_regions, default_width, default_height);

        ExclusiveRectangle {
            left: stream1.left.min(stream2.left),
            top: stream1.top.min(stream2.top),
            right: stream1.right.max(stream2.right),
            bottom: stream1.bottom.max(stream2.bottom),
        }
    }

    /// Queue a pre-encoded RDP6 Planar bitmap stream for transmission via EGFX.
    ///
    /// `planar_data` must represent a bitmap with the supplied destination
    /// dimensions and use the target surface's pixel format.
    ///
    /// Always places the bitmap at the surface origin.
    /// To send only the part of a frame that changed, use [`Self::try_send_planar_region()`].
    ///
    /// Returns `Some(frame_id)` if queued, `None` if the server is not ready,
    /// the surface does not exist, the destination exceeds the surface, or
    /// backpressure is active.
    pub fn send_planar_frame(
        &mut self,
        surface_id: u16,
        planar_data: &[u8],
        dest_width: u16,
        dest_height: u16,
        timestamp_ms: u32,
    ) -> Option<u32> {
        if !self.is_ready() {
            return None;
        }
        if self.should_backpressure() {
            self.qoe.record_backpressure();
            return None;
        }

        let surface = self.surfaces.get(surface_id)?;
        if dest_width > surface.width || dest_height > surface.height {
            return None;
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        let destination_rectangle = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: dest_width,
            bottom: dest_height,
        };

        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));

        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id: Codec1Type::Planar,
            pixel_format: surface.pixel_format,
            destination_rectangle,
            bitmap_data: planar_data.to_vec(),
        }));

        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Some(frame_id)
    }

    /// Queue part of a frame as an RDP 6.0 Planar bitmap, with a typed rejection.
    ///
    /// The bitmap goes in a `WireToSurface1` with `Codec1Type::Planar`, placed at `region` instead of at the surface
    /// origin, so a caller that knows which part of the screen changed can send only that part.
    /// MS-RDPEGFX [2.2.2.1] (`RDPGFX_WIRE_TO_SURFACE_PDU_1`) makes the destination rectangle both the point the decoded
    /// bitmap is copied to and the bitmap's width and height, and an `RDP6_BITMAP_STREAM` carries no dimensions of its
    /// own (MS-RDPEGDI 2.2.2.5.1), so the client decodes `planar_data` with those of `region`.
    ///
    /// `planar_data` is sent as is and must be an `RDP6_BITMAP_STREAM` of a bitmap the size of `region`.
    /// `region` uses exclusive right and bottom bounds, like the wire-format `RDPGFX_RECT16`.
    ///
    /// No capability flag is needed, since none of the capability sets of MS-RDPEGFX 2.2.3 has one for Planar.
    ///
    /// An empty region, a region that doesn't lie inside the surface and an empty `planar_data`, which can't hold the
    /// one-byte `FormatHeader` a stream starts with, are rejected with [`FrameSubmissionError::InvalidFrame`], as in
    /// [`Self::try_send_uncompressed_region()`].
    ///
    /// [2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/fb919fce-cc97-4d2b-8cf5-a737a00ef1a6
    pub fn try_send_planar_region(
        &mut self,
        surface_id: u16,
        planar_data: Vec<u8>,
        region: ExclusiveRectangle,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        let tile = PlanarRegion {
            destination: region,
            bitmap_data: planar_data,
            alpha: None,
        };
        self.try_send_planar_update(surface_id, None, vec![tile], timestamp_ms)
    }

    /// Copy pixels within a surface, if requested, then apply Planar regions in order in the same frame.
    ///
    /// The optional copy moves one rectangle to one destination point on the same surface
    /// ([MS-RDPEGFX 2.2.2.5] "RDPGFX_SURFACE_TO_SURFACE_PDU"); use [`Self::try_send_surface_to_surface`]
    /// for cross-surface or multi-point copies.
    /// A mapped window ignores the bitmap's alpha, so supply a separate alpha plane for opacity changes
    /// ([MS-RDPEGFX 3.3.5.1] "Processing an RDPGFX_WIRE_TO_SURFACE_PDU_1 Message").
    /// Invalid rectangles, empty bitmaps, mismatched alpha lengths, out-of-range copy coordinates, and alpha
    /// on XRGB reject the entire update.
    ///
    /// [MS-RDPEGFX 2.2.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/0b19d058-fff0-43e5-8671-8c4186d60529
    /// [MS-RDPEGFX 3.3.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/3fdfcd8d-ec4f-4b7a-8e0d-0385a840ec81
    pub fn try_send_planar_update(
        &mut self,
        surface_id: u16,
        copy: Option<(ExclusiveRectangle, Point)>,
        regions: Vec<PlanarRegion>,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        if copy.is_none() && regions.is_empty() {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        if let Some((src, dst)) = &copy {
            if !(src.left < src.right && src.top < src.bottom)
                || i16::try_from(dst.x).is_err()
                || i16::try_from(dst.y).is_err()
            {
                return Err(FrameSubmissionError::InvalidFrame);
            }
        }
        for tile in &regions {
            let r = &tile.destination;
            if !(r.left < r.right && r.top < r.bottom)
                || tile.bitmap_data.is_empty()
                || tile
                    .alpha
                    .as_ref()
                    .is_some_and(|values| !Self::alpha_args_valid(r, values))
            {
                return Err(FrameSubmissionError::InvalidFrame);
            }
        }
        let surface = self.prepare_with(surface_id, |_| Ok(()))?;
        if regions.iter().any(|tile| {
            !Self::rect_fits_surface(&surface, &tile.destination)
                || (tile.alpha.is_some() && surface.pixel_format != PixelFormat::ARgb)
        }) || copy
            .as_ref()
            .is_some_and(|(src, dst)| !Self::rect_fits_surface(&surface, src) || !Self::copy_fits(&surface, src, dst))
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        if let Some((source_rectangle, point)) = copy {
            self.output_queue
                .push_back(GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                    source_surface_id: surface_id,
                    destination_surface_id: surface_id,
                    source_rectangle,
                    destination_points: vec![point],
                }));
        }
        for tile in regions {
            self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id,
                codec_id: Codec1Type::Planar,
                pixel_format: surface.pixel_format,
                destination_rectangle: tile.destination.clone(),
                bitmap_data: tile.bitmap_data,
            }));
            if let Some(alpha) = tile.alpha {
                self.queue_alpha(&surface, &alpha, tile.destination);
            }
        }
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// Queue an uncompressed bitmap frame for transmission via EGFX
    ///
    /// Sends raw pixel data through `WireToSurface1` with `Codec1Type::Uncompressed`.
    /// Used for V8 clients that support EGFX but not H.264 (AVC420/AVC444).
    ///
    /// The `bitmap_data` should be in the surface's pixel format (typically XRGB).
    ///
    /// Always places the bitmap at the surface origin. To send only the part of a
    /// frame that changed, use [`Self::try_send_uncompressed_region()`].
    ///
    /// Returns `Some(frame_id)` if queued, `None` if not ready or backpressured.
    pub fn send_uncompressed_frame(
        &mut self,
        surface_id: u16,
        bitmap_data: &[u8],
        dest_width: u16,
        dest_height: u16,
        timestamp_ms: u32,
    ) -> Option<u32> {
        if !self.is_ready() {
            return None;
        }
        if self.should_backpressure() {
            self.qoe.record_backpressure();
            return None;
        }

        let surface = self.surfaces.get(surface_id)?;

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);

        let dest_rect = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: dest_width,
            bottom: dest_height,
        };

        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));

        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id: Codec1Type::Uncompressed,
            pixel_format: surface.pixel_format,
            destination_rectangle: dest_rect,
            bitmap_data: bitmap_data.to_vec(),
        }));

        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Some(frame_id)
    }

    /// Queue part of a frame as an uncompressed bitmap, with a typed rejection.
    ///
    /// Sends `bitmap_data` through `WireToSurface1` with `Codec1Type::Uncompressed`,
    /// placed at `region` instead of at the surface origin, so a caller that knows
    /// which part of the screen changed can send only that part. A client that
    /// decodes no compressed codec otherwise receives the whole frame for every
    /// update, 8 MB at 1920x1080.
    ///
    /// `bitmap_data` holds the rows of `region` in the surface's pixel format, four
    /// bytes a pixel and no row padding. `region` uses exclusive right and bottom
    /// bounds, like the wire-format `RDPGFX_RECT16`.
    ///
    /// An empty region, a region that doesn't lie inside the surface and a payload
    /// whose length isn't the region's area are rejected with
    /// [`FrameSubmissionError::InvalidFrame`], because the client can't place such a
    /// bitmap. An empty region or a wrong payload length is reported before readiness
    /// and backpressure, so those never hide it; whether the region lies inside the
    /// surface can only be known after the surface lookup.
    ///
    /// The payload still goes through the ZGFX stage of [`Self::drain_output()`]. With
    /// the default [`CompressionMode::Never`] it is sent as is. With `Auto` or
    /// `Always` the compressor runs over the whole payload before the single-segment
    /// size check, so the CPU cost grows with the area of `region`. Keep compression
    /// off, or send small regions, where that cost matters.
    pub fn try_send_uncompressed_region(
        &mut self,
        surface_id: u16,
        bitmap_data: &[u8],
        region: ExclusiveRectangle,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        self.send_bitmap_region(surface_id, bitmap_data, region, timestamp_ms, false)
    }

    /// Queue packed BGRA pixels for a surface with format [`PixelFormat::ARgb`] in one frame.
    ///
    /// A mapped window ignores alpha in uncompressed bitmaps ([MS-RDPEGFX 3.3.5.1]
    /// "Processing an RDPGFX_WIRE_TO_SURFACE_PDU_1 Message").
    /// Sending the Alpha command in the same frame keeps opacity and color together even with one frame in
    /// flight.
    /// The region and rejection rules match [`Self::try_send_uncompressed_region`], except that an XRGB
    /// surface returns [`FrameSubmissionError::InvalidFrame`].
    ///
    /// [MS-RDPEGFX 3.3.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/3fdfcd8d-ec4f-4b7a-8e0d-0385a840ec81
    pub fn try_send_bgra_region(
        &mut self,
        surface_id: u16,
        bgra: &[u8],
        region: ExclusiveRectangle,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        self.send_bitmap_region(surface_id, bgra, region, timestamp_ms, true)
    }

    fn send_bitmap_region(
        &mut self,
        surface_id: u16,
        bitmap_data: &[u8],
        region: ExclusiveRectangle,
        timestamp_ms: u32,
        send_alpha: bool,
    ) -> Result<u32, FrameSubmissionError> {
        // The checks that depend only on the arguments come first, as in the AVC444
        // sender, so `InvalidFrame` doesn't vary with readiness or backpressure and a
        // malformed region isn't counted as a backpressure rejection.
        if region.left >= region.right || region.top >= region.bottom {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        // INVARIANT: the check above established that both extents are positive.
        let area = usize::from(region.right - region.left) * usize::from(region.bottom - region.top);
        if area.checked_mul(UNCOMPRESSED_BYTES_PER_PIXEL) != Some(bitmap_data.len()) {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        // No codec capability is required: the point of this sender is a client that
        // decodes no compressed codec.
        let surface = self.prepare_with(surface_id, |_| Ok(()))?;
        // Whether the region lies inside the surface needs the surface, so it follows
        // the lookup.
        if !Self::rect_fits_surface(&surface, &region) || (send_alpha && surface.pixel_format != PixelFormat::ARgb) {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);

        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id: Codec1Type::Uncompressed,
            pixel_format: surface.pixel_format,
            destination_rectangle: region.clone(),
            bitmap_data: bitmap_data.to_vec(),
        }));
        if send_alpha {
            let alpha: Vec<_> = bitmap_data
                .chunks_exact(UNCOMPRESSED_BYTES_PER_PIXEL)
                .map(|p| p[3])
                .collect();
            self.queue_alpha(&surface, &alpha, region);
        }
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// Queue a copy of a rectangle of one surface to points on the same or another surface, with a typed rejection.
    ///
    /// The copy goes in an `RDPGFX_SURFACE_TO_SURFACE_PDU` (MS-RDPEGFX [2.2.2.5]), which is used "to instruct the
    /// client to copy bitmap data from a source surface to a destination surface or to replicate bitmap data within the
    /// same surface", so a scroll or a moved window costs a few bytes instead of an encoded bitmap of the area.
    /// The client copies the pixels of `source_rectangle` to each of `destination_points` (MS-RDPEGFX 3.3.5.5), and
    /// `destination_surface_id` may be `source_surface_id`.
    /// With several points on the source surface, keep each copy clear of `source_rectangle`, because clients differ:
    /// IronRDP's client copies every point from the source as it was, and FreeRDP's copies each point from the surface
    /// as the earlier points left it.
    /// It's queued between a `StartFrame` and an `EndFrame` of its own, since MS-RDPEGFX 3.2.5.5 requires it to be
    /// "part of a logical frame".
    ///
    /// `source_rectangle` uses exclusive right and bottom bounds, like the wire-format `RDPGFX_RECT16`.
    /// Each point is the top-left corner of one copy on the destination surface.
    ///
    /// No capability flag is needed, since none of the capability sets of MS-RDPEGFX 2.2.3 concerns this command.
    ///
    /// An empty list, more points than the 16-bit `destPtsCount` can count, a coordinate above `i16::MAX` (which the
    /// signed `RDPGFX_POINT16` of [2.2.1.1] can't carry), an empty source rectangle, a source rectangle that doesn't
    /// lie inside the source surface and a point whose copy doesn't lie inside the destination surface are rejected
    /// with [`FrameSubmissionError::InvalidFrame`], and nothing is queued, as in
    /// [`Self::try_send_uncompressed_region()`].
    /// An unknown source or destination surface is reported as [`FrameSubmissionError::UnknownSurface`] with its ID.
    /// Whether the source rectangle and the copies lie inside their surfaces is checked once the surfaces are looked
    /// up, so a channel that isn't ready and backpressure are reported ahead of it.
    ///
    /// [2.2.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/0b19d058-fff0-43e5-8671-8c4186d60529
    /// [2.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/dd4f5693-e2d1-470e-b3d1-e760a3134876
    pub fn try_send_surface_to_surface(
        &mut self,
        source_surface_id: u16,
        source_rectangle: ExclusiveRectangle,
        destination_surface_id: u16,
        destination_points: Vec<Point>,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        // The checks that need only the arguments come first, as in the region senders, so the rejection doesn't vary
        // with readiness or backpressure and isn't counted as backpressure.
        if !Self::surface_copy_args_valid(&source_rectangle, &destination_points) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        // INVARIANT: destination_points.len() <= u16::MAX, the most the 16-bit destPtsCount can count.
        // A longer list would fail to encode, and drain_output() treats an encoding failure as a bug.
        let source = self.prepare_with(source_surface_id, |_| Ok(()))?;
        let destination = self
            .surfaces
            .get(destination_surface_id)
            .ok_or(FrameSubmissionError::UnknownSurface {
                surface_id: destination_surface_id,
            })?;
        // Whether the rectangle and the copies lie inside their surfaces needs the surfaces, so it follows the lookups.
        if !Self::surface_copy_fits(&source, &source_rectangle, destination, &destination_points) {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue
            .push_back(GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id,
                destination_surface_id,
                source_rectangle,
                destination_points,
            }));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// What can be said of a copy without its surfaces: The rectangle isn't empty, and `RDPGFX_POINT16` and the 16-bit
    /// `destPtsCount` can carry the points.
    fn surface_copy_args_valid(source_rectangle: &ExclusiveRectangle, destination_points: &[Point]) -> bool {
        !destination_points.is_empty()
            && u16::try_from(destination_points.len()).is_ok()
            && destination_points
                .iter()
                .all(|point| i16::try_from(point.x).is_ok() && i16::try_from(point.y).is_ok())
            && source_rectangle.left < source_rectangle.right
            && source_rectangle.top < source_rectangle.bottom
    }

    /// Whether the rectangle and all of its copies lie inside their surfaces.
    fn surface_copy_fits(
        source: &Surface,
        source_rectangle: &ExclusiveRectangle,
        destination: &Surface,
        destination_points: &[Point],
    ) -> bool {
        Self::rect_fits_surface(source, source_rectangle)
            && destination_points
                .iter()
                .all(|point| Self::copy_fits(destination, source_rectangle, point))
    }

    // INVARIANT: callers verify positive source extents and i16-representable destination coordinates.
    fn copy_fits(destination: &Surface, source: &ExclusiveRectangle, point: &Point) -> bool {
        point
            .x
            .checked_add(source.right - source.left)
            .is_some_and(|x| x <= destination.width)
            && point
                .y
                .checked_add(source.bottom - source.top)
                .is_some_and(|y| y <= destination.height)
    }

    /// Queue the opacity of part of a surface as an Alpha codec bitmap ([MS-RDPEGFX] 2.2.4.3).
    ///
    /// For a surface mapped to a RemoteApp window this is the only way to make it translucent:
    /// [MS-RDPEGFX] 3.3.5.1 has the client keep the alpha other codecs carry out of such a
    /// surface. Send it after the color of the same region; the client keeps it while later
    /// commands change only the color.
    ///
    /// `alpha` holds one opacity byte per pixel of `region`, row by row. `region` uses exclusive
    /// right and bottom bounds and must lie inside the surface, which should use
    /// [`PixelFormat::ARgb`]. The rejections are those of [`Self::try_send_uncompressed_region()`].
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    pub fn try_send_alpha_region(
        &mut self,
        surface_id: u16,
        alpha: &[u8],
        region: ExclusiveRectangle,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        if !Self::alpha_args_valid(&region, alpha) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_with(surface_id, |_| Ok(()))?;
        if !Self::rect_fits_surface(&surface, &region) {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.queue_alpha(&surface, alpha, region);
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    fn alpha_args_valid(region: &ExclusiveRectangle, alpha: &[u8]) -> bool {
        if !(region.left < region.right && region.top < region.bottom) {
            return false;
        }
        // INVARIANT: the check above established that both extents are positive.
        let area = usize::from(region.right - region.left) * usize::from(region.bottom - region.top);
        area == alpha.len()
    }

    fn queue_alpha(&mut self, surface: &Surface, alpha: &[u8], region: ExclusiveRectangle) {
        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: surface.id,
            codec_id: Codec1Type::Alpha,
            pixel_format: surface.pixel_format,
            destination_rectangle: region,
            bitmap_data: ironrdp_graphics::alpha::encode(alpha),
        }));
    }

    /// Queue part of a frame as RemoteFX Codec data, with a typed rejection.
    ///
    /// The data goes in a `WireToSurface1` with `Codec1Type::RemoteFx`, which MS-RDPEGFX [2.2.2.1]
    /// (`RDPGFX_WIRE_TO_SURFACE_PDU_1`) names `RDPGFX_CODECID_CAVIDEO`, placed at `region`.
    ///
    /// `rfx_data` is sent as is and must be an encoded RemoteFX stream (MS-RDPRFX [2.2.2] Encode Messages) that decodes
    /// on its own.
    /// It starts with `TS_RFX_SYNC`, then `TS_RFX_CHANNELS`, `TS_RFX_CODEC_VERSIONS` and `TS_RFX_CONTEXT` in any order,
    /// followed by a frame of `TS_RFX_FRAME_BEGIN`, one `TS_RFX_REGION`, one `TS_RFX_TILESET` and `TS_RFX_FRAME_END`
    /// ([3.1.8.3.1] Encode Message Sequencing).
    /// The header messages can be repeated, and MS-RDPEGFX doesn't say whether each command starts a new stream, so
    /// send them with every command.
    /// MS-RDPEGFX [2.2.2.1] requires every `TS_RFX_RECT` in the stream to be relative to the top-left corner of
    /// `region`, and it gives `region` the dimensions of the bitmap, so every rectangle must also lie inside `region`.
    /// For the same reason the stream carries one frame, and the single channel of `TS_RFX_CHANNELS` ([3.1.8.3.1]) has
    /// the width and height of `region`, because a `TS_RFX_REGION` without rectangles covers the whole channel frame
    /// (MS-RDPRFX 2.2.2.3.3).
    ///
    /// No capability flag is needed.
    /// [2.2.3.1] (`RDPGFX_CAPSET_VERSION8`) even requires the RemoteFX Codec in place of RemoteFX Progressive for a
    /// client that sets `RDPGFX_CAPS_FLAG_THINCLIENT` at capability version 8.0 or 8.1.
    ///
    /// An empty region, a region that doesn't lie inside the surface and an empty `rfx_data`, which can't be a stream,
    /// are rejected with [`FrameSubmissionError::InvalidFrame`], as in [`Self::try_send_uncompressed_region()`].
    ///
    /// [2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/fb919fce-cc97-4d2b-8cf5-a737a00ef1a6
    /// [2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/027dd8eb-a066-42e8-ad65-2e0314c4dce5
    /// [2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/edd6c368-4f39-420a-bf14-a0e83c654ab7
    /// [3.1.8.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/028ed301-385c-4b17-84ec-0a158a22c1b2
    pub fn try_send_remotefx_region(
        &mut self,
        surface_id: u16,
        rfx_data: Vec<u8>,
        region: ExclusiveRectangle,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        // An empty region or payload is refused before readiness and backpressure, as in the other region senders, so
        // the rejection doesn't depend on them and isn't counted as backpressure.
        if !(region.left < region.right && region.top < region.bottom) || rfx_data.is_empty() {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_with(surface_id, |_| Ok(()))?;
        if !Self::rect_fits_surface(&surface, &region) {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id: Codec1Type::RemoteFx,
            pixel_format: surface.pixel_format,
            destination_rectangle: region,
            bitmap_data: rfx_data,
        }));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// Queue a RemoteFX Progressive frame for transmission.
    ///
    /// Progressive frames use `WireToSurface2Pdu` with a pre-encoded progressive
    /// block stream as the bitmap payload. The `codec_context_id` associates
    /// this data with persistent tile state on the client.
    ///
    /// The `progressive_data` must be a valid progressive block stream
    /// (SYNC + CONTEXT + FRAME_BEGIN + REGION + FRAME_END) as produced by
    /// `ironrdp_pdu::codecs::rfx::progressive::encode_progressive_stream()`.
    ///
    /// Returns `Some(frame_id)` if queued, `None` if not ready or backpressured.
    /// Also returns `None`, and logs the reason at trace level, for a client that must not be sent this codec
    /// ([`CodecCapabilities::remotefx_progressive`]).
    pub fn send_remotefx_progressive_frame(
        &mut self,
        surface_id: u16,
        codec_context_id: u32,
        progressive_data: Vec<u8>,
        timestamp_ms: u32,
    ) -> Option<u32> {
        if !self.is_ready() {
            return None;
        }
        if !self.supports_remotefx_progressive() {
            trace!(
                reason = "RemoteFX Progressive is not available to a client that set THINCLIENT",
                "Progressive frame refused"
            );
            return None;
        }
        if self.should_backpressure() {
            self.qoe.record_backpressure();
            return None;
        }

        let surface = self.surfaces.get(surface_id)?;

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);

        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));

        self.output_queue.push_back(GfxPdu::WireToSurface2(WireToSurface2Pdu {
            surface_id,
            codec_id: Codec2Type::RemoteFxProgressive,
            codec_context_id,
            pixel_format: surface.pixel_format,
            bitmap_data: progressive_data,
        }));

        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Some(frame_id)
    }

    /// Queue the deletion of a RemoteFX Progressive codec context on the client ([2.2.2.3]
    /// RDPGFX_DELETE_ENCODING_CONTEXT_PDU).
    ///
    /// The client creates a codec context the first time it receives a `codec_context_id` (MS-RDPEGFX [3.3.5.2]), from
    /// [`Self::send_remotefx_progressive_frame()`] or from a [`MixedTilePayload::RemoteFxProgressive`] tile.
    /// Per MS-RDPEGFX [3.3.1.1], a context is no longer required once its bitmap has been fully rendered, and the
    /// server sends this message once it determines that a context will no longer be used.
    ///
    /// Deleting a context does not reset what later difference tiles are added to.
    /// [3.3.1.3] keeps a tile's sub-band diffing context for the whole connection, or until its surface is deleted.
    ///
    /// [3.2.5.3] requires that the surface and the codec context both exist on the client.
    /// The server keeps no record of codec contexts, so `codec_context_id` must be one that the client received on this
    /// surface since the surface was created, and that has not been deleted since.
    /// Unlike [3.2.5.2] for the bitmap data, [3.2.5.3] does not require a logical frame.
    /// The PDU is queued on its own, and it falls between frames because every sender queues a whole frame at once.
    /// It has no frame ID, the client does not acknowledge it, and it is not refused under backpressure.
    ///
    /// Like [`Self::delete_surface()`] and [`Self::map_surface_to_window()`] it is not a frame.
    /// Unlike them it also refuses before the server is ready, because a channel that starts again without a close
    /// keeps its surfaces while it waits for capabilities.
    ///
    /// Returns `false`, and queues nothing, if the server is not ready or the surface is unknown.
    ///
    /// [2.2.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/0dfc9708-847a-4bf0-829a-481e7b826d6d
    /// [3.2.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/1e5c319d-8e52-4b1a-80b7-1b3d7f01ac58
    /// [3.2.5.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/68293839-e544-4a65-aacb-3493bf742b4a
    /// [3.3.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/299cd7a7-787e-4ec7-9ede-b47a1827aaf5
    /// [3.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/7d709f0b-6495-4ded-b0f7-505b7138cf6c
    /// [3.3.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/9791fc34-7644-4279-844f-7728ae9959c2
    pub fn delete_encoding_context(&mut self, surface_id: u16, codec_context_id: u32) -> bool {
        if !self.is_ready() || !self.surfaces.contains(surface_id) {
            return false;
        }

        self.output_queue
            .push_back(GfxPdu::DeleteEncodingContext(DeleteEncodingContextPdu {
                surface_id,
                codec_context_id,
            }));

        trace!(surface_id, codec_context_id, "Deleted encoding context");
        true
    }

    /// Queue a ClearCodec frame for transmission.
    ///
    /// ClearCodec is a mandatory lossless codec for all EGFX versions. It
    /// provides excellent compression for text, UI elements, and icons.
    ///
    /// `bitmap_data` should be a pre-encoded ClearCodec bitmap stream
    /// (as produced by `ironrdp_graphics::clearcodec::ClearCodecEncoder`).
    ///
    /// Returns `Some(frame_id)` if queued, `None` if backpressure is active
    /// or the server is not ready.
    pub fn send_clearcodec_frame(
        &mut self,
        surface_id: u16,
        destination_rectangle: ExclusiveRectangle,
        bitmap_data: Vec<u8>,
        timestamp_ms: u32,
    ) -> Option<u32> {
        if !self.is_ready() {
            return None;
        }
        if self.should_backpressure() {
            self.qoe.record_backpressure();
            return None;
        }

        let surface = self.surfaces.get(surface_id)?;

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);

        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));

        self.output_queue.push_back(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id: Codec1Type::ClearCodec,
            pixel_format: surface.pixel_format,
            destination_rectangle,
            bitmap_data,
        }));

        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Some(frame_id)
    }

    /// Queue a fill of rectangles of a surface with one color, with a typed rejection.
    ///
    /// The fill goes in an `RDPGFX_SOLIDFILL_PDU` (MS-RDPEGFX [2.2.2.4]), which is used "to instruct the client to fill
    /// a collection of rectangles on a destination surface with a solid color", so a region of one color costs eight
    /// bytes a rectangle instead of an encoded bitmap.
    /// It's queued between a `StartFrame` and an `EndFrame` of its own, since [MS-RDPEGFX] 3.2.5.4 requires it to be
    /// "part of a logical frame".
    ///
    /// `fill_pixel` is an `RDPGFX_COLOR32` ([2.2.1.3]) in the surface's pixel format, as [MS-RDPEGFX] 3.2.5.4 requires,
    /// so its `xa` byte is the alpha of a [`PixelFormat::ARgb`] surface and is ignored on a [`PixelFormat::XRgb`] one.
    /// `rectangles` use exclusive right and bottom bounds, like the wire-format `RDPGFX_RECT16`.
    ///
    /// No capability flag is needed, since none of the capability sets of [MS-RDPEGFX] 2.2.3 concerns this command.
    ///
    /// An empty list, more rectangles than the 16-bit `fillRectCount` can count, and a rectangle that is empty or
    /// doesn't lie inside the surface are rejected with [`FrameSubmissionError::InvalidFrame`], and nothing is
    /// queued, as in [`Self::try_send_uncompressed_region()`].
    ///
    /// [2.2.2.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/d696ab07-fd47-42f6-a601-c8b6fae26577
    /// [2.2.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/8ea9699d-d511-4e16-b7d3-74d6fc0e0652
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
    pub fn try_send_solid_fill(
        &mut self,
        surface_id: u16,
        fill_pixel: Color,
        rectangles: Vec<ExclusiveRectangle>,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        // The checks that need only the arguments come first, as in the region senders, so the rejection doesn't vary
        // with readiness or backpressure and isn't counted as backpressure.
        if !Self::solid_fill_args_valid(&rectangles) {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_with(surface_id, |_| Ok(()))?;
        // Whether a rectangle lies inside the surface needs the surface, so it follows the lookup.
        if !rectangles.iter().all(|rect| Self::rect_fits_surface(&surface, rect)) {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::SolidFill(SolidFillPdu {
            surface_id,
            fill_pixel,
            rectangles,
        }));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// Whether a fill has rectangles, none of them empty, and no more than the 16-bit `fillRectCount` can count.
    ///
    /// INVARIANT: for a list this accepts, `rectangles.len() <= u16::MAX`.
    /// A longer list would fail to encode, and [`Self::drain_output()`] treats an encoding failure as a bug.
    fn solid_fill_args_valid(rectangles: &[ExclusiveRectangle]) -> bool {
        !rectangles.is_empty()
            && u16::try_from(rectangles.len()).is_ok()
            && rectangles
                .iter()
                .all(|rect| rect.left < rect.right && rect.top < rect.bottom)
    }

    // ========================================================================
    // Bitmap Cache
    // ========================================================================

    /// Queue a copy of a rectangle of a surface into a slot of the client's bitmap cache, with a typed rejection.
    ///
    /// The copy goes in an `RDPGFX_SURFACE_TO_CACHE_PDU` (MS-RDPEGFX [2.2.2.6]).
    /// It is used "to instruct the client to copy bitmap data from a source surface to the bitmap cache".
    /// Pasting the entry later with [`Self::try_send_cache_to_surface()`] costs a few bytes, not an encoded bitmap.
    /// It's queued between a `StartFrame` and an `EndFrame` of its own, since MS-RDPEGFX [3.2.5.6] requires it to be
    /// "part of a logical frame", and the frame is tracked for acknowledgement.
    ///
    /// The server chooses the slot (MS-RDPEGFX [3.2.1.1]).
    /// Slots are one-based ([3.3.1.4]: "identified by a one-based slot index"), from 1 to 25,600.
    /// They run to 4,096 when the confirmed capabilities constrain the cache to 16 MB.
    /// `THINCLIENT` and `SMALL_CACHE` do that in versions 8 and 8.1, `SMALL_CACHE` in the later versions that have it,
    /// and version 10.3 does it without a flag.
    /// A slot that holds an entry is overwritten.
    /// FreeRDP's client sizes its slot table from its own `GfxSmallCache` setting, not from the confirmed set.
    /// A confirm without `SMALL_CACHE` can therefore leave slots 4,097 to 25,600 unusable on it.
    /// `cache_key` is the key the client tags the entry with.
    /// It reports the key in a `CacheImportOffer` ([2.2.2.16]) if it keeps the entry for a later connection.
    ///
    /// `source_rectangle` uses exclusive right and bottom bounds, like the wire-format `RDPGFX_RECT16`.
    /// An entry takes four bytes a pixel.
    /// [3.3.1.4] says the bitmap data in the occupied slots "MUST NOT exceed the total size of the cache".
    /// That is 100 MB, or 16 MB when the cache is constrained.
    /// The entries a client imported count at the size in the offer.
    ///
    /// Once the PDU is queued, the slot is recorded as filled.
    /// [3.2.5.6] says the Bitmap Cache Map "MUST be updated".
    /// That lets [`Self::try_send_cache_to_surface()`] and [`Self::try_send_evict_cache_entry()`] refer to it.
    /// The record outlives the surface the entry was copied from and a [`Self::resize()`].
    /// The cache isn't part of the graphics output, and [3.3.5.14] resizes only the output buffer.
    /// The record starts again when the client advertises capabilities again mid-session.
    /// After a confirm of version 10.3 or later, [3.2.5.18] has the server "assume that the client has disregarded all
    /// the messages sent by the server prior to RDPGFX_CAPS_CONFIRM_PDU".
    /// The server does the same for earlier versions.
    /// It also starts again when the channel closes, which ends the protocol (MS-RDPEGFX [1.5]).
    ///
    /// An empty source rectangle and slot 0 are rejected with [`FrameSubmissionError::InvalidFrame`] first of all.
    /// So are a source rectangle that doesn't lie inside the source surface, a slot above the number the cache has, and
    /// an entry that would take the occupied slots past the size of the cache.
    /// Nothing is queued by a rejection, as in [`Self::try_send_uncompressed_region()`].
    /// An unknown surface is reported as [`FrameSubmissionError::UnknownSurface`] with its ID.
    /// No capability flag is needed beyond the cache size, since none of the capability sets of MS-RDPEGFX 2.2.3
    /// concerns this command otherwise.
    ///
    /// [2.2.2.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/01108b9f-a888-4e5c-b790-42d5c5985998
    /// [2.2.2.16]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/890f0077-dedb-4b22-8b20-ea69b9cfcacd
    /// [3.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/66c6535d-3a26-4d41-a2be-5d390794242b
    /// [1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/b5f1dab5-a3ab-44c8-8c53-0c553a909907
    /// [3.2.5.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/dcc00e1d-2f76-4b91-b228-a9932b900ceb
    /// [3.2.5.18]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/478c0920-22a7-4817-bb25-683dc54ee570
    /// [3.3.1.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/d1c1540f-9bc7-4344-81e0-3cce6b845f86
    /// [3.3.5.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f39e0c2d-004e-400e-8ef2-7f52d1f62d49
    pub fn try_send_surface_to_cache(
        &mut self,
        surface_id: u16,
        source_rectangle: ExclusiveRectangle,
        cache_slot: u16,
        cache_key: u64,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        // The checks that need only the arguments come first, as in the region senders, so the rejection doesn't vary
        // with readiness or backpressure and isn't counted as backpressure.
        if cache_slot == 0
            || !(source_rectangle.left < source_rectangle.right && source_rectangle.top < source_rectangle.bottom)
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        let surface = self.prepare_with(surface_id, |_| Ok(()))?;
        // Whether the rectangle lies inside the surface, and what the cache can hold, need the surface and the
        // confirmed capabilities, so they follow the lookups.
        let caps = self.negotiated_caps.as_ref().ok_or(FrameSubmissionError::NotReady)?;
        let (max_slots, max_bytes) = bitmap_cache_capacity(caps);
        // INVARIANT: the check above established that both extents of the source rectangle are positive.
        let width = source_rectangle.right - source_rectangle.left;
        let height = source_rectangle.bottom - source_rectangle.top;
        let bytes = u64::from(width) * u64::from(height) * BITMAP_CACHE_BYTES_PER_PIXEL;
        // The entry this one replaces frees its bytes.
        let bytes_in_other_slots = self.bitmap_cache.bytes_outside(cache_slot);
        if !Self::rect_fits_surface(&surface, &source_rectangle)
            || max_slots < cache_slot
            || max_bytes < bytes.saturating_add(bytes_in_other_slots)
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::SurfaceToCache(SurfaceToCachePdu {
            surface_id,
            cache_key,
            cache_slot,
            source_rectangle,
        }));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));
        self.bitmap_cache.insert(
            cache_slot,
            BitmapCacheEntry {
                size: Some((width, height)),
                bytes,
            },
        );

        Ok(frame_id)
    }

    /// Queue a paste of an entry of the client's bitmap cache to points on a surface, with a typed rejection.
    ///
    /// The paste goes in an `RDPGFX_CACHE_TO_SURFACE_PDU` (MS-RDPEGFX [2.2.2.7]).
    /// It is used "to instruct the client to copy bitmap data from the bitmap cache to a destination surface".
    /// The client copies the bitmap to each of `destination_points` (MS-RDPEGFX [3.3.5.7]).
    /// Each point is the top-left corner of one copy on the destination surface.
    /// It's queued between a `StartFrame` and an `EndFrame` of its own, since MS-RDPEGFX [3.2.5.7] requires it to be
    /// "part of a logical frame", and the frame is tracked for acknowledgement.
    ///
    /// [3.2.5.7] also requires that "the bitmap cache slot identified by the cacheSlot field MUST contain a valid
    /// bitmap entry on the client".
    /// The server knows which slots do.
    /// They are the ones it filled with [`Self::try_send_surface_to_cache()`] and has not evicted, and the ones it
    /// assigned in the reply to a `CacheImportOffer`.
    /// Any other slot is reported as [`FrameSubmissionError::UnknownCacheSlot`] with its number.
    ///
    /// For an entry that [`Self::try_send_surface_to_cache()`] stored, each copy must lie inside the destination
    /// surface, as FreeRDP's client fails the whole command otherwise.
    /// The size of an imported entry isn't known to the server, so a paste of one isn't checked against the surface.
    ///
    /// An empty list, more points than the 16-bit `destPtsCount` can count and a coordinate above `i16::MAX` are
    /// rejected with [`FrameSubmissionError::InvalidFrame`] before anything else.
    /// The signed `RDPGFX_POINT16` of [2.2.1.1] can't carry such a coordinate.
    /// A copy that doesn't lie inside the destination surface is rejected the same way.
    /// Nothing is queued by a rejection, as in [`Self::try_send_uncompressed_region()`].
    /// An unknown surface is reported as [`FrameSubmissionError::UnknownSurface`] with its ID.
    ///
    /// [2.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/dd4f5693-e2d1-470e-b3d1-e760a3134876
    /// [2.2.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/78c00bcd-f5cb-4c33-8d6c-f4cd50facfab
    /// [3.2.5.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/48a7022d-7507-4d5c-91ea-51b907b9e75d
    /// [3.3.5.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/b2a60ac5-f4fe-4a31-855d-e7db2fab5729
    pub fn try_send_cache_to_surface(
        &mut self,
        cache_slot: u16,
        surface_id: u16,
        destination_points: Vec<Point>,
        timestamp_ms: u32,
    ) -> Result<u32, FrameSubmissionError> {
        // The checks that need only the arguments come first, so the rejection doesn't vary with readiness or
        // backpressure and isn't counted as backpressure.
        if destination_points.is_empty()
            || u16::try_from(destination_points.len()).is_err()
            || destination_points
                .iter()
                .any(|point| i16::try_from(point.x).is_err() || i16::try_from(point.y).is_err())
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }
        // INVARIANT: destination_points.len() <= u16::MAX, the most the 16-bit destPtsCount can count.
        // A longer list would fail to encode, and drain_output() treats an encoding failure as a bug.
        let destination = self.prepare_with(surface_id, |_| Ok(()))?;
        let entry = self
            .bitmap_cache
            .get(cache_slot)
            .ok_or(FrameSubmissionError::UnknownCacheSlot { cache_slot })?;
        let copy_fits = |point: &Point, (width, height): (u16, u16)| {
            point
                .x
                .checked_add(width)
                .is_some_and(|right| right <= destination.width)
                && point
                    .y
                    .checked_add(height)
                    .is_some_and(|bottom| bottom <= destination.height)
        };
        if let Some(size) = entry.size
            && !destination_points.iter().all(|point| copy_fits(point, size))
        {
            return Err(FrameSubmissionError::InvalidFrame);
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.push_back(GfxPdu::CacheToSurface(CacheToSurfacePdu {
            cache_slot,
            surface_id,
            destination_points,
        }));
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Ok(frame_id)
    }

    /// Queue the removal of an entry from the client's bitmap cache, with a typed rejection.
    ///
    /// The removal goes in an `RDPGFX_EVICT_CACHE_ENTRY_PDU` (MS-RDPEGFX [2.2.2.8]).
    /// It is used "to instruct the client to delete an entry from the bitmap cache".
    /// [3.2.5.8] requires that "the bitmap cache slot identified by the cacheSlot field MUST contain a valid bitmap
    /// entry on the client".
    /// A slot the server has no entry for is reported as [`FrameSubmissionError::UnknownCacheSlot`] with its number.
    /// Nothing is queued then.
    /// Once the PDU is queued the slot is no longer recorded as filled.
    /// [3.2.5.8] has the key and slot index "removed from the Bitmap Cache Map", and the slot can be filled again.
    ///
    /// Unlike [3.2.5.6] and [3.2.5.7] for the commands that fill and read the cache, [3.2.5.8] does not require a
    /// logical frame.
    /// The PDU is queued on its own, and it falls between frames because every sender queues a whole frame at once.
    /// It has no frame ID, the client does not acknowledge it, and it is not refused under backpressure.
    ///
    /// Returns [`FrameSubmissionError::NotReady`] before the capabilities are confirmed.
    ///
    /// [2.2.2.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/9dd32c5c-fabc-497b-81be-776fa581a4f6
    /// [3.2.5.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/dcc00e1d-2f76-4b91-b228-a9932b900ceb
    /// [3.2.5.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/48a7022d-7507-4d5c-91ea-51b907b9e75d
    /// [3.2.5.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/2ae028cb-47f7-425c-a205-c11b5edef982
    pub fn try_send_evict_cache_entry(&mut self, cache_slot: u16) -> Result<(), FrameSubmissionError> {
        if !self.is_ready() {
            return Err(FrameSubmissionError::NotReady);
        }
        if !self.bitmap_cache.remove(cache_slot) {
            return Err(FrameSubmissionError::UnknownCacheSlot { cache_slot });
        }

        self.output_queue
            .push_back(GfxPdu::EvictCacheEntry(EvictCacheEntryPdu { cache_slot }));

        Ok(())
    }

    // ========================================================================
    // Mixed-Codec Frame Support
    // ========================================================================

    /// Queue a mixed-codec frame containing tiles encoded with different codecs.
    ///
    /// This is the core of multi-codec EGFX: a single frame update can contain
    /// ClearCodec tiles (lossless text), Progressive tiles (photos), and H.264
    /// tiles (video), all sent between one `StartFrame`/`EndFrame` pair.
    ///
    /// MS-RDPEGFX [3.3.5.1] (processing an `RDPGFX_WIRE_TO_SURFACE_PDU_1`
    /// message) has the client copy a decoded ClearCodec or AVC420 tile to the
    /// surface when it processes the PDU, so where two such tiles overlap the
    /// one sent later is what remains. A Progressive tile follows [3.3.5.2]
    /// instead, which only says it SHOULD be copied once enough of it is
    /// decoded and updated as later PDUs arrive, so the spec doesn't order it
    /// against an overlapping tile. MS-RDPEGFX [2.2.3.7] requires a client that
    /// did not set `AVC_DISABLED` at capability version 10.4 or later to process
    /// AVC420 in the same frame as other codecs; earlier capability versions
    /// make no such promise. [`CodecCapabilities::avc420_in_mixed_frames`]
    /// reports whether the negotiated set makes it.
    /// Copies and fills don't count as a codec there.
    /// A copy is an `RDPGFX_SURFACE_TO_SURFACE_PDU` (2.2.2.5) and a fill an `RDPGFX_SOLIDFILL_PDU` (2.2.2.4).
    /// Neither message names a codec.
    ///
    /// Every tile is checked before the frame is queued.
    /// Progressive tiles need [`CodecCapabilities::remotefx_progressive`].
    /// AVC420 tiles need AVC420 support in the negotiated capabilities and AVC444 tiles need
    /// AVC444 support; an AVC444 tile's second sub-stream must be present
    /// exactly when its LC is `LUMA_AND_CHROMA`. A frame that mixes an AVC tile
    /// (AVC420, AVC444 or AVC444v2) with a tile of another codec needs
    /// capability version 10.4 or later. The spec promises that only for
    /// AVC420, and only from there; AVC444 beside another codec is held to the
    /// same floor because no version promises it at all. A frame whose tiles
    /// all use one codec is not covered by it. Each AVC tile needs at least one
    /// region, and so does the second sub-stream of an AVC444 tile, unlike
    /// [`Self::send_avc420_frame()`], which reads an empty list as the whole
    /// surface: a whole-surface tile would cover the tiles sent before it. Each
    /// AVC region, ClearCodec destination and rectangle of a fill must be
    /// non-empty and inside the surface. AVC regions also need a QP of at most 51 (for 8-bit video) and
    /// a quality of at most 100 (MS-RDPEGFX [2.2.4.4.2]). If any check fails
    /// nothing is queued and no frame is tracked.
    ///
    /// Returns `Some(frame_id)` if queued, `None` if not ready, backpressured,
    /// or a tile failed its checks. A refusal because of the tiles or the
    /// negotiated capabilities logs its reason at trace level.
    ///
    /// [3.3.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/3fdfcd8d-ec4f-4b7a-8e0d-0385a840ec81
    /// [3.3.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/9791fc34-7644-4279-844f-7728ae9959c2
    /// [2.2.3.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/be5ea8da-44db-478d-b55c-d42d82f11d26
    /// [2.2.4.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/bc54993f-2e3c-4285-b32b-58a4bf4cb02e
    pub fn send_mixed_frame(
        &mut self,
        surface_id: u16,
        tiles: Vec<MixedTilePayload>,
        timestamp_ms: u32,
    ) -> Option<u32> {
        self.send_mixed_frame_on_surfaces(vec![SurfaceTiles { surface_id, tiles }], timestamp_ms)
    }

    /// Queue one mixed-codec frame that draws on several surfaces.
    ///
    /// At the end of a frame the client copies every updated surface that is mapped to the output there, and then
    /// acknowledges the frame once (MS-RDPEGFX [3.3.5.12]), whatever surfaces its updates are for.
    /// So a video can be decoded on a small surface of its own, which isn't shown as long as it isn't mapped, and be
    /// copied to its place on the desktop's surface with [`MixedTilePayload::SurfaceCopy`], beside the desktop's own
    /// tiles.
    /// The server then encodes the video's pixels and not the whole desktop's.
    ///
    /// The parts and their tiles are sent in the order given, so a copy shows what earlier tiles drew on its source:
    /// The client has to have copied a decoded tile to its surface ([3.3.5.1]).
    /// A RemoteFX Progressive tile is the exception.
    /// [3.3.5.2] only says that its bitmap should be copied once enough of it is decoded, so a copy may miss it.
    /// MS-RDPEGFX doesn't say whether a client decodes the AVC streams of two surfaces separately.
    /// One that has a single decoder for all of them breaks when two surfaces are sent AVC.
    ///
    /// Every tile is checked as [`Self::send_mixed_frame()`] says, against its own surface, before anything is queued.
    /// What that says about mixing codecs is about the whole frame.
    ///
    /// A part without tiles is skipped.
    ///
    /// Returns `None` as [`Self::send_mixed_frame()`] does, and also if there are no tiles at all.
    ///
    /// [3.3.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/3fdfcd8d-ec4f-4b7a-8e0d-0385a840ec81
    /// [3.3.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/9791fc34-7644-4279-844f-7728ae9959c2
    /// [3.3.5.12]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/b140c496-b743-4548-84d9-f3c0b151f374
    pub fn send_mixed_frame_on_surfaces(&mut self, mut parts: Vec<SurfaceTiles>, timestamp_ms: u32) -> Option<u32> {
        if !self.is_ready() {
            return None;
        }
        if self.should_backpressure() {
            self.qoe.record_backpressure();
            return None;
        }
        parts.retain(|part| !part.tiles.is_empty());
        if parts.is_empty() {
            trace!("Mixed frame without tiles not sent");
            return None;
        }

        if let Some(reason) = self.mixed_frame_refusal(&parts) {
            trace!(reason, "Mixed frame refused");
            return None;
        }

        let mut updates = Vec::new();
        for SurfaceTiles { surface_id, tiles } in parts {
            let surface = self.surfaces.get(surface_id)?;
            updates.extend(tiles.into_iter().map(|tile| Self::mixed_tile_pdu(surface, tile)));
        }

        let timestamp = Self::make_timestamp(timestamp_ms);
        let frame_id = self.frames.begin_frame(timestamp);
        self.output_queue
            .push_back(GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
        self.output_queue.extend(updates);
        self.output_queue.push_back(GfxPdu::EndFrame(EndFramePdu { frame_id }));

        Some(frame_id)
    }

    /// Why the parts of a mixed frame can't be sent, if they can't.
    fn mixed_frame_refusal(&self, parts: &[SurfaceTiles]) -> Option<&'static str> {
        let tiles = || parts.iter().flat_map(|part| &part.tiles);

        let is_progressive = |tile: &MixedTilePayload| matches!(tile, MixedTilePayload::RemoteFxProgressive { .. });
        if tiles().any(is_progressive) && !self.supports_remotefx_progressive() {
            return Some("RemoteFX Progressive is not available to a client that set THINCLIENT");
        }

        let is_avc420 = |tile: &MixedTilePayload| matches!(tile, MixedTilePayload::Avc420 { .. });
        if tiles().any(is_avc420) && !self.supports_avc420() {
            return Some("AVC420 is not supported by the negotiated capabilities");
        }

        // Tiles of one codec family are never a mix; an AVC tile beside a tile of
        // another family needs the 10.4 floor (AVC444 and AVC444v2 count as one family).
        let families = || {
            tiles().filter_map(|tile| match tile {
                MixedTilePayload::ClearCodec { .. } => Some(0),
                MixedTilePayload::RemoteFxProgressive { .. } => Some(1),
                MixedTilePayload::Avc420 { .. } => Some(2),
                MixedTilePayload::Avc444(_) | MixedTilePayload::Avc444v2(_) => Some(3),
                MixedTilePayload::SurfaceCopy { .. } | MixedTilePayload::SolidFill { .. } => None,
            })
        };
        let first = families().next();
        let has_avc = families().any(|family| 2 <= family);
        let mixes_codecs = families().any(|family| Some(family) != first);
        if has_avc && mixes_codecs && !self.codec_caps.avc420_in_mixed_frames {
            return Some("AVC beside another codec is not promised by the negotiated capabilities");
        }

        parts.iter().find_map(|part| match self.surfaces.get(part.surface_id) {
            Some(surface) => part
                .tiles
                .iter()
                .find_map(|tile| self.mixed_tile_refusal(surface, tile)),
            None => Some("the surface doesn't exist"),
        })
    }

    /// Why a tile can't be sent for `surface`, if it can't.
    fn mixed_tile_refusal(&self, surface: &Surface, tile: &MixedTilePayload) -> Option<&'static str> {
        match tile {
            MixedTilePayload::ClearCodec { destination, .. } => (!Self::rect_fits_surface(surface, destination))
                .then_some("ClearCodec destination is empty or outside the surface"),
            MixedTilePayload::RemoteFxProgressive { .. } => None,
            MixedTilePayload::Avc420 { regions, .. } => Self::avc_regions_refusal(surface, regions),
            MixedTilePayload::Avc444(tile) | MixedTilePayload::Avc444v2(tile) => {
                if !self.supports_avc444() {
                    return Some("AVC444 is not supported by the negotiated capabilities");
                }
                if !Self::avc444_stream_shape_is_valid(tile.encoding, tile.stream2.is_some()) {
                    return Some("AVC444 second sub-stream does not match the LC value");
                }

                Self::avc_regions_refusal(surface, &tile.stream1_regions).or_else(|| {
                    tile.stream2
                        .as_ref()
                        .and_then(|stream2| Self::avc_regions_refusal(surface, &stream2.regions))
                })
            }
            MixedTilePayload::SurfaceCopy {
                source_surface_id,
                source_rectangle,
                destination_points,
            } => {
                let Some(source) = self.surfaces.get(*source_surface_id) else {
                    return Some("the surface to copy from doesn't exist");
                };
                (!Self::surface_copy_args_valid(source_rectangle, destination_points)
                    || !Self::surface_copy_fits(source, source_rectangle, surface, destination_points))
                .then_some("the copy is empty or outside a surface")
            }
            MixedTilePayload::SolidFill { rectangles, .. } => (!Self::solid_fill_args_valid(rectangles)
                || !rectangles.iter().all(|rect| Self::rect_fits_surface(surface, rect)))
            .then_some("the fill is empty or outside the surface"),
        }
    }

    /// The PDU for a tile that [`Self::mixed_tile_refusal`] has nothing against.
    fn mixed_tile_pdu(surface: &Surface, tile: MixedTilePayload) -> GfxPdu {
        let surface_id = surface.id;
        let pixel_format = surface.pixel_format;
        match tile {
            MixedTilePayload::ClearCodec {
                destination,
                bitmap_data,
            } => GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id,
                codec_id: Codec1Type::ClearCodec,
                pixel_format,
                destination_rectangle: destination,
                bitmap_data,
            }),
            MixedTilePayload::RemoteFxProgressive {
                codec_context_id,
                progressive_data,
            } => GfxPdu::WireToSurface2(WireToSurface2Pdu {
                surface_id,
                codec_id: Codec2Type::RemoteFxProgressive,
                codec_context_id,
                pixel_format,
                bitmap_data: progressive_data,
            }),
            MixedTilePayload::Avc420 { regions, h264_data } => GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id,
                codec_id: Codec1Type::Avc420,
                pixel_format,
                destination_rectangle: Self::compute_dest_rect(&regions, surface.width, surface.height),
                bitmap_data: encode_avc420_bitmap_stream(&regions, &h264_data),
            }),
            MixedTilePayload::Avc444(tile) => {
                GfxPdu::WireToSurface1(Self::avc444_tile_pdu(Codec1Type::Avc444, surface, &tile))
            }
            MixedTilePayload::Avc444v2(tile) => {
                GfxPdu::WireToSurface1(Self::avc444_tile_pdu(Codec1Type::Avc444v2, surface, &tile))
            }
            MixedTilePayload::SurfaceCopy {
                source_surface_id,
                source_rectangle,
                destination_points,
            } => GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id,
                destination_surface_id: surface_id,
                source_rectangle,
                destination_points,
            }),
            MixedTilePayload::SolidFill { fill_pixel, rectangles } => GfxPdu::SolidFill(SolidFillPdu {
                surface_id,
                fill_pixel,
                rectangles,
            }),
        }
    }

    // ========================================================================
    // Output Management
    // ========================================================================

    /// Drain the output queue, ZGFX-wrapping each PDU for DVC transmission.
    ///
    /// Each `GfxPdu` is encoded to bytes then wrapped in uncompressed ZGFX
    /// segment format. Windows clients expect this wrapping on the EGFX DVC.
    ///
    /// # Panics
    ///
    /// Panics if a `GfxPdu` fails to encode. This indicates a bug in the PDU
    /// encoding logic, not a runtime condition.
    #[expect(clippy::as_conversions, reason = "Box<T> to Box<dyn Trait> coercion")]
    pub fn drain_output(&mut self) -> Vec<DvcMessage> {
        let mode = self.compression_mode;
        let pdus: Vec<_> = self.output_queue.drain(..).collect();

        // `drain_output` runs synchronously on the caller's send path (for example under `GfxServerHandle`'s mutex on
        // the connection task), so slow ZGFX compression delays inbound PDU processing and outbound queuing.
        // `compression_budget` limits that work.
        let mut compression_budget = self.compression_budget.unwrap_or(usize::MAX);
        let drain_start = Instant::now();
        let mut total_uncompressed: usize = 0;
        let mut total_compressed: usize = 0;
        let pdu_count = pdus.len();

        let messages: Vec<DvcMessage> = pdus
            .into_iter()
            .map(|pdu| {
                let pdu_name = pdu.name();
                let pdu_size = pdu.size();
                let mut pdu_bytes = vec![0u8; pdu_size];
                let mut cursor = WriteCursor::new(&mut pdu_bytes);
                pdu.encode(&mut cursor).expect("GfxPdu encoding should not fail");
                total_uncompressed += pdu_size;

                // H.264 and HEVC bitstreams are already entropy coded, so searching them
                // for matches costs CPU on the caller's send path and almost never
                // shrinks them. Send them uncompressed, but still record their
                // bytes in the history (MS-RDPEGFX 3.1.9.1.2).
                let is_compressed_video = matches!(
                    &pdu,
                    GfxPdu::WireToSurface1(wire)
                        if matches!(
                            wire.codec_id,
                            Codec1Type::Avc420
                                | Codec1Type::Avc444
                                | Codec1Type::Avc444v2
                                | Codec1Type::Hevc420
                                | Codec1Type::Hevc444
                        )
                );

                let wrapped = match mode {
                    CompressionMode::Never => wrap_uncompressed(&pdu_bytes),
                    CompressionMode::Auto | CompressionMode::Always if is_compressed_video => {
                        wrap_uncompressed_recorded(&pdu_bytes, &mut self.zgfx_compressor)
                    }
                    CompressionMode::Auto | CompressionMode::Always => {
                        compress_and_wrap_egfx_within(
                            &pdu_bytes,
                            &mut self.zgfx_compressor,
                            mode,
                            &mut compression_budget,
                        )
                        // None of the compressor's encoders returns an error today. If one ever did, the
                        // tokens before it would already be in the history, so recording this PDU again
                        // here would not bring the peer back in step. Both histories would need a reset.
                        .unwrap_or_else(|_| wrap_uncompressed(&pdu_bytes))
                    }
                };
                total_compressed += wrapped.len();
                trace!(pdu_name, pdu_size, wrapped = wrapped.len(), mode = ?mode, "ZGFX output");

                Box::new(ZgfxWrappedBytes {
                    bytes: wrapped,
                    pdu_name,
                }) as DvcMessage
            })
            .collect();

        // Log batches taking at least 10 ms at INFO because they eat into the per-frame budget, and shorter non-empty
        // batches at DEBUG so the ZGFX compression ratio stays visible in debug traces.
        let elapsed = drain_start.elapsed();
        if elapsed >= core::time::Duration::from_millis(10) {
            tracing::info!(
                pdu_count,
                total_uncompressed,
                total_compressed,
                ratio = format!("{:.2}", total_uncompressed as f32 / total_compressed.max(1) as f32),
                drain_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                mode = ?mode,
                "EGFX drain_output (ZGFX compress) slow"
            );
        } else if pdu_count > 0 {
            tracing::debug!(
                pdu_count,
                total_uncompressed,
                total_compressed,
                ratio = format!("{:.2}", total_uncompressed as f32 / total_compressed.max(1) as f32),
                drain_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                mode = ?mode,
                "EGFX drain_output"
            );
        }
        messages
    }

    /// Check if there are pending PDUs to send
    #[must_use]
    pub fn has_pending_output(&self) -> bool {
        !self.output_queue.is_empty()
    }

    // ========================================================================
    // Internal Message Handlers
    // ========================================================================

    fn handle_capabilities_advertise(&mut self, pdu: CapabilitiesAdvertisePdu) {
        // Detect mid-session re-advertise. mstsc (and likely other clients)
        // emits a fresh CapsAdvertise as a decoder-recovery sequence under
        // load, typically when its EGFX decoder loses sync after a long
        // P-slice chain. Before sending CapsAdvertise the client has cleared
        // its surface/frame/cache state, so the server must mirror that
        // silently (no DeleteSurface PDUs, the client doesn't have those
        // surfaces anymore and treats a stray DeleteSurface as a protocol
        // violation, leading to TCP RST within milliseconds).
        //
        // Observed: macOS Windows App and mstsc on Windows 11 both initiate
        // this sequence.
        // MS-RDPEGFX 3.2.5.18 has a server that confirmed version 10.3 or later resend the confirm.
        // It must also "reset the protocol to the initial state" when it receives the advertisement again.
        // For earlier versions the spec is silent.
        // The empirical pattern there is CapsAdvertise ->
        // CacheImportOffer -> expect server to emit CapsConfirm +
        // ResetGraphics + CreateSurface(id=0) + MapSurfaceToOutput + IDR.
        let is_readvertise = self.state == ServerState::Ready;
        if is_readvertise {
            debug!(
                "EGFX: mid-session CapsAdvertise observed, silently clearing surface and frame \
                 state for re-initialization (no DeleteSurface PDU emitted, surface ID counter reset)"
            );
            self.surfaces.reset_for_reinit();
            self.bitmap_cache.clear();
            self.frames.clear_acknowledgement_state();
            self.reset_graphics_sent = false;
        }

        self.handler.capabilities_advertise(&pdu);
        let server_caps = self.handler.preferred_capabilities();

        // Parse client raw caps into typed. Silently skip unknown versions for
        // negotiation purposes (the raw form is still observable in `pdu`), but
        // treat parse failures for known versions as malformed input instead of
        // negotiating as if the client never advertised them.
        let mut client_caps = Vec::with_capacity(pdu.0.len());
        for raw in &pdu.0 {
            match raw.parsed() {
                Ok(Some(cap)) => client_caps.push(cap),
                Ok(None) => {}
                Err(e) => {
                    warn!(error = ?e, "Received malformed client capability set; aborting capability negotiation");
                    return;
                }
            }
        }

        // When no version overlaps with server preferences, confirm the client's
        // highest-priority capability to avoid confirming a version the client
        // did not advertise.
        let negotiated = sanitize_capabilities_for_confirm(
            negotiate_capabilities(&client_caps, &server_caps).unwrap_or_else(|| {
                warn!("No capability match with server preferences, selecting client's highest version");
                let mut client_sorted = client_caps.clone();
                client_sorted.sort_by_key(|cap| core::cmp::Reverse(capability_priority(cap)));
                client_sorted
                    .into_iter()
                    .next()
                    .map(retain_client_constraints)
                    .unwrap_or(CapabilitySet::V8 {
                        flags: CapabilitiesV8Flags::empty(),
                    })
            }),
        );

        if !self.handler.accept_capabilities(&negotiated) {
            debug!(
                ?negotiated,
                "EGFX: the handler declined the graphics pipeline, no CapabilitiesConfirm sent"
            );
            self.negotiated_caps = None;
            self.codec_caps = CodecCapabilities::default();
            self.state = ServerState::WaitingForCapabilities;
            return;
        }

        self.codec_caps = CodecCapabilities::from_capability_set(&negotiated);
        self.state = ServerState::Ready;
        let negotiated = self.negotiated_caps.insert(negotiated);

        self.output_queue
            .push_back(GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(
                negotiated,
            )));

        self.handler.on_ready(negotiated);
    }

    fn handle_frame_acknowledge(&mut self, pdu: FrameAcknowledgePdu) {
        let queue_depth = pdu.queue_depth.to_u32();
        let suspended = queue_depth == SUSPEND_FRAME_ACK_QUEUE_DEPTH;
        if !self.is_ready() && !suspended {
            debug!(
                frame_id = pdu.frame_id,
                "Ignoring frame acknowledgement outside active EGFX generation"
            );
            return;
        }

        let Some(info) = self.frames.acknowledge(pdu.frame_id, queue_depth) else {
            let accepted = if suspended {
                self.frames.suspend_from_untracked_ack(pdu.frame_id)
            } else {
                self.frames.resume_from_untracked_ack(pdu.frame_id, queue_depth)
            };
            if accepted {
                self.handler
                    .on_frame_ack(pdu.frame_id, queue_depth, pdu.total_frames_decoded);
                return;
            }
            debug!(
                frame_id = pdu.frame_id,
                queue_depth, "Ignoring unknown or stale frame acknowledgement"
            );
            return;
        };

        let rtt = info.sent_at.elapsed();
        self.qoe.record_rtt(rtt);
        self.qoe.record_frame_ack(info.size_bytes);
        debug!(
            frame_id = pdu.frame_id,
            latency_us = u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX),
            queue_depth,
            suspended,
            in_flight_after = self.frames.in_flight(),
            "EGFX FrameAcknowledge received"
        );
        self.handler
            .on_frame_ack(pdu.frame_id, queue_depth, pdu.total_frames_decoded);
    }

    fn handle_qoe_frame_acknowledge(&mut self, pdu: QoeFrameAcknowledgePdu) {
        let metrics = QoeMetrics {
            frame_id: pdu.frame_id,
            timestamp: pdu.timestamp,
            time_diff_se: pdu.time_diff_se,
            time_diff_dr: pdu.time_diff_dr,
        };

        self.qoe.record_qoe(&metrics);
        self.handler.on_qoe_metrics(metrics);
    }

    fn handle_cache_import_offer(&mut self, pdu: CacheImportOfferPdu) {
        let accepted = self.handler.on_cache_import_offer(&pdu);

        // 3.2.5.16: the slot assigned to each imported entry goes into the Bitmap Cache Map.
        // That lets the entry be pasted and evicted.
        // The reply pairs the Nth slot with the Nth offered entry.
        // A slot outside the cache is the handler's error, and the record skips it.
        if let Some(caps) = &self.negotiated_caps {
            let (max_slots, _) = bitmap_cache_capacity(caps);
            for (entry, &cache_slot) in pdu.cache_entries.iter().zip(&accepted) {
                if (1..=max_slots).contains(&cache_slot) {
                    self.bitmap_cache.insert(
                        cache_slot,
                        BitmapCacheEntry {
                            size: None,
                            bytes: u64::from(entry.bitmap_len),
                        },
                    );
                }
            }
        }

        self.output_queue
            .push_back(GfxPdu::CacheImportReply(CacheImportReplyPdu { cache_slots: accepted }));
    }
}

impl_as_any!(GraphicsPipelineServer);

impl DvcProcessor for GraphicsPipelineServer {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(256 * 1024)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        // The core capability clamp is applied before the dynamic channel opens,
        // so preserve it here. close() already clears the prior generation.
        self.state = ServerState::WaitingForCapabilities;
        self.channel_id = Some(channel_id);
        debug!(channel_id, "EGFX channel started");
        Ok(vec![])
    }

    fn close(&mut self, _channel_id: u32) {
        debug!("EGFX channel closed");
        self.reset_channel_state();
        self.state = ServerState::Closed;
        self.handler.on_close();
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu = decode(payload).map_err(|e| decode_err!(e))?;

        // Single-source dispatch log. DEBUG level so operators see every
        // client→server EGFX PDU at default debug builds without having to
        // enable TRACE (which floods on the encode side).
        // PROTOCOL COMPLIANCE: client-bound PDU types per MS-RDPEGFX 2.2:
        // CapabilitiesAdvertise (2.2.2.18), FrameAcknowledge (2.2.2.13),
        // QoeFrameAcknowledge (2.2.2.21), CacheImportOffer (2.2.2.16).
        // Anything else lands in the `_` arm as `debug!("Unhandled")`.
        let pdu_kind = match &pdu {
            GfxPdu::CapabilitiesAdvertise(_) => "CapabilitiesAdvertise",
            GfxPdu::FrameAcknowledge(_) => "FrameAcknowledge",
            GfxPdu::QoeFrameAcknowledge(_) => "QoeFrameAcknowledge",
            GfxPdu::CacheImportOffer(_) => "CacheImportOffer",
            _ => "other",
        };
        debug!(pdu_kind, payload_len = payload.len(), "EGFX DVC PDU received");

        match pdu {
            GfxPdu::CapabilitiesAdvertise(pdu) => {
                self.handle_capabilities_advertise(pdu);
            }
            GfxPdu::FrameAcknowledge(pdu) => {
                self.handle_frame_acknowledge(pdu);
            }
            GfxPdu::QoeFrameAcknowledge(pdu) => {
                self.handle_qoe_frame_acknowledge(pdu);
            }
            GfxPdu::CacheImportOffer(pdu) => {
                self.handle_cache_import_offer(pdu);
            }
            _ => {
                debug!(?pdu, "Unhandled client GFX PDU");
            }
        }

        Ok(self.drain_output())
    }
}

impl DvcServerProcessor for GraphicsPipelineServer {}

// ============================================================================
// AVC444 Encoding Helper
// ============================================================================

/// Encode an AVC444 bitmap stream to bytes
fn encode_avc444_bitmap_stream(stream: &Avc444BitmapStream<'_>) -> Vec<u8> {
    use ironrdp_pdu::Encode as _;

    let size = stream.size();
    let mut buf = vec![0u8; size];
    let mut cursor = WriteCursor::new(&mut buf);

    stream
        .encode(&mut cursor)
        .expect("encode_avc444_bitmap_stream: encoding failed");

    buf
}

/// One primary monitor covering the whole output, the layout of a single-monitor session.
///
/// The Reset Graphics PDU describes the session's monitor layout ([MS-RDPEGFX 2.2.2.14]). mstsc sizes its desktop from
/// these monitors: with none, it keeps its previous desktop size and scales or crops the new output into it.
///
/// An output with no width or height gets no monitor: a monitor's right and bottom edges are inclusive
/// (MS-RDPBCGR 2.2.1.3.6.1), so no monitor can cover an empty output, and one ending at -1 would be inverted.
/// [MS-RDPEGFX 2.2.2.14] bounds the output's width and height only above, at 32766.
///
/// [MS-RDPEGFX 2.2.2.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/60c8841c-3288-473b-82c3-340e24f51f98
fn primary_monitor(width: u16, height: u16) -> Vec<Monitor> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    vec![Monitor {
        left: 0,
        top: 0,
        right: i32::from(width) - 1,
        bottom: i32::from(height) - 1,
        flags: MonitorFlags::PRIMARY,
    }]
}

#[cfg(test)]
mod capability_negotiation_tests {
    use super::*;

    #[test]
    fn preserves_client_avc_disabled_constraint() {
        let cases = [
            (
                CapabilitySet::V10 {
                    flags: CapabilitiesV10Flags::AVC_DISABLED | CapabilitiesV10Flags::SMALL_CACHE,
                },
                CapabilitySet::V10 {
                    flags: CapabilitiesV10Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_2 {
                    flags: CapabilitiesV10Flags::AVC_DISABLED | CapabilitiesV10Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_2 {
                    flags: CapabilitiesV10Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_3 {
                    flags: CapabilitiesV103Flags::AVC_DISABLED,
                },
                CapabilitySet::V10_3 {
                    flags: CapabilitiesV103Flags::empty(),
                },
            ),
            (
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_5 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_5 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_6Err {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6Err {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::SMALL_CACHE,
                },
            ),
        ];

        for (client, server) in cases {
            assert_eq!(
                negotiate_capabilities(core::slice::from_ref(&client), &[server]),
                Some(client)
            );
        }
    }

    #[test]
    fn removes_avc_thin_client_from_malformed_avc_disabled_capabilities() {
        let cases = [
            (
                CapabilitySet::V10_3 {
                    flags: CapabilitiesV103Flags::AVC_DISABLED | CapabilitiesV103Flags::AVC_THIN_CLIENT,
                },
                CapabilitySet::V10_3 {
                    flags: CapabilitiesV103Flags::AVC_THIN_CLIENT,
                },
                CapabilitySet::V10_3 {
                    flags: CapabilitiesV103Flags::AVC_DISABLED,
                },
            ),
            (
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED
                        | CapabilitiesV104Flags::AVC_THIN_CLIENT
                        | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::AVC_THIN_CLIENT | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_5 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED
                        | CapabilitiesV104Flags::AVC_THIN_CLIENT
                        | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_5 {
                    flags: CapabilitiesV104Flags::AVC_THIN_CLIENT | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_5 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED
                        | CapabilitiesV104Flags::AVC_THIN_CLIENT
                        | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::AVC_THIN_CLIENT | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_6Err {
                    flags: CapabilitiesV104Flags::AVC_DISABLED
                        | CapabilitiesV104Flags::AVC_THIN_CLIENT
                        | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6Err {
                    flags: CapabilitiesV104Flags::AVC_THIN_CLIENT | CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6Err {
                    flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
                },
            ),
            (
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::AVC_DISABLED
                        | CapabilitiesV107Flags::AVC_THIN_CLIENT
                        | CapabilitiesV107Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::AVC_THIN_CLIENT | CapabilitiesV107Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
                },
            ),
        ];

        for (client, server, expected) in cases {
            assert_eq!(sanitize_capabilities_for_confirm(client.clone()), expected);
            assert_eq!(negotiate_capabilities(&[client], &[server]), Some(expected));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_suspend_ack_is_honoured_without_a_tracked_sample_or_ready_state() {
        let mut server = GraphicsPipelineServer::new(Box::new(DefaultsHandler));
        let frame_id = server.frames.begin_frame(GraphicsPipelineServer::make_timestamp(0));
        server.frames.acknowledge(frame_id, 0).unwrap();
        server.state = ServerState::Resizing;
        server.handle_frame_acknowledge(FrameAcknowledgePdu {
            frame_id,
            queue_depth: crate::pdu::QueueDepth::Suspend,
            total_frames_decoded: 1,
        });
        assert!(server.frames.is_ack_suspended());
        assert_eq!(server.frames.in_flight(), 0);
        assert!(!server.frames.should_backpressure());
        assert_eq!(
            server.frames.total_acked(),
            1,
            "suspension must not fabricate another RTT/ACK sample"
        );
    }

    #[test]
    fn suspension_resume_eligibility_handles_wrapping_ids_and_repeated_suspend() {
        let mut tracker = FrameTracker::new();
        tracker.next_frame_id = u32::MAX;
        tracker.generation_first_frame_id = u32::MAX;
        let suspended_frame = tracker.begin_frame(GraphicsPipelineServer::make_timestamp(0));
        tracker
            .acknowledge(suspended_frame, SUSPEND_FRAME_ACK_QUEUE_DEPTH)
            .unwrap();
        let during_pause = tracker.begin_frame(GraphicsPipelineServer::make_timestamp(0));
        assert_eq!(during_pause, 0);
        assert!(tracker.suspend_from_untracked_ack(suspended_frame));
        assert!(tracker.resume_from_untracked_ack(during_pause, 0));
        assert!(!tracker.is_ack_suspended());
        assert!(!tracker.resume_from_untracked_ack(during_pause, 99));
        tracker.clear();
        assert!(!tracker.suspend_from_untracked_ack(suspended_frame));
    }

    /// Declines every capability set and records the callbacks it gets.
    #[derive(Default)]
    struct DecliningHandler {
        decline: bool,
        offered: std::sync::Arc<core::sync::atomic::AtomicUsize>,
        ready: std::sync::Arc<core::sync::atomic::AtomicUsize>,
    }

    impl GraphicsPipelineHandler for DecliningHandler {
        fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}
        fn on_ready(&mut self, _negotiated: &CapabilitySet) {
            self.ready.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        fn accept_capabilities(&mut self, _negotiated: &CapabilitySet) -> bool {
            self.offered.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            !self.decline
        }
    }

    fn avc_disabled_advertise() -> CapabilitiesAdvertisePdu {
        CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
        }])
    }

    fn confirms(server: &GraphicsPipelineServer) -> usize {
        server
            .output_queue
            .iter()
            .filter(|pdu| matches!(pdu, GfxPdu::CapabilitiesConfirm(_)))
            .count()
    }

    #[test]
    fn a_declined_pipeline_sends_no_capabilities_confirm() {
        let handler = DecliningHandler {
            decline: true,
            ..Default::default()
        };
        let (offered, ready) = (
            std::sync::Arc::clone(&handler.offered),
            std::sync::Arc::clone(&handler.ready),
        );
        let mut server = GraphicsPipelineServer::new(Box::new(handler));

        server.handle_capabilities_advertise(avc_disabled_advertise());

        assert_eq!(offered.load(core::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(confirms(&server), 0);
        assert_eq!(ready.load(core::sync::atomic::Ordering::Relaxed), 0);
        assert!(!server.is_ready());
        assert!(server.negotiated_capabilities().is_none());
    }

    #[test]
    fn an_accepted_pipeline_is_confirmed() {
        let handler = DecliningHandler::default();
        let ready = std::sync::Arc::clone(&handler.ready);
        let mut server = GraphicsPipelineServer::new(Box::new(handler));

        server.handle_capabilities_advertise(avc_disabled_advertise());

        assert_eq!(confirms(&server), 1);
        assert_eq!(ready.load(core::sync::atomic::Ordering::Relaxed), 1);
        assert!(server.is_ready());
    }

    #[test]
    fn a_declined_re_advertise_leaves_the_ready_state() {
        let handler = DecliningHandler::default();
        let mut server = GraphicsPipelineServer::new(Box::new(handler));
        server.handle_capabilities_advertise(avc_disabled_advertise());
        assert!(server.is_ready());
        server.output_queue.clear();

        server.handler = Box::new(DecliningHandler {
            decline: true,
            ..Default::default()
        });
        server.handle_capabilities_advertise(avc_disabled_advertise());

        assert_eq!(confirms(&server), 0);
        assert!(!server.is_ready());
        assert!(server.negotiated_capabilities().is_none());
    }

    #[test]
    fn the_default_handler_accepts_every_set() {
        let mut server = GraphicsPipelineServer::new(Box::new(DefaultsHandler));
        server.handle_capabilities_advertise(avc_disabled_advertise());
        assert_eq!(confirms(&server), 1);
        assert!(server.is_ready());
    }

    struct DefaultsHandler;

    impl GraphicsPipelineHandler for DefaultsHandler {
        fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}
        fn on_ready(&mut self, _negotiated: &CapabilitySet) {}
    }

    /// Negotiation matches exact versions, so the default ladder must declare
    /// every version this build can interpret: a client advertising only a
    /// mid-tier V10 variant previously fell through every rung and lost the
    /// channel.
    #[test]
    fn mid_tier_only_client_negotiates_its_version() {
        let server_caps = DefaultsHandler.preferred_capabilities();
        let client_caps = [CapabilitySet::V10_6 {
            flags: CapabilitiesV104Flags::empty(),
        }];

        let negotiated = negotiate_capabilities(&client_caps, &server_caps).expect("V10.6-only client negotiates");

        assert!(matches!(negotiated, CapabilitySet::V10_6 { .. }));
        assert!(CodecCapabilities::from_capability_set(&negotiated).avc444);
    }

    #[test]
    fn higher_mid_tier_wins_when_client_advertises_several() {
        let server_caps = DefaultsHandler.preferred_capabilities();
        let client_caps = [
            CapabilitySet::V10_3 {
                flags: CapabilitiesV103Flags::empty(),
            },
            CapabilitySet::V10_6 {
                flags: CapabilitiesV104Flags::empty(),
            },
        ];

        let negotiated = negotiate_capabilities(&client_caps, &server_caps).expect("negotiates");

        assert!(matches!(negotiated, CapabilitySet::V10_6 { .. }));
    }

    #[test]
    fn every_declared_version_negotiates_as_sole_client_cap() {
        let server_caps = DefaultsHandler.preferred_capabilities();

        for cap in &server_caps {
            let client_caps = [cap.clone()];
            let negotiated = negotiate_capabilities(&client_caps, &server_caps)
                .unwrap_or_else(|| panic!("ladder entry failed to negotiate: {cap:?}"));
            assert_eq!(
                core::mem::discriminant(&negotiated),
                core::mem::discriminant(cap),
                "negotiated a different version than the sole client cap"
            );
        }
    }
}
