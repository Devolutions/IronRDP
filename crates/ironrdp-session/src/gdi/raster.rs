//! Raster operations on 32-bit surfaces.
//!
//! Pixels stay in the framebuffer's byte order.
//! Raster operations are bitwise, so they apply to the four bytes of a pixel at once whatever the
//! channel order; the alpha byte is then set to opaque.

use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::orders::ClientCacheLimits;

pub(super) const BYTES_PER_PIXEL: usize = 4;

/// A rectangle with exclusive right and bottom edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rect {
    pub(super) left: i32,
    pub(super) top: i32,
    pub(super) right: i32,
    pub(super) bottom: i32,
}

impl Rect {
    pub(super) fn from_size(left: i32, top: i32, width: i32, height: i32) -> Self {
        Self {
            left,
            top,
            right: left.saturating_add(width.max(0)),
            bottom: top.saturating_add(height.max(0)),
        }
    }

    /// Converts inclusive bounds.
    pub(super) fn from_inclusive(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right: right.saturating_add(1),
            bottom: bottom.saturating_add(1),
        }
    }

    pub(super) fn of_size(width: usize, height: usize) -> Self {
        Self {
            left: 0,
            top: 0,
            right: i32::try_from(width).unwrap_or(i32::MAX),
            bottom: i32::try_from(height).unwrap_or(i32::MAX),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    pub(super) fn intersect(&self, other: &Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    pub(super) fn union(&self, other: &Self) -> Self {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    pub(super) fn offset(&self, dx: i32, dy: i32) -> Self {
        Self {
            left: self.left.saturating_add(dx),
            top: self.top.saturating_add(dy),
            right: self.right.saturating_add(dx),
            bottom: self.bottom.saturating_add(dy),
        }
    }

    fn width(&self) -> usize {
        usize::try_from(self.right - self.left).unwrap_or(0)
    }
}

/// A 32-bit image the orders draw on or read from: an offscreen bitmap or a cached bitmap.
#[derive(Debug, Clone, Default)]
pub(super) struct Surface {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) data: Vec<u8>,
}

impl Surface {
    /// Creates a black, opaque surface.
    pub(super) fn new(width: usize, height: usize, format: PixelFormat) -> Self {
        let mut data = vec![0u8; width * height * BYTES_PER_PIXEL];
        let alpha = alpha_offset(format);
        for pixel in data.chunks_exact_mut(BYTES_PER_PIXEL) {
            pixel[alpha] = 0xFF;
        }
        Self { width, height, data }
    }

    pub(super) fn canvas(&mut self) -> Canvas<'_> {
        Canvas {
            data: &mut self.data,
            width: self.width,
            height: self.height,
        }
    }

    pub(super) fn byte_size(&self) -> usize {
        self.data.len()
    }
}

/// A mutable view of a drawing target.
pub(super) struct Canvas<'a> {
    pub(super) data: &'a mut [u8],
    pub(super) width: usize,
    pub(super) height: usize,
}

impl Canvas<'_> {
    pub(super) fn bounds(&self) -> Rect {
        Rect::of_size(self.width, self.height)
    }

    fn offset(&self, x: i32, y: i32) -> usize {
        // INVARIANT: callers clip to `bounds` first, so both coordinates are non-negative and in range.
        (usize::try_from(y).unwrap_or(0) * self.width + usize::try_from(x).unwrap_or(0)) * BYTES_PER_PIXEL
    }

    /// Copies the pixels of `rect`, which must lie within the canvas, into a new surface.
    pub(super) fn copy_out(&self, rect: &Rect) -> Surface {
        let width = rect.width();
        let height = usize::try_from(rect.bottom - rect.top).unwrap_or(0);
        let mut data = Vec::with_capacity(width * height * BYTES_PER_PIXEL);
        for y in rect.top..rect.bottom {
            let start = self.offset(rect.left, y);
            data.extend_from_slice(&self.data[start..start + width * BYTES_PER_PIXEL]);
        }
        Surface { width, height, data }
    }
}

/// The source of a blit: a surface, and the source position matching the destination's top-left
/// corner.
pub(super) struct Source<'a> {
    pub(super) surface: &'a Surface,
    pub(super) x: i32,
    pub(super) y: i32,
}

/// A brush expanded to pixels.
#[derive(Debug, Clone)]
pub(super) enum Pattern {
    Solid(u32),
    /// A monochrome 8x8 pattern, top row first: a set bit takes `back`, a clear bit `fore`.
    Mono {
        rows: [u8; 8],
        fore: u32,
        back: u32,
        origin: (i32, i32),
    },
    /// An 8x8 color pattern, top row first.
    Color {
        pixels: Box<[u32; 64]>,
        origin: (i32, i32),
    },
}

impl Pattern {
    /// Whether pixel (`x`, `y`) takes the background color of a monochrome pattern, which a transparent background
    /// leaves unchanged.
    fn is_background(&self, x: i32, y: i32) -> bool {
        match self {
            Self::Mono { rows, origin, .. } => mono_bit(rows, *origin, x, y),
            Self::Solid(_) | Self::Color { .. } => false,
        }
    }

    fn at(&self, x: i32, y: i32) -> u32 {
        match self {
            Self::Solid(pixel) => *pixel,
            Self::Mono {
                rows,
                fore,
                back,
                origin,
            } => {
                if mono_bit(rows, *origin, x, y) {
                    *back
                } else {
                    *fore
                }
            }
            Self::Color { pixels, origin } => pixels[pattern_index(y, origin.1) * 8 + pattern_index(x, origin.0)],
        }
    }
}

/// The column or row of an 8x8 pattern that `value` falls on, the pattern starting at `origin`.
fn pattern_index(value: i32, origin: i32) -> usize {
    usize::try_from((value - origin).rem_euclid(8)).unwrap_or(0)
}

/// Whether pixel (`x`, `y`) is set in a monochrome pattern, which then takes the background color.
fn mono_bit(rows: &[u8; 8], origin: (i32, i32), x: i32, y: i32) -> bool {
    rows[pattern_index(y, origin.1)] & (0x80 >> pattern_index(x, origin.0)) != 0
}

pub(super) fn alpha_offset(format: PixelFormat) -> usize {
    format.channel_offsets()[3]
}

/// Builds a pixel in `format` from red, green and blue.
pub(super) fn pixel(format: PixelFormat, [r, g, b]: [u8; 3]) -> u32 {
    let [ri, gi, bi, ai] = format.channel_offsets();
    let mut bytes = [0u8; 4];
    bytes[ri] = r;
    bytes[gi] = g;
    bytes[bi] = b;
    bytes[ai] = 0xFF;
    u32::from_ne_bytes(bytes)
}

/// Evaluates a ternary raster operation ([MS-RDPEGDI] 2.2.2.2.1.1.1.7 Ternary Raster Operation Index) on pattern,
/// source and destination bits.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn rop3(rop: u8, p: u32, s: u32, d: u32) -> u32 {
    match rop {
        0x00 => 0,
        0xFF => !0,
        0xCC => s,
        0xF0 => p,
        0xAA => d,
        0x55 => !d,
        0x33 => !s,
        0x0F => !p,
        0x5A => p ^ d,
        0x66 => s ^ d,
        0x88 => s & d,
        0xEE => s | d,
        0xC0 => p & s,
        0xBB => !s | d,
        0xFB => p | !s | d,
        0x44 => s & !d,
        0x11 => !(s | d),
        0x99 => !(s ^ d),
        0xB8 => (p & !s) | (s & d),
        0xE2 => (d & !s) | (p & s),
        _ => {
            let mut result = 0;
            for index in 0..8 {
                if rop & (1 << index) != 0 {
                    let pick = |bit: u8, value: u32| if index & bit != 0 { value } else { !value };
                    result |= pick(4, p) & pick(2, s) & pick(1, d);
                }
            }
            result
        }
    }
}

/// Converts a binary raster operation (R2_*, 1 to 16) to the equivalent ternary one.
pub(super) fn rop2_to_rop3(rop2: u8) -> u8 {
    let table = rop2.wrapping_sub(1) & 0x0F;
    let mut rop3 = 0u8;
    for index in 0..8u8 {
        let p = (index >> 2) & 1;
        let d = index & 1;
        if table & (1 << ((p << 1) | d)) != 0 {
            rop3 |= 1 << index;
        }
    }
    rop3
}

/// Applies `rop` over `dst ∩ clip` using the optional source and pattern.
///
/// Returns the area that changed, empty when nothing did.
pub(super) fn blit(
    canvas: &mut Canvas<'_>,
    format: PixelFormat,
    dst: Rect,
    clip: &Rect,
    source: Option<&Source<'_>>,
    pattern: Option<&Pattern>,
    rop: u8,
) -> Rect {
    let mut area = dst.intersect(clip).intersect(&canvas.bounds());
    if let Some(source) = source {
        // Keep only the part whose source pixels exist.
        let source_area =
            Rect::of_size(source.surface.width, source.surface.height).offset(dst.left - source.x, dst.top - source.y);
        area = area.intersect(&source_area);
    }
    if area.is_empty() {
        return area;
    }

    let alpha = alpha_offset(format);
    let width = area.width();
    let row_bytes = width * BYTES_PER_PIXEL;

    for y in area.top..area.bottom {
        let dst_start = canvas.offset(area.left, y);
        let dst_row = &mut canvas.data[dst_start..dst_start + row_bytes];
        let src_row = source.map(|source| {
            let sx = usize::try_from(area.left - dst.left + source.x).unwrap_or(0);
            let sy = usize::try_from(y - dst.top + source.y).unwrap_or(0);
            let start = (sy * source.surface.width + sx) * BYTES_PER_PIXEL;
            &source.surface.data[start..start + row_bytes]
        });

        match (rop, src_row, pattern) {
            (0xCC, Some(src_row), _) => dst_row.copy_from_slice(src_row),
            (0xF0, _, Some(Pattern::Solid(color))) => {
                let bytes = color.to_ne_bytes();
                for pixel in dst_row.chunks_exact_mut(BYTES_PER_PIXEL) {
                    pixel.copy_from_slice(&bytes);
                }
            }
            _ => {
                for (index, pixel) in dst_row.chunks_exact_mut(BYTES_PER_PIXEL).enumerate() {
                    let x = area.left + i32::try_from(index).unwrap_or(0);
                    let d = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
                    let s = src_row.map_or(0, |row| {
                        let at = index * BYTES_PER_PIXEL;
                        u32::from_ne_bytes([row[at], row[at + 1], row[at + 2], row[at + 3]])
                    });
                    let p = pattern.map_or(0, |pattern| pattern.at(x, y));
                    let mut bytes = rop3(rop, p, s, d).to_ne_bytes();
                    bytes[alpha] = 0xFF;
                    pixel.copy_from_slice(&bytes);
                }
            }
        }
    }

    area
}

/// Draws a one-pixel line from `start` to `end`, excluding the end point as GDI does.
///
/// Returns the area that changed.
pub(super) fn line(
    canvas: &mut Canvas<'_>,
    format: PixelFormat,
    start: (i32, i32),
    end: (i32, i32),
    clip: &Rect,
    color: u32,
    rop2: u8,
) -> Rect {
    let clip = clip.intersect(&canvas.bounds());
    let rop = rop2_to_rop3(rop2);
    let alpha = alpha_offset(format);
    let mut changed = Rect::from_size(0, 0, 0, 0);

    let (mut x, mut y) = start;
    let dx = (i64::from(end.0) - i64::from(x)).abs();
    let dy = -(i64::from(end.1) - i64::from(y)).abs();
    let step_x = if x < end.0 { 1 } else { -1 };
    let step_y = if y < end.1 { 1 } else { -1 };
    let mut error = dx + dy;

    // Coordinates are 16-bit on the wire, so a line has at most 2^17 pixels.
    while (x, y) != end {
        if clip.left <= x && x < clip.right && clip.top <= y && y < clip.bottom {
            let at = canvas.offset(x, y);
            let pixel = &mut canvas.data[at..at + BYTES_PER_PIXEL];
            let d = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
            let mut bytes = rop3(rop, color, 0, d).to_ne_bytes();
            bytes[alpha] = 0xFF;
            pixel.copy_from_slice(&bytes);
            changed = changed.union(&Rect::from_size(x, y, 1, 1));
        }
        let doubled = 2 * error;
        if dy <= doubled {
            error += dy;
            x += step_x;
        }
        if doubled <= dx {
            error += dx;
            y += step_y;
        }
    }

    changed
}

/// Sets the pixels of a 1 bpp glyph mask (rows padded to whole bytes, most significant bit first)
/// to `color`.
///
/// Returns the area that changed.
#[expect(clippy::too_many_arguments, reason = "the mask geometry and the drawing context")]
pub(super) fn draw_mask(
    canvas: &mut Canvas<'_>,
    x: i32,
    y: i32,
    width: usize,
    height: usize,
    mask: &[u8],
    clip: &Rect,
    color: u32,
) -> Rect {
    let width_i32 = i32::try_from(width).unwrap_or(0);
    let height_i32 = i32::try_from(height).unwrap_or(0);
    let area = Rect::from_size(x, y, width_i32, height_i32)
        .intersect(clip)
        .intersect(&canvas.bounds());
    if area.is_empty() {
        return area;
    }

    let stride = width.div_ceil(8);
    let bytes = color.to_ne_bytes();
    for py in area.top..area.bottom {
        let row = usize::try_from(py - y).unwrap_or(0);
        for px in area.left..area.right {
            let column = usize::try_from(px - x).unwrap_or(0);
            let Some(byte) = mask.get(row * stride + column / 8) else {
                continue;
            };
            if byte & (0x80 >> (column % 8)) != 0 {
                let at = canvas.offset(px, py);
                canvas.data[at..at + BYTES_PER_PIXEL].copy_from_slice(&bytes);
            }
        }
    }

    area
}

/// How a shape is painted: the brush, the raster operation and the background mode.
pub(super) struct Paint<'a> {
    pub(super) pattern: &'a Pattern,
    /// A ternary raster operation that does not read a source, as [`rop2_to_rop3`] returns.
    pub(super) rop: u8,
    /// Leaves the pixels a monochrome pattern gives its background color unchanged (TRANSPARENT background mode).
    pub(super) transparent: bool,
}

impl Paint<'_> {
    /// Paints pixel (`x`, `y`), which must lie within the canvas.
    fn pixel(&self, canvas: &mut Canvas<'_>, alpha: usize, x: i32, y: i32) {
        if self.transparent && self.pattern.is_background(x, y) {
            return;
        }
        let at = canvas.offset(x, y);
        let pixel = &mut canvas.data[at..at + BYTES_PER_PIXEL];
        let d = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
        let mut bytes = rop3(self.rop, self.pattern.at(x, y), 0, d).to_ne_bytes();
        bytes[alpha] = 0xFF;
        pixel.copy_from_slice(&bytes);
    }

    /// Paints the pixels `left..right` of row `y`, which must lie within the canvas.
    fn span(&self, canvas: &mut Canvas<'_>, alpha: usize, y: i32, left: i32, right: i32) {
        for x in left..right {
            self.pixel(canvas, alpha, x, y);
        }
    }
}

/// Polygon fill modes ([MS-RDPEGDI] 2.2.2.2.1.1.1.9 Fill Mode (FILL_MODE)).
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FillMode {
    /// ALTERNATE: a point is inside when a ray from it crosses the outline an odd number of times.
    Alternate,
    /// WINDING: a point is inside when the outlines a ray from it crosses do not cancel out.
    Winding,
}

/// Fills the closed polygon through `points`.
///
/// A pixel is inside when its center is, which leaves out the right and bottom edges of a polygon with integer
/// vertices, as GDI's filled shapes do.
///
/// Returns the area that changed.
pub(super) fn fill_polygon(
    canvas: &mut Canvas<'_>,
    format: PixelFormat,
    points: &[(i32, i32)],
    fill_mode: FillMode,
    clip: &Rect,
    paint: &Paint<'_>,
) -> Rect {
    let clip = clip.intersect(&canvas.bounds());
    let (Some(min_y), Some(max_y)) = (
        points.iter().map(|&(_, y)| y).min(),
        points.iter().map(|&(_, y)| y).max(),
    ) else {
        return Rect::from_size(0, 0, 0, 0);
    };
    let alpha = alpha_offset(format);
    let mut changed = Rect::from_size(0, 0, 0, 0);
    let edges = points.iter().zip(points.iter().cycle().skip(1));
    // Where each edge crossing the row starts the pixels to its right, and whether it goes down (1) or up (-1).
    let mut crossings: Vec<(i64, i32)> = Vec::with_capacity(points.len());

    // INVARIANT: a row is crossed at its center, y + 0.5, so rows from max_y on are below every edge.
    for y in clip.top.max(min_y)..clip.bottom.min(max_y) {
        crossings.clear();
        for (&(x0, y0), &(x1, y1)) in edges.clone() {
            let (direction, (xa, ya), (xb, yb)) = match y0.cmp(&y1) {
                core::cmp::Ordering::Less => (1, (x0, y0), (x1, y1)),
                core::cmp::Ordering::Greater => (-1, (x1, y1), (x0, y0)),
                core::cmp::Ordering::Equal => continue,
            };
            if !(ya <= y && y < yb) {
                continue;
            }
            // The edge crosses the row at x = N / (2 * dy), and the first pixel at its right is the first one whose
            // center, x + 0.5, is not left of that.
            // The products of 32-bit coordinates fit in an i128, and the quotient, which lies between xa and xb, in
            // an i64.
            let (xa, ya, dx, dy) = (
                i128::from(xa),
                i128::from(ya),
                i128::from(xb) - i128::from(xa),
                i128::from(yb) - i128::from(ya),
            );
            let n = 2 * xa * dy + (2 * (i128::from(y) - ya) + 1) * dx;
            let x = i64::try_from(ceil_div(n - dy, 2 * dy)).unwrap_or(i64::MAX);
            crossings.push((x, direction));
        }
        crossings.sort_unstable_by_key(|&(x, _)| x);

        let mut winding = 0;
        for (index, pair) in crossings.windows(2).enumerate() {
            let [(left, direction), (right, _)] = [pair[0], pair[1]];
            winding += direction;
            let inside = match fill_mode {
                FillMode::Alternate => index % 2 == 0,
                FillMode::Winding => winding != 0,
            };
            let left = i32::try_from(left.max(i64::from(clip.left))).unwrap_or(i32::MAX);
            let right = i32::try_from(right.min(i64::from(clip.right))).unwrap_or(i32::MIN);
            if inside && left < right {
                paint.span(canvas, alpha, y, left, right);
                changed = changed.union(&Rect {
                    left,
                    top: y,
                    right,
                    bottom: y + 1,
                });
            }
        }
    }

    changed
}

/// Divides, rounding toward positive infinity; `divisor` is positive.
fn ceil_div(dividend: i128, divisor: i128) -> i128 {
    -((-dividend).div_euclid(divisor))
}

/// Draws the ellipse inscribed in the inclusive rectangle from (`left`, `top`) to (`right`, `bottom`): its outline,
/// or, when `filled`, the outline and everything inside it.
///
/// Returns the area that changed.
pub(super) fn ellipse(
    canvas: &mut Canvas<'_>,
    format: PixelFormat,
    (left, top): (i32, i32),
    (right, bottom): (i32, i32),
    filled: bool,
    clip: &Rect,
    paint: &Paint<'_>,
) -> Rect {
    let clip = clip.intersect(&canvas.bounds());
    // INVARIANT: both diameters fit in 16 bits, as coordinates do on the wire, although deltas can carry them further.
    let fits = |low: i32, high: i32| u16::try_from((i64::from(high) - i64::from(low)).unsigned_abs()).is_ok();
    if clip.is_empty() || !fits(left, right) || !fits(top, bottom) {
        return Rect::from_size(0, 0, 0, 0);
    }
    let alpha = alpha_offset(format);
    let in_clip = |x: i64, y: i64| {
        i64::from(clip.left) <= x && x < i64::from(clip.right) && i64::from(clip.top) <= y && y < i64::from(clip.bottom)
    };
    let mut changed = Rect::from_size(0, 0, 0, 0);

    if filled {
        // The leftmost and rightmost outline pixels of each row that both the clip rectangle and the ellipse cover.
        let first_row = clip.top.max(top.min(bottom));
        let end_row = clip.bottom.min(top.max(bottom).saturating_add(1));
        let rows = usize::try_from(i64::from(end_row) - i64::from(first_row)).unwrap_or(0);
        let mut extents: Vec<Option<(i64, i64)>> = vec![None; rows];
        ellipse_outline(left, top, right, bottom, |x, y| {
            let Some(extent) = usize::try_from(y - i64::from(first_row))
                .ok()
                .and_then(|row| extents.get_mut(row))
            else {
                return;
            };
            let (min, max) = extent.get_or_insert((x, x));
            *min = (*min).min(x);
            *max = (*max).max(x);
        });
        for (y, extent) in (first_row..).zip(extents) {
            let Some((min, max)) = extent else {
                continue;
            };
            let left = i32::try_from(min.max(i64::from(clip.left))).unwrap_or(i32::MAX);
            let right = i32::try_from((max + 1).min(i64::from(clip.right))).unwrap_or(i32::MIN);
            if left < right {
                paint.span(canvas, alpha, y, left, right);
                changed = changed.union(&Rect {
                    left,
                    top: y,
                    right,
                    bottom: y + 1,
                });
            }
        }
    } else {
        // The algorithm reaches some pixels twice, and each must be painted once for raster operations such as
        // R2_XORPEN.
        let mut pixels = Vec::new();
        ellipse_outline(left, top, right, bottom, |x, y| {
            if in_clip(x, y) {
                // Per the clip test, both coordinates fit in an i32.
                pixels.push((
                    i32::try_from(y).unwrap_or(i32::MAX),
                    i32::try_from(x).unwrap_or(i32::MAX),
                ));
            }
        });
        pixels.sort_unstable();
        pixels.dedup();
        for (y, x) in pixels {
            paint.pixel(canvas, alpha, x, y);
            changed = changed.union(&Rect::from_size(x, y, 1, 1));
        }
    }

    changed
}

/// Calls `plot` for each pixel of the outline of the ellipse inscribed in an inclusive rectangle, some more than once.
///
/// This is Alois Zingl's `plotEllipseRect`, from "A Rasterizing Algorithm for Drawing Curves" (2012), which FreeRDP's
/// `gdi_Ellipse` also derives from.
/// Its last loop finishes the tips of narrow ellipses up to the rectangle's edges, as in Zingl's later revision.
///
/// The callers keep both diameters within 16 bits.
fn ellipse_outline(left: i32, top: i32, right: i32, bottom: i32, mut plot: impl FnMut(i64, i64)) {
    // Per the diameter bound, every product below fits in an i64, and the loops run at most 2^17 times each.
    let (mut x0, mut y0, mut x1, mut y1) = (i64::from(left), i64::from(top), i64::from(right), i64::from(bottom));
    let mut a = (x1 - x0).abs();
    let b = (y1 - y0).abs();
    let mut b1 = b & 1;
    let mut dx = 4 * (1 - a) * b * b;
    let mut dy = 4 * (b1 + 1) * a * a;
    let mut error = dx + dy + b1 * a * a;

    if x1 < x0 {
        x0 = x1;
        x1 += a;
    }
    if y1 < y0 {
        y0 = y1;
    }
    y0 += (b + 1) / 2;
    y1 = y0 - b1;
    a = 8 * a * a;
    b1 = 8 * b * b;

    loop {
        plot(x1, y0);
        plot(x0, y0);
        plot(x0, y1);
        plot(x1, y1);
        let doubled = 2 * error;
        if doubled <= dy {
            y0 += 1;
            y1 -= 1;
            dy += a;
            error += dy;
        }
        if dx <= doubled || dy < 2 * error {
            x0 += 1;
            x1 -= 1;
            dx += b1;
            error += dx;
        }
        if x1 < x0 {
            break;
        }
    }

    while y0 - y1 <= b {
        plot(x0 - 1, y0);
        plot(x1 + 1, y0);
        y0 += 1;
        plot(x0 - 1, y1);
        plot(x1 + 1, y1);
        y1 -= 1;
    }
}

/// Calls `copy` with each pixel of `rect ∩ area` that a SaveBitmap order stores in the Save Bitmap, and the pixel of
/// the Save Bitmap that holds it.
///
/// [MS-RDPEGDI] 2.2.2.2.1.1.2.12 SaveBitmap places the rectangle at `position`, an area counted in strips of
/// `desktopSaveYGranularity` rows across the 480 pixels of the Save Bitmap.
/// The rectangle is cut into strips of that many rows, stored one after the other and wrapping to the next band of
/// strips at the right edge, as 4.5 Save Bitmap Example shows.
/// Pixels past the end of the Save Bitmap are not stored.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn for_each_saved_pixel(rect: &Rect, area: &Rect, position: u32, mut copy: impl FnMut(i32, i32, usize, usize)) {
    let size = usize::from(ClientCacheLimits::SAVE_BITMAP_SIZE);
    let strip_height = usize::from(ClientCacheLimits::SAVE_BITMAP_Y_GRANULARITY);
    // The Save Bitmap seen as one row of strip columns.
    let columns = size / strip_height * size;
    let (Ok(start), Ok(width)) = (
        usize::try_from(position / u32::from(ClientCacheLimits::SAVE_BITMAP_Y_GRANULARITY)),
        usize::try_from(i64::from(rect.right) - i64::from(rect.left)),
    ) else {
        return;
    };
    let area = rect.intersect(area);
    // INVARIANT: the area lies within `rect`, so its offsets from the top-left corner of `rect` are not negative.
    let (Ok(first_row), Ok(first_offset)) = (
        usize::try_from(i64::from(area.top) - i64::from(rect.top)),
        usize::try_from(i64::from(area.left) - i64::from(rect.left)),
    ) else {
        return;
    };
    for (row, y) in (first_row..).zip(area.top..area.bottom) {
        let Some(first) = (row / strip_height)
            .checked_mul(width)
            .and_then(|offset| offset.checked_add(start))
        else {
            return;
        };
        for (offset, x) in (first_offset..).zip(area.left..area.right) {
            // The width and position come from the server, so the column can lie past the Save Bitmap.
            let column = offset.checked_add(first).filter(|&column| column < columns);
            let Some(column) = column else {
                // The later pixels of this row are further on.
                break;
            };
            copy(x, y, column % size, column / size * strip_height + row % strip_height);
        }
    }
}

/// Stores the pixels of `rect` in the Save Bitmap (SV_SAVEBITS).
pub(super) fn save_bits(canvas: &Canvas<'_>, save: &mut Surface, rect: &Rect, position: u32) {
    for_each_saved_pixel(rect, &canvas.bounds(), position, |x, y, save_x, save_y| {
        let from = canvas.offset(x, y);
        let to = (save_y * save.width + save_x) * BYTES_PER_PIXEL;
        save.data[to..to + BYTES_PER_PIXEL].copy_from_slice(&canvas.data[from..from + BYTES_PER_PIXEL]);
    });
}

/// Draws the pixels of `rect` back from the Save Bitmap (SV_RESTOREBITS), within `clip`.
///
/// Returns the area that changed.
pub(super) fn restore_bits(canvas: &mut Canvas<'_>, save: &Surface, rect: &Rect, position: u32, clip: &Rect) -> Rect {
    let mut changed = Rect::from_size(0, 0, 0, 0);
    let area = clip.intersect(&canvas.bounds());
    for_each_saved_pixel(rect, &area, position, |x, y, save_x, save_y| {
        let from = (save_y * save.width + save_x) * BYTES_PER_PIXEL;
        let to = canvas.offset(x, y);
        canvas.data[to..to + BYTES_PER_PIXEL].copy_from_slice(&save.data[from..from + BYTES_PER_PIXEL]);
        changed = changed.union(&Rect::from_size(x, y, 1, 1));
    });
    changed
}
