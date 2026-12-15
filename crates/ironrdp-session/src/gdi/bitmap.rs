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
    /// The layout of uncompressed pixels of `bpp` bits.
    fn of(bpp: u8) -> Option<Self> {
        let layout = match bpp {
            32 => Self::Bgrx32,
            24 => Self::Bgr24,
            16 => Self::Rgb16,
            15 => Self::Rgb15,
            8 => Self::Palette8,
            _ => return None,
        };
        Some(layout)
    }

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

/// Treats 16 bpp pixels as 15 bpp in a 15 bpp session, as FreeRDP does for cached bitmaps.
fn session_bpp(color_depth: u32, bpp: u8) -> u8 {
    if color_depth == 15 && bpp == 16 { 15 } else { bpp }
}

/// How the data of a cached bitmap is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Encoding {
    /// Uncompressed rows, bottom row first.
    Raw,
    /// Interleaved RLE, or RDP 6.0 planar at 32 bpp, bottom row first.
    Compressed,
    /// NSCodec ([MS-RDPNSC]), bottom row first like the other bitmaps of a Cache Bitmap order.
    ///
    /// [MS-RDPNSC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpnsc
    NsCodec,
}

/// The bitmap fields of a Cache Bitmap order.
pub(super) struct BitmapData<'a> {
    pub(super) data: &'a [u8],
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) bpp: u8,
    pub(super) encoding: Encoding,
}

/// A bitmap from a Cache Bitmap order.
#[derive(Clone)]
pub(super) struct CachedBitmap {
    /// The bitmap, with palette indices resolved through the session palette.
    pub(super) surface: Surface,
    /// The palette indices of an 8 bpp bitmap, top row first, which a cached color table can resolve instead.
    pub(super) indices: Option<Vec<u8>>,
}

impl CachedBitmap {
    /// The bitmap with its palette indices resolved through `table`, or as cached when it has none.
    pub(super) fn with_color_table(&self, format: PixelFormat, table: &[[u8; 3]; 256]) -> Option<Surface> {
        let indices = self.indices.as_ref()?;
        let data = indices
            .iter()
            .flat_map(|&index| pixel(format, table[usize::from(index)]).to_ne_bytes())
            .collect();
        Some(Surface {
            width: self.surface.width,
            height: self.surface.height,
            data,
        })
    }
}

/// Decodes the bitmap of a Cache Bitmap order into a top-down surface.
///
/// Returns `None` when the data does not decode to a `width` x `height` bitmap.
pub(super) fn decode_cache_bitmap(
    format: PixelFormat,
    palette: &[[u8; 3]; 256],
    color_depth: u32,
    planar: &mut BitmapStreamDecoder,
    bitmap: &BitmapData<'_>,
) -> Option<CachedBitmap> {
    let &BitmapData {
        data,
        width,
        height,
        bpp,
        encoding,
    } = bitmap;
    let bpp = session_bpp(color_depth, bpp);
    if encoding == Encoding::NsCodec {
        // The decoder returns BGRA rows in the order they are encoded, which is bottom row first here, as FreeRDP's
        // gdi_Bitmap_Decompress reads them (FREERDP_FLIP_VERTICAL), so the rows are reversed.
        let pixels = ironrdp_graphics::nscodec::decode(data, width, height).ok()?;
        let row = usize::from(width) * 4;
        if pixels.len() != row * usize::from(height) || pixels.is_empty() {
            return None;
        }
        let data = pixels
            .chunks_exact(row)
            .rev()
            .flat_map(|row| row.chunks_exact(4))
            .flat_map(|bgra| pixel(format, [bgra[2], bgra[1], bgra[0]]).to_ne_bytes())
            .collect();
        let surface = Surface {
            width: usize::from(width),
            height: usize::from(height),
            data,
        };
        return Some(CachedBitmap { surface, indices: None });
    }
    let compressed = encoding == Encoding::Compressed;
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
        let layout = Layout::of(bpp)?;
        let row = width * layout.bytes_per_pixel();
        let padded = row.next_multiple_of(4);
        // Rows are normally padded to four bytes, except perhaps the last one.
        // Tightly packed data is accepted only at its exact length, so truncated padded data is not misread as it.
        let stride = if padded * (height - 1) + row <= data.len() {
            padded
        } else if row * height == data.len() {
            row
        } else {
            return None;
        };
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
    let mut indices = matches!(layout, Layout::Palette8).then(|| Vec::with_capacity(width * height));
    for y in (0..height).rev() {
        let row = &pixels[y * stride..y * stride + row_bytes];
        if let Some(indices) = &mut indices {
            indices.extend_from_slice(row);
        }
        for source in row.chunks_exact(layout.bytes_per_pixel()) {
            surface
                .data
                .extend_from_slice(&pixel(format, layout.rgb(source, palette)).to_ne_bytes());
        }
    }
    Some(CachedBitmap { surface, indices })
}

/// Converts the pixels of a cached 8x8 color brush (top row first) to `format`.
pub(super) fn brush_pixels(
    format: PixelFormat,
    palette: &[[u8; 3]; 256],
    color_depth: u32,
    bpp: u8,
    data: &[u8],
) -> Option<Box<[u32; 64]>> {
    let layout = Layout::of(session_bpp(color_depth, bpp))?;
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
