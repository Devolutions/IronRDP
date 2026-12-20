//! Client-side surface compositor for the Graphics Pipeline (EGFX).
//!
//! MS-RDPEGFX surfaces are persistent pixel canvases: the server creates them,
//! writes decoded bitmaps into sub-rectangles, fills and scrolls regions, caches
//! tiles, and maps surfaces onto the graphics output. A client that only decodes
//! `WireToSurface1` or `WireToSurface2` bitmaps and forwards the remaining surface commands renders
//! incorrectly against any server that uses them (GNOME Remote Desktop and
//! Windows both do).
//!
//! [`Compositor`] holds the surface and cache pixel state, applies each command
//! into it, and accumulates the regions of the *output* that changed. Updates are
//! committed per logical frame (`EndFrame`) and drained by the consumer, so a
//! partially-built frame is never observed.
//!
//! All canvases are stored as tightly-packed RGBA8888, matching
//! [`BitmapUpdate`](crate::client::BitmapUpdate) and the session's decoded image,
//! so a drained region is ready to blit without conversion.

use std::borrow::Cow;
use std::collections::BTreeMap;

use ironrdp_graphics::alpha::{self, AlphaDecodeError, AlphaRun};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use tracing::debug;

use crate::cache::{CACHE_BYTES, CachedBitmap, SMALL_CACHE_BYTES};
use crate::pdu::{Color, PixelFormat, Point};

const BYTES_PER_PIXEL: usize = 4;

/// Upper bound on a surface edge, in pixels.
///
/// Larger than any real display dimension (8K is 7680x4320); its purpose is to
/// bound the per-surface allocation so a malformed or hostile `CreateSurface`
/// cannot request an unbounded buffer.
const MAX_SURFACE_DIM: u16 = 16384;
const MAX_OUTPUT_DIM: u16 = 32766;

/// Upper bound on the pixel bytes the compositor will hold at once, across every
/// surface and every cache slot.
///
/// [`MAX_SURFACE_DIM`] bounds one allocation, which is not the property that
/// matters: surfaces are keyed by `u16` and cache slots likewise, so a peer that
/// stays under the per-edge limit can still ask for tens of thousands of them.
/// This bounds the total instead.
///
/// 256 MiB is chosen against what a real session needs rather than as a round
/// number. A 4K surface is 3840*2160*4, about 33 MiB; MS-RDPEGFX servers
/// legitimately keep a handful of those plus an offscreen cache, so this leaves
/// room for roughly eight full-screen 4K canvases while making the 1 GiB
/// single-surface case (16384*16384*4) impossible to reach.
const MAX_COMPOSITOR_BYTES: usize = 256 * 1024 * 1024;

/// A rectangular region of the graphics output whose pixels changed within a frame.
///
/// `region` is in output space (after a surface-to-output mapping), using the
/// egfx exclusive-rectangle convention (`right`/`bottom` are one past the edge).
/// `data` is tightly-packed RGBA8888, row-major, exactly
/// `region.width() * region.height() * 4` bytes.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OutputUpdate {
    /// Changed region, in output-buffer coordinates.
    pub region: ExclusiveRectangle,
    /// RGBA8888 pixels for `region`, row-major.
    pub data: Vec<u8>,
}

/// A completed RGBA8888 output region, borrowing an unscaled surface when possible.
///
/// Rows are top-down. The first pixel is at offset zero and the last row ends
/// after its last pixel. The intervening rows can have padding, so copy only
/// `(region.right - region.left) * 4` bytes at each multiple of `stride`.
#[derive(Debug)]
#[non_exhaustive]
pub struct OutputView<'a> {
    /// Changed output region, with exclusive right and bottom edges.
    pub region: ExclusiveRectangle,
    /// Byte distance between adjacent row starts.
    pub stride: usize,
    /// RGBA8888 pixels, borrowed from a surface or owned by a snapshot.
    pub data: Cow<'a, [u8]>,
}

/// A rectangular region of a RemoteApp window whose pixels changed within a frame.
///
/// Produced for surfaces the server mapped to a RAIL window with
/// [2.2.2.20] RDPGFX_MAP_SURFACE_TO_WINDOW_PDU or
/// [2.2.2.23] RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU instead of to the graphics
/// output. `region` is in window coordinates, relative to the window's top-left
/// corner, and `data` is tightly-packed RGBA8888 for it. The alpha channel is opaque
/// unless the server set the surface's alpha with the Alpha codec, because [3.3.5.1]
/// ignores the alpha of every other codec for window-mapped surfaces.
///
/// [2.2.2.20]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/2ec1357c-ee65-4d9b-89f3-8fc49348c92a
/// [2.2.2.23]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/22fc0ec7-38ce-4d9d-ad6d-93a0e9f3c38c
/// [3.3.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/3fdfcd8d-ec4f-4b7a-8e0d-0385a840ec81
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WindowUpdate {
    /// The RAIL window the surface is mapped to.
    pub window_id: u64,
    /// Width of the window content the surface is presented at.
    pub width: u16,
    /// Height of the window content the surface is presented at.
    pub height: u16,
    /// Changed region, in window coordinates.
    pub region: ExclusiveRectangle,
    /// RGBA8888 pixels for `region`, row-major.
    pub data: Vec<u8>,
}

impl WindowUpdate {
    /// Window content that reaches the client by another path than a graphics pipeline surface,
    /// such as a shared memory buffer, so that it is presented the same way.
    pub fn new(window_id: u64, width: u16, height: u16, region: ExclusiveRectangle, data: Vec<u8>) -> Self {
        Self {
            window_id,
            width,
            height,
            region,
            data,
        }
    }
}

/// A surface-space rectangle that changed within the frame being built.
///
/// Regions rather than pixels: one PDU may carry 65,535 rectangles or destination
/// points, so copying eagerly at each command lets a small wire payload amplify
/// into an unbounded queue of full-surface buffers. Committing the pixels at
/// `EndFrame` means the consumer receives the frame's final state instead of
/// intermediate states it would immediately paint over.
#[derive(Debug, Clone)]
struct DirtyRegion {
    surface_id: u16,
    /// Already clipped to the surface, so materialization can trust it.
    rect: ExclusiveRectangle,
}

/// A persistent client surface: a pixel canvas and its optional output mapping.
#[derive(Debug)]
struct Surface {
    /// First pending descriptor for this canvas. Earlier ones under the same
    /// ID refer to a deleted canvas. None until the first successful append,
    /// then zero after its first frame. This keeps deletion independent of
    /// the number of pending regions and the descriptors compact.
    first_dirty: Option<usize>,
    width: u16,
    height: u16,
    /// RGBA8888, `width * height * 4` bytes.
    data: Vec<u8>,
    /// Output mapping if this surface is visible on the graphics output, else `None`.
    mapping: Option<OutputMapping>,
    /// RAIL window mapping if this surface is presented in a RemoteApp window, else `None`.
    window: Option<WindowMapping>,
    /// Whether this surface's alpha channel is its own: an ARGB surface's from its creation,
    /// starting transparent, and an XRGB surface's once an Alpha codec command, or a copy of
    /// pixels that had alpha, set it, starting from opaque.
    ///
    /// INVARIANT: until it is set, window updates are opaque; once set, every pixel's
    /// alpha byte holds the surface's alpha.
    has_alpha: bool,
}

/// A surface-to-window mapping: the surface's top-left `mapped_width` by
/// `mapped_height` pixels presented at `target_width` by `target_height`.
#[derive(Debug, Clone, Copy)]
struct WindowMapping {
    window_id: u64,
    mapped_width: u16,
    mapped_height: u16,
    target_width: u16,
    target_height: u16,
}

impl WindowMapping {
    /// Validates a mapping against its surface size.
    ///
    /// INVARIANT: every dimension of a returned mapping is nonzero, the mapped area
    /// lies within the surface, the target is at most `MAX_OUTPUT_DIM` on each edge, and a
    /// full-target window update fits the compositor's memory budget.
    fn new(
        window_id: u64,
        (surface_width, surface_height): (u16, u16),
        (mapped_width, mapped_height): (u32, u32),
        (target_width, target_height): (u32, u32),
    ) -> Option<Self> {
        let mapped_width = u16::try_from(mapped_width).ok()?;
        let mapped_height = u16::try_from(mapped_height).ok()?;
        let target_width = u16::try_from(target_width).ok()?;
        let target_height = u16::try_from(target_height).ok()?;
        let within_limits = (1..=surface_width).contains(&mapped_width)
            && (1..=surface_height).contains(&mapped_height)
            && Compositor::materializable_output_size(u32::from(target_width), u32::from(target_height)).is_some();

        within_limits.then_some(Self {
            window_id,
            mapped_width,
            mapped_height,
            target_width,
            target_height,
        })
    }
}

/// A surface-to-output mapping, including the scaled output dimensions.
#[derive(Debug, Clone, Copy)]
struct OutputMapping {
    origin: (u32, u32),
    target_width: u32,
    target_height: u32,
}

impl Surface {
    /// Project one clipped surface rectangle into the output. Both drains
    /// and the reservation at EndFrame must agree on the exact pixel count.
    fn project(
        &self,
        rect: &ExclusiveRectangle,
        width: u16,
        height: u16,
    ) -> Option<(OutputMapping, ExclusiveRectangle, usize)> {
        let mapping = self.mapping?;
        let edge = |at, source, target, origin: u32, limit: u16| {
            let mapped = if u32::from(source) == target {
                u32::from(at)
            } else {
                scaled_edge(at, source, target)
            };
            u16::try_from(origin.saturating_add(mapped))
                .unwrap_or(u16::MAX)
                .min(limit)
        };
        let x = |v| edge(v, self.width, mapping.target_width, mapping.origin.0, width);
        let y = |v| edge(v, self.height, mapping.target_height, mapping.origin.1, height);
        let region = ExclusiveRectangle {
            left: x(rect.left),
            top: y(rect.top),
            right: x(rect.right),
            bottom: y(rect.bottom),
        };
        if !(region.left < region.right && region.top < region.bottom) {
            return None;
        }
        let len = pixel_data_len(region.right - region.left, region.bottom - region.top)?;
        Some((mapping, region, len))
    }

    fn unscaled(&self, mapping: OutputMapping) -> bool {
        mapping.target_width == u32::from(self.width) && mapping.target_height == u32::from(self.height)
    }

    /// Sets [`Self::has_alpha`], keeping its invariant.
    fn admit_alpha(&mut self) {
        if !self.has_alpha {
            make_opaque(&mut self.data);
            self.has_alpha = true;
        }
    }

    /// A mutable view of this surface's pixel buffer, for the blit/fill helpers.
    fn canvas_mut(&mut self) -> CanvasMut<'_> {
        CanvasMut {
            data: &mut self.data,
            width: self.width,
            height: self.height,
        }
    }
}

/// A mutable view of an RGBA8888 canvas: its pixel buffer and dimensions.
struct CanvasMut<'a> {
    data: &'a mut [u8],
    width: u16,
    height: u16,
}

/// A cached bitmap tile (MS-RDPEGFX 3.3.1.4 bitmap cache, filled by `SurfaceToCache`, 2.2.2.6).
#[derive(Debug)]
struct CachedTile {
    /// Server-assigned key, kept so the tile can be saved to the persistent cache (3.3.1.5).
    cache_key: u64,
    width: u16,
    height: u16,
    /// RGBA8888, `width * height * 4` bytes.
    data: Vec<u8>,
    /// Whether the tile's alpha bytes hold alpha: it came from a surface whose alpha was set, or
    /// from the persistent cache with a pixel that is not opaque. A tile from a surface without
    /// alpha is stored opaque, so neither a paste nor a saved copy of it carries alpha its source
    /// did not have. Windows refills a window's surface after a graphics reset largely from cached
    /// tiles, whose alpha (its frame's edges) the Alpha codec does not send again.
    has_alpha: bool,
    /// Value of [`Compositor::use_clock`] when the tile was last stored or pasted, so the
    /// persistent cache can keep the most recently used tiles first.
    last_used: u64,
}

/// A snapshot copied from a completed frame, in paint order.
#[derive(Debug)]
struct Snapshot {
    update: OutputUpdate,
    /// The copy used space freed after EndFrame and must yield to later commands.
    optional: bool,
}

/// Client-side EGFX surface compositor.
///
/// Applies surface commands into persistent RGBA8888 buffers and accumulates the
/// output regions that change. The
/// [`GraphicsPipelineClient`](crate::client::GraphicsPipelineClient) feeds it each
/// command and drains completed frames via [`drain_output`](Self::drain_output).
#[derive(Debug, Default)]
pub(crate) struct Compositor {
    surfaces: BTreeMap<u16, Surface>,
    cache: BTreeMap<u16, CachedTile>,
    /// Advances on every cache store or paste; orders cache tiles by recency.
    use_clock: u64,
    /// Pixel bytes and dirty descriptors charged against [`MAX_COMPOSITOR_BYTES`].
    /// Kept as a running total rather than
    /// recomputed so the check before an allocation stays O(1).
    allocated_bytes: usize,
    /// The part of `allocated_bytes` reserved beside surfaces ([`Self::reserve_for_surface`]).
    reserved_bytes: usize,
    output_width: u16,
    output_height: u16,
    /// Regions dirtied since the last `EndFrame`, invisible until commit.
    frame: Vec<DirtyRegion>,
    /// Deltas from completed frames, awaiting drain.
    ready: Vec<Snapshot>,
    /// Bytes that can be reclaimed from optional snapshots in `ready`.
    optional_bytes: usize,
    /// Bound reclamation to one pass over the queue between drains.
    reclaimed: bool,
    /// Desktop regions in paint order, valid until the next write.
    committed: Vec<DirtyRegion>,
    /// Bytes admitted for an owned desktop snapshot at EndFrame.
    /// The charge covers the larger of this sum and the live descriptors.
    snapshot_bytes: usize,
    /// Whether the confirmed capabilities constrain the bitmap cache to 16 MB.
    small_bitmap_cache: bool,
    /// Window deltas from completed frames, awaiting drain.
    ready_windows: Vec<WindowUpdate>,
}

impl Compositor {
    /// Discard channel pixels while retaining the last announced output extent.
    pub(crate) fn reset_protocol(&mut self) {
        *self = Self {
            output_width: self.output_width,
            output_height: self.output_height,
            ..Self::default()
        };
    }

    pub(crate) fn materializable_output_size(width: u32, height: u32) -> Option<(u16, u16)> {
        let width = u16::try_from(width).ok()?;
        let height = u16::try_from(height).ok()?;
        let byte_len = usize::from(width)
            .checked_mul(usize::from(height))?
            .checked_mul(BYTES_PER_PIXEL)?;

        (width != 0
            && height != 0
            && width <= MAX_OUTPUT_DIM
            && height <= MAX_OUTPUT_DIM
            && byte_len <= MAX_COMPOSITOR_BYTES)
            .then_some((width, height))
    }

    /// Handle `ResetGraphics`: set the output size and drop the output deltas not yet
    /// drained. Surfaces, window deltas and the bitmap cache are kept, the cache while it
    /// stays within the protocol's cap.
    ///
    /// [3.3.5.14] Processing an RDPGFX_RESET_GRAPHICS_PDU message has the client resize the
    /// Graphics Output Buffer and nothing more, so surfaces outlive it, with the codec buffers
    /// reserved beside them. Windows deletes the surfaces it replaces with `DeleteSurface` after
    /// the reset and keeps drawing into the others, such as a RemoteApp window's, so a surface
    /// dropped here makes its next command fail as one for an unknown surface. A window delta is
    /// drawn into its window rather than the output, so the new output does not change it either.
    ///
    /// What a reset keeps stays charged against [`MAX_COMPOSITOR_BYTES`] until the server deletes
    /// it, so a server that creates a surface's replacement before deleting the surface needs room
    /// for both. Beside a full bitmap cache that is two 4K surfaces and their replacements; a
    /// creation past the budget is refused like any other, and the surface's commands draw nothing.
    ///
    /// Output deltas produced before the reset are discarded, including committed ones
    /// the consumer has not drained yet: a payload may carry `EndFrame` and
    /// `ResetGraphics` together, and those deltas were clipped against the previous
    /// output, so painting them into the new one repaints stale pixels and, after a
    /// shrink, addresses a region the new output no longer contains.
    ///
    /// The bitmap cache ([3.3.1.4] Bitmap Cache) is not part of the graphics output and survives a
    /// reset: [3.3.5.14] only resizes the Graphics Output Buffer, and cache
    /// slots are released by `EvictCacheEntry`, a cache import or the end of the
    /// channel. Windows sends a `ResetGraphics` for every desktop resize and
    /// then keeps pasting toolbars, icons and text from slots it filled before the
    /// reset, so dropping them here leaves those regions black until something
    /// forces a fresh upload.
    ///
    /// [3.3.1.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/d1c1540f-9bc7-4344-81e0-3cce6b845f86
    /// [3.3.5.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f39e0c2d-004e-400e-8ef2-7f52d1f62d49
    pub(crate) fn reset(&mut self, width: u32, height: u32) {
        self.output_width = u16::try_from(width).unwrap_or(u16::MAX);
        self.output_height = u16::try_from(height).unwrap_or(u16::MAX);
        // Retire only committed desktop deltas clipped to the previous output.
        // Pending draws belong to their surfaces and window updates have independent bounds.
        self.ready = Vec::new();
        self.optional_bytes = 0;
        self.reclaimed = false;
        self.committed = Vec::new();
        self.snapshot_bytes = 0;
        // The charge is counted again from what the reset keeps.
        let kept_bytes = self.surfaces.values().map(|surface| surface.data.len()).sum::<usize>()
            + self.reserved_bytes
            + self.ready_windows.iter().map(|update| update.data.len()).sum::<usize>()
            + self.frame.len() * size_of::<DirtyRegion>();
        // Within the 3.3.1.4 cap the cache leaves room in the budget for the surfaces the server
        // creates after the reset. A server that filled the cache past the cap could otherwise
        // hold that room for the rest of the session, so such a cache is dropped on the reset.
        let mut cached_bytes: usize = self.cache.values().map(|tile| tile.data.len()).sum();
        let cap = if self.small_bitmap_cache {
            SMALL_CACHE_BYTES
        } else {
            CACHE_BYTES
        };
        if cap < cached_bytes {
            debug!(
                cached_bytes,
                cap, "Bitmap cache exceeds the MS-RDPEGFX cap; dropping it on reset"
            );
            self.cache.clear();
            cached_bytes = 0;
        }
        self.allocated_bytes = kept_bytes + cached_bytes;
    }

    /// Apply the bitmap cache size the server confirmed (MS-RDPEGFX 3.3.1.4).
    pub(crate) fn set_small_bitmap_cache(&mut self, small: bool) {
        self.small_bitmap_cache = small;
    }

    /// Reserve only free space, without displacing any queued output.
    fn charge_free(allocated: &mut usize, len: usize) -> bool {
        if let Some(total) = allocated.checked_add(len)
            && total <= MAX_COMPOSITOR_BYTES
        {
            *allocated = total;
            true
        } else {
            false
        }
    }

    /// Allocate without displacing any region admitted for copying at EndFrame.
    /// Retain optional output if relinquishing it would not save the allocation.
    fn try_charge(&mut self, len: usize) -> bool {
        if Self::charge_free(&mut self.allocated_bytes, len) {
            return true;
        }
        let free = MAX_COMPOSITOR_BYTES - self.allocated_bytes;
        let descriptors = self.committed.len() * size_of::<DirtyRegion>();
        let reclaimable = descriptors.saturating_sub(self.snapshot_bytes) + self.optional_bytes;
        if reclaimable < len - free {
            return false;
        }
        if self.optional_bytes != 0 {
            let bytes = core::mem::take(&mut self.optional_bytes);
            self.ready.retain(|snapshot| !snapshot.optional);
            self.release(bytes);
            self.reclaimed = true;
            debug!(bytes, "Released optional output copies for a later graphics command");
            if Self::charge_free(&mut self.allocated_bytes, len) {
                return true;
            }
        }

        // The excess descriptor charge covers the remaining shortfall.
        // Pay for this command before attempting any optional copies.
        let (frame, snapshot) = self.take_committed();
        let charged = Self::charge_free(&mut self.allocated_bytes, len);
        self.materialize_desktop(frame, snapshot);
        charged
    }

    fn charge(&mut self, len: usize) -> bool {
        if self.try_charge(len) {
            return true;
        }
        debug!(
            len,
            allocated = self.allocated_bytes,
            budget = MAX_COMPOSITOR_BYTES,
            "compositor allocation refused: budget exhausted"
        );
        false
    }

    /// Release a charge taken by [`Self::charge`].
    fn release(&mut self, len: usize) {
        // Saturating rather than wrapping: an accounting slip must not underflow
        // into a huge budget that disables the limit entirely.
        self.allocated_bytes = self.allocated_bytes.saturating_sub(len);
    }

    /// Reserve `len` bytes for a buffer kept beside surface `id`, such as a codec's reference picture.
    ///
    /// Refused when the compositor holds no canvas for the surface (it was too large or over budget)
    /// or the reservation would exceed the budget. A `ResetGraphics` keeps the reservation, as it
    /// keeps the surface, and a protocol reset releases every reservation, so the owner drops these
    /// buffers then; otherwise it returns the bytes with [`Self::release_reservation`].
    pub(crate) fn reserve_for_surface(&mut self, id: u16, len: usize) -> bool {
        let reserved = self.surfaces.contains_key(&id) && self.charge(len);
        if reserved {
            self.reserved_bytes += len;
        }
        reserved
    }

    /// Return bytes reserved with [`Self::reserve_for_surface`].
    pub(crate) fn release_reservation(&mut self, len: usize) {
        self.reserved_bytes = self.reserved_bytes.saturating_sub(len);
        self.release(len);
    }

    /// Handle `CreateSurface`: allocate a zeroed RGBA8888 canvas.
    ///
    /// Surfaces beyond [`MAX_SURFACE_DIM`] on either edge are skipped rather than
    /// allocated; subsequent commands targeting them become no-ops (the metadata
    /// tracked by the client is unaffected).
    ///
    /// An ARGB surface's pixels have valid alpha ([2.2.1.4] RDPGFX_PIXELFORMAT), which a codec other
    /// than the Alpha codec leaves as it is ([3.3.5.1] Processing an RDPGFX_WIRE_TO_SURFACE_PDU_1
    /// message), so the surface keeps its own alpha from the start, and a window drawn from it shows
    /// nothing where the server has drawn nothing. Windows maps a layered window's surface, such as
    /// the overlay it shows while a window is dragged, and draws only part of it; the rest must not
    /// cover the windows beneath.
    ///
    /// [2.2.1.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/80afb419-0cd5-49f8-8256-f77cc1787ec9
    /// [3.3.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/3fdfcd8d-ec4f-4b7a-8e0d-0385a840ec81
    pub(crate) fn create_surface(&mut self, id: u16, width: u16, height: u16, pixel_format: PixelFormat) {
        self.snapshot_committed();
        // Release first: `BTreeMap::insert` drops any surface already under this id,
        // so re-creating one must not charge twice for the same slot.
        // A refused re-creation also drops the previous canvas, so its commands become no-ops.
        if let Some(previous) = self.surfaces.remove(&id) {
            self.release(previous.data.len());
        }

        if width == 0 || height == 0 || width > MAX_SURFACE_DIM || height > MAX_SURFACE_DIM {
            return;
        }
        let len = usize::from(width) * usize::from(height) * BYTES_PER_PIXEL;

        if !self.charge(len) {
            return;
        }

        self.surfaces.insert(
            id,
            Surface {
                first_dirty: None,
                width,
                height,
                data: vec![0; len],
                mapping: None,
                window: None,
                has_alpha: pixel_format == PixelFormat::ARgb,
            },
        );
    }

    /// Whether surface `id` has pixels: it was created and not refused.
    pub(crate) fn has_surface(&self, id: u16) -> bool {
        self.surfaces.contains_key(&id)
    }

    /// Handle `DeleteSurface`.
    pub(crate) fn delete_surface(&mut self, id: u16) {
        self.snapshot_committed();
        if let Some(surface) = self.surfaces.remove(&id) {
            self.release(surface.data.len());
        }
    }

    /// Handle `MapSurfaceToOutput`: record the mapping and make the surface's
    /// current contents visible at `(origin_x, origin_y)`.
    pub(crate) fn map_surface(&mut self, id: u16, origin_x: u32, origin_y: u32) {
        let Some((width, height)) = self.surfaces.get(&id).map(|surface| (surface.width, surface.height)) else {
            return;
        };

        self.map_surface_scaled(id, origin_x, origin_y, u32::from(width), u32::from(height));
    }

    /// Handle `MapSurfaceToScaledOutput`: record the scaled mapping and make the
    /// surface's current contents visible at `(origin_x, origin_y)`.
    pub(crate) fn map_surface_scaled(
        &mut self,
        id: u16,
        origin_x: u32,
        origin_y: u32,
        target_width: u32,
        target_height: u32,
    ) {
        self.snapshot_committed();
        let mapping = OutputMapping {
            origin: (origin_x, origin_y),
            target_width,
            target_height,
        };
        let Some(surface) = self.surfaces.get_mut(&id) else {
            return;
        };
        surface.mapping = Some(mapping);
        surface.window = None;
        let (w, h) = (surface.width, surface.height);
        // The whole surface becomes visible at its new origin.
        self.record_dirty(id, 0, 0, w, h);
    }

    /// Handle `MapSurfaceToWindow` and `MapSurfaceToScaledWindow`: present the surface's
    /// top-left `mapped_width` by `mapped_height` pixels in a RemoteApp window, scaled to
    /// `target_width` by `target_height`, instead of on the graphics output.
    ///
    /// A mapped area that is empty or larger than the surface, or a target that is
    /// empty or beyond the output size limit, cannot be presented, so the mapping is
    /// ignored and the surface keeps its previous output or window mapping.
    /// MS-RDPEGFX 3.3.5.20 and 3.3.5.23 define no rejection for such values; keeping
    /// the earlier association, as FreeRDP's client does when it refuses an oversized
    /// mapping, leaves the surface visible until the server maps it again.
    pub(crate) fn map_surface_to_window(&mut self, id: u16, window_id: u64, mapped: (u32, u32), target: (u32, u32)) {
        self.snapshot_committed();
        let Some(surface) = self.surfaces.get_mut(&id) else {
            return;
        };
        let Some(window) = WindowMapping::new(window_id, (surface.width, surface.height), mapped, target) else {
            debug!(
                id,
                window_id,
                ?mapped,
                ?target,
                "Surface window mapping cannot be presented"
            );
            return;
        };
        surface.mapping = None;
        surface.window = Some(window);
        // The mapped area becomes visible in its window.
        self.record_dirty(id, 0, 0, window.mapped_width, window.mapped_height);
    }

    /// Write a decoded RGBA8888 bitmap into a surface sub-rectangle (the output of
    /// a `WireToSurface1` or `WireToSurface2` decode) and record the resulting output delta.
    ///
    /// `rgba` is expected to be `dest.width() * dest.height() * 4` bytes; short or
    /// long buffers are handled defensively by the row-wise blit.
    pub(crate) fn apply_bitmap(&mut self, surface_id: u16, dest: &ExclusiveRectangle, rgba: &[u8]) {
        self.snapshot_committed();
        let x = dest.left;
        let y = dest.top;
        let w = dest.right.saturating_sub(dest.left);
        let h = dest.bottom.saturating_sub(dest.top);
        if let Some(surface) = self.surfaces.get_mut(&surface_id) {
            if surface.has_alpha && surface.window.is_some() {
                // MS-RDPEGFX 3.3.5.1: a non-Alpha codec copies only the color channels into a
                // window-mapped surface, leaving the alpha the Alpha codec set.
                blit_color_region(surface.canvas_mut(), x, y, w, h, rgba);
            } else {
                blit_region(surface.canvas_mut(), x, y, w, h, rgba);
            }
        }
        self.record_dirty(surface_id, x, y, w, h);
    }

    /// Replace the alpha channel of a surface sub-rectangle with an `ALPHACODEC_BITMAP_STREAM`
    /// (an `RDPGFX_CODECID_ALPHA` `WireToSurface1`), leaving its color channels untouched
    /// (MS-RDPEGFX 3.3.5.1).
    ///
    /// Runs are written straight into the surface, clipped to it, so a stream describing far
    /// more pixels than the surface holds costs no allocation.
    ///
    /// Returns the destination clipped to the surface with its RGBA pixels after the update, or
    /// `None` when the surface does not exist or the destination lies outside it.
    pub(crate) fn apply_alpha(
        &mut self,
        surface_id: u16,
        dest: &ExclusiveRectangle,
        stream: &[u8],
    ) -> Result<Option<(ExclusiveRectangle, Vec<u8>)>, AlphaDecodeError> {
        self.snapshot_committed();
        let x = dest.left;
        let y = dest.top;
        let w = dest.right.saturating_sub(dest.left);
        let h = dest.bottom.saturating_sub(dest.top);

        let Some(surface) = self.surfaces.get_mut(&surface_id) else {
            // Validate anyway, so a malformed command is reported the same either way.
            alpha::decode(stream, w, h, |_, _| {})?;
            return Ok(None);
        };
        surface.admit_alpha();
        let mut canvas = surface.canvas_mut();
        alpha::decode(stream, w, h, |first_pixel, run| {
            write_alpha_run(&mut canvas, (x, y, w), first_pixel, run);
        })?;

        let right = dest.right.min(surface.width);
        let bottom = dest.bottom.min(surface.height);
        let composited = (x < right && y < bottom).then(|| {
            let data = copy_region(&surface.data, surface.width, x, y, right - x, bottom - y);
            (
                ExclusiveRectangle {
                    left: x,
                    top: y,
                    right,
                    bottom,
                },
                data,
            )
        });

        self.record_dirty(surface_id, x, y, w, h);
        Ok(composited)
    }

    /// Fill each rectangle of a surface with a solid, opaque color (`SolidFill`).
    pub(crate) fn solid_fill(&mut self, surface_id: u16, color: &Color, rects: &[ExclusiveRectangle]) {
        self.snapshot_committed();
        let px = [color.r, color.g, color.b, 0xFF];
        for rect in rects {
            let x = rect.left;
            let y = rect.top;
            let w = rect.right.saturating_sub(rect.left);
            let h = rect.bottom.saturating_sub(rect.top);
            if let Some(surface) = self.surfaces.get_mut(&surface_id) {
                fill_region(surface.canvas_mut(), x, y, w, h, px);
            }
            self.record_dirty(surface_id, x, y, w, h);
        }
    }

    /// Copy a rectangle from one surface to points on another (`SurfaceToSurface`;
    /// a copy or an on-screen scroll when source and destination are the same
    /// surface). The source region is read once; each destination point receives a
    /// copy.
    pub(crate) fn surface_to_surface(
        &mut self,
        src_id: u16,
        dst_id: u16,
        src_rect: &ExclusiveRectangle,
        dst_points: &[Point],
    ) {
        self.snapshot_committed();
        // Read the source region into an owned tile first, so a scroll within one
        // surface (src_id == dst_id) reads pre-move pixels and never aliases.
        let Some(src) = self.surfaces.get(&src_id) else {
            return;
        };
        // Clamp the copy to the source surface: the tile is exactly the valid
        // source pixels, so a malformed rectangle can't drive an oversized
        // allocation. It is deliberately not charged against the budget, since it
        // can be no larger than the source surface, which is, bounding the peak at
        // two surfaces rather than leaving it open.
        let w = src_rect
            .right
            .saturating_sub(src_rect.left)
            .min(src.width.saturating_sub(src_rect.left));
        let h = src_rect
            .bottom
            .saturating_sub(src_rect.top)
            .min(src.height.saturating_sub(src_rect.top));
        let mut tile = copy_region(&src.data, src.width, src_rect.left, src_rect.top, w, h);
        let tile_has_alpha = src.has_alpha;

        if let Some(dst) = self.surfaces.get_mut(&dst_id) {
            // A pixel without valid alpha (2.2.1.4) lands opaque, whatever its alpha byte holds.
            if tile_has_alpha {
                dst.admit_alpha();
            } else if dst.has_alpha {
                make_opaque(&mut tile);
            }
            for point in dst_points {
                blit_region(dst.canvas_mut(), point.x, point.y, w, h, &tile);
            }
        }
        for point in dst_points {
            self.record_dirty(dst_id, point.x, point.y, w, h);
        }
    }

    /// Copy a surface rectangle into a cache slot (`SurfaceToCache`). The cache is
    /// off-screen, so this produces no output delta.
    pub(crate) fn surface_to_cache(
        &mut self,
        surface_id: u16,
        cache_slot: u16,
        cache_key: u64,
        src_rect: &ExclusiveRectangle,
    ) {
        // Size the tile in a scope that ends the surface borrow, so the budget calls
        // below can take `&mut self` while the charge still precedes the allocation.
        let (w, h) = {
            let Some(surface) = self.surfaces.get(&surface_id) else {
                return;
            };
            // Clamp to the source surface so a malformed rectangle can't drive an
            // oversized allocation.
            let w = src_rect
                .right
                .saturating_sub(src_rect.left)
                .min(surface.width.saturating_sub(src_rect.left));
            let h = src_rect
                .bottom
                .saturating_sub(src_rect.top)
                .min(surface.height.saturating_sub(src_rect.top));
            (w, h)
        };

        // An empty source holds no bitmap to cache, so the slot keeps what it had.
        if w == 0 || h == 0 {
            return;
        }
        let len = usize::from(w) * usize::from(h) * BYTES_PER_PIXEL;

        // Charged before `copy_region`, not around the insert: the copy is the
        // allocation, so checking afterwards would still let a peer drive the
        // transient the budget exists to prevent. The cache shares the surfaces'
        // budget because both draw on the same process memory.
        if !self.claim_slot(cache_slot, len) {
            return;
        }

        // Nothing above removes a surface, so this lookup cannot fail. Handle it by
        // releasing rather than unwrapping: a charge without a matching insert would
        // leak budget permanently, which is a worse failure than a skipped tile.
        let Some(surface) = self.surfaces.get(&surface_id) else {
            self.release(len);
            return;
        };

        let mut data = copy_region(&surface.data, surface.width, src_rect.left, src_rect.top, w, h);
        let has_alpha = surface.has_alpha;
        if !has_alpha {
            make_opaque(&mut data);
        }
        self.fill_slot(cache_slot, cache_key, w, h, data, has_alpha);
    }

    /// Store a tile read back from the persistent cache into a slot the server assigned it in
    /// `CacheImportReply` (3.3.5.17). Returns whether the tile was stored: a malformed tile, or
    /// one the budget cannot hold, leaves the slot empty.
    pub(crate) fn import_cache_entry(
        &mut self,
        cache_slot: u16,
        cache_key: u64,
        width: u16,
        height: u16,
        data: Vec<u8>,
    ) -> bool {
        if width == 0 || height == 0 || pixel_data_len(width, height) != Some(data.len()) {
            return false;
        }

        if !self.claim_slot(cache_slot, data.len()) {
            return false;
        }
        let has_alpha = data.chunks_exact(BYTES_PER_PIXEL).any(|pixel| pixel[3] != 0xFF);
        self.fill_slot(cache_slot, cache_key, width, height, data, has_alpha);
        true
    }

    /// Empty a cache slot and charge `len` bytes for its new tile, or refuse if the budget cannot
    /// hold them, leaving the slot empty.
    ///
    /// The slot is released first, for the same reason as `create_surface`: `BTreeMap::insert`
    /// drops whatever occupied it, so caching repeatedly into one slot must not accumulate charge.
    fn claim_slot(&mut self, cache_slot: u16, len: usize) -> bool {
        self.evict_cache_entry(cache_slot);
        self.charge(len)
    }

    /// Store a tile in a slot claimed with [`Self::claim_slot`], as the most recently used.
    fn fill_slot(&mut self, cache_slot: u16, cache_key: u64, width: u16, height: u16, data: Vec<u8>, has_alpha: bool) {
        let last_used = self.tick();
        self.cache.insert(
            cache_slot,
            CachedTile {
                cache_key,
                width,
                height,
                data,
                has_alpha,
                last_used,
            },
        );
    }

    /// Every cached tile, most recently used first, for saving to the persistent cache.
    pub(crate) fn cache_entries(&self) -> Vec<CachedBitmap<'_>> {
        let mut tiles: Vec<&CachedTile> = self.cache.values().collect();
        tiles.sort_by_key(|tile| core::cmp::Reverse(tile.last_used));
        tiles
            .into_iter()
            .map(|tile| CachedBitmap {
                cache_key: tile.cache_key,
                width: tile.width,
                height: tile.height,
                data: &tile.data,
            })
            .collect()
    }

    fn tick(&mut self) -> u64 {
        self.use_clock = self.use_clock.wrapping_add(1);
        self.use_clock
    }

    /// Render a cached tile onto a surface at each destination point
    /// (`CacheToSurface`).
    pub(crate) fn cache_to_surface(&mut self, cache_slot: u16, surface_id: u16, dst_points: &[Point]) {
        self.snapshot_committed();
        let now = self.tick();
        let Some(tile) = self.cache.get_mut(&cache_slot) else {
            return;
        };
        tile.last_used = now;
        let (w, h) = (tile.width, tile.height);

        // `cache` and `surfaces` are disjoint fields, so the tile stays borrowed
        // across the blits rather than being copied to satisfy the borrow checker.
        // Recording is what needs all of `&mut self`, so it follows in its own loop
        // once the tile borrow has ended.
        if let Some(surface) = self.surfaces.get_mut(&surface_id) {
            if tile.has_alpha {
                surface.admit_alpha();
            }
            for point in dst_points {
                blit_region(surface.canvas_mut(), point.x, point.y, w, h, &tile.data);
            }
        }
        for point in dst_points {
            self.record_dirty(surface_id, point.x, point.y, w, h);
        }
    }

    /// Evict a cache slot (`EvictCacheEntry`).
    pub(crate) fn evict_cache_entry(&mut self, cache_slot: u16) {
        if let Some(tile) = self.cache.remove(&cache_slot) {
            self.release(tile.data.len());
        }
    }

    /// Commit the current frame's deltas (`EndFrame`), making them drainable.
    ///
    /// Only the final surface state matters. Preserve it until the consumer
    /// drains it, or snapshot it before a later command can change it.
    pub(crate) fn end_frame(&mut self) {
        if self.frame.is_empty() {
            return;
        }
        self.snapshot_committed();
        let mut frame = core::mem::take(&mut self.frame);
        // Retire all descriptors before admitting snapshots, just as the
        // eager drain did. Desktop and RemoteApp share one budget even
        // though the consumer drains them separately.
        self.release(frame.len() * size_of::<DirtyRegion>());
        let mut snapshot = 0;
        let mut borrow_only = false;
        let mut next_index = 0;
        frame.retain(|dirty| {
            let index = next_index;
            next_index += 1;
            let Some(surface) = self.surfaces.get_mut(&dirty.surface_id) else {
                return false;
            };
            // INVARIANT: the rectangle was clipped against this very canvas.
            // A recycled ID can otherwise pair an old row with a narrower stride.
            if surface.first_dirty.is_none_or(|first| index < first) {
                return false;
            }
            surface.first_dirty = Some(0);
            if let Some(window) = surface.window {
                self.materialize_window(dirty, window);
                return false;
            }
            let Some((mapping, _, len)) = surface.project(&dirty.rect, self.output_width, self.output_height) else {
                return false;
            };
            let unscaled = surface.unscaled(mapping);
            if self.try_charge(len) {
                snapshot += len;
            } else if unscaled {
                // A direct row view can still present this region without a copy.
                borrow_only = true;
            } else {
                return false;
            }
            true
        });

        // Prefer the cheaper representation for tiny updates. If borrowed
        // rows can recover an otherwise skipped repaint, keep their descriptors
        // only when the extra charge fits alongside the admitted snapshots.
        let descriptors = frame.len() * size_of::<DirtyRegion>();
        if descriptors > snapshot && (!borrow_only || !self.charge(descriptors - snapshot)) {
            self.materialize_desktop(frame, snapshot);
            return;
        }
        // Clipping can remove most or all of a frame without reducing the allocation.
        // Keep spare slots only when the snapshot reservation already covers them.
        if frame.is_empty() {
            return;
        }
        let paid_slots = descriptors.max(snapshot) / size_of::<DirtyRegion>();
        if paid_slots < frame.capacity() {
            frame.shrink_to_fit();
        }
        self.snapshot_bytes = snapshot;
        self.committed = frame;
    }

    /// Release any excess descriptor charge. The caller owns the reservation
    /// for copying pixels and must spend or release it.
    fn take_committed(&mut self) -> (Vec<DirtyRegion>, usize) {
        let frame = core::mem::take(&mut self.committed);
        let snapshot = core::mem::take(&mut self.snapshot_bytes);
        self.release((frame.len() * size_of::<DirtyRegion>()).saturating_sub(snapshot));
        (frame, snapshot)
    }

    /// Two frames can share one DVC message. Once another command writes
    /// or remaps a surface, earlier output must no longer borrow its pixels.
    fn snapshot_committed(&mut self) {
        if self.committed.is_empty() {
            return;
        }
        let (frame, snapshot) = self.take_committed();
        self.materialize_desktop(frame, snapshot);
    }

    /// Release the queue charge, including any copies that could still be reclaimed.
    fn take_snapshots(&mut self) -> (Vec<Snapshot>, usize) {
        let drained = core::mem::take(&mut self.ready);
        let bytes = drained.iter().map(|snapshot| snapshot.update.data.len()).sum();
        self.optional_bytes = 0;
        self.reclaimed = false;
        self.release(bytes);
        (drained, bytes)
    }

    /// Take all committed output updates, leaving the pending set empty.
    pub(crate) fn drain_output(&mut self) -> Vec<OutputUpdate> {
        self.snapshot_committed();
        let (snapshots, _) = self.take_snapshots();
        snapshots.into_iter().map(|s| s.update).collect()
    }

    /// Borrow unscaled rows from a completed frame without a second
    /// full-desktop allocation. Older snapshots are yielded in paint order.
    pub(crate) fn drain_output_views(&mut self) -> impl Iterator<Item = OutputView<'_>> {
        let (snapshots, bytes) = self.take_snapshots();
        let (frame, mut reserved) = self.take_committed();
        self.release(reserved);
        // Optional views may only use spare work. Even overlapping requests
        // must leave room for all the repaints admitted in wire order.
        let mut spare = MAX_COMPOSITOR_BYTES.saturating_sub(bytes + reserved);
        let owned = snapshots.into_iter().map(|Snapshot { update, .. }| OutputView {
            stride: usize::from(update.region.right - update.region.left) * BYTES_PER_PIXEL,
            region: update.region,
            data: Cow::Owned(update.data),
        });
        let surfaces = &self.surfaces;
        let (width, height) = (self.output_width, self.output_height);
        owned.chain(frame.into_iter().filter_map(move |dirty| {
            let surface = surfaces.get(&dirty.surface_id)?;
            let (mapping, region, len) = surface.project(&dirty.rect, width, height)?;
            let unscaled = surface.unscaled(mapping);
            if !Self::spend_snapshot(&mut reserved, len) {
                if !unscaled {
                    return None;
                }
                spare = spare.checked_sub(len)?;
            }
            let w = usize::from(region.right - region.left);
            let h = usize::from(region.bottom - region.top);
            let (stride, data) = if unscaled {
                let stride = usize::from(surface.width) * BYTES_PER_PIXEL;
                let start = usize::from(dirty.rect.top) * stride + usize::from(dirty.rect.left) * BYTES_PER_PIXEL;
                let end = start + (h - 1) * stride + w * BYTES_PER_PIXEL;
                (stride, Cow::Borrowed(surface.data.get(start..end)?))
            } else {
                let pixels = copy_scaled_region(
                    &surface.data,
                    surface.width,
                    (surface.width, surface.height),
                    mapping,
                    &region,
                );
                (w * BYTES_PER_PIXEL, Cow::Owned(pixels))
            };
            Some(OutputView { region, stride, data })
        }))
    }

    /// Take all committed window updates, leaving the pending set empty.
    pub(crate) fn drain_window_updates(&mut self) -> Vec<WindowUpdate> {
        let drained = core::mem::take(&mut self.ready_windows);
        let released = drained.iter().map(|update| update.data.len()).sum();
        self.release(released);
        drained
    }

    /// INVARIANT: both drains visit the same rectangles in the same order
    /// and with the same mapping as at EndFrame, before any surface change.
    /// A skipped region exceeded *all* the free bytes at that point, so its
    /// length exceeds the sum reserved for every later region together.
    /// This recovers the decision without growing each dirty descriptor.
    fn spend_snapshot(remaining: &mut usize, len: usize) -> bool {
        if let Some(rest) = remaining.checked_sub(len) {
            *remaining = rest;
            true
        } else {
            false
        }
    }

    /// Copy admitted pixels before a write or an owned drain. A cache eviction
    /// or released storage may now pay for more, but never spend bytes reserved
    /// for a later repaint on one of these additional copies.
    fn materialize_desktop(&mut self, frame: Vec<DirtyRegion>, mut reserved: usize) {
        let mut dropped = 0;
        for dirty in frame {
            let Some(surface) = self.surfaces.get(&dirty.surface_id) else {
                continue;
            };
            let Some((mapping, region, len)) = surface.project(&dirty.rect, self.output_width, self.output_height)
            else {
                continue;
            };
            let optional = !Self::spend_snapshot(&mut reserved, len);
            if optional {
                if self.reclaimed || !Self::charge_free(&mut self.allocated_bytes, len) {
                    dropped += 1;
                    continue;
                }
                self.optional_bytes += len;
            }
            let data = if surface.unscaled(mapping) {
                copy_region(
                    &surface.data,
                    surface.width,
                    dirty.rect.left,
                    dirty.rect.top,
                    region.right - region.left,
                    region.bottom - region.top,
                )
            } else {
                copy_scaled_region(
                    &surface.data,
                    surface.width,
                    (surface.width, surface.height),
                    mapping,
                    &region,
                )
            };
            self.ready.push(Snapshot {
                update: OutputUpdate { region, data },
                optional,
            });
        }
        self.release(reserved);
        if dropped != 0 {
            debug!(dropped, "Skipped borrowed regions without a snapshot reservation");
        }
    }

    /// Copy the pixels for one dirty region of a window-mapped surface into the
    /// drainable window queue, clipped to the mapped area.
    fn materialize_window(&mut self, dirty: &DirtyRegion, window: WindowMapping) {
        let source = ExclusiveRectangle {
            left: dirty.rect.left.min(window.mapped_width),
            top: dirty.rect.top.min(window.mapped_height),
            right: dirty.rect.right.min(window.mapped_width),
            bottom: dirty.rect.bottom.min(window.mapped_height),
        };
        if !(source.left < source.right && source.top < source.bottom) {
            return;
        }
        let target_width = u32::from(window.target_width);
        let target_height = u32::from(window.target_height);
        // `scaled_edge` returns at most its target length, which fits in `u16`
        // per the `WindowMapping::new` invariant, so the conversion never saturates.
        let edge = |source_edge, source_length, target_length| {
            u16::try_from(scaled_edge(source_edge, source_length, target_length)).unwrap_or(u16::MAX)
        };
        let region = ExclusiveRectangle {
            left: edge(source.left, window.mapped_width, target_width),
            top: edge(source.top, window.mapped_height, target_height),
            right: edge(source.right, window.mapped_width, target_width),
            bottom: edge(source.bottom, window.mapped_height, target_height),
        };
        let w = region.right.saturating_sub(region.left);
        let h = region.bottom.saturating_sub(region.top);
        let Some(len) = pixel_data_len(w, h) else {
            return;
        };
        if len == 0 || !self.charge(len) {
            return;
        }
        let Some(surface) = self.surfaces.get(&dirty.surface_id) else {
            self.release(len);
            return;
        };
        let mut data = if window.target_width == window.mapped_width && window.target_height == window.mapped_height {
            copy_region(&surface.data, surface.width, source.left, source.top, w, h)
        } else {
            copy_scaled_region(
                &surface.data,
                surface.width,
                (window.mapped_width, window.mapped_height),
                OutputMapping {
                    origin: (0, 0),
                    target_width,
                    target_height,
                },
                &region,
            )
        };
        // MS-RDPEGFX 3.3.5.1: only the Alpha codec gives a window-mapped surface its alpha.
        if !surface.has_alpha {
            for pixel in data.chunks_exact_mut(BYTES_PER_PIXEL) {
                pixel[3] = 0xFF;
            }
        }
        self.ready_windows.push(WindowUpdate {
            window_id: window.window_id,
            width: window.target_width,
            height: window.target_height,
            region,
            data,
        });
    }

    /// Record that a surface-space rectangle changed, for materialization at
    /// `EndFrame`.
    ///
    /// A no-op if the surface is gone. The rectangle is clipped to the surface here,
    /// while the surface is already in hand, so a malformed server rectangle can
    /// shrink the update to empty but never reads out of range.
    fn record_dirty(&mut self, surface_id: u16, sx: u16, sy: u16, sw: u16, sh: u16) {
        let Some(surface) = self.surfaces.get(&surface_id) else {
            return;
        };
        let first_dirty = surface.first_dirty;
        let left = sx.min(surface.width);
        let top = sy.min(surface.height);
        let right = sx.saturating_add(sw).min(surface.width);
        let bottom = sy.saturating_add(sh).min(surface.height);
        if right <= left || bottom <= top {
            return;
        }
        let rect = ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        };

        // Repeated paints of one region are the cheap half of the amplification
        // deferral addresses: a PDU naming the same rectangle 65,535 times collapses
        // to a single entry. Comparing against only the previous entry keeps this
        // O(1); it is a repeat filter, not region coalescing.
        if let Some(last) = self.frame.last() {
            if first_dirty.is_some() && last.surface_id == surface_id && covers(&last.rect, &rect) {
                return;
            }
        }

        // The filter above only collapses consecutive repeats, so alternating
        // rectangles still land one entry each and the frame stays open until the
        // peer sends `EndFrame`. Charging the entry puts that growth under the same
        // ceiling as the pixel buffers: `RDPGFX_POINT16` is four bytes on the wire
        // against ten resident here, so an uncharged queue would let a peer trade
        // its own bandwidth for 2.5 times as much of the client's memory.
        if !self.charge(size_of::<DirtyRegion>()) {
            return;
        }
        if first_dirty.is_none() {
            let surface = self.surfaces.get_mut(&surface_id).expect("surface still present");
            surface.first_dirty = Some(self.frame.len());
        }
        self.frame.push(DirtyRegion { surface_id, rect });
    }
}

/// Whether `outer` fully contains `inner`, both in the exclusive convention.
fn covers(outer: &ExclusiveRectangle, inner: &ExclusiveRectangle) -> bool {
    outer.left <= inner.left && outer.top <= inner.top && outer.right >= inner.right && outer.bottom >= inner.bottom
}

/// Return the target-space edge for a source-space edge with nearest-neighbor
/// scaling. Rounding up means a dirty source rectangle covers every output pixel
/// that samples from it.
fn scaled_edge(source_edge: u16, source_length: u16, target_length: u32) -> u32 {
    if source_length == 0 {
        return 0;
    }

    let scaled = (u64::from(source_edge) * u64::from(target_length)).div_ceil(u64::from(source_length));
    u32::try_from(scaled).unwrap_or(u32::MAX)
}

/// Return the byte length of a tightly-packed RGBA8888 rectangle.
fn pixel_data_len(width: u16, height: u16) -> Option<usize> {
    usize::from(width)
        .checked_mul(usize::from(height))?
        .checked_mul(BYTES_PER_PIXEL)
}

/// Set every pixel's alpha byte to opaque.
fn make_opaque(pixels: &mut [u8]) {
    for pixel in pixels.chunks_exact_mut(BYTES_PER_PIXEL) {
        pixel[3] = 0xFF;
    }
}

/// Copy a sub-rectangle out of an RGBA8888 canvas into a tightly-packed buffer.
///
/// Rows that fall outside the source (short buffer, out-of-range rect) are padded
/// with zeroes so the result is always `w * h * 4` bytes. Callers must bound
/// `w`/`h` to the source surface, since the returned buffer is allocated at that
/// size regardless of how much source actually exists.
fn copy_region(src: &[u8], src_width: u16, x: u16, y: u16, w: u16, h: u16) -> Vec<u8> {
    let src_stride = usize::from(src_width) * BYTES_PER_PIXEL;
    let row_bytes = usize::from(w) * BYTES_PER_PIXEL;
    let mut out = Vec::with_capacity(row_bytes * usize::from(h));
    for row in 0..usize::from(h) {
        let src_y = usize::from(y) + row;
        let start = src_y * src_stride + usize::from(x) * BYTES_PER_PIXEL;
        let end = start + row_bytes;
        if end <= src.len() {
            out.extend_from_slice(&src[start..end]);
        } else {
            out.resize(out.len() + row_bytes, 0);
        }
    }
    out
}

/// Scale a target-space rectangle from the top-left `src_width` by `src_height`
/// pixels of an RGBA8888 canvas `stride_width` pixels wide, using nearest
/// neighbor sampling.
fn copy_scaled_region(
    src: &[u8],
    stride_width: u16,
    (src_width, src_height): (u16, u16),
    mapping: OutputMapping,
    output_rect: &ExclusiveRectangle,
) -> Vec<u8> {
    let width = output_rect.right.saturating_sub(output_rect.left);
    let height = output_rect.bottom.saturating_sub(output_rect.top);
    let Some(len) = pixel_data_len(width, height) else {
        return Vec::new();
    };
    let mut out = vec![0; len];
    let target_left = u32::from(output_rect.left).saturating_sub(mapping.origin.0);
    let target_top = u32::from(output_rect.top).saturating_sub(mapping.origin.1);
    let source_column_offsets = (0..width)
        .map(|x| {
            usize::from(
                u16::try_from(
                    (u64::from(target_left) + u64::from(x)) * u64::from(src_width) / u64::from(mapping.target_width),
                )
                .unwrap_or(u16::MAX),
            ) * BYTES_PER_PIXEL
        })
        .collect::<Vec<_>>();

    for y in 0..height {
        let source_y = u16::try_from(
            (u64::from(target_top) + u64::from(y)) * u64::from(src_height) / u64::from(mapping.target_height),
        )
        .unwrap_or(u16::MAX);
        let source_row_offset = usize::from(source_y) * usize::from(stride_width) * BYTES_PER_PIXEL;
        for x in 0..width {
            let source_offset = source_row_offset + source_column_offsets[usize::from(x)];
            let target_offset = (usize::from(y) * usize::from(width) + usize::from(x)) * BYTES_PER_PIXEL;
            if source_offset + BYTES_PER_PIXEL <= src.len() {
                out[target_offset..target_offset + BYTES_PER_PIXEL]
                    .copy_from_slice(&src[source_offset..source_offset + BYTES_PER_PIXEL]);
            }
        }
    }

    out
}

/// Write a tightly-packed RGBA8888 buffer into a sub-rectangle of a canvas,
/// clipping to the canvas bounds.
fn blit_region(dst: CanvasMut<'_>, x: u16, y: u16, w: u16, h: u16, src: &[u8]) {
    let dst_stride = usize::from(dst.width) * BYTES_PER_PIXEL;
    let src_stride = usize::from(w) * BYTES_PER_PIXEL;
    let copy_cols = usize::from(w).min(usize::from(dst.width).saturating_sub(usize::from(x)));
    let copy_rows = usize::from(h).min(usize::from(dst.height).saturating_sub(usize::from(y)));
    let copy_bytes = copy_cols * BYTES_PER_PIXEL;
    if copy_bytes == 0 {
        return;
    }
    for row in 0..copy_rows {
        let dst_y = usize::from(y) + row;
        let dstart = dst_y * dst_stride + usize::from(x) * BYTES_PER_PIXEL;
        let sstart = row * src_stride;
        if dstart + copy_bytes <= dst.data.len() && sstart + copy_bytes <= src.len() {
            dst.data[dstart..dstart + copy_bytes].copy_from_slice(&src[sstart..sstart + copy_bytes]);
        }
    }
}

/// Write one alpha run of a `w`-pixel-wide rectangle at `(x, y)` into the alpha bytes of a canvas,
/// clipping to the canvas. `first_pixel` is the run's row-major index within the rectangle.
fn write_alpha_run(dst: &mut CanvasMut<'_>, (x, y, w): (u16, u16, u16), first_pixel: usize, run: AlphaRun<'_>) {
    let width = usize::from(w);
    if width == 0 {
        return;
    }
    let stride = usize::from(dst.width) * BYTES_PER_PIXEL;
    let visible_cols = width.min(usize::from(dst.width).saturating_sub(usize::from(x)));
    let visible_rows = usize::from(dst.height).saturating_sub(usize::from(y));
    if visible_cols == 0 || visible_rows == 0 {
        return;
    }

    let mut pixel = first_pixel;
    let mut offset = 0usize;
    let len = run.len();
    while offset < len {
        let row = pixel / width;
        let col = pixel % width;
        // Rows only grow, so once one falls below the canvas the rest of the run does too.
        if visible_rows <= row {
            break;
        }
        let count = (width - col).min(len - offset);
        let row_base = (usize::from(y) + row) * stride + usize::from(x) * BYTES_PER_PIXEL;
        for i in 0..count.min(visible_cols.saturating_sub(col)) {
            let value = match run {
                AlphaRun::Values(values) => values[offset + i],
                AlphaRun::Fill { value, .. } => value,
            };
            if let Some(byte) = dst.data.get_mut(row_base + (col + i) * BYTES_PER_PIXEL + 3) {
                *byte = value;
            }
        }
        pixel += count;
        offset += count;
    }
}

/// Like [`blit_region`], but writes only the red, green and blue channels, keeping the
/// canvas's alpha.
fn blit_color_region(dst: CanvasMut<'_>, x: u16, y: u16, w: u16, h: u16, src: &[u8]) {
    let dst_stride = usize::from(dst.width) * BYTES_PER_PIXEL;
    let src_stride = usize::from(w) * BYTES_PER_PIXEL;
    let copy_cols = usize::from(w).min(usize::from(dst.width).saturating_sub(usize::from(x)));
    let copy_rows = usize::from(h).min(usize::from(dst.height).saturating_sub(usize::from(y)));
    for row in 0..copy_rows {
        let dst_start = (usize::from(y) + row) * dst_stride + usize::from(x) * BYTES_PER_PIXEL;
        let src_start = row * src_stride;
        for col in 0..copy_cols {
            let d = dst_start + col * BYTES_PER_PIXEL;
            let s = src_start + col * BYTES_PER_PIXEL;
            if let (Some(dst_pixel), Some(src_pixel)) = (dst.data.get_mut(d..d + 3), src.get(s..s + 3)) {
                dst_pixel.copy_from_slice(src_pixel);
            }
        }
    }
}

/// Fill a sub-rectangle of a canvas with a single RGBA8888 pixel, clipping to the
/// canvas bounds.
fn fill_region(dst: CanvasMut<'_>, x: u16, y: u16, w: u16, h: u16, px: [u8; 4]) {
    let dst_stride = usize::from(dst.width) * BYTES_PER_PIXEL;
    let copy_cols = usize::from(w).min(usize::from(dst.width).saturating_sub(usize::from(x)));
    let copy_rows = usize::from(h).min(usize::from(dst.height).saturating_sub(usize::from(y)));
    for row in 0..copy_rows {
        let dst_y = usize::from(y) + row;
        let base = dst_y * dst_stride + usize::from(x) * BYTES_PER_PIXEL;
        for col in 0..copy_cols {
            let offset = base + col * BYTES_PER_PIXEL;
            if offset + BYTES_PER_PIXEL <= dst.data.len() {
                dst.data[offset..offset + BYTES_PER_PIXEL].copy_from_slice(&px);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
        ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        }
    }

    /// A translucent bitmap on a window-mapped surface drains one window update
    /// with alpha forced to 0xFF.
    // oracle: spec MS-RDPEGFX §3.3.5.1 (a non-Alpha codec's alpha is ignored for a window-mapped surface)
    #[test]
    fn window_updates_are_opaque() {
        let mut c = Compositor::default();
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.map_surface_to_window(1, 7, (1, 1), (1, 1));
        c.end_frame();
        let _ = c.drain_window_updates();

        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[0x10, 0x20, 0x30, 0x40]);
        c.end_frame();
        let updates = c.drain_window_updates();

        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data, [0x10, 0x20, 0x30, 0xFF]);
    }

    /// Alpha set by the Alpha codec reaches the window, and later color-only bitmaps keep it.
    // oracle: spec MS-RDPEGFX §3.3.5.1 (the Alpha codec updates only the target's alpha; other
    // codecs copy only red, green and blue into a window-mapped surface) and §2.2.4.3 (raw stream)
    #[test]
    fn window_updates_carry_alpha_codec_values() {
        let mut c = Compositor::default();
        c.create_surface(1, 2, 1, PixelFormat::XRgb);
        c.map_surface_to_window(1, 7, (2, 1), (2, 1));
        c.apply_bitmap(1, &rect(0, 0, 2, 1), &[0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF]);
        // ALPHACODEC_BITMAP_STREAM: alphaSig 0x414C, compressed 0, one byte for the first pixel.
        c.apply_alpha(1, &rect(0, 0, 1, 1), &[0x4C, 0x41, 0x00, 0x00, 0x80])
            .unwrap();
        c.end_frame();
        let _ = c.drain_window_updates();

        c.apply_bitmap(1, &rect(0, 0, 2, 1), &[0x11, 0x21, 0x31, 0x00, 0x41, 0x51, 0x61, 0x00]);
        c.end_frame();
        let updates = c.drain_window_updates();

        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data, [0x11, 0x21, 0x31, 0x80, 0x41, 0x51, 0x61, 0xFF]);
    }

    /// The alpha a window's last updates give its top-left pixel.
    fn alpha_at_origin(updates: &[WindowUpdate]) -> Option<u8> {
        updates
            .iter()
            .rev()
            .find(|update| update.region.left == 0 && update.region.top == 0)
            .map(|update| update.data[3])
    }

    /// A window surface with a translucent top-left pixel, cached in slot 3.
    fn surface_with_translucent_pixel_cached(c: &mut Compositor) {
        c.create_surface(1, 2, 1, PixelFormat::XRgb);
        c.map_surface_to_window(1, 7, (2, 1), (2, 1));
        c.apply_bitmap(1, &rect(0, 0, 2, 1), &[0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF]);
        c.apply_alpha(1, &rect(0, 0, 1, 1), &[0x4C, 0x41, 0x00, 0x00, 0x80])
            .unwrap();
        c.surface_to_cache(1, 3, 0, &rect(0, 0, 1, 1));
    }

    /// A cached tile keeps its alpha when pasted into a new surface that the Alpha codec reaches
    /// only afterwards and elsewhere, as when Windows refills a window's surface from cached
    /// tiles after a graphics reset.
    // oracle: spec MS-RDPEGFX §3.3.5.6 and §3.3.5.7 (SurfaceToCache and CacheToSurface copy pixels with SRCCOPY,
    // alpha included; §3.3.5.1 ignores only a codec's alpha)
    #[test]
    fn a_pasted_tile_keeps_its_alpha_when_the_alpha_codec_comes_later() {
        let mut c = Compositor::default();
        surface_with_translucent_pixel_cached(&mut c);
        c.create_surface(2, 2, 1, PixelFormat::XRgb);
        c.map_surface_to_window(2, 7, (2, 1), (2, 1));
        c.cache_to_surface(3, 2, &[Point { x: 0, y: 0 }]);
        c.apply_bitmap(2, &rect(1, 0, 2, 1), &[0x41, 0x51, 0x61, 0xFF]);
        c.apply_alpha(2, &rect(1, 0, 2, 1), &[0x4C, 0x41, 0x00, 0x00, 0xFF])
            .unwrap();
        c.end_frame();

        assert_eq!(alpha_at_origin(&c.drain_window_updates()), Some(0x80));
    }

    /// A copy from a surface with alpha brings that alpha along, before any Alpha codec command
    /// reaches the destination.
    // oracle: spec MS-RDPEGFX §3.3.5.5 (SurfaceToSurface copies pixels with SRCCOPY, alpha included; §3.3.5.1
    // ignores only a codec's alpha)
    #[test]
    fn a_copy_from_a_surface_with_alpha_keeps_its_alpha() {
        let mut c = Compositor::default();
        surface_with_translucent_pixel_cached(&mut c);
        c.create_surface(2, 2, 1, PixelFormat::XRgb);
        c.map_surface_to_window(2, 7, (2, 1), (2, 1));
        c.surface_to_surface(1, 2, &rect(0, 0, 1, 1), &[Point { x: 0, y: 0 }]);
        c.end_frame();

        assert_eq!(alpha_at_origin(&c.drain_window_updates()), Some(0x80));
    }

    /// A tile from the persistent cache whose every pixel is opaque leaves a window surface opaque,
    /// as before any Alpha codec command.
    // oracle: mutant every imported tile treated as carrying alpha
    #[test]
    fn an_opaque_imported_tile_pastes_without_alpha() {
        let mut c = Compositor::default();
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.map_surface_to_window(2, 7, (1, 1), (1, 1));
        assert!(c.import_cache_entry(4, 0, 1, 1, vec![0x10, 0x20, 0x30, 0xFF]));
        c.cache_to_surface(4, 2, &[Point { x: 0, y: 0 }]);
        c.apply_bitmap(2, &rect(0, 0, 1, 1), &[0x10, 0x20, 0x30, 0x00]);
        c.end_frame();
        assert_eq!(alpha_at_origin(&c.drain_window_updates()), Some(0xFF));
    }

    /// A tile from the persistent cache with a pixel that is not opaque carries alpha.
    // oracle: mutant no imported tile treated as carrying alpha
    #[test]
    fn a_translucent_imported_tile_pastes_its_alpha() {
        let mut c = Compositor::default();
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.map_surface_to_window(2, 7, (1, 1), (1, 1));
        assert!(c.import_cache_entry(5, 0, 1, 1, vec![0x10, 0x20, 0x30, 0x40]));
        c.cache_to_surface(5, 2, &[Point { x: 0, y: 0 }]);
        c.end_frame();
        assert_eq!(alpha_at_origin(&c.drain_window_updates()), Some(0x40));
    }

    /// An ARGB window surface shows nothing where the server drew nothing, and a color codec
    /// leaves its alpha alone; the Alpha codec shows the pixels it reaches. Windows draws only
    /// a band of the overlay it maps over the desktop while a window is dragged.
    #[test]
    fn an_argb_window_surface_shows_only_what_its_alpha_shows() {
        let mut c = Compositor::default();
        c.create_surface(1, 2, 1, PixelFormat::ARgb);
        c.map_surface_to_window(1, 7, (2, 1), (2, 1));
        c.end_frame();
        let updates = c.drain_window_updates();
        // oracle: mutant an ARGB surface that starts opaque (the spec leaves a new surface's contents open)
        assert_eq!(updates[0].data[3], 0, "nothing drawn, nothing shown");
        assert_eq!(updates[0].data[7], 0);

        c.apply_bitmap(1, &rect(0, 0, 2, 1), &[0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF]);
        c.apply_alpha(1, &rect(0, 0, 1, 1), &[0x4C, 0x41, 0x00, 0x00, 0x80])
            .unwrap();
        c.end_frame();
        let updates = c.drain_window_updates();

        // oracle: spec MS-RDPEGFX §3.3.5.1 (only the Alpha codec updates a window-mapped surface's alpha)
        assert_eq!(
            updates.last().expect("a window update").data,
            [0x10, 0x20, 0x30, 0x80, 0x40, 0x50, 0x60, 0x00],
            "the Alpha codec's pixel shows, the color-only one stays transparent"
        );
    }

    /// An XRGB window surface stays opaque where the server drew nothing.
    // oracle: spec MS-RDPEGFX §2.2.1.4 (PIXEL_FORMAT_XRGB_8888 has no valid alpha)
    #[test]
    fn an_xrgb_window_surface_is_opaque_where_nothing_was_drawn() {
        let mut c = Compositor::default();
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.map_surface_to_window(1, 7, (1, 1), (1, 1));
        c.end_frame();

        assert_eq!(c.drain_window_updates()[0].data[3], 0xFF);
    }

    /// A copy from a surface without alpha, straight or through the cache, lands opaque on a
    /// window surface with alpha, whatever the source's alpha bytes held.
    // oracle: spec MS-RDPEGFX §2.2.1.4 (an XRGB pixel has no valid alpha, so it cannot make a pixel transparent)
    #[test]
    fn a_copy_without_alpha_lands_opaque() {
        let mut c = Compositor::default();
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.create_surface(2, 2, 1, PixelFormat::ARgb);
        c.map_surface_to_window(2, 7, (2, 1), (2, 1));
        c.surface_to_surface(1, 2, &rect(0, 0, 1, 1), &[Point { x: 0, y: 0 }]);
        c.surface_to_cache(1, 3, 0, &rect(0, 0, 1, 1));
        c.cache_to_surface(3, 2, &[Point { x: 1, y: 0 }]);
        c.end_frame();

        let updates = c.drain_window_updates();
        let pixels = &updates.last().expect("a window update").data;
        assert_eq!((pixels[3], pixels[7]), (0xFF, 0xFF));
    }

    /// A tile cached from a surface without alpha is saved opaque, so importing it back does not
    /// make it carry alpha.
    // oracle: spec MS-RDPEGFX §2.2.1.4 (an XRGB pixel has no valid alpha)
    #[test]
    fn a_saved_tile_without_alpha_imports_without_alpha() {
        let mut c = Compositor::default();
        c.create_surface(1, 2, 2, PixelFormat::XRgb);
        c.surface_to_cache(1, 3, 9, &rect(0, 0, 2, 2));
        let saved = c.cache_entries()[0].data.to_vec();

        let mut next = Compositor::default();
        assert!(next.import_cache_entry(3, 9, 2, 2, saved));
        next.create_surface(2, 2, 2, PixelFormat::XRgb);
        next.map_surface_to_window(2, 7, (2, 2), (2, 2));
        next.cache_to_surface(3, 2, &[Point { x: 0, y: 0 }]);
        next.end_frame();
        assert_eq!(alpha_at_origin(&next.drain_window_updates()), Some(0xFF));
    }

    /// An imported tile carries alpha exactly when one of its pixels is not opaque, for every
    /// alpha byte in either pixel of a two-pixel tile.
    // oracle: mutant an imported tile's alpha read from one pixel only, or from a threshold
    #[test]
    fn an_imported_tile_carries_alpha_for_any_pixel_that_is_not_opaque() {
        for pixel in 0..2 {
            for alpha in 0..=u8::MAX {
                let mut c = Compositor::default();
                c.create_surface(2, 2, 1, PixelFormat::XRgb);
                c.map_surface_to_window(2, 7, (2, 1), (2, 1));
                let mut data = vec![0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF];
                data[pixel * BYTES_PER_PIXEL + 3] = alpha;
                assert!(c.import_cache_entry(1, 0, 2, 1, data));
                c.cache_to_surface(1, 2, &[Point { x: 0, y: 0 }]);
                c.end_frame();

                let updates = c.drain_window_updates();
                let pasted = updates[0].data[pixel * BYTES_PER_PIXEL + 3];
                assert_eq!(pasted, alpha, "pixel {pixel}, alpha {alpha}");
            }
        }
    }

    /// A mapped surface filled with a solid color drains one output update, in
    /// output coordinates, with the expected pixels.
    #[test]
    fn solid_fill_on_mapped_surface_drains_output() {
        let mut c = Compositor::default();
        c.reset(200, 100);
        c.create_surface(1, 64, 64, PixelFormat::XRgb);
        c.map_surface(1, 10, 20);
        // map made the (zeroed) surface visible; commit and discard that delta.
        c.end_frame();
        let _ = c.drain_output();

        c.solid_fill(
            1,
            &Color {
                b: 0x33,
                g: 0x22,
                r: 0x11,
                xa: 0,
            },
            &[rect(0, 0, 4, 2)],
        );
        c.end_frame();
        let updates = c.drain_output();

        assert_eq!(updates.len(), 1);
        let u = &updates[0];
        assert_eq!(
            (u.region.left, u.region.top, u.region.right, u.region.bottom),
            (10, 20, 14, 22)
        );
        assert_eq!(u.data.len(), 4 * 2 * BYTES_PER_PIXEL);
        assert_eq!(&u.data[0..4], &[0x11, 0x22, 0x33, 0xFF]);
    }

    #[test]
    fn scaled_surface_materializes_nearest_neighbor_pixels_and_dirty_bounds() {
        let mut c = Compositor::default();
        c.reset(10, 10);
        c.create_surface(1, 2, 2, PixelFormat::XRgb);
        c.apply_bitmap(
            1,
            &rect(0, 0, 2, 2),
            &[
                0x10, 0x11, 0x12, 0xFF, 0x20, 0x21, 0x22, 0xFF, 0x30, 0x31, 0x32, 0xFF, 0x40, 0x41, 0x42, 0xFF,
            ],
        );
        c.end_frame();

        c.map_surface_scaled(1, 4, 3, 3, 3);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].region, rect(4, 3, 7, 6));
        assert_eq!(
            updates[0].data,
            [
                0x10, 0x11, 0x12, 0xFF, 0x10, 0x11, 0x12, 0xFF, 0x20, 0x21, 0x22, 0xFF, 0x10, 0x11, 0x12, 0xFF, 0x10,
                0x11, 0x12, 0xFF, 0x20, 0x21, 0x22, 0xFF, 0x30, 0x31, 0x32, 0xFF, 0x30, 0x31, 0x32, 0xFF, 0x40, 0x41,
                0x42, 0xFF,
            ]
        );

        c.solid_fill(
            1,
            &Color {
                b: 0x53,
                g: 0x52,
                r: 0x51,
                xa: 0,
            },
            &[rect(1, 1, 2, 2)],
        );
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].region, rect(6, 5, 7, 6));
        assert_eq!(updates[0].data, [0x51, 0x52, 0x53, 0xFF]);
    }

    #[test]
    fn scaled_mapping_clips_without_discarding_other_output() {
        let mut c = Compositor::default();
        c.reset(8, 8);
        c.create_surface(1, 2, 2, PixelFormat::XRgb);
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.map_surface(2, 0, 0);
        c.end_frame();
        c.map_surface_scaled(1, 6, 5, 3, 3);
        c.end_frame();

        let updates = c.drain_output();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].region, rect(0, 0, 1, 1));
        assert_eq!(updates[1].region, rect(6, 5, 8, 8));
    }

    #[test]
    fn oversized_scaled_mapping_preserves_the_wire_scale_factor() {
        let mut c = Compositor::default();
        c.reset(u32::from(u16::MAX), 1);
        c.create_surface(1, 2, 1, PixelFormat::XRgb);
        c.apply_bitmap(1, &rect(0, 0, 2, 1), &[0x10, 0x11, 0x12, 0xFF, 0x20, 0x21, 0x22, 0xFF]);
        c.end_frame();

        c.map_surface_scaled(1, 0, 0, u32::MAX, 1);
        c.end_frame();
        let updates = c.drain_output();

        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].region, rect(0, 0, u16::MAX, 1));
        assert_eq!(&updates[0].data[0..4], &[0x10, 0x11, 0x12, 0xFF]);
        assert_eq!(
            &updates[0].data[updates[0].data.len() - BYTES_PER_PIXEL..],
            &[0x10, 0x11, 0x12, 0xFF]
        );
    }

    #[test]
    fn zero_scale_mapping_produces_no_output() {
        let mut c = Compositor::default();
        c.reset(8, 8);
        c.create_surface(1, 2, 2, PixelFormat::XRgb);
        c.map_surface_scaled(1, 0, 0, 0, 2);
        c.end_frame();

        assert!(c.drain_output().is_empty());
    }

    /// Deltas only become drainable after `EndFrame`.
    #[test]
    fn frame_is_atomic() {
        let mut c = Compositor::default();
        c.reset(200, 100);
        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        c.solid_fill(
            1,
            &Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 0,
            },
            &[rect(0, 0, 8, 8)],
        );
        // Not committed yet.
        assert!(c.drain_output().is_empty());
        c.end_frame();
        assert_eq!(c.drain_output().len(), 1);
    }

    /// An unmapped surface produces no output.
    #[test]
    fn unmapped_surface_produces_no_output() {
        let mut c = Compositor::default();
        c.reset(200, 100);
        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.solid_fill(
            1,
            &Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 0,
            },
            &[rect(0, 0, 8, 8)],
        );
        c.end_frame();
        assert!(c.drain_output().is_empty());
    }

    /// `apply_bitmap` writes into the surface and drains the mapped region.
    #[test]
    fn apply_bitmap_composites_and_drains() {
        let mut c = Compositor::default();
        c.reset(64, 64);
        c.create_surface(1, 32, 32, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        let px = vec![0xAAu8; 2 * 2 * BYTES_PER_PIXEL];
        c.apply_bitmap(1, &rect(4, 4, 6, 6), &px);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            (
                updates[0].region.left,
                updates[0].region.top,
                updates[0].region.right,
                updates[0].region.bottom
            ),
            (4, 4, 6, 6)
        );
        assert_eq!(&updates[0].data[0..4], &[0xAA, 0xAA, 0xAA, 0xAA]);
    }

    /// A cache round-trip (surface -> cache -> other surface) reproduces the pixels.
    #[test]
    fn cache_round_trip() {
        let mut c = Compositor::default();
        c.reset(128, 128);
        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.create_surface(2, 16, 16, PixelFormat::XRgb);
        c.map_surface(2, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        c.solid_fill(
            1,
            &Color {
                b: 0x10,
                g: 0x20,
                r: 0x30,
                xa: 0,
            },
            &[rect(0, 0, 8, 8)],
        );
        c.surface_to_cache(1, 7, 0, &rect(0, 0, 8, 8));
        c.cache_to_surface(7, 2, &[Point { x: 2, y: 2 }]);
        c.end_frame();

        let updates = c.drain_output();
        // One update on surface 2 (surface 1 is unmapped, so its fill drained nothing).
        assert_eq!(updates.len(), 1);
        let u = &updates[0];
        assert_eq!(
            (u.region.left, u.region.top, u.region.right, u.region.bottom),
            (2, 2, 10, 10)
        );
        assert_eq!(&u.data[0..4], &[0x30, 0x20, 0x10, 0xFF]);
    }

    /// A destination rectangle larger than the surface is clipped, not panicked.
    #[test]
    fn oversized_rect_is_clipped() {
        let mut c = Compositor::default();
        c.reset(64, 64);
        c.create_surface(1, 8, 8, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        c.solid_fill(
            1,
            &Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 0,
            },
            &[rect(0, 0, 1000, 1000)],
        );
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        // Clipped to the 8x8 surface.
        assert_eq!((updates[0].region.right, updates[0].region.bottom), (8, 8));
    }

    /// A surface outlives `ResetGraphics`, mapping and all: only its `DeleteSurface` removes it.
    // oracle: spec MS-RDPEGFX §3.3.5.14 - a reset only resizes the Graphics Output Buffer
    // oracle: reference FreeRDP/FreeRDP@23aa571c67f5:libfreerdp/gdi/gfx.c gdi_ResetGraphics keeps every surface
    #[test]
    fn a_surface_outlives_a_reset() {
        let mut c = Compositor::default();
        c.reset(64, 64);
        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();
        c.reset(32, 32);

        c.solid_fill(
            1,
            &Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 0,
            },
            &[rect(0, 0, 8, 8)],
        );
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1, "the kept surface still draws into the output");

        c.delete_surface(1);
        c.solid_fill(
            1,
            &Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 0,
            },
            &[rect(0, 0, 8, 8)],
        );
        c.end_frame();
        assert!(c.drain_output().is_empty(), "a deleted surface draws nothing");
    }

    /// A window update committed before `ResetGraphics` is still drained after it: it is drawn into
    /// its window, which the new output size does not change.
    // oracle: spec MS-RDPEGFX §3.3.5.14 (a reset resizes only the Graphics Output Buffer)
    #[test]
    fn a_reset_keeps_window_updates_not_yet_drained() {
        let mut c = Compositor::default();
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.map_surface_to_window(1, 7, (1, 1), (1, 1));
        c.end_frame();
        let _ = c.drain_window_updates();

        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[0x10, 0x20, 0x30, 0xFF]);
        c.end_frame();
        c.reset(32, 32);

        let updates = c.drain_window_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].window_id, 7);
    }

    // oracle: mutant a reset that drops a kept window update's charge, or a drain that leaves it
    #[test]
    fn a_window_update_a_reset_keeps_stays_charged_until_drained() {
        let mut c = Compositor::default();
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.map_surface_to_window(1, 7, (1, 1), (1, 1));
        c.end_frame();
        let _ = c.drain_window_updates();
        let surface_bytes = c.allocated_bytes;

        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[0x10, 0x20, 0x30, 0xFF]);
        c.end_frame();
        let charged = c.allocated_bytes;
        assert!(surface_bytes < charged);
        c.reset(32, 32);
        assert_eq!(c.allocated_bytes, charged, "the reset kept the update's charge");

        let _ = c.drain_window_updates();
        assert_eq!(c.allocated_bytes, surface_bytes, "the drain released it");
    }

    // oracle: mutant a reset that drops a reservation its owner still holds
    #[test]
    fn a_reset_keeps_a_reservation_charged_until_its_release() {
        let mut c = Compositor::default();
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        let surface_bytes = c.allocated_bytes;
        assert!(c.reserve_for_surface(1, 16));

        c.reset(32, 32);
        assert_eq!(c.allocated_bytes, surface_bytes + 16);

        c.release_reservation(16);
        assert_eq!(c.allocated_bytes, surface_bytes);
    }

    /// The surfaces a reset keeps stay charged, so a reset cannot reopen the budget for more.
    // oracle: mutant a reset that releases the charges of the surfaces it keeps
    #[test]
    fn a_reset_keeps_charging_the_surfaces_it_keeps() {
        const EDGE: u16 = 4096; // 4096 * 4096 * 4 == 64 MiB
        let per_surface = usize::from(EDGE) * usize::from(EDGE) * BYTES_PER_PIXEL;
        let fit = u16::try_from(MAX_COMPOSITOR_BYTES / per_surface).unwrap();

        let mut c = Compositor::default();
        c.reset(1920, 1080);
        for id in 0..fit {
            c.create_surface(id, EDGE, EDGE, PixelFormat::XRgb);
        }
        c.reset(1280, 720);

        assert_eq!(c.allocated_bytes, usize::from(fit) * per_surface);
        c.create_surface(fit, EDGE, EDGE, PixelFormat::XRgb);
        assert!(!c.has_surface(fit), "the surface crossing the budget is still refused");
    }

    /// A `SurfaceToSurface` source rectangle larger than the source surface is
    /// clamped to it, so the copied tile is bounded (no oversized allocation).
    #[test]
    fn oversized_source_rect_is_clamped_to_source() {
        let mut c = Compositor::default();
        c.reset(128, 128);
        c.create_surface(1, 8, 8, PixelFormat::XRgb);
        c.create_surface(2, 64, 64, PixelFormat::XRgb);
        c.map_surface(2, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        // Source rectangle wildly exceeds surface 1 (8x8); it must clamp to 8x8.
        c.surface_to_surface(1, 2, &rect(0, 0, 60000, 60000), &[Point { x: 0, y: 0 }]);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!((updates[0].region.right, updates[0].region.bottom), (8, 8));
        assert_eq!(updates[0].data.len(), 8 * 8 * BYTES_PER_PIXEL);
    }

    /// A single surface at the per-edge limit is 1 GiB, which the aggregate budget
    /// must refuse outright. The edge limit alone never did.
    #[test]
    fn a_surface_larger_than_the_budget_is_refused() {
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, MAX_SURFACE_DIM, MAX_SURFACE_DIM, PixelFormat::XRgb);

        assert!(c.surfaces.is_empty(), "a 1 GiB surface must not be allocated");
        assert_eq!(c.allocated_bytes, 0);
    }

    /// Surfaces that each fit are still refused once their total would not.
    /// Bounding one allocation is not the property that matters when the peer
    /// chooses how many to ask for.
    #[test]
    fn surfaces_are_refused_once_the_total_would_exceed_the_budget() {
        const EDGE: u16 = 4096; // 4096 * 4096 * 4 == 64 MiB
        let per_surface = usize::from(EDGE) * usize::from(EDGE) * BYTES_PER_PIXEL;
        let fit = MAX_COMPOSITOR_BYTES / per_surface;

        let mut c = Compositor::default();
        c.reset(1920, 1080);

        for id in 0..u16::try_from(fit).unwrap() {
            c.create_surface(id, EDGE, EDGE, PixelFormat::XRgb);
        }
        assert_eq!(c.surfaces.len(), fit, "every surface within budget must be allocated");

        c.create_surface(u16::try_from(fit).unwrap(), EDGE, EDGE, PixelFormat::XRgb);
        assert_eq!(c.surfaces.len(), fit, "the surface crossing the budget must be refused");
        assert!(c.allocated_bytes <= MAX_COMPOSITOR_BYTES);
    }

    /// Deleting a surface returns its bytes, so the budget is a live figure rather
    /// than a high-water mark that permanently poisons the session.
    #[test]
    fn deleting_a_surface_releases_its_charge() {
        const EDGE: u16 = 4096;
        let mut c = Compositor::default();
        c.reset(1920, 1080);

        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        let charged = c.allocated_bytes;
        assert!(charged > 0);

        c.delete_surface(1);
        assert_eq!(c.allocated_bytes, 0, "the charge must be released on delete");

        // And the freed budget is usable again.
        c.create_surface(2, EDGE, EDGE, PixelFormat::XRgb);
        assert_eq!(c.allocated_bytes, charged);
    }

    /// `BTreeMap::insert` drops whatever was under the id, so re-creating a surface
    /// must not charge twice for one slot. Without the release this leaks budget
    /// until the compositor refuses everything.
    #[test]
    fn recreating_a_surface_does_not_double_charge() {
        const EDGE: u16 = 4096;
        let mut c = Compositor::default();
        c.reset(1920, 1080);

        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        let once = c.allocated_bytes;

        for _ in 0..8 {
            c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        }

        assert_eq!(c.allocated_bytes, once, "re-creating one id must not accumulate charge");
        assert_eq!(c.surfaces.len(), 1);
    }

    /// `ResetGraphics` keeps the surfaces and the cache, and so their charges.
    // oracle: spec MS-RDPEGFX §3.3.5.14 (what the reset keeps: it resizes only the Graphics Output Buffer)
    // oracle: mutant a reset that releases the kept surfaces' or the cache's charge (the charge assertions)
    #[test]
    fn reset_keeps_the_surface_and_cache_charges() {
        const EDGE: u16 = 4096;
        let per_surface = usize::from(EDGE) * usize::from(EDGE) * BYTES_PER_PIXEL;
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        c.create_surface(2, EDGE, EDGE, PixelFormat::XRgb);

        c.reset(1920, 1080);
        assert_eq!(c.allocated_bytes, 2 * per_surface, "the kept surfaces stay charged");
        c.delete_surface(1);
        c.delete_surface(2);
        assert_eq!(c.allocated_bytes, 0, "deleting them releases the charge");

        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.surface_to_cache(1, 7, 0, &rect(0, 0, 16, 16));
        c.end_frame();
        let _ = c.drain_output();
        let cached = c.cache[&7].data.len();
        assert!(cached > 0);

        c.reset(1920, 1080);
        assert_eq!(c.cache.len(), 1, "reset keeps the bitmap cache");
        assert_eq!(
            c.allocated_bytes,
            cached + 16 * 16 * BYTES_PER_PIXEL,
            "the cache and the kept surface stay charged"
        );

        // The kept tile is still usable on a surface created after the reset.
        c.create_surface(2, 16, 16, PixelFormat::XRgb);
        c.map_surface(2, 0, 0);
        c.cache_to_surface(7, 2, &[Point { x: 0, y: 0 }]);
        c.end_frame();
        assert_eq!(
            c.drain_output().len(),
            1,
            "a cache paste after the reset still produces output"
        );
    }

    /// A cache past the MS-RDPEGFX 3.3.1.4 cap is dropped on reset, so it cannot hold the
    /// budget the surfaces created after the reset need.
    // oracle: spec MS-RDPEGFX §3.3.1.4
    #[test]
    fn reset_drops_a_cache_over_the_protocol_cap() {
        const EDGE: u16 = 4096; // 64 MiB per surface, and per full-surface tile
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        for slot in 0..2 {
            c.surface_to_cache(1, slot, 0, &rect(0, 0, EDGE, EDGE));
        }
        assert_eq!(c.cache.len(), 2);
        assert!(c.cache.values().map(|tile| tile.data.len()).sum::<usize>() > CACHE_BYTES);

        c.reset(1920, 1080);
        assert!(c.cache.is_empty(), "a cache over the cap does not survive the reset");
        // oracle: mutant the dropped cache left charged
        assert_eq!(
            c.allocated_bytes,
            usize::from(EDGE) * usize::from(EDGE) * BYTES_PER_PIXEL,
            "only the kept surface stays charged"
        );
    }

    /// A server confirming a 16 MB cache drops a larger one on reset.
    // oracle: spec MS-RDPEGFX §3.3.1.4
    #[test]
    fn reset_drops_a_cache_over_the_small_cache_cap() {
        const EDGE: u16 = 2048; // 16 MiB per surface, and per full-surface tile
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        for slot in 0..2 {
            c.surface_to_cache(1, slot, 0, &rect(0, 0, EDGE, EDGE));
        }
        let cached: usize = c.cache.values().map(|tile| tile.data.len()).sum();
        assert!(SMALL_CACHE_BYTES < cached && cached < CACHE_BYTES);

        c.reset(1920, 1080);
        assert_eq!(c.cache.len(), 2, "a 32 MiB cache is within the 100 MB cap");

        c.set_small_bitmap_cache(true);
        c.reset(1920, 1080);
        assert!(c.cache.is_empty(), "a 32 MiB cache exceeds the 16 MB cap");
        // oracle: mutant a reset that releases the kept surface's charge
        assert_eq!(
            c.allocated_bytes,
            usize::from(EDGE) * usize::from(EDGE) * BYTES_PER_PIXEL,
            "only the kept surface stays charged"
        );
    }

    /// Cache slots are a second allocation pool keyed by `u16`. Charging them against
    /// the same budget is what stops a peer from bypassing the surface limit by
    /// parking the same pixels in tens of thousands of slots instead.
    #[test]
    fn cache_entries_are_refused_once_the_total_would_exceed_the_budget() {
        const EDGE: u16 = 4096; // 64 MiB per surface, and per full-surface tile
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);

        let after_surface = c.allocated_bytes;
        let slots_that_fit = (MAX_COMPOSITOR_BYTES - after_surface) / after_surface;

        for slot in 0..u16::try_from(slots_that_fit).unwrap() {
            c.surface_to_cache(1, slot, 0, &rect(0, 0, EDGE, EDGE));
        }
        assert_eq!(c.cache.len(), slots_that_fit);

        c.surface_to_cache(1, u16::try_from(slots_that_fit).unwrap(), 0, &rect(0, 0, EDGE, EDGE));
        assert_eq!(
            c.cache.len(),
            slots_that_fit,
            "the tile crossing the shared budget must be refused"
        );
        assert!(c.allocated_bytes <= MAX_COMPOSITOR_BYTES);
    }

    /// The cache twin of the surface double-charge: repeatedly caching into one slot
    /// replaces the tile, so it must not accumulate charge.
    #[test]
    fn recaching_into_one_slot_does_not_double_charge() {
        const EDGE: u16 = 2048;
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);

        c.surface_to_cache(1, 7, 0, &rect(0, 0, EDGE, EDGE));
        let once = c.allocated_bytes;

        for _ in 0..8 {
            c.surface_to_cache(1, 7, 0, &rect(0, 0, EDGE, EDGE));
        }

        assert_eq!(c.allocated_bytes, once, "one slot must hold one charge");
        assert_eq!(c.cache.len(), 1);
    }

    /// Evicting a slot returns its bytes, so a session that cycles the cache does not
    /// ratchet the budget upward.
    #[test]
    fn evicting_a_cache_entry_releases_its_charge() {
        const EDGE: u16 = 2048;
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        let surface_only = c.allocated_bytes;

        c.surface_to_cache(1, 7, 0, &rect(0, 0, EDGE, EDGE));
        assert!(c.allocated_bytes > surface_only);

        c.evict_cache_entry(7);
        assert_eq!(
            c.allocated_bytes, surface_only,
            "eviction must return the tile's bytes to the budget"
        );
    }

    /// Every destination point receives the cached pixels. The blits share one
    /// borrow of the tile and one surface lookup, so this pins that the loop still
    /// paints each point rather than only the first.
    #[test]
    fn cache_to_surface_paints_every_destination_point() {
        let mut c = Compositor::default();
        c.reset(128, 128);
        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.create_surface(2, 16, 16, PixelFormat::XRgb);
        c.map_surface(2, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        c.solid_fill(
            1,
            &Color {
                b: 0x10,
                g: 0x20,
                r: 0x30,
                xa: 0,
            },
            &[rect(0, 0, 8, 8)],
        );
        c.surface_to_cache(1, 7, 0, &rect(0, 0, 8, 8));
        c.cache_to_surface(7, 2, &[Point { x: 0, y: 0 }, Point { x: 8, y: 8 }]);
        c.end_frame();

        let updates = c.drain_output();
        assert_eq!(updates.len(), 2, "each destination point produces its own delta");
        for update in &updates {
            assert_eq!(&update.data[0..4], &[0x30, 0x20, 0x10, 0xFF]);
        }
        assert_eq!(
            (updates[1].region.left, updates[1].region.top),
            (8, 8),
            "the second point must be painted, not skipped"
        );
    }

    /// A PDU that names one rectangle repeatedly queues one delta, not one per
    /// entry: `rectCount` is a `u16`, so eager copies would amplify a small
    /// payload into 65,535 full-region buffers.
    #[test]
    fn repeated_paints_of_one_region_queue_a_single_delta() {
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, 512, 512, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        let color = Color {
            b: 0x11,
            g: 0x22,
            r: 0x33,
            xa: 0,
        };
        let repeated = vec![rect(0, 0, 512, 512); 4096];
        c.solid_fill(1, &color, &repeated);
        c.end_frame();

        let updates = c.drain_output();
        assert_eq!(updates.len(), 1, "identical rectangles must collapse to one delta");
    }

    /// Pixels are committed at `EndFrame`, so a region painted twice within a frame
    /// yields one delta carrying the second color rather than two the consumer
    /// would paint over each other.
    #[test]
    fn deferred_pixels_carry_the_frames_final_state() {
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        let first = Color {
            b: 0x01,
            g: 0x02,
            r: 0x03,
            xa: 0,
        };
        let second = Color {
            b: 0xF1,
            g: 0xF2,
            r: 0xF3,
            xa: 0,
        };
        c.solid_fill(1, &first, &[rect(0, 0, 8, 8)]);
        c.solid_fill(1, &second, &[rect(0, 0, 8, 8)]);
        c.end_frame();

        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(&updates[0].data[0..4], &[0xF3, 0xF2, 0xF1, 0xFF]);
    }

    /// Deferral reads the surface as it stands at commit, so a surface deleted
    /// mid-frame contributes nothing: its output region is repainted by whatever
    /// maps there next.
    #[test]
    fn a_surface_deleted_mid_frame_contributes_no_delta() {
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, 16, 16, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        c.solid_fill(
            1,
            &Color {
                b: 0x11,
                g: 0x22,
                r: 0x33,
                xa: 0,
            },
            &[rect(0, 0, 8, 8)],
        );
        c.delete_surface(1);
        c.end_frame();

        assert!(c.drain_output().is_empty());
    }

    /// Distinct rectangles still materialize one copy each, so the queue is
    /// charged against the same budget as the surfaces and refuses past it.
    #[test]
    fn queued_deltas_are_refused_once_they_would_exceed_the_budget() {
        const EDGE: u16 = 4096; // 4096 * 4096 * 4 == 64 MiB
        let mut c = Compositor::default();
        c.reset(u32::from(EDGE), u32::from(EDGE));
        c.create_surface(1, EDGE, EDGE, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        let _ = c.drain_output();

        // Neither rectangle contains the other, so the repeat filter keeps all four
        // as distinct dirty regions. Each is one pixel row short of the surface.
        c.solid_fill(
            1,
            &Color {
                b: 0,
                g: 0,
                r: 0,
                xa: 0,
            },
            &[
                rect(0, 0, EDGE, EDGE - 1),
                rect(0, 1, EDGE, EDGE),
                rect(0, 0, EDGE, EDGE - 1),
                rect(0, 1, EDGE, EDGE),
            ],
        );
        c.end_frame();

        // 64 MiB of surface leaves room for three of the four deltas, each one row
        // short of 64 MiB. An exact count also proves the repeat filter left all
        // four regions distinct rather than collapsing them.
        let updates = c.drain_output();
        assert_eq!(
            updates.len(),
            3,
            "the queue must refuse deltas once the shared budget is exhausted"
        );
        assert!(c.allocated_bytes <= MAX_COMPOSITOR_BYTES);
    }

    /// The repeat filter only collapses consecutive repeats, so a peer that never
    /// sends `EndFrame` can alternate two rectangles and add a dirty entry per
    /// rectangle indefinitely. The entries are charged, so that growth stops at the
    /// budget instead of running to exhaustion.
    #[test]
    fn alternating_dirty_rectangles_stop_at_the_budget() {
        const ENTRY: usize = size_of::<DirtyRegion>();
        const FIT: usize = 64;
        let mut c = Compositor::default();
        c.reset(64, 64);
        c.create_surface(1, 64, 64, PixelFormat::XRgb);

        // Spend the budget down to a known headroom rather than allocating 256 MiB
        // of surfaces to reach it, so the loop below stays short.
        let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes - FIT * ENTRY;
        assert!(c.charge(reserve));

        // Neither rectangle contains the other, so every one of these survives the
        // repeat filter and reaches the push. No `EndFrame` in between: this is the
        // single unbounded frame the filter cannot collapse.
        let black = Color {
            b: 0,
            g: 0,
            r: 0,
            xa: 0,
        };
        for _ in 0..FIT {
            c.solid_fill(1, &black, &[rect(0, 0, 64, 63), rect(0, 1, 64, 64)]);
        }

        assert_eq!(c.frame.len(), FIT, "the frame must stop growing at the budget");
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES);
    }

    // oracle: mutant requiring another surface allocation to present a completed frame.
    #[test]
    fn a_full_repaint_borrows_pixels_even_when_only_the_descriptor_fits() {
        let mut c = Compositor::default();
        c.reset(64, 32);
        c.create_surface(1, 64, 32, PixelFormat::XRgb);
        let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes - size_of::<DirtyRegion>();
        assert!(c.reserve_for_surface(1, reserve));
        c.map_surface(1, 0, 0);
        c.apply_bitmap(1, &rect(0, 0, 64, 32), &[0x42; 64 * 32 * 4]);
        c.end_frame();
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES);
        // A 64-byte cache store still cannot fit after giving up the descriptor.
        // Refusing the store must leave the borrowed repaint intact.
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 4));
        assert!(c.cache.is_empty());
        let pixels = c.surfaces[&1].data.as_ptr();
        {
            let mut views = c.drain_output_views();
            let update = views.next().unwrap();
            assert_eq!(update.region, rect(0, 0, 64, 32));
            assert_eq!(update.stride, 64 * 4);
            assert!(matches!(update.data, Cow::Borrowed(_)));
            assert_eq!(update.data.as_ptr(), pixels);
            assert_eq!(update.data.len(), 64 * 32 * 4);
            assert!(update.data.iter().all(|&v| v == 0x42));
            assert!(views.next().is_none());
        }
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - size_of::<DirtyRegion>());
        assert!(c.drain_output().is_empty());
    }

    // oracle: mutant treating the cropped row width as the surface stride.
    // The translated output contains only source columns 1 and 2 on rows 1 and 2.
    #[test]
    fn a_clipped_subrectangle_keeps_the_surface_stride_but_no_final_padding() {
        let mut c = Compositor::default();
        c.reset(5, 4);
        c.create_surface(1, 5, 4, PixelFormat::XRgb);
        c.map_surface(1, 2, 1);
        c.end_frame();
        let _ = c.drain_output();
        let data: Vec<_> = (1..=12).flat_map(|pixel| [pixel; 4]).collect();
        c.apply_bitmap(1, &rect(1, 1, 5, 4), &data);
        assert!(c.drain_output_views().next().is_none());
        c.end_frame();
        let update = c.drain_output_views().next().unwrap();
        assert_eq!(update.region, rect(3, 2, 5, 4));
        assert_eq!(update.stride, 20);
        assert_eq!(update.data.len(), 28);
        assert_eq!(&update.data[..8], &data[..8]);
        assert_eq!(&update.data[20..], &data[16..24]);
    }

    // oracle: mutant using the translated right edge or the surface width as the packed row length.
    #[test]
    fn a_translated_snapshot_packs_adjacent_rows_before_the_next_write() {
        let mut c = Compositor::default();
        c.reset(10, 6);
        c.create_surface(1, 7, 5, PixelFormat::XRgb);
        c.map_surface(1, 1, 2);
        c.end_frame();
        let _ = c.drain_output();

        let data = [[1; 4], [2; 4], [3; 4], [4; 4], [5; 4], [6; 4]];
        let region = rect(1, 1, 4, 3);
        c.apply_bitmap(1, &region, data.as_flattened());
        c.end_frame();
        c.apply_bitmap(1, &region, &[9; 24]);

        let mut views = c.drain_output_views();
        let snapshot = views.next().unwrap();
        assert_eq!(snapshot.region, rect(2, 3, 5, 5));
        assert_eq!(snapshot.stride, 12);
        assert!(matches!(snapshot.data, Cow::Owned(_)));
        assert_eq!(snapshot.data.as_ref(), data.as_flattened());
        assert!(views.next().is_none());
    }

    // oracle: spec MS-RDPEGFX §3.3.5.12 (each EndFrame copies the updated mapped surfaces to the output).
    // oracle: mutant reading frame one from frame two's modified or remapped canvas.
    #[test]
    fn an_unfinished_frame_cannot_change_committed_pixels_or_their_mapping() {
        let mut c = Compositor::default();
        c.reset(8, 4);
        c.create_surface(1, 4, 4, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.apply_bitmap(1, &rect(0, 0, 4, 4), &[1; 64]);
        c.end_frame();
        c.apply_bitmap(1, &rect(0, 0, 4, 4), &[2; 64]);
        c.end_frame();
        c.map_surface(1, 4, 0);
        c.apply_bitmap(1, &rect(0, 0, 4, 4), &[3; 64]);
        {
            let mut views = c.drain_output_views();
            for expected in [1, 2] {
                let view = views.next().unwrap();
                assert_eq!(view.region, rect(0, 0, 4, 4));
                assert_eq!(view.data.as_ref(), [expected; 64]);
            }
            assert!(views.next().is_none());
        }
        c.end_frame();
        c.delete_surface(1);
        let third = c.drain_output().pop().unwrap();
        assert_eq!(third.region, rect(4, 0, 8, 4));
        assert_eq!(third.data, [3; 64]);
        assert_eq!(c.allocated_bytes, 0);
    }

    fn one_pixel_output_with_a_hidden_surface() -> Compositor {
        let mut c = Compositor::default();
        c.reset(1, 1);
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.map_surface(2, 0, 0);
        c
    }

    fn check_cached_paint(mut c: Compositor) {
        c.end_frame();
        drop(c.drain_output_views());
        let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes - size_of::<DirtyRegion>();
        assert!(c.reserve_for_surface(1, reserve));
        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[1, 2, 3, 255]);
        c.end_frame();
        c.surface_to_cache(1, 7, 0, &rect(0, 0, 1, 1));
        c.release(reserve);
        c.cache_to_surface(7, 2, &[Point { x: 0, y: 0 }]);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data, [1, 2, 3, 255]);
        assert_eq!(c.allocated_bytes, 12);
    }

    // oracle: mutant retaining unmapped regions until the next drain.
    #[test]
    fn unmapped_regions_do_not_displace_a_later_cached_paint() {
        check_cached_paint(one_pixel_output_with_a_hidden_surface());
    }

    // oracle: mutant charging a mapped but entirely clipped region after EndFrame.
    #[test]
    fn offscreen_regions_do_not_displace_a_later_cached_paint() {
        let mut c = one_pixel_output_with_a_hidden_surface();
        c.map_surface(1, 1, 0);
        check_cached_paint(c);
    }

    // oracle: mutant keeping two ten-byte descriptors when the previous drain needed only eight pixel bytes.
    #[test]
    fn tiny_visible_changes_leave_room_for_a_later_cached_paint() {
        let mut c = Compositor::default();
        c.reset(2, 1);
        c.create_surface(1, 2, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());

        let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes - 2 * size_of::<DirtyRegion>();
        assert!(c.reserve_for_surface(1, reserve));
        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[1, 2, 3, 255]);
        c.apply_bitmap(1, &rect(1, 0, 2, 1), &[4, 5, 6, 255]);
        c.end_frame();
        c.surface_to_cache(1, 7, 0, &rect(0, 0, 1, 1));
        c.release(reserve);
        c.cache_to_surface(7, 1, &[Point { x: 1, y: 0 }]);
        c.end_frame();

        let updates = c.drain_output();
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0].data, [1, 2, 3, 255]);
        assert_eq!(updates[1].data, [4, 5, 6, 255]);
        assert_eq!(updates[2].region, rect(1, 0, 2, 1));
        assert_eq!(updates[2].data, [1, 2, 3, 255]);
        assert_eq!(c.allocated_bytes, 12);
    }

    // oracle: mutant scaling after clipping changes the sampling coordinates.
    // Expand each pixel into a 2 by 2 block, then take the top-left 3 by 3 pixels.
    #[test]
    fn scaled_views_sample_the_translated_surface_before_clipping() {
        let mut c = Compositor::default();
        c.reset(5, 4);
        c.create_surface(1, 2, 2, PixelFormat::XRgb);
        let [a, b, c1, d] = [[1, 2, 3, 255], [4, 5, 6, 255], [7, 8, 9, 255], [10, 11, 12, 255]];
        c.apply_bitmap(1, &rect(0, 0, 2, 2), [a, b, c1, d].as_flattened());
        c.end_frame();
        c.map_surface_scaled(1, 2, 1, 4, 4);
        c.end_frame();

        let mut views = c.drain_output_views();
        let view = views.next().unwrap();
        assert_eq!(view.region, rect(2, 1, 5, 4));
        assert_eq!(view.stride, 12);
        assert_eq!(view.data.as_ref(), [a, a, b, a, a, b, c1, c1, d].as_flattened());
        assert!(views.next().is_none());
    }

    fn assert_committed_pixels_survive(mutate: impl FnOnce(&mut Compositor)) {
        let mut c = Compositor::default();
        c.reset(3, 1);
        c.create_surface(1, 3, 1, PixelFormat::XRgb);
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.surface_to_cache(2, 7, 0, &rect(0, 0, 1, 1));
        c.map_surface(1, 0, 0);
        c.apply_bitmap(1, &rect(0, 0, 3, 1), &[1, 2, 3, 255].repeat(3));
        c.end_frame();
        mutate(&mut c);
        let mut views = c.drain_output_views();
        let view = views.next().unwrap();
        assert_eq!(view.region, rect(0, 0, 3, 1));
        assert_eq!(view.data.as_ref(), [1, 2, 3, 255].repeat(3));
        assert!(views.next().is_none());
    }

    // oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
    #[test]
    fn a_solid_fill_preserves_the_completed_frame() {
        assert_committed_pixels_survive(|c| {
            c.solid_fill(
                1,
                &Color {
                    b: 9,
                    g: 8,
                    r: 7,
                    xa: 0,
                },
                &[rect(0, 0, 1, 1)],
            )
        });
    }

    // oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
    #[test]
    fn a_surface_copy_preserves_the_completed_frame() {
        assert_committed_pixels_survive(|c| c.surface_to_surface(2, 1, &rect(0, 0, 1, 1), &[Point { x: 0, y: 0 }]));
    }

    // oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
    #[test]
    fn a_cache_paste_preserves_the_completed_frame() {
        assert_committed_pixels_survive(|c| c.cache_to_surface(7, 1, &[Point { x: 0, y: 0 }]));
    }

    // oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
    #[test]
    fn an_alpha_update_preserves_the_completed_frame() {
        assert_committed_pixels_survive(|c| {
            c.apply_alpha(1, &rect(0, 0, 1, 1), &[0x4C, 0x41, 0, 0, 128]).unwrap();
        });
    }

    // oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
    #[test]
    fn a_window_remap_preserves_the_completed_frame() {
        assert_committed_pixels_survive(|c| c.map_surface_to_window(1, 7, (1, 1), (1, 1)));
    }

    // oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
    #[test]
    fn a_surface_replacement_preserves_the_completed_frame() {
        assert_committed_pixels_survive(|c| c.create_surface(1, 1, 1, PixelFormat::XRgb));
    }

    // oracle: mutant accepting damage from a deleted surface when the replacement has none.
    #[test]
    fn a_refused_mapping_cannot_inherit_damage_from_the_deleted_surface() {
        let mut c = Compositor::default();
        c.reset(4, 2);
        c.create_surface(1, 4, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.delete_surface(1);
        c.create_surface(1, 2, 2, PixelFormat::XRgb);
        // The pending 4x1 row is the only descriptor that fits.
        assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - c.allocated_bytes));
        c.map_surface(1, 0, 0);
        c.end_frame();
        assert!(c.drain_output_views().next().is_none());
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - size_of::<DirtyRegion>());
    }

    // oracle: mutant projecting an old 16-byte row through the new eight-byte stride.
    #[test]
    fn recycled_surface_id_does_not_reuse_a_wider_pending_row() {
        let mut c = Compositor::default();
        c.reset(4, 2);
        c.create_surface(1, 4, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.delete_surface(1);
        c.create_surface(1, 2, 2, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.apply_bitmap(1, &rect(0, 0, 2, 2), &[7; 16]);
        c.end_frame();
        {
            let mut views = c.drain_output_views();
            let update = views.next().unwrap();
            assert_eq!(update.region, rect(0, 0, 2, 2));
            assert_eq!(update.stride, 8);
            assert_eq!(update.data.as_ref(), &[7; 16]);
            assert!(views.next().is_none());
        }
        assert_eq!(c.allocated_bytes, 16);
    }

    // oracle: mutant treating a covering rectangle from a deleted surface as a duplicate.
    #[test]
    fn a_covering_row_on_the_deleted_canvas_cannot_hide_the_next_mapping() {
        let mut c = Compositor::default();
        c.reset(4, 1);
        c.create_surface(1, 4, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.map_surface(1, 2, 0);
        c.end_frame();
        let first = c.drain_output();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].region, rect(2, 0, 3, 1));

        // The next frame starts at index zero even though this surface
        // had to ignore an earlier row in the first one.
        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[9; 4]);
        c.end_frame();
        let next = c.drain_output();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].data, [9; 4]);
        assert_eq!(c.allocated_bytes, 4);
    }

    // oracle: mutant retaining an old paint or discarding its neighbor when the ID is replaced.
    #[test]
    fn replacing_a_surface_keeps_sibling_paints_in_order() {
        let mut c = Compositor::default();
        c.reset(4, 2);
        c.create_surface(1, 4, 2, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.map_surface(2, 3, 1);
        c.create_surface(1, 2, 1, PixelFormat::XRgb);
        c.map_surface(1, 1, 0);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].region, rect(3, 1, 4, 2));
        assert_eq!(updates[1].region, rect(1, 0, 3, 1));
        assert_eq!(c.allocated_bytes, 12);
    }

    // oracle: mutant retaining an optional unpaid descriptor beside a committed window.
    #[test]
    fn a_window_snapshot_can_leave_too_little_space_for_a_desktop_view() {
        let mut c = Compositor::default();
        c.reset(6, 1);
        c.create_surface(1, 6, 1, PixelFormat::XRgb);
        c.create_surface(2, 2, 2, PixelFormat::XRgb);
        let resident = MAX_COMPOSITOR_BYTES - 2 * size_of::<DirtyRegion>();
        assert!(c.reserve_for_surface(1, resident - c.allocated_bytes));
        c.map_surface(1, 0, 0);
        c.map_surface_to_window(2, 7, (2, 2), (2, 2));
        c.end_frame();
        assert!(c.drain_output_views().next().is_none());
        assert_eq!(c.allocated_bytes, resident + 16);
        assert_eq!(c.drain_window_updates().len(), 1);
        assert_eq!(c.allocated_bytes, resident);
    }

    // oracle: mutant allowing a post-commit cache allocation to displace an owned repaint.
    #[test]
    fn later_cache_writes_cannot_displace_a_committed_frame() {
        let mut c = Compositor::default();
        c.reset(8, 8);
        c.create_surface(1, 8, 8, PixelFormat::XRgb);
        // Enough room for the snapshot and a later one-pixel change, but not a 4x4 tile.
        let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes - 8 * 8 * 4 - size_of::<DirtyRegion>();
        assert!(c.reserve_for_surface(1, reserve));
        c.map_surface(1, 0, 0);
        c.apply_bitmap(1, &rect(0, 0, 8, 8), &[1; 8 * 8 * 4]);
        c.end_frame();
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 4));
        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[2; 4]);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].data, [1; 8 * 8 * 4]);
        assert_eq!(updates[1].data, [2; 4]);
        assert!(c.cache.is_empty());
        assert_eq!(c.allocated_bytes, reserve + 8 * 8 * 4);
    }

    const MIXED_RESIDENT: usize = MAX_COMPOSITOR_BYTES - 28;

    fn mixed_snapshot(map: impl FnOnce(&mut Compositor)) -> Compositor {
        let mut c = Compositor::default();
        c.reset(2, 2);
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.create_surface(2, 2, 2, PixelFormat::XRgb);
        // Either sixteen-byte snapshot fits after retiring both descriptors.
        assert!(c.reserve_for_surface(1, MIXED_RESIDENT - c.allocated_bytes));
        map(&mut c);
        c.end_frame();
        c
    }

    fn desktop_first() -> Compositor {
        mixed_snapshot(|c| {
            c.map_surface_scaled(1, 0, 0, 2, 2);
            c.map_surface_to_window(2, 7, (2, 2), (2, 2));
        })
    }

    fn window_first() -> Compositor {
        mixed_snapshot(|c| {
            c.map_surface_to_window(2, 7, (2, 2), (2, 2));
            c.map_surface_scaled(1, 0, 0, 2, 2);
        })
    }

    // oracle: mutant admitting every window before considering scaled desktop views.
    #[test]
    fn desktop_view_reserves_space_before_a_later_window() {
        let mut c = desktop_first();
        assert_eq!(
            c.drain_output_views().map(|view| view.data.len()).collect::<Vec<_>>(),
            [16]
        );
        assert!(c.drain_window_updates().is_empty());
        assert_eq!(c.allocated_bytes, MIXED_RESIDENT);
    }

    // oracle: mutant admitting every window before considering owned desktop updates.
    #[test]
    fn owned_desktop_reserves_space_before_a_later_window() {
        let mut c = desktop_first();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data.len(), 16);
        assert!(c.drain_window_updates().is_empty());
        assert_eq!(c.allocated_bytes, MIXED_RESIDENT);
    }

    // oracle: mutant preferring scaled desktop views to an earlier window.
    #[test]
    fn earlier_window_leaves_no_room_for_a_desktop_view() {
        let mut c = window_first();
        assert!(c.drain_output_views().next().is_none());
        assert_eq!(c.drain_window_updates().len(), 1);
        assert_eq!(c.allocated_bytes, MIXED_RESIDENT);
    }

    // oracle: mutant preferring owned desktop updates to an earlier window.
    #[test]
    fn earlier_window_leaves_no_room_for_an_owned_desktop_update() {
        let mut c = window_first();
        assert!(c.drain_output().is_empty());
        assert_eq!(c.drain_window_updates().len(), 1);
        assert_eq!(c.allocated_bytes, MIXED_RESIDENT);
    }

    // oracle: mutant reserving only the descriptors when the full repaint does not fit.
    #[test]
    fn partial_snapshot_admission_survives_a_cache_store_and_a_write() {
        let mut c = Compositor::default();
        c.reset(16, 1);
        c.create_surface(1, 16, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        // Admit 32 bytes, skip 20. A 16-byte tile would fit alongside
        // two descriptors but must not displace the first 32-byte strip.
        let resident = MAX_COMPOSITOR_BYTES - 44;
        assert!(c.reserve_for_surface(1, resident - c.allocated_bytes));
        c.apply_bitmap(1, &rect(0, 0, 8, 1), &[1; 32]);
        c.apply_bitmap(1, &rect(10, 0, 15, 1), &[2; 20]);
        c.end_frame();
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 1));
        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[3; 4]);
        c.end_frame();

        let updates = c.drain_output();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].region, rect(0, 0, 8, 1));
        assert_eq!(updates[0].data, [1; 32]);
        assert_eq!(updates[1].data, [3; 4]);
        assert!(c.cache.is_empty());
        assert_eq!(c.allocated_bytes, resident);
    }

    // With 44 bytes available at EndFrame, only the second strip fits as a copy.
    // Evicting the cache tile returns four bytes per pixel before the next command.
    fn after_tile_eviction(width: u16) -> Compositor {
        let mut c = Compositor::default();
        c.reset(24, 1);
        c.create_surface(1, 24, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        c.surface_to_cache(1, 7, 123, &rect(0, 0, width, 1));
        assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - 44 - c.allocated_bytes));
        c.apply_bitmap(1, &rect(0, 0, 12, 1), &[1; 48]);
        c.apply_bitmap(1, &rect(14, 0, 22, 1), &[2; 32]);
        c.end_frame();
        c.evict_cache_entry(7);
        c
    }

    // oracle: mutant an earlier skipped strip takes the space reserved for a later one.
    #[test]
    fn partial_snapshot_admission_cannot_change_after_cache_eviction() {
        // 60 bytes can hold either strip, but cannot hold both.
        let mut c = after_tile_eviction(4);
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].region, rect(14, 0, 22, 1));
        assert_eq!(updates[0].data, [2; 32]);
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 60);
    }

    // oracle: mutant a cache eviction frees enough bytes for both strips, but the earlier one never gets copied.
    #[test]
    fn freed_cache_space_preserves_a_borrowed_strip_before_the_next_write() {
        // 92 bytes can hold both copies and the pending descriptor.
        let mut c = after_tile_eviction(12);
        let first = rect(0, 0, 12, 1);
        c.apply_bitmap(1, &first, &[3; 48]);
        let updates = c.drain_output();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].region, first);
        assert_eq!(updates[0].data, [1; 48]);
        assert_eq!(updates[1].region, rect(14, 0, 22, 1));
        assert_eq!(updates[1].data, [2; 32]);
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 92 + size_of::<DirtyRegion>());
    }

    // oracle: mutant recovering a strip prevents the next write from recording damage.
    #[test]
    fn recovering_a_strip_cannot_displace_the_next_frame() {
        // 80 bytes can hold both strips, but no further descriptor.
        let mut c = after_tile_eviction(9);
        let first = rect(0, 0, 12, 1);
        c.apply_bitmap(1, &first, &[3; 48]);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].region, rect(14, 0, 22, 1));
        assert_eq!(updates[0].data, [2; 32]);
        assert_eq!(updates[1].region, first);
        assert_eq!(updates[1].data, [3; 48]);
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 80);
    }

    // oracle: mutant releasing space after reclamation lets a second optional snapshot trigger another queue scan.
    #[test]
    fn optional_snapshots_can_be_reclaimed_only_once_between_drains() {
        let mut c = after_tile_eviction(12);
        let strip = rect(0, 0, 12, 1);
        c.apply_bitmap(1, &strip, &[3; 48]);
        assert_eq!(c.optional_bytes, 48);

        // Reserving 16 bytes reclaims the first copy and leaves 44 bytes for the next 48-byte strip.
        assert!(c.reserve_for_surface(1, 16));
        c.end_frame();
        c.release_reservation(16);
        c.apply_bitmap(1, &strip, &[4; 48]);
        assert_eq!(c.optional_bytes, 0);
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data, [2; 32]);

        // The same 44-byte limit in a fresh queue allows recovery again.
        assert!(c.reserve_for_surface(1, 48));
        c.end_frame();
        c.release_reservation(48);
        c.apply_bitmap(1, &strip, &[5; 48]);
        assert_eq!(c.optional_bytes, 48);
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data, [4; 48]);
    }

    // oracle: mutant releasing a recovered copy for a cache allocation that cannot fit even after reclamation.
    #[test]
    fn refusing_an_oversized_tile_preserves_recovered_pixels() {
        let mut c = after_tile_eviction(12);
        c.apply_bitmap(1, &rect(0, 0, 12, 1), &[3; 48]);
        c.surface_to_cache(1, 8, 123, &rect(0, 0, 24, 1));
        assert!(c.cache.is_empty());
        let mut views = c.drain_output_views();
        assert_eq!(views.next().unwrap().data.as_ref(), [1; 48]);
        assert_eq!(views.next().unwrap().data.as_ref(), [2; 32]);
        assert!(views.next().is_none());
        drop(views);
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 92 + size_of::<DirtyRegion>());
    }

    // oracle: mutant letting borrowed rows exhaust the work limit before an admitted final pixel.
    #[test]
    fn extra_row_views_leave_work_for_a_later_admitted_repaint() {
        let mut c = Compositor::default();
        c.reset(513, 512);
        c.create_surface(1, 513, 512, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        let resident = MAX_COMPOSITOR_BYTES - 4096;
        assert!(c.reserve_for_surface(1, resident - c.allocated_bytes));
        // A complete set of overlapping 1 MiB views would use the entire
        // work allowance. Only the final pixel fits as a snapshot.
        for _ in 0..128 {
            c.record_dirty(1, 0, 0, 512, 512);
            c.record_dirty(1, 1, 0, 512, 512);
        }
        c.record_dirty(1, 0, 0, 1, 1);
        c.end_frame();
        {
            let mut views = c.drain_output_views();
            for _ in 0..255 {
                assert_eq!(views.next().unwrap().region.bottom, 512);
            }
            assert_eq!(views.next().unwrap().region, rect(0, 0, 1, 1));
            assert!(views.next().is_none());
        }
        assert_eq!(c.allocated_bytes, resident);
    }

    // oracle: mutant snapshotting when len == free discards both completed repaints.
    #[test]
    fn a_cache_tile_that_exactly_fits_keeps_completed_rows() {
        let mut c = Compositor::default();
        c.reset(16, 1);
        c.create_surface(1, 16, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        // Leave room for two descriptors and a one-pixel tile, but neither 28-byte copy.
        let resident = MAX_COMPOSITOR_BYTES - 2 * size_of::<DirtyRegion>() - 4;
        assert!(c.reserve_for_surface(1, resident - c.allocated_bytes));
        let left = rect(0, 0, 7, 1);
        let right = rect(9, 0, 16, 1);
        c.apply_bitmap(1, &left, &[5; 28]);
        c.apply_bitmap(1, &right, &[6; 28]);
        c.end_frame();
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 1, 1));

        assert_eq!(c.cache_entries().first().unwrap().data, [5, 5, 5, 255]);
        let updates: Vec<_> = c.drain_output_views().collect();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].region, left);
        assert_eq!(updates[0].data.as_ref(), [5; 28]);
        assert_eq!(updates[1].region, right);
        assert_eq!(updates[1].data.as_ref(), [6; 28]);
        assert_eq!(c.allocated_bytes, resident + 4);
    }

    // Both views fit in 28 bytes, but only the last pixel can be copied.
    fn frame_with_only_the_last_pixel_admitted_for_copy() -> Compositor {
        let mut c = Compositor::default();
        c.reset(16, 1);
        c.create_surface(1, 16, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        let resident = MAX_COMPOSITOR_BYTES - 28;
        assert!(c.reserve_for_surface(1, resident - c.allocated_bytes));
        c.apply_bitmap(1, &rect(0, 0, 12, 1), &[5; 48]);
        c.apply_bitmap(1, &rect(15, 0, 16, 1), &[6; 4]);
        c.end_frame();
        c
    }

    // oracle: mutant refusing a cache store to keep an optional unscaled descriptor.
    #[test]
    fn extra_row_views_yield_to_a_cache_store_that_previously_fit() {
        let mut c = frame_with_only_the_last_pixel_admitted_for_copy();
        // The 16-byte tile fits beside the admitted four-byte snapshot,
        // but cannot coexist with two ten-byte descriptors.
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 1));
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].data, [6; 4]);
        assert_eq!(c.cache_entries().first().unwrap().data, [5, 5, 5, 255].repeat(4));
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 28 + 16);
    }

    // oracle: mutant reclaiming descriptors only if the copy leaves spare bytes.
    #[test]
    fn a_cache_tile_can_use_the_last_byte_recovered_by_copying() {
        let mut c = frame_with_only_the_last_pixel_admitted_for_copy();
        // The four-byte copy and this 24-byte tile fit exactly.
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 6, 1));
        assert_eq!(c.cache_entries().first().unwrap().data, [5, 5, 5, 255].repeat(6));
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES);
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].region, rect(15, 0, 16, 1));
        assert_eq!(updates[0].data, [6; 4]);
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 4);
    }

    // oracle: mutant discarding a view even when doing so cannot save the cache store.
    #[test]
    fn an_unaffordable_cache_tile_keeps_both_completed_repaints() {
        let mut c = frame_with_only_the_last_pixel_admitted_for_copy();
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 7, 1));
        assert!(c.cache_entries().is_empty());
        let updates: Vec<_> = c.drain_output_views().collect();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].data.as_ref(), [5; 48]);
        assert_eq!(updates[1].data.as_ref(), [6; 4]);
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 28);
    }

    // The second surface starts after another surface's first descriptor.
    fn two_surfaces_with_the_first_mapped() -> Compositor {
        let mut c = Compositor::default();
        c.reset(2, 1);
        c.create_surface(1, 1, 1, PixelFormat::XRgb);
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c
    }

    // oracle: mutant keeping an unmapped paint's old index when it becomes visible in a new frame.
    #[test]
    fn a_previously_unmapped_surface_can_lead_the_next_desktop_frame() {
        let mut c = two_surfaces_with_the_first_mapped();
        c.apply_bitmap(2, &rect(0, 0, 1, 1), &[1, 2, 3, 255]);
        c.end_frame();
        drop(c.drain_output_views());

        c.map_surface(2, 1, 0);
        c.end_frame();
        let updates: Vec<_> = c.drain_output_views().collect();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].region, rect(1, 0, 2, 1));
        assert_eq!(updates[0].data.as_ref(), [1, 2, 3, 255]);
    }

    // oracle: mutant retaining a clipped surface's index until its first successful projection.
    #[test]
    fn a_previously_clipped_surface_can_lead_the_next_desktop_frame() {
        let mut c = two_surfaces_with_the_first_mapped();
        c.map_surface(2, 2, 0);
        c.end_frame();
        drop(c.drain_output_views());

        c.map_surface(2, 1, 0);
        c.end_frame();
        let updates = c.drain_output();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].region, rect(1, 0, 2, 1));
    }

    // oracle: mutant updating the first descriptor index only for desktop mappings.
    #[test]
    fn a_remoteapp_window_can_lead_the_next_frame_after_a_desktop_paint() {
        let mut c = two_surfaces_with_the_first_mapped();
        c.map_surface_to_window(2, 7, (1, 1), (1, 1));
        c.end_frame();
        drop(c.drain_output_views());
        assert_eq!(c.drain_window_updates().len(), 1);

        c.apply_bitmap(2, &rect(0, 0, 1, 1), &[4, 5, 6, 255]);
        c.end_frame();
        let updates = c.drain_window_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].window_id, 7);
        assert_eq!(updates[0].data, [4, 5, 6, 255]);
    }

    fn partially_visible_desktop(visible: bool) -> Compositor {
        let mut c = Compositor::default();
        c.reset(8, 4);
        c.create_surface(1, 2, 1, PixelFormat::XRgb);
        c.create_surface(2, 3, 2, PixelFormat::XRgb);
        c.map_surface(1, 8, 0);
        c.end_frame();
        drop(c.drain_output_views());
        for _ in 0..16 {
            c.record_dirty(1, 0, 0, 1, 1);
            c.record_dirty(1, 1, 0, 1, 1);
        }
        if visible {
            c.map_surface(2, 2, 1);
        }
        c
    }

    // oracle: mutant keeping the descriptor allocation after every region was clipped.
    #[test]
    fn end_frame_releases_storage_for_a_fully_clipped_frame() {
        let mut c = partially_visible_desktop(false);
        assert_eq!(c.frame.len(), 32);
        c.end_frame();
        assert_eq!(c.committed.capacity(), 0);
        assert_eq!(c.allocated_bytes, 32);
        assert!(c.drain_output_views().next().is_none());
    }

    // oracle: mutant freeing only a completely empty descriptor list.
    #[test]
    fn end_frame_keeps_only_paid_storage_for_a_partly_clipped_frame() {
        let mut c = partially_visible_desktop(true);
        assert_eq!(c.frame.len(), 33);
        c.end_frame();
        assert_eq!(c.allocated_bytes, 32 + 24);
        assert!(c.committed.capacity() * size_of::<DirtyRegion>() <= 24);
        {
            let mut views = c.drain_output_views();
            let visible = views.next().unwrap();
            assert_eq!(visible.region, rect(2, 1, 5, 3));
            assert!(matches!(visible.data, Cow::Borrowed(_)));
            assert!(views.next().is_none());
        }
        assert_eq!(c.allocated_bytes, 32);
    }

    // oracle: mutant counting the descriptor and snapshot reservations twice.
    #[test]
    fn descriptor_and_snapshot_bytes_share_one_reservation() {
        let mut c = Compositor::default();
        c.reset(7, 1);
        c.create_surface(1, 7, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());

        // Two disjoint three-pixel strips reserve 24 bytes in total. The
        // descriptors live in that same space until the next mutation.
        c.frame.reserve_exact(4);
        c.apply_bitmap(1, &rect(0, 0, 3, 1), &[1; 12]);
        c.apply_bitmap(1, &rect(4, 0, 7, 1), &[2; 12]);
        assert!(c.frame.capacity() * size_of::<DirtyRegion>() > 24);
        c.end_frame();
        assert_eq!(c.allocated_bytes, 28 + 24);
        assert_eq!(c.committed.len(), 2);
        assert!(c.committed.capacity() * size_of::<DirtyRegion>() <= 24);
        {
            let mut updates = c.drain_output_views();
            for color in [1, 2] {
                let update = updates.next().unwrap();
                assert!(matches!(update.data, Cow::Borrowed(_)));
                assert_eq!(update.data.as_ref(), [color; 12]);
            }
            assert!(updates.next().is_none());
        }
        assert_eq!(c.allocated_bytes, 28);
    }

    // oracle: mutant keep committed desktop rows or throw away the dirty regions in an unfinished frame.
    #[test]
    fn reset_keeps_pending_surface_drawing_and_releases_committed_desktop_storage() {
        let mut c = partially_visible_desktop(true);
        let pending = c.allocated_bytes;
        c.reset(5, 4);
        assert_eq!(c.allocated_bytes, pending);
        c.end_frame();
        assert_eq!(c.committed.len(), 1);
        c.reset(4, 4);
        assert_eq!(c.committed.capacity(), 0);
        assert_eq!(c.snapshot_bytes, 0);
        // Only the two surfaces (2 by 1 and 3 by 2) remain.
        assert_eq!(c.allocated_bytes, 32);
    }

    // oracle: mutant keep owned desktop snapshots beyond reset or release a queued RemoteApp update.
    #[test]
    fn reset_discards_the_desktop_snapshot_but_keeps_the_window() {
        let mut c = partially_visible_desktop(true);
        c.end_frame();
        c.map_surface_to_window(2, 7, (3, 2), (3, 2));
        c.end_frame();
        assert_eq!(c.ready.len(), 1);
        assert_eq!(c.ready_windows.len(), 1);
        c.reset(5, 4);
        assert_eq!(c.ready.capacity(), 0);
        assert_eq!(c.allocated_bytes, 32 + 24);
        let windows = c.drain_window_updates();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_id, 7);
        assert_eq!(windows[0].data.len(), 24);
        assert_eq!(c.allocated_bytes, 32);
    }

    // oracle: mutant releasing a discarded frame's descriptors or snapshots from surviving cache bytes.
    #[test]
    fn draining_after_a_reset_preserves_the_retained_cache_charge() {
        let mut c = Compositor::default();
        c.reset(4, 4);
        c.create_surface(1, 4, 4, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 4));
        c.end_frame();

        c.reset(2, 2);
        assert_eq!(c.drain_output_views().count(), 0);
        assert_eq!(c.cache[&7].data.len(), 64);
        assert_eq!(c.allocated_bytes, 128);
        c.evict_cache_entry(7);
        assert_eq!(c.allocated_bytes, 64);
        c.delete_surface(1);
        assert_eq!(c.allocated_bytes, 0);
    }

    // oracle: mutant snapshotting a borrow-only repaint on an empty EndFrame.
    #[test]
    fn an_empty_frame_preserves_a_repaint_that_only_fits_as_borrowed_rows() {
        let mut c = Compositor::default();
        c.reset(4, 4);
        c.create_surface(1, 4, 4, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        // Leave room for a descriptor but no copy of the 64-byte surface.
        let resident = MAX_COMPOSITOR_BYTES - size_of::<DirtyRegion>();
        assert!(c.reserve_for_surface(1, resident - c.allocated_bytes));
        c.apply_bitmap(1, &rect(0, 0, 4, 4), &[7; 64]);
        c.end_frame();
        c.end_frame();

        {
            let mut views = c.drain_output_views();
            let view = views.next().unwrap();
            assert_eq!(view.region, rect(0, 0, 4, 4));
            assert!(matches!(view.data, Cow::Borrowed(_)));
            assert_eq!(view.data.as_ref(), [7; 64]);
            assert!(views.next().is_none());
        }
        assert_eq!(c.allocated_bytes, resident);
    }

    // oracle: mutant forcing a desktop copy because a sibling needs scaling or a window drain.
    #[test]
    fn a_mixed_frame_borrows_only_the_unscaled_output_in_paint_order() {
        let mut c = Compositor::default();
        c.reset(8, 8);
        c.create_surface(1, 8, 8, PixelFormat::XRgb);
        c.create_surface(2, 1, 1, PixelFormat::XRgb);
        c.create_surface(3, 1, 1, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.map_surface_scaled(2, 1, 1, 2, 2);
        c.map_surface_to_window(3, 42, (1, 1), (1, 1));
        c.apply_bitmap(1, &rect(3, 3, 4, 4), &[7; 4]);
        let held = c.allocated_bytes;
        assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - held - 20));
        c.end_frame();
        {
            let mut views = c.drain_output_views();
            let desktop = views.next().unwrap();
            assert_eq!(desktop.region, rect(0, 0, 8, 8));
            assert!(matches!(desktop.data, Cow::Borrowed(_)));
            let scaled = views.next().unwrap();
            assert_eq!(scaled.region, rect(1, 1, 3, 3));
            assert!(matches!(scaled.data, Cow::Owned(_)));
            assert_eq!(scaled.stride, 8);
            assert_eq!(scaled.data.len(), 16);
            let last = views.next().unwrap();
            assert_eq!(last.region, rect(3, 3, 4, 4));
            assert_eq!(last.data.as_ref(), [7; 4]);
            assert!(matches!(last.data, Cow::Borrowed(_)));
            assert!(views.next().is_none());
        }
        let windows = c.drain_window_updates();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_id, 42);
    }

    // oracle: mutant releasing only one descriptor before each window snapshot.
    #[test]
    fn retiring_window_descriptors_can_pay_for_the_first_snapshot() {
        let mut c = Compositor::default();
        c.create_surface(1, 8, 9, PixelFormat::XRgb);
        c.map_surface_to_window(1, 7, (8, 9), (8, 9));
        c.end_frame();
        drop(c.drain_window_updates());

        c.record_dirty(1, 0, 0, 8, 8);
        for index in 0..63 {
            c.record_dirty(1, (index % 2) * 7, 8, 1, 1);
        }
        assert_eq!(c.frame.len(), 64);
        // Together the retiring descriptors cover 256 + 63 * 4 bytes.
        assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - c.allocated_bytes));
        let resident = MAX_COMPOSITOR_BYTES - 64 * size_of::<DirtyRegion>();
        c.end_frame();
        let windows = c.drain_window_updates();
        assert_eq!(windows.len(), 64);
        assert_eq!(windows[0].data.len(), 256);
        assert_eq!(c.allocated_bytes, resident);
    }

    // oracle: mutant using the whole memory budget for each scaled view or
    // returning an earlier snapshot's charge before computing available space.
    #[test]
    fn scaled_views_share_the_allocation_budget_with_live_snapshots() {
        let mut c = Compositor::default();
        c.reset(6, 4);
        c.create_surface(1, 3, 2, PixelFormat::XRgb);
        c.map_surface_scaled(1, 0, 0, 6, 4);
        c.end_frame();
        c.snapshot_committed();
        // Leave exactly one scaled column (2 x 4 pixels) alongside the
        // full 6 x 4 snapshot. Both dirty descriptors fit in that space.
        assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - c.allocated_bytes - 32));
        c.record_dirty(1, 0, 0, 1, 2);
        c.record_dirty(1, 2, 0, 1, 2);
        assert_eq!(c.frame.len(), 2);
        c.end_frame();
        {
            let views: Vec<_> = c.drain_output_views().collect();
            assert_eq!(views.len(), 2);
            assert_eq!(views[0].region, rect(0, 0, 6, 4));
            assert_eq!(views[1].region, rect(0, 0, 2, 4));
            assert_eq!(views[0].data.len() + views[1].data.len(), 96 + 32);
        }
        assert_eq!(c.allocated_bytes, MAX_COMPOSITOR_BYTES - 96 - 32);
    }

    // oracle: mutant failing to debit the earlier snapshot or each overlapping view.
    #[test]
    fn overlapping_views_and_snapshots_share_one_output_work_limit() {
        let mut c = Compositor::default();
        // Each region covers one MiB. Alternate columns to avoid containment.
        c.reset(513, 512);
        c.create_surface(1, 513, 512, PixelFormat::XRgb);
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        c.record_dirty(1, 0, 0, 512, 512);
        c.end_frame();
        c.snapshot_committed();
        for _ in 0..130 {
            c.record_dirty(1, 0, 0, 512, 512);
            c.record_dirty(1, 1, 0, 512, 512);
        }
        c.end_frame();
        let mut views = c.drain_output_views();
        assert!(matches!(views.next().unwrap().data, Cow::Owned(_)));
        assert_eq!(views.count(), 255);
    }

    // oracle: mutant discarding the earlier snapshot or retaining a partially drained frame.
    #[test]
    fn mixed_snapshots_and_views_drain_once_in_wire_order() {
        let mut c = Compositor::default();
        c.reset(8, 4);
        c.create_surface(1, 4, 4, PixelFormat::XRgb);
        c.map_surface_scaled(1, 0, 0, 8, 4);
        c.end_frame();
        c.map_surface(1, 2, 0);
        c.end_frame();
        {
            let mut views = c.drain_output_views();
            let first = views.next().unwrap();
            assert_eq!(first.region, rect(0, 0, 8, 4));
            assert_eq!(first.stride, 32);
            assert!(matches!(first.data, Cow::Owned(_)));
            let second = views.next().unwrap();
            assert_eq!(second.region, rect(2, 0, 6, 4));
            assert!(matches!(second.data, Cow::Borrowed(_)));
            assert!(views.next().is_none());
        }
        c.map_surface(1, 0, 0);
        c.end_frame();
        drop(c.drain_output_views());
        assert!(c.drain_output_views().next().is_none());
        assert_eq!(c.allocated_bytes, 4 * 4 * 4);
    }

    /// Draining hands the pixels to the consumer, so the queue's charge returns to
    /// the budget rather than ratcheting it upward frame after frame.
    #[test]
    fn draining_releases_the_queue_charge() {
        let mut c = Compositor::default();
        c.reset(1920, 1080);
        c.create_surface(1, 512, 512, PixelFormat::XRgb);
        let surface_only = c.allocated_bytes;

        c.map_surface(1, 0, 0);
        c.end_frame();
        assert!(c.allocated_bytes > surface_only, "the queued delta must be charged");

        let _ = c.drain_output();
        assert_eq!(
            c.allocated_bytes, surface_only,
            "draining must return the delta's bytes to the budget"
        );
    }

    /// A payload may carry `EndFrame` and `ResetGraphics` together, since `process`
    /// handles every PDU in it before the consumer can drain. Deltas committed
    /// before the reset were clipped against the previous output, so they must not
    /// survive into the new one.
    #[test]
    fn reset_discards_deltas_committed_before_it() {
        let mut c = Compositor::default();
        c.reset(4096, 4096);
        c.create_surface(1, 2048, 2048, PixelFormat::XRgb);
        c.map_surface(1, 2048, 2048);
        c.end_frame();
        assert!(
            !c.committed.is_empty(),
            "the mapped surface must have committed a delta"
        );

        // Shrinking the output is the case that matters: the queued region sits
        // outside the new bounds entirely.
        c.reset(1920, 1080);
        assert!(c.drain_output().is_empty(), "pre-reset deltas must not be drainable");
        // oracle: mutant a reset that releases the kept surface's charge
        assert_eq!(
            c.allocated_bytes,
            2048 * 2048 * BYTES_PER_PIXEL,
            "only the kept surface stays charged"
        );
    }
}
