//! Decoding of the bitmaps carried by Cache Bitmap orders.

use ironrdp_graphics::color_conversion::{rdp_15bit_to_rgb, rdp_16bit_to_rgb};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::rdp6::BitmapStreamDecoder;
use ironrdp_graphics::rle::{self, RlePixelFormat};

use super::raster::{BYTES_PER_PIXEL, Surface, pixel};

/// How the pixels of a decoded bitmap are laid out.
#[derive(Clone, Copy)]
enum Layout {
    /// Blue, green, red.
    Bgr24,
    /// Blue, green, red, unused.
    Bgrx32,
    /// Red, green, blue (RDP 6.0 planar output).
    Rgb24,
    Rgb16,
    Rgb15,
    Palette8,
}

impl Layout {
    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgr24 | Self::Rgb24 => 3,
            Self::Bgrx32 => 4,
            Self::Rgb16 | Self::Rgb15 => 2,
            Self::Palette8 => 1,
        }
    }

    fn rgb(self, bytes: &[u8], palette: &[[u8; 3]; 256]) -> [u8; 3] {
        match self {
            Self::Bgr24 | Self::Bgrx32 => [bytes[2], bytes[1], bytes[0]],
            Self::Rgb24 => [bytes[0], bytes[1], bytes[2]],
            Self::Rgb16 => rdp_16bit_to_rgb(u16::from_le_bytes([bytes[0], bytes[1]])),
            Self::Rgb15 => rdp_15bit_to_rgb(u16::from_le_bytes([bytes[0], bytes[1]])),
            Self::Palette8 => palette[usize::from(bytes[0])],
        }
    }
}

/// Decodes the bitmap of a Cache Bitmap (Revision 1 or 2) order into a top-down surface.
///
/// Returns `None` when the data does not decode to a `width` x `height` bitmap.
#[expect(clippy::too_many_arguments, reason = "the bitmap fields and the decoding context")]
pub(super) fn decode_cache_bitmap(
    data: &[u8],
    width: u16,
    height: u16,
    bpp: u8,
    compressed: bool,
    palette: &[[u8; 3]; 256],
    planar: &mut BitmapStreamDecoder,
    format: PixelFormat,
) -> Option<Surface> {
    let width = usize::from(width);
    let height = usize::from(height);
    if width == 0 || height == 0 {
        return None;
    }

    let mut buffer = Vec::new();
    let (pixels, layout, stride): (&[u8], Layout, usize) = if compressed && bpp == 32 {
        planar
            .decode_bitmap_stream_to_rgb24(data, &mut buffer, width, height)
            .ok()?;
        (&buffer, Layout::Rgb24, width * 3)
    } else if compressed {
        let layout = match rle::decompress(data, &mut buffer, width, height, usize::from(bpp)).ok()? {
            RlePixelFormat::Rgb24 => Layout::Bgr24,
            RlePixelFormat::Rgb16 => Layout::Rgb16,
            RlePixelFormat::Rgb15 => Layout::Rgb15,
            RlePixelFormat::Rgb8 => Layout::Palette8,
        };
        (&buffer, layout, width * layout.bytes_per_pixel())
    } else {
        let layout = match bpp {
            32 => Layout::Bgrx32,
            24 => Layout::Bgr24,
            16 => Layout::Rgb16,
            15 => Layout::Rgb15,
            8 => Layout::Palette8,
            _ => return None,
        };
        let row = width * layout.bytes_per_pixel();
        let padded = row.next_multiple_of(4);
        // Rows are normally padded to four bytes; accept tightly packed data as well.
        let stride = if padded * height <= data.len() { padded } else { row };
        (data, layout, stride)
    };

    let row_bytes = width * layout.bytes_per_pixel();
    if stride < row_bytes || pixels.len() < stride * (height - 1) + row_bytes {
        return None;
    }

    // Every source is stored bottom row first.
    let mut surface = Surface {
        width,
        height,
        data: Vec::with_capacity(width * height * BYTES_PER_PIXEL),
    };
    for y in (0..height).rev() {
        let row = &pixels[y * stride..y * stride + row_bytes];
        for source in row.chunks_exact(layout.bytes_per_pixel()) {
            surface
                .data
                .extend_from_slice(&pixel(format, layout.rgb(source, palette)).to_ne_bytes());
        }
    }
    Some(surface)
}

/// Converts the pixels of a cached color brush (top row first) to `format`.
pub(super) fn brush_pixels(
    data: &[u8],
    bpp: u8,
    color_depth: u32,
    palette: &[[u8; 3]; 256],
    format: PixelFormat,
) -> Option<Box<[u32; 64]>> {
    let layout = match bpp {
        8 => Layout::Palette8,
        // A 16 bpp brush is RGB555 in a 15 bpp session.
        16 if color_depth == 15 => Layout::Rgb15,
        16 => Layout::Rgb16,
        24 => Layout::Bgr24,
        32 => Layout::Bgrx32,
        _ => return None,
    };
    let mut pixels = Box::new([0u32; 64]);
    let chunks = data.chunks_exact(layout.bytes_per_pixel());
    if chunks.len() < 64 {
        return None;
    }
    for (out, source) in pixels.iter_mut().zip(chunks) {
        *out = pixel(format, layout.rgb(source, palette));
    }
    Some(pixels)
}
