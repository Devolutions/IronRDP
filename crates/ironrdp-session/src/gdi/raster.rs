//! Raster operations on 32-bit surfaces.
//!
//! Pixels stay in the framebuffer's byte order.
//! Raster operations are bitwise, so they apply to the four bytes of a pixel at once whatever the
//! channel order; the alpha byte is then set to opaque.

use ironrdp_graphics::image_processing::PixelFormat;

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
    fn at(&self, x: i32, y: i32) -> u32 {
        let index = |value: i32, origin: i32| usize::try_from((value - origin).rem_euclid(8)).unwrap_or(0);
        match self {
            Self::Solid(pixel) => *pixel,
            Self::Mono {
                rows,
                fore,
                back,
                origin,
            } => {
                let row = rows[index(y, origin.1)];
                if row & (0x80 >> index(x, origin.0)) != 0 {
                    *back
                } else {
                    *fore
                }
            }
            Self::Color { pixels, origin } => pixels[index(y, origin.1) * 8 + index(x, origin.0)],
        }
    }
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
