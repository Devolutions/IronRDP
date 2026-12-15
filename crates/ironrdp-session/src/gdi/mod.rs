//! Software rendering of MS-RDPEGDI drawing orders.
//!
//! The renderer keeps the caches the orders refer to (bitmaps, color tables, glyphs, glyph
//! fragments, brushes and offscreen bitmaps), sized by [`ClientCacheLimits::DEFAULT`], which is what the connector
//! advertises.
//! It draws into the [`DecodedImage`] or into the current offscreen bitmap.
//!
//! UNTESTED: the advance of vertical text with SO_CHAR_INC_EQUAL_BM_BASE, which uses the glyph
//! height, has no rendering test: [MS-RDPEGDI] 2.2.2.2.1.1.2.13 does not say how far vertical glyphs advance then, and
//! FreeRDP advances horizontally.
//!
//! [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi

mod bitmap;
mod raster;

use ironrdp_core::ReadCursor;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::rdp6::BitmapStreamDecoder;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::orders::{
    AltSecOrder, BITMAP_CACHE_WAITING_LIST_INDEX, Bounds, Brush, CacheBrush, ClientCacheLimits, DeltaPoint,
    DeltaRectangle, DrawingOrder, FastGlyph, FastIndex, Glyph, GlyphIndex, OrderDecoder, PrimaryOrder,
    SCREEN_BITMAP_SURFACE, SaveBitmap, SecondaryOrder,
};
use ironrdp_pdu::rdp::capability_sets::{CODEC_ID_NONE, CODEC_ID_NSCODEC, CodecId};
use ironrdp_pdu::window::WindowingOrder;
use tracing::{trace, warn};

use self::bitmap::{BitmapData, CachedBitmap, Encoding};
use self::raster::{Canvas, FillMode, Paint, Pattern, Rect, Source, Surface};
use crate::image::DecodedImage;
use crate::{SessionError, SessionErrorExt as _, SessionResult};

/// How the session renders drawing orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawingOrdersConfig {
    /// The session color depth: 8, 15, 16, 24 or 32.
    /// Order colors are encoded at this depth.
    pub color_depth: u32,
}

/// What rendering one Orders update produced.
#[derive(Debug, Default)]
pub(crate) struct OrdersOutput {
    /// The part of the framebuffer that changed.
    pub(crate) region: Option<InclusiveRectangle>,
    /// RemoteApp windowing orders found in the update, for the caller to forward.
    pub(crate) windowing_orders: Vec<WindowingOrder>,
}

/// `cacheId` value of a MemBlt or Mem3Blt order whose source is an offscreen bitmap.
const OFFSCREEN_SOURCE: u8 = 0xFF;
/// The number of color tables a client keeps ([MS-RDPEGDI] 3.1.1.1.3: "a color table cache with entries for six
/// palettes is implied when palettized color is being used").
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
const COLOR_TABLE_CACHE_ENTRIES: usize = 6;
/// flAccel flags of the text orders ([MS-RDPEGDI] 2.2.2.2.1.1.2.13 GlyphIndex).
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
const SO_VERTICAL: u8 = 0x04;
const SO_REVERSED: u8 = 0x08;
const SO_CHAR_INC_EQUAL_BM_BASE: u8 = 0x20;
/// Glyph fragment operators.
const FRAGMENT_USE: u8 = 0xFE;
const FRAGMENT_ADD: u8 = 0xFF;
/// The coordinate value that means "same as the background rectangle" in FastIndex and FastGlyph.
const SAME_AS_BACKGROUND: i32 = -32768;
/// SaveBitmap operations ([MS-RDPEGDI] 2.2.2.2.1.1.2.12 SaveBitmap).
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
const SV_SAVEBITS: u8 = 0x00;
const SV_RESTOREBITS: u8 = 0x01;
/// The two fields of the `bRop2` field of PolygonCB and EllipseCB ([MS-RDPEGDI] 2.2.2.2.1.1.2.17 PolygonCB): the ROP2,
/// and the background mode, TRANSPARENT when set as in FreeRDP's `update_read_polygon_cb_order`.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
const ROP2_MASK: u8 = 0x1F;
const TRANSPARENT_BACKGROUND: u8 = 0x80;
/// Fill modes ([MS-RDPEGDI] 2.2.2.2.1.1.2.19 EllipseSC and 2.2.2.2.1.1.1.9 Fill Mode (FILL_MODE)).
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
const NO_FILL: u8 = 0x00;
const ALTERNATE: u8 = 0x01;
const WINDING: u8 = 0x02;

/// Hatch patterns, top row first; a set bit is background ([MS-RDPEGDI] 2.2.2.2.1.1.2.3 PatBlt).
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
const HATCH_PATTERNS: [[u8; 8]; 6] = [
    [0xFF, 0xFF, 0xFF, 0x00, 0xFF, 0xFF, 0xFF, 0xFF], // HS_HORIZONTAL
    [0xF7, 0xF7, 0xF7, 0xF7, 0xF7, 0xF7, 0xF7, 0xF7], // HS_VERTICAL
    [0xFE, 0xFD, 0xFB, 0xF7, 0xEF, 0xDF, 0xBF, 0x7F], // HS_FDIAGONAL
    [0x7F, 0xBF, 0xDF, 0xEF, 0xF7, 0xFB, 0xFD, 0xFE], // HS_BDIAGONAL
    [0xF7, 0xF7, 0xF7, 0x00, 0xF7, 0xF7, 0xF7, 0xF7], // HS_CROSS
    [0x7E, 0xBD, 0xDB, 0xE7, 0xE7, 0xDB, 0xBD, 0x7E], // HS_DIACROSS
];

/// A drawing target: the framebuffer, or an offscreen bitmap.
enum Target<'a> {
    Screen(&'a mut DecodedImage),
    Offscreen(&'a mut Surface),
}

pub(crate) struct OrderRenderer {
    decoder: OrderDecoder,
    color_depth: u32,
    planar: BitmapStreamDecoder,
    bitmaps: [Vec<Option<CachedBitmap>>; 3],
    /// The last bitmap each cache received with CBR2_DO_NOT_CACHE, drawn from the waiting list index.
    waiting_bitmaps: [Option<CachedBitmap>; 3],
    color_tables: [Option<Box<[[u8; 3]; 256]>>; COLOR_TABLE_CACHE_ENTRIES],
    glyphs: Vec<Vec<Option<Glyph>>>,
    fragments: Vec<Option<Vec<u8>>>,
    mono_brushes: Vec<Option<[u8; 8]>>,
    color_brushes: Vec<Option<CacheBrush>>,
    offscreen: Vec<Option<Surface>>,
    /// INVARIANT: the sum of the byte sizes of the surfaces in `offscreen`, which Create Offscreen Bitmap orders
    /// keep within the advertised offscreen cache size.
    offscreen_bytes: usize,
    /// The offscreen bitmap orders draw on, or `None` for the screen.
    target: Option<u16>,
    /// The Save Bitmap of SaveBitmap orders, created by the first one that saves.
    save_bitmap: Option<Surface>,
}

impl core::fmt::Debug for OrderRenderer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OrderRenderer")
            .field("color_depth", &self.color_depth)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl OrderRenderer {
    pub(crate) fn new(config: DrawingOrdersConfig) -> Self {
        let limits = ClientCacheLimits::DEFAULT;
        Self {
            decoder: OrderDecoder::new(),
            color_depth: config.color_depth,
            planar: BitmapStreamDecoder::default(),
            bitmaps: limits.bitmap_cache_entries.map(|count| vec![None; usize::from(count)]),
            waiting_bitmaps: Default::default(),
            color_tables: Default::default(),
            glyphs: limits
                .glyph_caches
                .iter()
                .map(|&(entries, _)| vec![None; usize::from(entries)])
                .collect(),
            fragments: vec![None; usize::from(limits.fragment_cache.0)],
            mono_brushes: vec![None; usize::from(limits.brush_cache_entries)],
            color_brushes: vec![None; usize::from(limits.brush_cache_entries)],
            offscreen: vec![None; usize::from(limits.offscreen_cache.1)],
            offscreen_bytes: 0,
            target: None,
            save_bitmap: None,
        }
    }

    /// Renders a fast-path Orders update ([MS-RDPEGDI] 2.2.2.2 Fast-Path Orders Update).
    ///
    /// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
    pub(crate) fn process_fast_path(
        &mut self,
        image: &mut DecodedImage,
        palette: &[[u8; 3]; 256],
        data: &[u8],
    ) -> SessionResult<OrdersOutput> {
        let orders = self
            .decoder
            .decode_fast_path_update(&mut ReadCursor::new(data))
            .map_err(SessionError::decode)?;
        self.render(image, palette, orders)
    }

    /// Renders a slow-path Orders update, read after its `updateType` field ([MS-RDPEGDI] 2.2.2.1 Orders Update).
    ///
    /// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
    pub(crate) fn process_slow_path(
        &mut self,
        image: &mut DecodedImage,
        palette: &[[u8; 3]; 256],
        src: &mut ReadCursor<'_>,
    ) -> SessionResult<OrdersOutput> {
        let orders = self
            .decoder
            .decode_slow_path_update(src)
            .map_err(SessionError::decode)?;
        self.render(image, palette, orders)
    }

    fn render(
        &mut self,
        image: &mut DecodedImage,
        palette: &[[u8; 3]; 256],
        orders: Vec<DrawingOrder>,
    ) -> SessionResult<OrdersOutput> {
        let mut output = OrdersOutput::default();
        let mut damage = Rect::from_size(0, 0, 0, 0);

        for order in orders {
            trace!(?order, "Drawing order");
            match order {
                DrawingOrder::Primary { bounds, order } => {
                    let changed = self.draw_primary(image, palette, bounds, &order)?;
                    damage = damage.union(&changed);
                }
                DrawingOrder::Secondary(order) => self.cache(image.pixel_format(), palette, order),
                DrawingOrder::AltSec(AltSecOrder::Window(order)) => output.windowing_orders.push(order),
                DrawingOrder::AltSec(order) => self.apply_altsec(image.pixel_format(), order),
            }
        }

        if !damage.is_empty() {
            output.region = to_inclusive(&damage);
        }
        Ok(output)
    }

    fn apply_altsec(&mut self, format: PixelFormat, order: AltSecOrder) {
        match order {
            AltSecOrder::SwitchSurface { bitmap_id } => {
                self.target = (bitmap_id != SCREEN_BITMAP_SURFACE).then_some(bitmap_id);
            }
            AltSecOrder::CreateOffscreenBitmap(create) => {
                for id in create.delete_list {
                    self.delete_offscreen(id);
                }
                self.delete_offscreen(create.id);

                // Checked, since the products overflow a 32-bit usize.
                let limit = usize::from(ClientCacheLimits::DEFAULT.offscreen_cache.0)
                    .checked_mul(1024 * raster::BYTES_PER_PIXEL);
                let size = usize::from(create.cx)
                    .checked_mul(usize::from(create.cy))
                    .and_then(|pixels| pixels.checked_mul(raster::BYTES_PER_PIXEL));
                let Some(slot) = self.offscreen.get_mut(usize::from(create.id)) else {
                    warn!(
                        id = create.id,
                        "Offscreen bitmap identifier exceeds the advertised cache"
                    );
                    return;
                };
                let total = size.and_then(|size| self.offscreen_bytes.checked_add(size));
                let (Some(limit), Some(size), Some(total)) = (limit, size, total) else {
                    warn!(id = create.id, "Offscreen bitmap size overflows");
                    return;
                };
                if limit < total {
                    warn!(id = create.id, "Offscreen bitmap exceeds the advertised cache size");
                    return;
                }
                *slot = Some(Surface::new(usize::from(create.cx), usize::from(create.cy), format));
                self.offscreen_bytes += size;
            }
            AltSecOrder::FrameMarker(_) | AltSecOrder::Skipped { .. } => {}
            // Forwarded by `render`.
            AltSecOrder::Window(_) => {}
        }
    }

    fn delete_offscreen(&mut self, id: u16) {
        if let Some(surface) = self.offscreen.get_mut(usize::from(id)).and_then(Option::take) {
            self.offscreen_bytes -= surface.byte_size();
        }
    }

    fn cache(&mut self, format: PixelFormat, palette: &[[u8; 3]; 256], order: SecondaryOrder) {
        match order {
            SecondaryOrder::CacheBitmap(bitmap) => {
                let data = BitmapData {
                    data: &bitmap.data,
                    width: u16::from(bitmap.width),
                    height: u16::from(bitmap.height),
                    bpp: bitmap.bpp,
                    encoding: if bitmap.compressed {
                        Encoding::Compressed
                    } else {
                        Encoding::Raw
                    },
                };
                self.cache_bitmap(format, palette, (bitmap.cache_id, bitmap.cache_index), &data);
            }
            SecondaryOrder::CacheBitmapV2(bitmap) => {
                let data = BitmapData {
                    data: &bitmap.data,
                    width: bitmap.width,
                    height: bitmap.height,
                    bpp: bitmap.bpp,
                    encoding: if bitmap.compressed {
                        Encoding::Compressed
                    } else {
                        Encoding::Raw
                    },
                };
                self.cache_bitmap(format, palette, (bitmap.cache_id, bitmap.cache_index), &data);
            }
            SecondaryOrder::CacheBitmapV3(bitmap) => {
                // The connector advertises Revision 3 only when these are the codecs a server may use
                // ([MS-RDPEGDI] 2.2.2.2.1.2.8), and NSCodec always has the ID 1 ([MS-RDPBCGR] 2.2.7.2.10.1.1).
                let encoding = match CodecId::from_u8(bitmap.bitmap.codec_id) {
                    Some(CODEC_ID_NONE) => Encoding::Raw,
                    Some(CODEC_ID_NSCODEC) => Encoding::NsCodec,
                    _ => {
                        warn!(codec_id = bitmap.bitmap.codec_id, "Unsupported cached bitmap codec");
                        return;
                    }
                };
                let data = BitmapData {
                    data: &bitmap.bitmap.data,
                    width: bitmap.bitmap.width,
                    height: bitmap.bitmap.height,
                    bpp: bitmap.bitmap.bpp,
                    encoding,
                };
                let cache_index = if bitmap.do_not_cache {
                    BITMAP_CACHE_WAITING_LIST_INDEX
                } else {
                    bitmap.cache_index
                };
                self.cache_bitmap(format, palette, (bitmap.cache_id, cache_index), &data);
            }
            SecondaryOrder::CacheColorTable(table) => {
                let colors = <[[u8; 3]; 256]>::try_from(table.colors.as_slice()).ok();
                match (self.color_tables.get_mut(usize::from(table.cache_index)), colors) {
                    (Some(slot), Some(colors)) => *slot = Some(Box::new(colors)),
                    _ => warn!(cache_index = table.cache_index, "Invalid color table"),
                }
            }
            SecondaryOrder::CacheGlyph(cache) => {
                let Some(glyphs) = self.glyphs.get_mut(usize::from(cache.cache_id)) else {
                    warn!(cache_id = cache.cache_id, "Invalid glyph cache identifier");
                    return;
                };
                for entry in cache.glyphs {
                    match glyphs.get_mut(usize::from(entry.cache_index)) {
                        Some(slot) => *slot = Some(entry.glyph),
                        None => warn!(
                            cache_id = cache.cache_id,
                            cache_index = entry.cache_index,
                            "Glyph cache index out of range"
                        ),
                    }
                }
            }
            SecondaryOrder::CacheBrush(brush) => {
                let index = usize::from(brush.cache_index);
                if brush.width != 8 || brush.height != 8 {
                    // The connector advertises BRUSH_COLOR_8x8.
                    warn!(
                        cache_index = brush.cache_index,
                        width = brush.width,
                        height = brush.height,
                        "Brush is not 8x8"
                    );
                } else if brush.bpp == 1 {
                    let rows = <[u8; 8]>::try_from(brush.data.as_slice()).ok();
                    match (self.mono_brushes.get_mut(index), rows) {
                        (Some(slot), Some(rows)) => *slot = Some(rows),
                        _ => warn!(cache_index = brush.cache_index, "Invalid monochrome brush"),
                    }
                } else {
                    match self.color_brushes.get_mut(index) {
                        Some(slot) => *slot = Some(brush),
                        None => warn!(cache_index = brush.cache_index, "Brush cache index out of range"),
                    }
                }
            }
            SecondaryOrder::Unknown { order_type } => trace!(order_type, "Ignoring unknown secondary order"),
        }
    }

    /// Decodes and stores a cached bitmap, or the waiting list bitmap ([MS-RDPEGDI] 2.2.2.2.1.2.3: CBR2_DO_NOT_CACHE
    /// places the bitmap in the last entry of the cache).
    ///
    /// Bitmaps larger than the tile size of their cache ([MS-RDPEGDI] 3.1.1.1.1 Bitmap Caches) are dropped.
    /// This bounds the memory the caches take.
    ///
    /// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
    fn cache_bitmap(
        &mut self,
        format: PixelFormat,
        palette: &[[u8; 3]; 256],
        (cache_id, cache_index): (u8, u16),
        data: &BitmapData<'_>,
    ) {
        let pixels = usize::from(data.width) * usize::from(data.height);
        if ClientCacheLimits::bitmap_cache_cell_pixels(cache_id) < pixels {
            warn!(cache_id, cache_index, "Cached bitmap is larger than its cache cell");
            return;
        }
        let surface = bitmap::decode_cache_bitmap(format, palette, self.color_depth, &mut self.planar, data);
        let Some(surface) = surface else {
            warn!(cache_id, cache_index, "Undecodable cached bitmap");
            return;
        };
        let slot = if cache_index == BITMAP_CACHE_WAITING_LIST_INDEX {
            self.waiting_bitmaps.get_mut(usize::from(cache_id))
        } else {
            self.bitmaps
                .get_mut(usize::from(cache_id))
                .and_then(|cache| cache.get_mut(usize::from(cache_index)))
        };
        match slot {
            Some(slot) => *slot = Some(surface),
            None => warn!(cache_id, cache_index, "Bitmap cache index out of range"),
        }
    }

    /// Converts an order color (TS_COLOR) to a pixel.
    ///
    /// [MS-RDPEGDI] 2.2.2.2.1.1.1.8 describes TS_COLOR as a palette index at 8 bpp and as red, green and blue
    /// bytes otherwise.
    /// At 15 and 16 bpp the first two bytes are read as one packed RGB555 or RGB565 value instead, as FreeRDP's
    /// `gdi_decode_color` does.
    ///
    /// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
    fn color(&self, format: PixelFormat, palette: &[[u8; 3]; 256], color: u32) -> u32 {
        let [b0, b1, b2, _] = color.to_le_bytes();
        let rgb = match self.color_depth {
            8 => palette[usize::from(b0)],
            15 => ironrdp_graphics::color_conversion::rdp_15bit_to_rgb(u16::from_le_bytes([b0, b1])),
            16 => ironrdp_graphics::color_conversion::rdp_16bit_to_rgb(u16::from_le_bytes([b0, b1])),
            _ => [b0, b1, b2],
        };
        raster::pixel(format, rgb)
    }

    fn pattern(
        &self,
        format: PixelFormat,
        palette: &[[u8; 3]; 256],
        brush: &Brush,
        fore: u32,
        back: u32,
    ) -> Option<Pattern> {
        let origin = (i32::from(brush.org_x), i32::from(brush.org_y));
        let fore = self.color(format, palette, fore);
        let back = self.color(format, palette, back);
        let pattern = match BrushStyle::of(brush) {
            BrushStyle::Solid => Pattern::Solid(fore),
            BrushStyle::Hatched => Pattern::Mono {
                rows: *HATCH_PATTERNS.get(usize::from(brush.hatch))?,
                fore,
                back,
                origin,
            },
            BrushStyle::Pattern => Pattern::Mono {
                rows: brush.pattern,
                fore,
                back,
                origin,
            },
            BrushStyle::Cached(index) => {
                let index = usize::from(index);
                // The low nibble is the color depth of the cached brush, BMF_1BPP for a monochrome one
                // ([MS-RDPEGDI] 2.2.2.2.1.1.2.3 PatBlt).
                if brush.style & 0x0F == 1 {
                    Pattern::Mono {
                        rows: (*self.mono_brushes.get(index)?)?,
                        fore,
                        back,
                        origin,
                    }
                } else {
                    let cached = self.color_brushes.get(index)?.as_ref()?;
                    Pattern::Color {
                        pixels: bitmap::brush_pixels(format, palette, self.color_depth, cached.bpp, &cached.data)?,
                        origin,
                    }
                }
            }
            BrushStyle::Null | BrushStyle::Unknown(_) => return None,
        };
        Some(pattern)
    }

    /// Draws a primary order and returns the changed part of the screen.
    fn draw_primary(
        &mut self,
        image: &mut DecodedImage,
        palette: &[[u8; 3]; 256],
        bounds: Option<Bounds>,
        order: &PrimaryOrder,
    ) -> SessionResult<Rect> {
        let format = image.pixel_format();
        let clip = bounds.map_or_else(
            || Rect::from_size(0, 0, i32::MAX, i32::MAX),
            |bounds| Rect::from_inclusive(bounds.left, bounds.top, bounds.right, bounds.bottom),
        );

        // Take the offscreen target out of the cache so the caches stay readable while drawing.
        let mut offscreen = match self.target {
            None => None,
            Some(id) => match self.offscreen.get_mut(usize::from(id)).and_then(Option::take) {
                Some(surface) => Some((id, surface)),
                None => {
                    warn!(id, "Drawing order targets a missing offscreen bitmap");
                    return Ok(Rect::from_size(0, 0, 0, 0));
                }
            },
        };

        let result = match &mut offscreen {
            Some((_, surface)) => self.draw_on(Target::Offscreen(surface), Some(image), format, palette, &clip, order),
            None => self.draw_on(Target::Screen(image), None, format, palette, &clip, order),
        };

        if let Some((id, surface)) = offscreen {
            if let Some(slot) = self.offscreen.get_mut(usize::from(id)) {
                *slot = Some(surface);
            }
            // Offscreen drawing does not change the screen.
            result.map(|_| Rect::from_size(0, 0, 0, 0))
        } else {
            result
        }
    }

    /// Draws a primary order on `target`; `screen` is the screen when `target` is an offscreen bitmap.
    fn draw_on(
        &mut self,
        target: Target<'_>,
        screen: Option<&mut DecodedImage>,
        format: PixelFormat,
        palette: &[[u8; 3]; 256],
        clip: &Rect,
        order: &PrimaryOrder,
    ) -> SessionResult<Rect> {
        match order {
            PrimaryOrder::DstBlt(o) => {
                let dst = Rect::from_size(o.left, o.top, o.width, o.height);
                blit_rects(target, format, clip, &[dst], None, None, o.rop)
            }
            PrimaryOrder::MultiDstBlt(o) => {
                let rects = delta_rects(&o.rectangles);
                blit_rects(target, format, clip, &rects, None, None, o.rop)
            }
            PrimaryOrder::PatBlt(o) => {
                let Some(pattern) = self.pattern(format, palette, &o.brush, o.fore_color, o.back_color) else {
                    return Ok(empty());
                };
                let dst = Rect::from_size(o.left, o.top, o.width, o.height);
                blit_rects(target, format, clip, &[dst], None, Some(&pattern), o.rop)
            }
            PrimaryOrder::MultiPatBlt(o) => {
                let Some(pattern) = self.pattern(format, palette, &o.brush, o.fore_color, o.back_color) else {
                    return Ok(empty());
                };
                let rects = delta_rects(&o.rectangles);
                blit_rects(target, format, clip, &rects, None, Some(&pattern), o.rop)
            }
            PrimaryOrder::OpaqueRect(o) => {
                let pattern = Pattern::Solid(self.color(format, palette, o.color));
                let dst = Rect::from_size(o.left, o.top, o.width, o.height);
                blit_rects(target, format, clip, &[dst], None, Some(&pattern), 0xF0)
            }
            PrimaryOrder::MultiOpaqueRect(o) => {
                let pattern = Pattern::Solid(self.color(format, palette, o.color));
                let rects = delta_rects(&o.rectangles);
                blit_rects(target, format, clip, &rects, None, Some(&pattern), 0xF0)
            }
            PrimaryOrder::ScrBlt(o) => {
                let dst = Rect::from_size(o.left, o.top, o.width, o.height);
                scr_blt(target, screen, format, clip, &[(dst, o.src_x, o.src_y)], o.rop)
            }
            PrimaryOrder::MultiScrBlt(o) => {
                let blits: Vec<_> = o
                    .rectangles
                    .iter()
                    .map(|r| {
                        let rect = Rect::from_size(r.left, r.top, r.width, r.height);
                        (rect, o.src_x + rect.left - o.left, o.src_y + rect.top - o.top)
                    })
                    .collect();
                scr_blt(target, screen, format, clip, &blits, o.rop)
            }
            PrimaryOrder::MemBlt(o) => {
                let dst = Rect::from_size(o.left, o.top, o.width, o.height);
                self.mem_blt(
                    target,
                    format,
                    clip,
                    dst,
                    (o.bitmap_cache_id(), o.color_table_index(), o.cache_index),
                    (o.src_x, o.src_y),
                    None,
                    o.rop,
                )
            }
            PrimaryOrder::Mem3Blt(o) => {
                let Some(pattern) = self.pattern(format, palette, &o.brush, o.fore_color, o.back_color) else {
                    return Ok(empty());
                };
                let dst = Rect::from_size(o.left, o.top, o.width, o.height);
                self.mem_blt(
                    target,
                    format,
                    clip,
                    dst,
                    (o.bitmap_cache_id(), o.color_table_index(), o.cache_index),
                    (o.src_x, o.src_y),
                    Some(&pattern),
                    o.rop,
                )
            }
            PrimaryOrder::LineTo(o) => {
                let color = self.color(format, palette, o.pen_color);
                let segments = [((o.start_x, o.start_y), (o.end_x, o.end_y))];
                draw_lines(target, format, clip, &segments, color, o.rop2)
            }
            PrimaryOrder::Polyline(o) => {
                let color = self.color(format, palette, o.pen_color);
                let mut segments = Vec::with_capacity(o.points.len());
                let mut from = (o.start_x, o.start_y);
                for point in o.points.iter().take(usize::from(o.num_delta_entries)) {
                    let to = (from.0.wrapping_add(point.x), from.1.wrapping_add(point.y));
                    segments.push((from, to));
                    from = to;
                }
                draw_lines(target, format, clip, &segments, color, o.rop2)
            }
            PrimaryOrder::GlyphIndex(o) => {
                let text = TextOrder::from_glyph_index(o);
                self.draw_text(target, format, palette, clip, &text)
            }
            PrimaryOrder::FastIndex(o) => {
                let text = TextOrder::from_fast_index(o);
                self.draw_text(target, format, palette, clip, &text)
            }
            PrimaryOrder::FastGlyph(o) => self.draw_fast_glyph(target, format, palette, clip, o),
            PrimaryOrder::SaveBitmap(o) => self.save_bitmap(target, format, clip, o),
            PrimaryOrder::PolygonSc(o) => {
                let pattern = Pattern::Solid(self.color(format, palette, o.brush_color));
                let paint = Paint {
                    pattern: &pattern,
                    rop: raster::rop2_to_rop3(o.rop2),
                    transparent: false,
                };
                let points = (o.start_x, o.start_y, o.num_points, o.points.as_slice());
                fill_polygon(target, format, clip, points, o.fill_mode, &paint)
            }
            PrimaryOrder::PolygonCb(o) => {
                let Some(pattern) = self.pattern(format, palette, &o.brush, o.fore_color, o.back_color) else {
                    return Ok(empty());
                };
                let paint = Paint {
                    pattern: &pattern,
                    rop: raster::rop2_to_rop3(o.rop2 & ROP2_MASK),
                    transparent: o.rop2 & TRANSPARENT_BACKGROUND != 0,
                };
                let points = (o.start_x, o.start_y, o.num_points, o.points.as_slice());
                fill_polygon(target, format, clip, points, o.fill_mode, &paint)
            }
            PrimaryOrder::EllipseSc(o) => {
                let pattern = Pattern::Solid(self.color(format, palette, o.color));
                let paint = Paint {
                    pattern: &pattern,
                    rop: raster::rop2_to_rop3(o.rop2),
                    transparent: false,
                };
                let bounds = [o.left, o.top, o.right, o.bottom];
                draw_ellipse(target, format, clip, bounds, o.fill_mode, &paint)
            }
            PrimaryOrder::EllipseCb(o) => {
                let Some(pattern) = self.pattern(format, palette, &o.brush, o.fore_color, o.back_color) else {
                    return Ok(empty());
                };
                let paint = Paint {
                    pattern: &pattern,
                    rop: raster::rop2_to_rop3(o.rop2 & ROP2_MASK),
                    transparent: o.rop2 & TRANSPARENT_BACKGROUND != 0,
                };
                let bounds = [o.left, o.top, o.right, o.bottom];
                draw_ellipse(target, format, clip, bounds, o.fill_mode, &paint)
            }
            PrimaryOrder::DrawNineGrid(_) | PrimaryOrder::MultiDrawNineGrid(_) => {
                // Not advertised: they draw from the NineGrid Bitmap Cache, which the session does not keep.
                trace!("Ignoring nine-grid drawing order");
                Ok(empty())
            }
        }
    }

    /// Saves a rectangle of the target to the Save Bitmap, or draws it back ([MS-RDPEGDI] 2.2.2.2.1.1.2.12
    /// SaveBitmap).
    ///
    /// The order works on the current drawing surface, like the other primary orders.
    /// Saving reads the whole rectangle, while restoring draws within the order bounds.
    ///
    /// UNTESTED: a SaveBitmap order sent while an offscreen bitmap is the target works on that bitmap.
    /// The specification speaks only of the screen, and a server sends the order for screen saves, so a test would
    /// pin a choice no source makes; check the Switch Surface handling if this changes.
    ///
    /// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
    fn save_bitmap(
        &mut self,
        target: Target<'_>,
        format: PixelFormat,
        clip: &Rect,
        order: &SaveBitmap,
    ) -> SessionResult<Rect> {
        let rect = Rect::from_inclusive(order.left, order.top, order.right, order.bottom);
        let position = order.saved_bitmap_position;
        match order.operation {
            SV_SAVEBITS => {
                let save = self.save_bitmap.get_or_insert_with(|| {
                    let size = usize::from(ClientCacheLimits::SAVE_BITMAP_SIZE);
                    Surface::new(size, size, format)
                });
                with_canvas(target, &rect, |canvas| {
                    raster::save_bits(canvas, save, &rect, position);
                    empty()
                })
            }
            SV_RESTOREBITS => {
                let Some(save) = &self.save_bitmap else {
                    warn!("SaveBitmap restores before any save");
                    return Ok(empty());
                };
                with_canvas(target, &rect.intersect(clip), |canvas| {
                    raster::restore_bits(canvas, save, &rect, position, clip)
                })
            }
            operation => {
                trace!(operation, "Ignoring unknown SaveBitmap operation");
                Ok(empty())
            }
        }
    }

    /// Draws a cached or offscreen bitmap.
    ///
    /// A cached 8 bpp bitmap takes its colors from the color table the order selects ([MS-RDPEGDI] 2.2.2.2.1.1.2.9:
    /// "The high byte contains the index of the color table entry to use"), once a Cache Color Table order has
    /// stored one there, and from the session palette otherwise.
    ///
    /// `src_y` is used as a row of the top-down source, as FreeRDP's `gdi_memblt` does.
    /// [MS-RDPEGDI] 2.2.2.2.1.1.2.9 calls nYSrc "inverted" and gives
    /// "ActualYSrc = (SourceBitmapHeight - nHeight) - nYSrc", which is the same row counted from the bottom of a
    /// bottom-up bitmap.
    ///
    /// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
    #[expect(clippy::too_many_arguments, reason = "one argument per blit operand")]
    fn mem_blt(
        &self,
        target: Target<'_>,
        format: PixelFormat,
        clip: &Rect,
        dst: Rect,
        (cache_id, color_table, cache_index): (u8, u8, u16),
        (src_x, src_y): (i32, i32),
        pattern: Option<&Pattern>,
        rop: u8,
    ) -> SessionResult<Rect> {
        let recolored;
        let surface = if cache_id == OFFSCREEN_SOURCE {
            self.offscreen.get(usize::from(cache_index)).and_then(Option::as_ref)
        } else {
            let cached = if cache_index == BITMAP_CACHE_WAITING_LIST_INDEX {
                self.waiting_bitmaps.get(usize::from(cache_id)).and_then(Option::as_ref)
            } else {
                self.bitmaps
                    .get(usize::from(cache_id))
                    .and_then(|cache| cache.get(usize::from(cache_index)))
                    .and_then(Option::as_ref)
            };
            let table = self
                .color_tables
                .get(usize::from(color_table))
                .and_then(Option::as_deref);
            match (cached, table) {
                (Some(bitmap), Some(table)) => {
                    recolored = bitmap.with_color_table(format, table);
                    Some(recolored.as_ref().unwrap_or(&bitmap.surface))
                }
                (cached, _) => cached.map(|bitmap| &bitmap.surface),
            }
        };
        let Some(surface) = surface else {
            if cache_id == OFFSCREEN_SOURCE && self.target == Some(cache_index) {
                // The source is the offscreen bitmap being drawn on.
                return screen_to_screen(target, format, clip, &[(dst, src_x, src_y)], pattern, rop);
            }
            warn!(cache_id, cache_index, "MemBlt source bitmap is not cached");
            return Ok(empty());
        };
        let source = Source {
            surface,
            x: src_x,
            y: src_y,
        };
        blit_rects(target, format, clip, &[dst], Some(&source), pattern, rop)
    }

    fn draw_fast_glyph(
        &mut self,
        target: Target<'_>,
        format: PixelFormat,
        palette: &[[u8; 3]; 256],
        clip: &Rect,
        order: &FastGlyph,
    ) -> SessionResult<Rect> {
        let Some(data) = &order.glyph else {
            return Ok(empty());
        };
        if let Some(glyph) = &data.glyph {
            match self
                .glyphs
                .get_mut(usize::from(order.cache_id))
                .and_then(|cache| cache.get_mut(usize::from(data.cache_index)))
            {
                Some(slot) => *slot = Some(glyph.clone()),
                None => warn!(
                    cache_id = order.cache_id,
                    cache_index = data.cache_index,
                    "FastGlyph cache index out of range"
                ),
            }
        }

        let mut text = TextOrder::fast(
            order.cache_id,
            order.fl_accel,
            order.ul_char_inc,
            order.back_color,
            order.fore_color,
            [order.bk_left, order.bk_top, order.bk_right, order.bk_bottom],
            [order.op_left, order.op_top, order.op_right, order.op_bottom],
            (order.x, order.y),
        );
        // A single glyph, drawn without any position delta.
        let index = [data.cache_index];
        text.data = &index;
        text.fl_accel |= SO_CHAR_INC_EQUAL_BM_BASE;
        self.draw_text(target, format, palette, clip, &text)
    }

    fn draw_text(
        &mut self,
        target: Target<'_>,
        format: PixelFormat,
        palette: &[[u8; 3]; 256],
        clip: &Rect,
        text: &TextOrder<'_>,
    ) -> SessionResult<Rect> {
        let Some(glyph_cache) = self.glyphs.get(usize::from(text.cache_id)) else {
            warn!(cache_id = text.cache_id, "Invalid glyph cache identifier");
            return Ok(empty());
        };

        let mut glyphs = Vec::new();
        let mut position = text.origin;
        lay_out_glyphs(
            text,
            text.data,
            glyph_cache,
            &mut self.fragments,
            &mut position,
            &mut glyphs,
            true,
        );

        let text_color = self.color(format, palette, text.text_color);
        let opaque = text
            .opaque
            .map(|rect| (rect, Pattern::Solid(self.color(format, palette, text.opaque_color))));
        let glyph_clip = text.background.map_or(*clip, |background| background.intersect(clip));

        let extent = glyphs.iter().fold(
            opaque.as_ref().map_or_else(empty, |(rect, _)| rect.intersect(clip)),
            |extent, (rect, _)| extent.union(&rect.intersect(&glyph_clip)),
        );

        with_canvas(target, &extent, |canvas| {
            let opaque_changed = opaque.as_ref().map_or_else(empty, |(rect, pattern)| {
                raster::blit(canvas, format, *rect, clip, None, Some(pattern), 0xF0)
            });
            glyphs.iter().fold(opaque_changed, |changed, (rect, glyph)| {
                changed.union(&raster::draw_mask(
                    canvas,
                    rect.left,
                    rect.top,
                    usize::from(glyph.cx),
                    usize::from(glyph.cy),
                    &glyph.bitmap,
                    &glyph_clip,
                    text_color,
                ))
            })
        })
    }
}

/// Applies one blit to each destination rectangle.
fn blit_rects(
    target: Target<'_>,
    format: PixelFormat,
    clip: &Rect,
    rects: &[Rect],
    source: Option<&Source<'_>>,
    pattern: Option<&Pattern>,
    rop: u8,
) -> SessionResult<Rect> {
    let extent = rects
        .iter()
        .fold(empty(), |extent, rect| extent.union(rect))
        .intersect(clip);
    with_canvas(target, &extent, |canvas| {
        rects.iter().fold(empty(), |changed, rect| {
            changed.union(&raster::blit(canvas, format, *rect, clip, source, pattern, rop))
        })
    })
}

/// Applies the blits of a ScrBlt or MultiScrBlt order, whose source is the screen even when an offscreen bitmap is the
/// target, as in FreeRDP.
///
/// `screen` is the screen when the target is an offscreen bitmap, and `None` when the target is the screen.
fn scr_blt(
    target: Target<'_>,
    screen: Option<&mut DecodedImage>,
    format: PixelFormat,
    clip: &Rect,
    blits: &[(Rect, i32, i32)],
    rop: u8,
) -> SessionResult<Rect> {
    let Some(image) = screen else {
        return screen_to_screen(target, format, clip, blits, None, rop);
    };

    let screen = Rect::of_size(usize::from(image.width()), usize::from(image.height()));
    let mut copies = Vec::with_capacity(blits.len());
    for &(dst, src_x, src_y) in blits {
        let src_rect = dst.offset(src_x - dst.left, src_y - dst.top).intersect(&screen);
        let Some(extent) = to_inclusive(&src_rect).filter(|_| !src_rect.is_empty()) else {
            continue;
        };
        // Copied with the software pointer erased.
        let (copy, _) = image.draw_with_pointer(&extent, |data, width, height| {
            Canvas { data, width, height }.copy_out(&src_rect)
        })?;
        copies.push((dst, src_x - src_rect.left, src_y - src_rect.top, copy));
    }

    let extent = copies
        .iter()
        .fold(empty(), |extent, (dst, ..)| extent.union(dst))
        .intersect(clip);
    with_canvas(target, &extent, |canvas| {
        copies.iter().fold(empty(), |changed, (dst, x, y, copy)| {
            let source = Source {
                surface: copy,
                x: *x,
                y: *y,
            };
            changed.union(&raster::blit(canvas, format, *dst, clip, Some(&source), None, rop))
        })
    })
}

/// Copies within the target surface, through a copy of the source pixels.
fn screen_to_screen(
    target: Target<'_>,
    format: PixelFormat,
    clip: &Rect,
    blits: &[(Rect, i32, i32)],
    pattern: Option<&Pattern>,
    rop: u8,
) -> SessionResult<Rect> {
    // The pointer must be erased from the source area too.
    let extent = blits.iter().fold(empty(), |extent, (dst, src_x, src_y)| {
        let src = dst.offset(src_x - dst.left, src_y - dst.top);
        extent.union(&dst.intersect(clip)).union(&src)
    });
    with_canvas(target, &extent, |canvas| {
        let bounds = canvas.bounds();
        blits.iter().fold(empty(), |changed, &(dst, src_x, src_y)| {
            let src_rect = dst.offset(src_x - dst.left, src_y - dst.top).intersect(&bounds);
            if src_rect.is_empty() {
                return changed;
            }
            let copy = canvas.copy_out(&src_rect);
            let source = Source {
                surface: &copy,
                x: src_x - src_rect.left,
                y: src_y - src_rect.top,
            };
            changed.union(&raster::blit(canvas, format, dst, clip, Some(&source), pattern, rop))
        })
    })
}

fn empty() -> Rect {
    Rect::from_size(0, 0, 0, 0)
}

fn delta_rects(rectangles: &[DeltaRectangle]) -> Vec<Rect> {
    rectangles
        .iter()
        .map(|rect| Rect::from_size(rect.left, rect.top, rect.width, rect.height))
        .collect()
}

fn to_inclusive(rect: &Rect) -> Option<InclusiveRectangle> {
    Some(InclusiveRectangle {
        left: u16::try_from(rect.left).ok()?,
        top: u16::try_from(rect.top).ok()?,
        right: u16::try_from(rect.right - 1).ok()?,
        bottom: u16::try_from(rect.bottom - 1).ok()?,
    })
}

/// Runs `draw` on the target, erasing and restoring the software pointer around `extent` when
/// the target is the screen.
/// Returns the changed screen area, including the pointer's.
fn with_canvas(target: Target<'_>, extent: &Rect, draw: impl FnOnce(&mut Canvas<'_>) -> Rect) -> SessionResult<Rect> {
    match target {
        Target::Offscreen(surface) => Ok(draw(&mut surface.canvas())),
        Target::Screen(image) => {
            let extent = extent.intersect(&Rect::of_size(usize::from(image.width()), usize::from(image.height())));
            let Some(extent) = to_inclusive(&extent).filter(|_| !extent.is_empty()) else {
                return Ok(empty());
            };
            let (changed, redrawn) =
                image.draw_with_pointer(&extent, |data, width, height| draw(&mut Canvas { data, width, height }))?;
            if changed.is_empty() {
                return Ok(changed);
            }
            Ok(changed.union(&Rect::from_inclusive(
                i32::from(redrawn.left),
                i32::from(redrawn.top),
                i32::from(redrawn.right),
                i32::from(redrawn.bottom),
            )))
        }
    }
}

/// A line from a start point to an end point.
type Segment = ((i32, i32), (i32, i32));

fn draw_lines(
    target: Target<'_>,
    format: PixelFormat,
    clip: &Rect,
    segments: &[Segment],
    color: u32,
    rop2: u8,
) -> SessionResult<Rect> {
    let extent = segments
        .iter()
        .fold(empty(), |extent, &((x0, y0), (x1, y1))| {
            extent.union(&Rect {
                left: x0.min(x1),
                top: y0.min(y1),
                right: x0.max(x1).saturating_add(1),
                bottom: y0.max(y1).saturating_add(1),
            })
        })
        .intersect(clip);
    with_canvas(target, &extent, |canvas| {
        segments.iter().fold(empty(), |changed, &(start, end)| {
            changed.union(&raster::line(canvas, format, start, end, clip, color, rop2))
        })
    })
}

/// Fills a PolygonSC or PolygonCB polygon: the start point and `count` of the `deltas` that follow it, each relative to
/// the previous point ([MS-RDPEGDI] 2.2.2.2.1.1.2.16 PolygonSC).
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn fill_polygon(
    target: Target<'_>,
    format: PixelFormat,
    clip: &Rect,
    (start_x, start_y, count, deltas): (i32, i32, u8, &[DeltaPoint]),
    fill_mode: u8,
    paint: &Paint<'_>,
) -> SessionResult<Rect> {
    let fill_mode = match fill_mode {
        ALTERNATE => FillMode::Alternate,
        WINDING => FillMode::Winding,
        fill_mode => {
            trace!(fill_mode, "Ignoring polygon with an unknown fill mode");
            return Ok(empty());
        }
    };
    let mut points = Vec::with_capacity(usize::from(count) + 1);
    let mut vertex = (start_x, start_y);
    points.push(vertex);
    for delta in deltas.iter().take(usize::from(count)) {
        vertex = (vertex.0.wrapping_add(delta.x), vertex.1.wrapping_add(delta.y));
        points.push(vertex);
    }
    let extent = points
        .iter()
        .fold(empty(), |extent, &(x, y)| extent.union(&Rect::from_size(x, y, 1, 1)))
        .intersect(clip);
    with_canvas(target, &extent, |canvas| {
        raster::fill_polygon(canvas, format, &points, fill_mode, clip, paint)
    })
}

/// Draws an EllipseSC or EllipseCB ellipse, inscribed in the inclusive rectangle `[left, top, right, bottom]`
/// ([MS-RDPEGDI] 2.2.2.2.1.1.2.19 EllipseSC).
///
/// NOFILL draws the outline, and ALTERNATE and WINDING, which agree on a convex shape, fill it.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn draw_ellipse(
    target: Target<'_>,
    format: PixelFormat,
    clip: &Rect,
    [left, top, right, bottom]: [i32; 4],
    fill_mode: u8,
    paint: &Paint<'_>,
) -> SessionResult<Rect> {
    let filled = match fill_mode {
        NO_FILL => false,
        ALTERNATE | WINDING => true,
        fill_mode => {
            trace!(fill_mode, "Ignoring ellipse with an unknown fill mode");
            return Ok(empty());
        }
    };
    let extent =
        Rect::from_inclusive(left.min(right), top.min(bottom), left.max(right), top.max(bottom)).intersect(clip);
    with_canvas(target, &extent, |canvas| {
        raster::ellipse(canvas, format, (left, top), (right, bottom), filled, clip, paint)
    })
}

/// The fields the three text orders share.
struct TextOrder<'a> {
    cache_id: u8,
    fl_accel: u8,
    ul_char_inc: u8,
    text_color: u32,
    opaque_color: u32,
    /// Glyphs are clipped to the background rectangle.
    background: Option<Rect>,
    opaque: Option<Rect>,
    origin: (i32, i32),
    data: &'a [u8],
}

/// Converts inclusive text rectangle bounds; a rectangle whose right or bottom edge does not
/// exceed its left or top edge is absent.
fn text_rect(left: i32, top: i32, right: i32, bottom: i32) -> Option<Rect> {
    (left < right && top < bottom).then(|| Rect::from_inclusive(left, top, right, bottom))
}

impl<'a> TextOrder<'a> {
    fn from_glyph_index(order: &'a GlyphIndex) -> Self {
        let background = text_rect(order.bk_left, order.bk_top, order.bk_right, order.bk_bottom);
        // A redundant opaque rectangle means a transparent background ([MS-RDPEGDI] 2.2.2.2.1.1.2.13 GlyphIndex).
        let opaque = if order.f_op_redundant != 0 {
            None
        } else {
            text_rect(order.op_left, order.op_top, order.op_right, order.op_bottom)
        };
        Self {
            cache_id: order.cache_id,
            fl_accel: order.fl_accel,
            ul_char_inc: order.ul_char_inc,
            text_color: order.back_color,
            opaque_color: order.fore_color,
            background,
            opaque,
            origin: (order.x, order.y),
            data: &order.data,
        }
    }

    fn from_fast_index(order: &'a FastIndex) -> Self {
        let mut text = Self::fast(
            order.cache_id,
            order.fl_accel,
            order.ul_char_inc,
            order.back_color,
            order.fore_color,
            [order.bk_left, order.bk_top, order.bk_right, order.bk_bottom],
            [order.op_left, order.op_top, order.op_right, order.op_bottom],
            (order.x, order.y),
        );
        text.data = &order.data;
        text
    }

    /// Resolves the FastIndex and FastGlyph rectangle shorthands ([MS-RDPEGDI] 2.2.2.2.1.1.2.14 FastIndex).
    ///
    /// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
    #[expect(clippy::too_many_arguments, reason = "mirrors the order fields")]
    fn fast(
        cache_id: u8,
        fl_accel: u8,
        ul_char_inc: u8,
        text_color: u32,
        opaque_color: u32,
        [bk_left, bk_top, bk_right, bk_bottom]: [i32; 4],
        [mut op_left, mut op_top, mut op_right, mut op_bottom]: [i32; 4],
        (mut x, mut y): (i32, i32),
    ) -> Self {
        if op_bottom == SAME_AS_BACKGROUND {
            let flags = op_top & 0x0F;
            if flags & 0x01 != 0 {
                op_bottom = bk_bottom;
            }
            if flags & 0x02 != 0 {
                op_right = bk_right;
            }
            if flags & 0x04 != 0 {
                op_top = bk_top;
            }
            if flags & 0x08 != 0 {
                op_left = bk_left;
            }
        }
        if op_left == 0 {
            op_left = bk_left;
        }
        if op_right == 0 {
            op_right = bk_right;
        }
        if x == SAME_AS_BACKGROUND {
            x = bk_left;
        }
        if y == SAME_AS_BACKGROUND {
            y = bk_top;
        }

        Self {
            cache_id,
            fl_accel,
            ul_char_inc,
            text_color,
            opaque_color,
            background: text_rect(bk_left, bk_top, bk_right, bk_bottom),
            opaque: text_rect(op_left, op_top, op_right, op_bottom),
            origin: (x, y),
            data: &[],
        }
    }

    fn has_deltas(&self) -> bool {
        self.ul_char_inc == 0 && self.fl_accel & SO_CHAR_INC_EQUAL_BM_BASE == 0
    }
}

/// Reads a glyph distance ([MS-RDPEGDI] 2.2.2.2.1.1.2.13 GlyphIndex).
///
/// > If the distance is greater than 127 (0x7F), then the value 0x80 MUST be used, and the following two bytes will be
/// > set to contain the actual distance formatted as an unsigned integer in little-endian order.
///
/// Like FreeRDP, any byte with its high bit set introduces the two-byte form.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn read_delta(data: &[u8], index: &mut usize) -> i32 {
    let Some(&first) = data.get(*index) else {
        return 0;
    };
    *index += 1;
    if first & 0x80 != 0 {
        let value = match data.get(*index..*index + 2) {
            Some(&[low, high]) => i32::from(u16::from_le_bytes([low, high])),
            _ => 0,
        };
        *index += 2;
        value
    } else {
        i32::from(first)
    }
}

/// Resolves glyph indices and fragment operators ([MS-RDPEGDI] 2.2.2.2.1.1.2.13 GlyphIndex) into the cached glyphs
/// and the rectangles they are drawn in, storing fragments as it goes.
/// Glyphs missing from the cache are skipped.
///
/// Fragments do not nest: a fragment is laid out by a recursive call with `allow_fragments`
/// off, which keeps this terminating.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn lay_out_glyphs<'a>(
    text: &TextOrder<'_>,
    data: &[u8],
    glyph_cache: &'a [Option<Glyph>],
    fragments: &mut [Option<Vec<u8>>],
    position: &mut (i32, i32),
    layout: &mut Vec<(Rect, &'a Glyph)>,
    allow_fragments: bool,
) {
    let vertical = text.fl_accel & SO_VERTICAL != 0;
    // SO_REVERSED: right to left, or bottom to top.
    let direction = if text.fl_accel & SO_REVERSED != 0 { -1 } else { 1 };
    // Moves along the text axis.
    let advance = |distance: i32, position: &mut (i32, i32)| {
        let delta = direction * distance;
        if vertical {
            position.1 = position.1.wrapping_add(delta);
        } else {
            position.0 = position.0.wrapping_add(delta);
        }
    };

    let mut index = 0;
    while let Some(&byte) = data.get(index) {
        match byte {
            FRAGMENT_ADD if allow_fragments => {
                let (Some(&fragment), Some(&size)) = (data.get(index + 1), data.get(index + 2)) else {
                    break;
                };
                let size = usize::from(size);
                // The fragment is the `size` bytes before the operator.
                match (index.checked_sub(size), fragments.get_mut(usize::from(fragment))) {
                    (Some(start), Some(slot)) => *slot = Some(data[start..index].to_vec()),
                    _ => warn!(fragment, size, "Invalid glyph fragment"),
                }
                index += 3;
            }
            FRAGMENT_USE if allow_fragments => {
                let Some(&fragment) = data.get(index + 1) else {
                    break;
                };
                index += 2;
                if text.has_deltas() {
                    advance(read_delta(data, &mut index), position);
                }
                match fragments.get(usize::from(fragment)).cloned().flatten() {
                    Some(bytes) => lay_out_glyphs(text, &bytes, glyph_cache, fragments, position, layout, false),
                    None => warn!(fragment, "Glyph fragment is not cached"),
                }
            }
            glyph => {
                index += 1;
                if text.has_deltas() {
                    advance(read_delta(data, &mut index), position);
                }
                let cached = glyph_cache.get(usize::from(glyph)).and_then(Option::as_ref);
                if let Some(cached) = cached {
                    let rect = Rect::from_size(
                        position.0 + i32::from(cached.x),
                        position.1 + i32::from(cached.y),
                        i32::from(cached.cx),
                        i32::from(cached.cy),
                    );
                    layout.push((rect, cached));
                }
                if text.fl_accel & SO_CHAR_INC_EQUAL_BM_BASE != 0 {
                    if let Some(cached) = cached {
                        let size = if vertical { cached.cy } else { cached.cx };
                        advance(i32::from(size), position);
                    }
                } else if text.ul_char_inc != 0 {
                    advance(i32::from(text.ul_char_inc), position);
                }
            }
        }
    }
}

/// Brush style of a [`Brush`] ([MS-RDPEGDI] 2.2.2.2.1.1.2.3 PatBlt).
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrushStyle {
    /// BS_SOLID.
    Solid,
    /// BS_NULL.
    Null,
    /// BS_HATCHED.
    Hatched,
    /// BS_PATTERN.
    Pattern,
    /// A brush stored with a Cache Brush order (`TS_CACHED_BRUSH`).
    ///
    /// The payload is the brush cache index, from `BrushHatch`.
    Cached(u8),
    Unknown(u8),
}

impl BrushStyle {
    /// The `TS_CACHED_BRUSH` flag of the `BrushStyle` field.
    const CACHED_BRUSH: u8 = 0x80;

    fn of(brush: &Brush) -> Self {
        if brush.style & Self::CACHED_BRUSH != 0 {
            return Self::Cached(brush.hatch);
        }
        match brush.style {
            0 => Self::Solid,
            1 => Self::Null,
            2 => Self::Hatched,
            3 => Self::Pattern,
            other => Self::Unknown(other),
        }
    }
}
