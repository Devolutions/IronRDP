//! ClearCodec bitmap decoder and encoder (MS-RDPEGFX 2.2.4.1).
//!
//! ClearCodec is a mandatory lossless codec for EGFX that uses three-layer
//! compositing (residual BGR RLE, bands with V-bar caching, subcodecs) to
//! efficiently encode text, UI elements, and icons.

mod glyph_cache;
mod vbar_cache;

pub use self::glyph_cache::{GLYPH_CACHE_SIZE, GlyphCache, GlyphEntry};
pub use self::vbar_cache::{FullVBar, ShortVBar, VBarCache};

/// Glyph cache size as u16 for index arithmetic. GLYPH_CACHE_SIZE=4000 fits in u16.
const GLYPH_CACHE_WRAP: u16 = 4_000;

use core::hash::BuildHasher as _;
use std::collections::hash_map::RandomState;

use ironrdp_core::{DecodeResult, ReadCursor, invalid_field_err};
use ironrdp_pdu::codecs::clearcodec::{
    ClearCodecBitmapStream, CompositePayload, FLAG_GLYPH_INDEX, MAX_BAND_HEIGHT, RgbRunSegment, SubcodecId, VBar,
    decode_bands_layer, decode_residual_layer, decode_subcodec_layer,
};

const BGR_BYTES: usize = 3;
const BGRA_BYTES: usize = 4;

/// ClearCodec decoder maintaining persistent cache state across frames.
pub struct ClearCodecDecoder {
    vbar_cache: VBarCache,
    glyph_cache: GlyphCache,
}

impl ClearCodecDecoder {
    pub fn new() -> Self {
        Self {
            vbar_cache: VBarCache::new(),
            glyph_cache: GlyphCache::new(),
        }
    }

    /// Decode a ClearCodec bitmap stream into BGRA pixel data.
    ///
    /// The output buffer is `width * height * 4` bytes in BGRA format.
    /// The caller is responsible for compositing the result onto the target
    /// surface at the destination rectangle.
    ///
    /// **Alpha contract:** ClearCodec is lossless on the three color channels
    /// (B, G, R) per MS-RDPEGFX 2.2.4.1. The wire format does not transmit
    /// alpha. Every painted pixel is opaque. Pixels untouched by all layers
    /// remain zero-initialized. Callers that need to preserve alpha across
    /// the network must transport it separately.
    pub fn decode(&mut self, data: &[u8], width: u16, height: u16) -> DecodeResult<Vec<u8>> {
        let mut src = ReadCursor::new(data);
        let stream = ClearCodecBitmapStream::decode(&mut src)?;

        // Handle cache reset
        if stream.is_cache_reset() {
            self.vbar_cache.reset();
        }

        // Validate glyph index range per spec: 0..3999 inclusive
        if let Some(idx) = stream.glyph_index {
            if idx >= GLYPH_CACHE_WRAP {
                return Err(invalid_field_err!("glyphIndex", "glyph index out of range 0-3999", in: src));
            }
        }

        let w = usize::from(width);
        let h = usize::from(height);
        // width/height are decode() parameters supplied by the caller, not read from
        // src, so an overflow here has no stream position: the None case decode.rs
        // documents for "an integer conversion".
        let pixel_count = w
            .checked_mul(h)
            .ok_or_else(|| invalid_field_err!("dimensions", "width * height overflow"))?;

        // Handle glyph hit: return cached pixel data
        if stream.is_glyph_hit() {
            let glyph_index = stream
                .glyph_index
                .ok_or_else(|| invalid_field_err!("flags", "GLYPH_HIT without GLYPH_INDEX", in: src))?;
            // A cache-state failure, not a stream-position failure (decode.rs's None
            // case): src has already advanced past the whole bitmap stream by this
            // point, so a position here would just report the end of the header.
            let entry = self
                .glyph_cache
                .get(glyph_index)
                .ok_or_else(|| invalid_field_err!("glyphIndex", "glyph cache miss on hit"))?;
            // MS-RDPEGFX 4.1.1.5 stores a glyph as a dimensionless linear pixel stream, so the
            // destination rectangle supplies the shape and any rectangle of the same area is
            // valid (a glyph cached at 2x8 may be hit as 4x4). Only the pixel count has to
            // agree. Dividing the cached length rather than multiplying `pixel_count` keeps this
            // free of overflow: the per-axis cap below has not been applied yet, so
            // `pixel_count` can still be as large as 65535 * 65535, which times four does not
            // fit a 32-bit usize.
            if entry.pixels.len() / 4 != pixel_count {
                return Err(invalid_field_err!(
                    "glyphIndex",
                    "cached glyph area does not match destination",
                    in: src
                ));
            }
            return Ok(entry.pixels.clone());
        }

        // Cap allocation to prevent OOM from adversarial dimensions.
        // MS-RDPEGFX caps surfaces at 32767x32767; the spec does not
        // mandate a separate tile cap. We cap each tile dimension at
        // 8192 (supports 8K displays at 7680x4320 plus headroom). The
        // per-dimension form rather than a per-pixel-count form is
        // important because the original pixel-count cap (8192*8192
        // = 67M) accepted degenerate aspect ratios like 63961x771
        // (49M pixels, under cap) that allocate ~197MB from a few
        // attacker-controlled bytes. Capping each axis directly
        // rejects implausible tile shapes regardless of total area.
        const MAX_DECODE_DIM: u16 = 8192;
        if width > MAX_DECODE_DIM || height > MAX_DECODE_DIM {
            // Same caller-supplied-dimension reasoning as the overflow check above:
            // width/height are decode() parameters, not read from src.
            return Err(invalid_field_err!(
                "dimensions",
                "width or height exceeds 8192-pixel decoder limit"
            ));
        }

        // Decode composite payload
        let mut output = vec![0u8; pixel_count * 4];

        if let Some(ref composite) = stream.composite {
            self.decode_composite(composite, &mut output, width, height)?;
        }

        // Store in glyph cache if applicable (area <= 1024 pixels)
        if stream.flags & FLAG_GLYPH_INDEX != 0 {
            if let Some(glyph_index) = stream.glyph_index {
                if pixel_count <= 1024 {
                    self.glyph_cache.store(
                        glyph_index,
                        GlyphEntry {
                            width,
                            height,
                            pixels: output.clone(),
                        },
                    );
                }
            }
        }

        Ok(output)
    }

    fn decode_composite(
        &mut self,
        composite: &CompositePayload<'_>,
        output: &mut [u8],
        width: u16,
        height: u16,
    ) -> DecodeResult<()> {
        let w = usize::from(width);

        // Layer 1: Residual (BGR RLE) - fills the entire output.
        // Cap pixel writes to the output buffer size to prevent CPU-spin DoS
        // from adversarial run_length values (FreeRDP CVE GHSA-32q9-m5qr-9j2v).
        if !composite.residual_data.is_empty() {
            let segments = decode_residual_layer(composite.residual_data)?;
            let max_offset = output.len();
            let mut offset = 0;
            for seg in &segments {
                // Trim each segment's run_length to the bytes remaining in the
                // output buffer. When a segment's declared run would exceed
                // the buffer, the excess is intentionally dropped (not a
                // parse error) so a single malformed segment cannot CPU-spin
                // the decoder. Subsequent segments are also skipped via the
                // `break` below once the buffer is full.
                let pixels_remaining = (max_offset.saturating_sub(offset)) / 4;
                let effective_run = u32::try_from(pixels_remaining).unwrap_or(u32::MAX).min(seg.run_length);
                for _ in 0..effective_run {
                    output[offset] = seg.blue;
                    output[offset + 1] = seg.green;
                    output[offset + 2] = seg.red;
                    output[offset + 3] = 0xFF; // Alpha
                    offset += 4;
                }
                if offset >= max_offset {
                    break;
                }
            }
        }

        // Layer 2: Bands (V-bar cached columns) - composite on top.
        for band in decode_bands_layer(composite.bands_data)? {
            let band_height = band.y_end - band.y_start + 1;
            let background = [band.blue_bkg, band.green_bkg, band.red_bkg];
            let rows = usize::from(band_height.min(height.saturating_sub(band.y_start)));
            for (col_offset, vbar) in band.vbars.iter().enumerate() {
                // Cache cursors track the wire sequence, including clipped columns.
                let column = self.resolve_vbar(vbar, band_height, background)?;
                let x = usize::from(band.x_start) + col_offset;
                if w <= x || rows == 0 {
                    continue;
                }

                let first = usize::from(band.y_start) * w + x;
                for (dst, bgr) in output[first * BGRA_BYTES..]
                    .chunks_exact_mut(BGRA_BYTES)
                    .step_by(w)
                    .take(rows)
                    .zip(column.chunks_exact(BGR_BYTES))
                {
                    dst.copy_from_slice(&[bgr[0], bgr[1], bgr[2], 0xFF]);
                }
            }
        }

        // Layer 3: Subcodecs - composite on top
        if !composite.subcodec_data.is_empty() {
            let subcodecs = decode_subcodec_layer(composite.subcodec_data)?;
            for sub in &subcodecs {
                Self::decode_subcodec_region(sub, output, width)?;
            }
        }

        Ok(())
    }

    fn resolve_vbar(&mut self, vbar: &VBar<'_>, band_height: u16, background: [u8; 3]) -> DecodeResult<&[u8]> {
        let (index, y_on) = match vbar {
            VBar::CacheHit { index } => {
                // Match FreeRDP's zero-filled column for an empty full cache slot.
                #[expect(clippy::as_conversions, reason = "u16 fits in usize and From is not const")]
                const BLACK: &[u8] = &[0; MAX_BAND_HEIGHT as usize * BGR_BYTES];
                return Ok(self.vbar_cache.full_column(*index, band_height).unwrap_or(BLACK));
            }
            VBar::ShortCacheHit { index, y_on } => (*index, *y_on),
            VBar::ShortCacheMiss(miss) => {
                let index = self
                    .vbar_cache
                    .store_short_column(miss.y_on, miss.y_off_delta, miss.pixel_data);
                (index, miss.y_on)
            }
        };
        // An empty short slot is a background-only column. The reference
        // supplies a fresh yOn, independent of the position used on insertion.
        let len = self.vbar_cache.get_short_vbar(index).map_or(0, |bar| bar.pixel_count);
        if band_height < u16::from(y_on) + u16::from(len) {
            return Err(invalid_field_err!(
                "shortVBarYOn",
                "y_on + pixel_count exceeds band height"
            ));
        }
        Ok(self
            .vbar_cache
            .expand_short_column(index, y_on, band_height, background))
    }

    fn decode_subcodec_region(
        sub: &ironrdp_pdu::codecs::clearcodec::Subcodec<'_>,
        output: &mut [u8],
        surface_width: u16,
    ) -> DecodeResult<()> {
        let sw = usize::from(surface_width);
        let sh = output.len() / (sw * 4).max(1);

        let x_end = usize::from(sub.x_start) + usize::from(sub.width);
        let y_end = usize::from(sub.y_start) + usize::from(sub.height);
        if x_end > sw || y_end > sh {
            return Err(invalid_field_err!("subcodec", "region exceeds surface bounds"));
        }
        let max_bitmap_data_len = usize::from(sub.width)
            .checked_mul(usize::from(sub.height))
            .and_then(|len| len.checked_mul(3))
            .ok_or_else(|| invalid_field_err!("bitmapDataByteCount", "subcodec dimensions overflow"))?;
        if sub.bitmap_data.len() > max_bitmap_data_len {
            return Err(invalid_field_err!(
                "bitmapDataByteCount",
                "subcodec data exceeds region limit"
            ));
        }

        match sub.codec_id {
            SubcodecId::Raw => {
                let w = usize::from(sub.width);
                let h = usize::from(sub.height);
                let expected = w
                    .checked_mul(h)
                    .and_then(|v| v.checked_mul(3))
                    .ok_or_else(|| invalid_field_err!("bitmapData", "raw subcodec dimensions overflow"))?;
                if sub.bitmap_data.len() < expected {
                    return Err(invalid_field_err!("bitmapData", "raw subcodec data too short"));
                }
                for row in 0..h {
                    for col in 0..w {
                        let x = usize::from(sub.x_start) + col;
                        let y = usize::from(sub.y_start) + row;
                        let src_idx = (row * w + col) * 3;
                        let dst_idx = (y * sw + x) * 4;
                        output[dst_idx] = sub.bitmap_data[src_idx];
                        output[dst_idx + 1] = sub.bitmap_data[src_idx + 1];
                        output[dst_idx + 2] = sub.bitmap_data[src_idx + 2];
                        output[dst_idx + 3] = 0xFF;
                    }
                }
            }
            SubcodecId::Rlex => {
                let rlex = ironrdp_pdu::codecs::clearcodec::decode_rlex(sub.bitmap_data)?;
                let w = usize::from(sub.width);
                let h = usize::from(sub.height);
                let pixel_budget = w * h;
                let mut px = 0usize;

                for seg in &rlex.segments {
                    // Run: repeat start_index color for run_length pixels
                    if let Some(color) = rlex.palette.get(usize::from(seg.start_index)) {
                        for _ in 0..seg.run_length {
                            if px >= pixel_budget {
                                break;
                            }
                            let col = px % w;
                            let row = px / w;
                            let x = usize::from(sub.x_start) + col;
                            let y = usize::from(sub.y_start) + row;
                            let dst_idx = (y * sw + x) * 4;
                            if dst_idx + 3 < output.len() {
                                output[dst_idx] = color[0]; // B
                                output[dst_idx + 1] = color[1]; // G
                                output[dst_idx + 2] = color[2]; // R
                                output[dst_idx + 3] = 0xFF;
                            }
                            px += 1;
                        }
                    }

                    // Suite: sequential palette walk from start_index to stop_index
                    for palette_idx in seg.start_index..=seg.stop_index {
                        if px >= pixel_budget {
                            break;
                        }
                        if let Some(color) = rlex.palette.get(usize::from(palette_idx)) {
                            let col = px % w;
                            let row = px / w;
                            let x = usize::from(sub.x_start) + col;
                            let y = usize::from(sub.y_start) + row;
                            let dst_idx = (y * sw + x) * 4;
                            if dst_idx + 3 < output.len() {
                                output[dst_idx] = color[0];
                                output[dst_idx + 1] = color[1];
                                output[dst_idx + 2] = color[2];
                                output[dst_idx + 3] = 0xFF;
                            }
                            px += 1;
                        }
                    }
                }
            }
            SubcodecId::NsCodec => {
                let pixels = crate::nscodec::decode(sub.bitmap_data, sub.width, sub.height)?;
                let w = usize::from(sub.width);
                let h = usize::from(sub.height);

                for row in 0..h {
                    let src_start = row * w * 4;
                    let dst_start = ((usize::from(sub.y_start) + row) * sw + usize::from(sub.x_start)) * 4;
                    output[dst_start..dst_start + w * 4].copy_from_slice(&pixels[src_start..src_start + w * 4]);
                }
            }
        }

        Ok(())
    }
}

impl Default for ClearCodecDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// ClearCodec encoder for server-side bitmap compression.
///
/// Encodes BGRA pixel data into ClearCodec bitmap streams using the residual
/// (BGR RLE) layer. The residual-only strategy gives good compression for
/// solid regions and text without requiring V-bar cache synchronization.
pub struct ClearCodecEncoder {
    seq_number: u8,
    glyph_cache: GlyphCache,
    /// INVARIANT: `glyph_fingerprints[i]` is the fingerprint of the glyph that `glyph_cache` holds at `i`.
    /// Only `store_glyph` writes to either of them.
    /// A wrong fingerprint would only cost a missed match, since `find_glyph_match` compares the pixels.
    glyph_fingerprints: Vec<u64>,
    /// Keyed at random for each encoder, so that no picture can be made whose glyphs all have the same fingerprint.
    fingerprint_key: RandomState,
    next_glyph_index: u16,
    /// The residual layer of the bitmap being encoded, kept for its allocation.
    residual: Vec<u8>,
}

impl ClearCodecEncoder {
    pub fn new() -> Self {
        Self {
            seq_number: 0,
            glyph_cache: GlyphCache::new(),
            glyph_fingerprints: Vec::new(),
            fingerprint_key: RandomState::new(),
            next_glyph_index: 0,
            residual: Vec::new(),
        }
    }

    /// Encode BGRA pixel data into a ClearCodec bitmap stream.
    ///
    /// Input: BGRA pixels in row-major order, `width * height * 4` bytes.
    /// Returns the wire-format ClearCodec bitmap stream ready for
    /// `WireToSurface1Pdu.bitmap_data`.
    ///
    /// **Alpha contract:** ClearCodec is lossless on the three color channels
    /// (B, G, R) per MS-RDPEGFX 2.2.4.1. The wire format does not transmit
    /// alpha; this encoder reads only B, G, R from each input pixel and
    /// discards the alpha byte. Callers that need to preserve alpha across
    /// the network must transport it separately.
    pub fn encode(&mut self, bgra: &[u8], width: u16, height: u16) -> Vec<u8> {
        let w = usize::from(width);
        let h = usize::from(height);
        let pixel_count = w.saturating_mul(h);

        // Bitmaps of up to 1024 pixels go into the glyph cache, unless they are in it already.
        let glyph_index = if pixel_count <= 1024 {
            let fingerprint = self.fingerprint_key.hash_one((width, height, bgra));
            if let Some(hit_index) = self.find_glyph_match(fingerprint, bgra, width, height) {
                return self.encode_glyph_hit(hit_index);
            }
            Some(self.store_glyph(fingerprint, bgra, width, height))
        } else {
            None
        };

        let seq = self.seq_number;
        self.seq_number = seq.wrapping_add(1);

        self.residual.clear();
        encode_runs(bgra, pixel_count, &mut self.residual);

        // Build the wire-format bitmap stream
        let mut out = Vec::with_capacity(2 + 2 + 12 + self.residual.len());
        out.push(if glyph_index.is_some() { FLAG_GLYPH_INDEX } else { 0 });
        out.push(seq);

        if let Some(idx) = glyph_index {
            out.extend_from_slice(&idx.to_le_bytes());
        }

        // Composite payload: residual only (bands=0, subcodec=0)
        // ClearCodec tiles are bounded by EGFX surface limits, so residual
        // data for a single tile is always well within u32 range.
        let residual_len = u32::try_from(self.residual.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&residual_len.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // bandsByteCount
        out.extend_from_slice(&0u32.to_le_bytes()); // subcodecByteCount
        out.extend_from_slice(&self.residual);

        out
    }

    /// Encode a cache reset message (FLAG_CACHE_RESET).
    ///
    /// It resets the two V-bar storage cursors and nothing else, per [MS-RDPEGFX 2.2.4.1] "CLEARCODEC_BITMAP_STREAM".
    /// The glyphs stay stored on both sides, so they are kept here as well.
    ///
    /// [MS-RDPEGFX 2.2.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f6c8a114-eaba-489f-9626-f41ad27a19b1
    pub fn encode_cache_reset(&mut self) -> Vec<u8> {
        let seq = self.seq_number;
        self.seq_number = seq.wrapping_add(1);
        vec![ironrdp_pdu::codecs::clearcodec::FLAG_CACHE_RESET, seq]
    }

    /// The index of the glyph with these pixels and dimensions.
    fn find_glyph_match(&self, fingerprint: u64, bgra: &[u8], width: u16, height: u16) -> Option<u16> {
        for (index, stored) in (0..).zip(&self.glyph_fingerprints) {
            if *stored == fingerprint
                && let Some(entry) = self.glyph_cache.get(index)
                && entry.width == width
                && entry.height == height
                && entry.pixels == bgra
            {
                return Some(index);
            }
        }

        None
    }

    /// Store a glyph in place of the oldest one and return its index.
    fn store_glyph(&mut self, fingerprint: u64, bgra: &[u8], width: u16, height: u16) -> u16 {
        let index = self.next_glyph_index;
        self.next_glyph_index = (index + 1) % GLYPH_CACHE_WRAP;

        self.glyph_cache.store(
            index,
            GlyphEntry {
                width,
                height,
                pixels: bgra.to_vec(),
            },
        );
        match self.glyph_fingerprints.get_mut(usize::from(index)) {
            Some(stored) => *stored = fingerprint,
            None => self.glyph_fingerprints.push(fingerprint),
        }

        index
    }

    fn encode_glyph_hit(&mut self, index: u16) -> Vec<u8> {
        let seq = self.seq_number;
        self.seq_number = seq.wrapping_add(1);

        let flags = FLAG_GLYPH_INDEX | ironrdp_pdu::codecs::clearcodec::FLAG_GLYPH_HIT;
        let mut out = Vec::with_capacity(4);
        out.push(flags);
        out.push(seq);
        out.extend_from_slice(&index.to_le_bytes());
        out
    }
}

impl Default for ClearCodecEncoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Append the runs of the first `pixel_count` pixels, or of all of `bgra` if it holds fewer, as a residual layer.
///
/// Alpha is ignored, since ClearCodec is always opaque.
fn encode_runs(bgra: &[u8], pixel_count: usize, out: &mut Vec<u8>) {
    /// Pixels compared at once where a run is long.
    const STEP: usize = 8;

    let mut rest = &bgra[..pixel_count.min(bgra.len() / BGRA_BYTES) * BGRA_BYTES];

    while let Some((first, mut after)) = rest.split_first_chunk() {
        let wanted = color(first);
        let mut run_length = 1;

        while let Some((step, next)) = after.split_first_chunk::<{ STEP * BGRA_BYTES }>() {
            // Without a branch for each pixel, the compiler turns this into vector instructions.
            #[expect(
                clippy::incompatible_msrv,
                reason = "slice::as_chunks is available in the pinned Rust 1.94 toolchain"
            )]
            let (pixels, _) = step.as_chunks::<BGRA_BYTES>();
            let difference = pixels
                .iter()
                .fold(0, |difference, pixel| difference | (color(pixel) ^ wanted));
            if difference != 0 {
                break;
            }
            run_length += STEP;
            after = next;
        }
        while let Some((pixel, next)) = after.split_first_chunk() {
            if color(pixel) != wanted {
                break;
            }
            run_length += 1;
            after = next;
        }

        let [blue, green, red, _] = *first;
        RgbRunSegment {
            blue,
            green,
            red,
            run_length: u32::try_from(run_length).expect("a bitmap has fewer than 2^32 pixels"),
        }
        .write_to(out);
        rest = after;
    }
}

/// The three color channels of a pixel.
fn color(bgra: &[u8; BGRA_BYTES]) -> u32 {
    u32::from_le_bytes(*bgra) & 0x00FF_FFFF
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::codecs::clearcodec::{FLAG_CACHE_RESET, FLAG_GLYPH_HIT};

    use super::*;

    fn make_residual_only_stream(width: u16, height: u16, blue: u8, green: u8, red: u8) -> Vec<u8> {
        let pixel_count = u32::from(width) * u32::from(height);
        let mut data = Vec::new();

        // Flags=0x00 (no glyph, no cache reset), seq=0x00
        data.push(0x00);
        data.push(0x00);

        // Composite payload header
        // Residual: 4 bytes (1 run segment: BGR + short run)
        let run_length = pixel_count;
        let residual = if run_length < 0xFF {
            vec![blue, green, red, u8::try_from(run_length).unwrap()]
        } else if run_length < 0xFFFF {
            let mut v = vec![blue, green, red, 0xFF];
            v.extend_from_slice(&u16::try_from(run_length).unwrap().to_le_bytes());
            v
        } else {
            let mut v = vec![blue, green, red, 0xFF, 0xFF, 0xFF];
            v.extend_from_slice(&run_length.to_le_bytes());
            v
        };
        let residual_len = u32::try_from(residual.len()).unwrap();

        data.extend_from_slice(&residual_len.to_le_bytes()); // residualByteCount
        data.extend_from_slice(&0u32.to_le_bytes()); // bandsByteCount
        data.extend_from_slice(&0u32.to_le_bytes()); // subcodecByteCount
        data.extend_from_slice(&residual);

        data
    }

    #[test]
    fn decode_solid_red_4x4() {
        let mut decoder = ClearCodecDecoder::new();
        let stream = make_residual_only_stream(4, 4, 0x00, 0x00, 0xFF); // red in BGR
        let pixels = decoder.decode(&stream, 4, 4).unwrap();
        assert_eq!(pixels.len(), 4 * 4 * 4);
        // Check first pixel: BGRA
        assert_eq!(pixels[0], 0x00); // B
        assert_eq!(pixels[1], 0x00); // G
        assert_eq!(pixels[2], 0xFF); // R
        assert_eq!(pixels[3], 0xFF); // A
    }

    #[test]
    fn glyph_cache_round_trip() {
        let mut decoder = ClearCodecDecoder::new();

        // First decode: GLYPH_INDEX set, stores in glyph cache
        let mut stream = Vec::new();
        stream.push(FLAG_GLYPH_INDEX); // flags
        stream.push(0x00); // seq
        stream.extend_from_slice(&42u16.to_le_bytes()); // glyph_index = 42
        // Composite with 1-pixel residual (white)
        let residual = [0xFF, 0xFF, 0xFF, 0x01]; // BGR white, run=1
        stream.extend_from_slice(&4u32.to_le_bytes()); // residual bytes
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands bytes
        stream.extend_from_slice(&0u32.to_le_bytes()); // subcodec bytes
        stream.extend_from_slice(&residual);

        let pixels1 = decoder.decode(&stream, 1, 1).unwrap();
        assert_eq!(pixels1.len(), 4);

        // Second decode: GLYPH_HIT - should return cached data
        let mut hit_stream = Vec::new();
        hit_stream.push(FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT); // flags
        hit_stream.push(0x01); // seq = 1
        hit_stream.extend_from_slice(&42u16.to_le_bytes()); // glyph_index = 42

        let pixels2 = decoder.decode(&hit_stream, 1, 1).unwrap();
        assert_eq!(pixels1, pixels2);
    }

    #[test]
    fn raw_subcodec_decode() {
        let mut decoder = ClearCodecDecoder::new();
        let mut stream = Vec::new();
        stream.push(0x00); // flags
        stream.push(0x00); // seq

        // Composite: no residual, no bands, 1 raw subcodec region
        let mut subcodec_data = Vec::new();
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // x_start
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // y_start
        subcodec_data.extend_from_slice(&2u16.to_le_bytes()); // width
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // height
        subcodec_data.extend_from_slice(&6u32.to_le_bytes()); // 2 pixels * 3 bytes
        subcodec_data.push(0x00); // SubcodecId::Raw
        subcodec_data.extend_from_slice(&[0x00, 0x00, 0xFF]); // pixel 0: red
        subcodec_data.extend_from_slice(&[0xFF, 0x00, 0x00]); // pixel 1: blue

        let subcodec_len = u32::try_from(subcodec_data.len()).unwrap();
        stream.extend_from_slice(&0u32.to_le_bytes()); // residual
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands
        stream.extend_from_slice(&subcodec_len.to_le_bytes()); // subcodec
        stream.extend_from_slice(&subcodec_data);

        let pixels = decoder.decode(&stream, 2, 1).unwrap();
        assert_eq!(pixels.len(), 2 * 4); // 2 pixels * BGRA
        // Pixel 0: red (BGR: 0x00, 0x00, 0xFF)
        assert_eq!(&pixels[0..4], &[0x00, 0x00, 0xFF, 0xFF]);
        // Pixel 1: blue (BGR: 0xFF, 0x00, 0x00)
        assert_eq!(&pixels[4..8], &[0xFF, 0x00, 0x00, 0xFF]);
    }

    #[test]
    fn nscodec_subcodec_blits_positioned_region() {
        let mut decoder = ClearCodecDecoder::new();
        let mut nscodec_data = Vec::new();
        nscodec_data.extend_from_slice(&10u32.to_le_bytes()); // Y
        nscodec_data.extend_from_slice(&10u32.to_le_bytes()); // Co
        nscodec_data.extend_from_slice(&7u32.to_le_bytes()); // Cg
        nscodec_data.extend_from_slice(&0u32.to_le_bytes()); // alpha omitted
        nscodec_data.extend_from_slice(&[1, 0, 0, 0]); // CLL=1, no chroma subsampling
        nscodec_data.extend_from_slice(&[100, 100, 8, 80, 80, 4, 80, 80, 80, 80]); // Y RLE
        nscodec_data.extend_from_slice(&[10, 10, 8, 246, 246, 4, 246, 246, 246, 246]); // Co RLE
        nscodec_data.extend_from_slice(&[0, 0, 14, 0, 0, 0, 0]); // Cg RLE

        let mut subcodec_data = Vec::new();
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // x_start
        subcodec_data.extend_from_slice(&2u16.to_le_bytes()); // y_start
        subcodec_data.extend_from_slice(&5u16.to_le_bytes()); // width
        subcodec_data.extend_from_slice(&4u16.to_le_bytes()); // height
        subcodec_data.extend_from_slice(
            &u32::try_from(nscodec_data.len())
                .expect("test data length fits")
                .to_le_bytes(),
        );
        subcodec_data.push(0x01); // SubcodecId::NsCodec
        subcodec_data.extend_from_slice(&nscodec_data);

        let mut stream = vec![0, 0]; // flags, sequence number
        stream.extend_from_slice(&0u32.to_le_bytes()); // residual
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands
        stream.extend_from_slice(
            &u32::try_from(subcodec_data.len())
                .expect("test data length fits")
                .to_le_bytes(),
        );
        stream.extend_from_slice(&subcodec_data);

        let pixels = decoder.decode(&stream, 7, 7).unwrap();
        let mut expected = vec![0; 7 * 7 * 4];
        for row in 0..4 {
            let pixel = if row < 2 {
                [90, 100, 110, 0xFF]
            } else {
                [90, 80, 70, 0xFF]
            };
            for col in 0..5 {
                let offset = ((row + 2) * 7 + col + 1) * 4;
                expected[offset..offset + 4].copy_from_slice(&pixel);
            }
        }

        assert_eq!(pixels, expected);
    }

    #[test]
    fn rejects_oversized_subcodec_data() {
        let mut subcodec_data = Vec::new();
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // x_start
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // y_start
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // width
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // height
        subcodec_data.extend_from_slice(&4u32.to_le_bytes()); // bitmap data exceeds 3 * width * height
        subcodec_data.push(0x01); // SubcodecId::NsCodec
        subcodec_data.extend_from_slice(&[0; 4]);

        let mut stream = vec![0, 0]; // flags, sequence number
        stream.extend_from_slice(&0u32.to_le_bytes()); // residual
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands
        stream.extend_from_slice(
            &u32::try_from(subcodec_data.len())
                .expect("test data length fits")
                .to_le_bytes(),
        );
        stream.extend_from_slice(&subcodec_data);

        assert!(ClearCodecDecoder::new().decode(&stream, 1, 1).is_err());
    }

    #[test]
    fn cache_reset_clears_vbar_cursors() {
        let mut decoder = ClearCodecDecoder::new();
        // Decode something to advance cursors, then reset
        let stream = make_residual_only_stream(1, 1, 0, 0, 0);
        decoder.decode(&stream, 1, 1).unwrap();

        // Cache reset message
        let reset_data = [FLAG_CACHE_RESET, 0x01]; // flags=CACHE_RESET, seq=1
        let _ = decoder.decode(&reset_data, 0, 0); // zero dimensions, but cache reset still processed
    }

    // --- Encoder tests ---

    #[test]
    fn encode_solid_color_round_trip() {
        let mut enc = ClearCodecEncoder::new();
        let mut dec = ClearCodecDecoder::new();

        // 4x4 solid red (BGRA: 0,0,255,255)
        let bgra: Vec<u8> = (0..16).flat_map(|_| [0x00, 0x00, 0xFF, 0xFF]).collect();

        let wire = enc.encode(&bgra, 4, 4);
        let result = dec.decode(&wire, 4, 4).unwrap();

        assert_eq!(result, bgra);
    }

    #[test]
    fn encode_two_color_stripe_round_trip() {
        let mut enc = ClearCodecEncoder::new();
        let mut dec = ClearCodecDecoder::new();

        // 4x1: 2 red + 2 blue pixels
        let mut bgra = Vec::new();
        bgra.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]); // red
        bgra.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]); // red
        bgra.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]); // blue
        bgra.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]); // blue

        let wire = enc.encode(&bgra, 4, 1);
        let result = dec.decode(&wire, 4, 1).unwrap();

        assert_eq!(result, bgra);
    }

    #[test]
    fn encode_glyph_cache_hit() {
        let mut encoder = ClearCodecEncoder::new();

        // Small 1x1 pixel (fits glyph cache: area=1 <= 1024)
        let bgra = vec![0xFF, 0x00, 0x00, 0xFF]; // blue

        let first = encoder.encode(&bgra, 1, 1);
        let second = encoder.encode(&bgra, 1, 1);

        // Second encode should be a glyph hit (shorter)
        assert!(
            second.len() < first.len(),
            "glyph hit should be shorter than full encode"
        );

        // Both should decode to the same pixels
        let mut decoder = ClearCodecDecoder::new();
        let p1 = decoder.decode(&first, 1, 1).unwrap();
        let p2 = decoder.decode(&second, 1, 1).unwrap();
        assert_eq!(p1, p2);
        assert_eq!(p1, bgra);
    }

    #[test]
    fn encode_sequence_numbers_increment() {
        let mut encoder = ClearCodecEncoder::new();
        let bgra = vec![0x00, 0x00, 0x00, 0xFF]; // 1x1 black

        let e1 = encoder.encode(&bgra, 1, 1);
        let e2 = encoder.encode(&bgra, 1, 1);

        // Seq numbers are at byte offset 1
        // First frame starts with glyph_index flag + seq=0
        assert_eq!(e1[1], 0x00);
        // Second is glyph hit: seq=1
        assert_eq!(e2[1], 0x01);
    }

    #[test]
    fn encode_cache_reset() {
        let mut encoder = ClearCodecEncoder::new();
        let reset = encoder.encode_cache_reset();

        let mut decoder = ClearCodecDecoder::new();
        let _ = decoder.decode(&reset, 0, 0);
        // Just verifies it doesn't error
    }

    // oracle: mutant that takes any glyph with the same fingerprint.
    #[test]
    fn glyphs_with_one_fingerprint_are_told_apart() {
        const FINGERPRINT: u64 = 7;
        let glyphs = [([1u8; 16], 2, 2), ([2u8; 16], 2, 2), ([1u8; 16], 4, 1)];

        let mut encoder = ClearCodecEncoder::new();
        for (index, (pixels, width, height)) in (0..).zip(&glyphs) {
            assert_eq!(encoder.find_glyph_match(FINGERPRINT, pixels, *width, *height), None);
            assert_eq!(encoder.store_glyph(FINGERPRINT, pixels, *width, *height), index);
        }
        for (index, (pixels, width, height)) in (0..).zip(&glyphs) {
            assert_eq!(
                encoder.find_glyph_match(FINGERPRINT, pixels, *width, *height),
                Some(index)
            );
        }
    }

    // oracle: mutant with one key for every encoder.
    #[test]
    fn each_encoder_has_a_fingerprint_key_of_its_own() {
        let fingerprint = || ClearCodecEncoder::new().fingerprint_key.hash_one([1u8; 16]);
        assert_ne!(fingerprint(), fingerprint());
    }

    proptest::proptest! {
        // oracle: reference the runs counted pixel by pixel.
        #[test]
        fn runs_agree_with_single_pixels(
            colors in proptest::collection::vec((0usize..3, 1usize..40), 0..40),
            alphas in proptest::collection::vec(proptest::num::u8::ANY, 1..7),
            extra_bytes in 0usize..4,
            pixel_count in 0usize..1000,
        ) {
            // The three colors differ in one channel each.
            const COLORS: [[u8; 3]; 3] = [[0x10, 0x20, 0x30], [0x10, 0x20, 0x31], [0x11, 0x20, 0x30]];
            let pixels: Vec<[u8; 3]> = colors
                .iter()
                .flat_map(|(color, length)| core::iter::repeat_n(COLORS[*color], *length))
                .collect();
            let mut bgra: Vec<u8> = pixels
                .iter()
                .zip(alphas.iter().cycle())
                .flat_map(|([blue, green, red], alpha)| [*blue, *green, *red, *alpha])
                .collect();
            bgra.extend(core::iter::repeat_n(0x10, extra_bytes));

            let mut expected: Vec<([u8; 3], u32)> = Vec::new();
            for pixel in pixels.iter().take(pixel_count) {
                match expected.last_mut() {
                    Some((color, length)) if color == pixel => *length += 1,
                    _ => expected.push((*pixel, 1)),
                }
            }

            let mut residual = Vec::new();
            encode_runs(&bgra, pixel_count, &mut residual);
            let actual: Vec<([u8; 3], u32)> = decode_residual_layer(&residual)
                .unwrap()
                .iter()
                .map(|run| ([run.blue, run.green, run.red], run.run_length))
                .collect();
            proptest::prop_assert_eq!(actual, expected);
        }
    }
}
