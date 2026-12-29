use core::fmt;

use bit_field::BitField as _;
use bitflags::bitflags;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_fixed_part_size,
    ensure_size, invalid_field_err,
};
use tracing::warn;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuantQuality {
    pub quantization_parameter: u8,
    pub progressive: bool,
    pub quality: u8,
}

// Manual `Arbitrary` impl: the encoder packs `quantization_parameter` into bits 0..6
// and fails when the value exceeds 6 bits. Mask the field to its wire-allowed range
// so fuzz inputs always round-trip through `Encode`. The other fields use their full
// type range.
#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for QuantQuality {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self {
            quantization_parameter: u.arbitrary::<u8>()? & 0x3F, // 6 bits
            progressive: u.arbitrary()?,
            quality: u.arbitrary()?,
        })
    }
}

impl QuantQuality {
    const NAME: &'static str = "GfxQuantQuality";

    const FIXED_PART_SIZE: usize = 1 /* data */ + 1 /* quality */;
}

impl Encode for QuantQuality {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_fixed_part_size!(in: dst);

        if 0x3F < self.quantization_parameter {
            return Err(invalid_field_err!("quantization_parameter", "must fit in 6 bits", in: dst));
        }

        let mut data = 0u8;
        data.set_bits(0..6, self.quantization_parameter);
        data.set_bit(7, self.progressive);
        dst.write_u8(data);
        dst.write_u8(self.quality);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for QuantQuality {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);

        let data = src.read_u8();
        let qp = data.get_bits(0..6);
        let progressive = data.get_bit(7);
        let quality = src.read_u8();
        Ok(QuantQuality {
            quantization_parameter: qp,
            progressive,
            quality,
        })
    }
}

#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[derive(Clone, PartialEq, Eq)]
pub struct Avc420BitmapStream<'a> {
    /// Region masks encoded as `RDPGFX_RECT16` with exclusive right/bottom bounds.
    pub rectangles: Vec<ExclusiveRectangle>,
    pub quant_qual_vals: Vec<QuantQuality>,
    pub data: &'a [u8],
}

impl fmt::Debug for Avc420BitmapStream<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Avc420BitmapStream")
            .field("rectangles", &self.rectangles)
            .field("quant_qual_vals", &self.quant_qual_vals)
            .field("data_len", &self.data.len())
            .finish()
    }
}

impl Avc420BitmapStream<'_> {
    const NAME: &'static str = "Avc420BitmapStream";

    const FIXED_PART_SIZE: usize = 4 /* nRect */;
}

impl Encode for Avc420BitmapStream<'_> {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());

        // INVARIANT: rectangles.len() == quant_qual_vals.len()
        debug_assert_eq!(self.rectangles.len(), self.quant_qual_vals.len());

        dst.write_u32(cast_length!("len", self.rectangles.len(), in: dst)?);
        for rectangle in &self.rectangles {
            rectangle.encode(dst)?;
        }
        for quant_qual_val in &self.quant_qual_vals {
            quant_qual_val.encode(dst)?;
        }
        dst.write_slice(self.data);

        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        // Each rectangle is 8 bytes and 2 bytes for each quant val
        Self::FIXED_PART_SIZE + self.rectangles.len() * 10 + self.data.len()
    }
}

impl<'de> Decode<'de> for Avc420BitmapStream<'de> {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);

        let num_regions = src.read_u32();
        #[expect(clippy::as_conversions, reason = "num_regions bounded by practical limits")]
        let num_regions_usize = num_regions as usize;
        // Cap pre-allocation against the remaining buffer to avoid OOM from a
        // malicious num_regions: each region needs at least one rectangle
        // (8 bytes) plus one QuantQuality entry (2 bytes). The actual read
        // loop will fail with NotEnoughBytes if num_regions is bogus.
        let per_region = ExclusiveRectangle::ENCODED_SIZE + QuantQuality::FIXED_PART_SIZE;
        let max_possible = src.len() / per_region;
        let bounded_capacity = num_regions_usize.min(max_possible);
        let mut rectangles = Vec::with_capacity(bounded_capacity);
        let mut quant_qual_vals = Vec::with_capacity(bounded_capacity);
        for _ in 0..num_regions {
            rectangles.push(ExclusiveRectangle::decode(src)?);
        }
        for _ in 0..num_regions {
            quant_qual_vals.push(QuantQuality::decode(src)?);
        }
        let data = src.remaining();
        Ok(Avc420BitmapStream {
            rectangles,
            quant_qual_vals,
            data,
        })
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Encoding: u8 {
        const LUMA_AND_CHROMA = 0x00;
        const LUMA = 0x01;
        const CHROMA = 0x02;

        const _ = !0;
    }
}

// Manual `Arbitrary` impl: the encoder packs `encoding.bits()` into 2 bits via
// `set_bits(30..32, ...)` on the Avc444BitmapStream stream-info field. The bitflag
// otherwise accepts any u8 value (via `const _ = !0`), so the bitflags-crate-provided
// derive would generate values that exceed the 2-bit wire range and panic the encoder.
// Mask to 2 bits.
#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for Encoding {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self::from_bits_retain(u.arbitrary::<u8>()? & 0x03))
    }
}

#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Avc444BitmapStream<'a> {
    pub encoding: Encoding,
    pub stream1: Avc420BitmapStream<'a>,
    /// INVARIANT: `Some` exactly when `encoding` is `LUMA_AND_CHROMA`.
    ///
    /// MS-RDPEGFX 2.2.4.5 and 2.2.4.6 carry a second sub-stream for LC 0 and none for LC 1 and 2, and `encode`
    /// rejects a value that breaks this.
    pub stream2: Option<Avc420BitmapStream<'a>>,
}

impl Avc444BitmapStream<'_> {
    const NAME: &'static str = "Avc444BitmapStream";

    const FIXED_PART_SIZE: usize = 4 /* streamInfo */;
}

impl Encode for Avc444BitmapStream<'_> {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_fixed_part_size!(in: dst);

        // LC decides which sub-streams are on the wire (MS-RDPEGFX 2.2.4.5, 2.2.4.6), so the value has to
        // agree with it. A second sub-stream under LC 1 or 2 would be taken for more data in the first one,
        // and LC 0 without one would be cut short.
        if self.stream2.is_some() != (self.encoding == Encoding::LUMA_AND_CHROMA) {
            return Err(invalid_field_err!(
                "stream2",
                "must be present exactly when the encoding is LUMA_AND_CHROMA",
                in: dst
            ));
        }

        // cbAvc420EncodedBitstream1 is the size of the YUV420 frame in the first
        // sub-stream and MUST be zero when there is none (MS-RDPEGFX 2.2.4.5, 2.2.4.6).
        // With LC set to CHROMA the first sub-stream carries only the Chroma420 view.
        //
        // The zero is safe for clients that follow the spec. FreeRDP's client
        // (rdpgfx_decode_AVC444 in channels/rdpgfx/client/rdpgfx_codec.c, checked in
        // 3.32.0) uses this field only when LC is 0 and takes the rest of the command
        // as stream 1 otherwise, and the decoder below accepts both forms, so nothing
        // known depends on the non-zero value. Restoring the sub-stream length would
        // need a client that does.
        let stream1_size = if self.encoding == Encoding::CHROMA {
            0
        } else {
            self.stream1.size()
        };

        let mut stream_info = 0u32;
        stream_info.set_bits(0..30, cast_length!("stream1size", stream1_size, in: dst)?);
        stream_info.set_bits(30..32, self.encoding.bits().into());
        dst.write_u32(stream_info);
        self.stream1.encode(dst)?;
        if let Some(stream) = self.stream2.as_ref() {
            stream.encode(dst)?;
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        let stream2_size = if let Some(stream) = self.stream2.as_ref() {
            stream.size()
        } else {
            0
        };

        Self::FIXED_PART_SIZE + self.stream1.size() + stream2_size
    }
}

impl<'de> Decode<'de> for Avc444BitmapStream<'de> {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);

        let stream_info = src.read_u32();
        let stream_len = stream_info.get_bits(0..30);
        #[expect(clippy::unwrap_used, reason = "2-bit extraction always fits in u8")]
        let encoding_raw: u8 = stream_info.get_bits(30..32).try_into().unwrap();
        // Only 0x00 (LUMA_AND_CHROMA), 0x01 (LUMA), 0x02 (CHROMA) are defined.
        if encoding_raw > 2 {
            return Err(invalid_field_err!("encoding", "reserved encoding value", in: src));
        }
        let encoding = Encoding::from_bits_retain(encoding_raw);

        if stream_len == 0 {
            if encoding == Encoding::LUMA_AND_CHROMA {
                return Err(invalid_field_err!("encoding", "invalid encoding", in: src));
            }

            let stream1 = Avc420BitmapStream::decode(src)?;
            Ok(Avc444BitmapStream {
                encoding,
                stream1,
                stream2: None,
            })
        } else {
            #[expect(clippy::as_conversions, reason = "30-bit value fits in usize")]
            let stream_len = stream_len as usize;
            // Validate that the declared stream length fits in the remaining
            // buffer; src.split_at panics on overflow, so a malformed
            // streamLen field would otherwise crash the decoder. Surfaced
            // by the pdu_decode fuzz target.
            ensure_size!(ctx: Self::NAME, in: src, size: stream_len);
            let (mut stream1, mut stream2) = src.split_at(stream_len);
            let stream1 = Avc420BitmapStream::decode(&mut stream1)?;
            let stream2 = if encoding == Encoding::LUMA_AND_CHROMA {
                Some(Avc420BitmapStream::decode(&mut stream2)?)
            } else {
                None
            };
            Ok(Avc444BitmapStream {
                encoding,
                stream1,
                stream2,
            })
        }
    }
}

// ============================================================================
// Server-side utilities for H.264/AVC encoding
// ============================================================================

/// Region metadata for AVC420 bitmap streams (server-side)
///
/// Describes a rectangular region within the frame along with its
/// H.264 encoding parameters.
///
/// # Example
///
/// ```
/// use ironrdp_egfx::pdu::Avc420Region;
///
/// // Create a region covering a 1920x1080 frame
/// let region = Avc420Region::full_frame(1920, 1080, 22);
/// assert_eq!(region.left, 0);
/// assert_eq!(region.right, 1920);
/// ```
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Avc420Region {
    /// Left edge of the region (inclusive)
    pub left: u16,
    /// Top edge of the region (inclusive)
    pub top: u16,
    /// Right edge of the region (exclusive)
    pub right: u16,
    /// Bottom edge of the region (exclusive)
    pub bottom: u16,
    /// H.264 quantization parameter (0-51, lower = higher quality)
    pub quantization_parameter: u8,
    /// Quality value (0-100)
    pub quality: u8,
}

impl Avc420Region {
    /// Create a region covering the entire frame
    ///
    /// # Arguments
    ///
    /// * `width` - Frame width in pixels
    /// * `height` - Frame height in pixels
    /// * `qp` - H.264 quantization parameter (0-51)
    #[must_use]
    pub fn full_frame(width: u16, height: u16, qp: u8) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
            quantization_parameter: qp,
            quality: 100,
        }
    }

    /// Create a region with custom bounds
    #[must_use]
    pub fn new(left: u16, top: u16, right: u16, bottom: u16, qp: u8, quality: u8) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
            quantization_parameter: qp,
            quality,
        }
    }

    /// Convert to the exclusive `RDPGFX_RECT16` representation for PDU encoding.
    #[must_use]
    pub fn to_rectangle(&self) -> ExclusiveRectangle {
        ExclusiveRectangle {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }

    /// Convert to `QuantQuality` for PDU encoding
    #[must_use]
    pub fn to_quant_quality(&self) -> QuantQuality {
        QuantQuality {
            quantization_parameter: self.quantization_parameter,
            progressive: false,
            quality: self.quality,
        }
    }
}

/// Whether `data` is H.264 AVC format (4-byte big-endian length prefixes)
/// rather than an Annex B byte stream
///
/// MS-RDPEGFX specifies Annex B, so a buffer that starts with a start code
/// (`00 00 01` or `00 00 00 01`) is Annex B. Any other buffer is AVC format
/// if its length prefixes chain exactly to the end of the buffer.
///
/// Checking the chain first would misread valid Annex B: `00 00 01 67`
/// followed by 359 bytes is also a well-formed one-unit AVC buffer. Checking
/// the start code first moves the ambiguity to AVC senders whose first NAL
/// unit is 1 or 256..=511 bytes long, which don't follow the specification.
pub fn is_avc_format(data: &[u8]) -> bool {
    if data.starts_with(&[0x00, 0x00, 0x01]) || data.starts_with(&[0x00, 0x00, 0x00, 0x01]) {
        return false;
    }
    let mut offset = 0usize;
    loop {
        if offset == data.len() {
            return !data.is_empty();
        }
        let Some(len_bytes) = data.get(offset..offset + 4).and_then(|b| <[u8; 4]>::try_from(b).ok()) else {
            return false;
        };
        let next = usize::try_from(u32::from_be_bytes(len_bytes))
            .ok()
            .filter(|&len| len > 0)
            .and_then(|len| (offset + 4).checked_add(len));
        match next {
            Some(next) if next <= data.len() => offset = next,
            _ => return false,
        }
    }
}

/// Convert H.264 AVC format to Annex B format
///
/// OpenH264 and similar decoders consume Annex B format (start code prefixed).
/// MS-RDPEGFX specifies Annex B on the wire, but earlier versions of this
/// crate documented AVC format (length-prefixed NAL units), so senders may
/// still use it. This helper converts AVC input by
/// replacing each 4-byte big-endian length prefix with the 4-byte Annex B
/// start code `[0x00, 0x00, 0x00, 0x01]`.
///
/// ```text
/// AVC:     <4-byte BE length> <NAL> <4-byte BE length> <NAL> ...
/// Annex B: 00 00 00 01 <NAL> 00 00 00 01 <NAL> ...
/// ```
///
/// On malformed input (a NAL length extending past the buffer, or arithmetic
/// overflow on `offset + nal_len`), the conversion stops at the last
/// well-formed NAL unit and discards the remaining bytes.
///
/// # Arguments
///
/// * `data` - H.264 bitstream in AVC format
///
/// # Returns
///
/// H.264 bitstream in Annex B format with 4-byte start codes
///
/// # Example
///
/// ```
/// use ironrdp_egfx::pdu::avc_to_annex_b;
///
/// // Length-prefixed NAL unit (length 3, payload [0x67, 0x42, 0x00])
/// let avc = [0x00, 0x00, 0x00, 0x03, 0x67, 0x42, 0x00];
/// let annex_b = avc_to_annex_b(&avc);
/// assert_eq!(annex_b, [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00]);
/// ```
#[must_use]
pub fn avc_to_annex_b(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    avc_to_annex_b_into(data, &mut out);
    out
}

/// In-place variant of [`avc_to_annex_b`] that writes the conversion result
/// into a caller-provided buffer.
///
/// The caller's buffer is cleared before the conversion begins. This shape
/// lets the caller reuse one allocation across many calls in a hot loop
/// (for example a per-frame decoder pipeline) without per-call allocation.
///
/// See [`avc_to_annex_b`] for the conversion semantics.
pub fn avc_to_annex_b_into(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let mut offset = 0;

    while offset + 4 <= data.len() {
        let nal_len = u32::from_be_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]);

        #[expect(clippy::as_conversions, reason = "NAL length from wire format")]
        let nal_len = nal_len as usize;
        offset += 4;

        let Some(end) = offset.checked_add(nal_len) else {
            warn!(nal_len, offset, "AVC NAL length overflow, discarding remaining data");
            break;
        };
        if end > data.len() {
            warn!(
                nal_len,
                offset,
                data_len = data.len(),
                "AVC NAL extends beyond buffer, discarding remaining data"
            );
            break;
        }

        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&data[offset..offset + nal_len]);
        offset += nal_len;
    }
}

/// Convert H.264 Annex B format to AVC format
///
/// MS-RDPEGFX specifies Annex B (start code prefixed) on the wire, so this is
/// only needed to produce AVC format (length-prefixed NAL units) for
/// consumers that require it.
///
/// ```text
/// Annex B: 00 00 00 01 <NAL> 00 00 00 01 <NAL> ...
/// AVC:     <4-byte BE length> <NAL> <4-byte BE length> <NAL> ...
/// ```
///
/// # Arguments
///
/// * `data` - H.264 bitstream in Annex B format
///
/// # Returns
///
/// H.264 bitstream in AVC format with 4-byte big-endian length prefixes
///
/// # Example
///
/// ```
/// use ironrdp_egfx::pdu::annex_b_to_avc;
///
/// // NAL unit with 3-byte start code
/// let annex_b = [0x00, 0x00, 0x01, 0x67, 0x42, 0x00];
/// let avc = annex_b_to_avc(&annex_b);
/// // Result: [0x00, 0x00, 0x00, 0x03, 0x67, 0x42, 0x00]
/// assert_eq!(avc[0..4], [0, 0, 0, 3]); // 4-byte length = 3
/// ```
#[must_use]
pub fn annex_b_to_avc(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len());
    let mut i = 0;

    while i < data.len() {
        // Find start code (00 00 01 or 00 00 00 01)
        let start;

        if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            start = i + 4;
        } else if i + 3 <= data.len() && data[i..i + 3] == [0, 0, 1] {
            start = i + 3;
        } else {
            i += 1;
            continue;
        }

        // Find next start code or end of data
        let mut end = data.len();
        for j in start..data.len().saturating_sub(2) {
            if data[j..j + 3] == [0, 0, 1] {
                // Could be 3-byte or 4-byte start code
                // Check if there's a leading zero (4-byte)
                if j > 0 && data[j - 1] == 0 {
                    end = j - 1;
                } else {
                    end = j;
                }
                break;
            }
        }

        // Write length-prefixed NAL unit
        let nal_data = &data[start..end];
        if !nal_data.is_empty() {
            // NAL units in H.264 are limited to ~4GB (32-bit length), so truncation is not a concern
            #[expect(
                clippy::cast_possible_truncation,
                clippy::as_conversions,
                reason = "NAL unit length fits in u32"
            )]
            let len = nal_data.len() as u32;
            result.extend_from_slice(&len.to_be_bytes());
            result.extend_from_slice(nal_data);
        }

        // Move to end of current NAL unit; next iteration will find the next start code
        i = end;
    }

    result
}

/// Align a dimension to 16-pixel boundary
///
/// H.264 operates on 16x16 macroblocks. This function rounds up
/// a dimension to the nearest multiple of 16.
///
/// # Example
///
/// ```
/// use ironrdp_egfx::pdu::align_to_16;
///
/// assert_eq!(align_to_16(1920), 1920); // Already aligned
/// assert_eq!(align_to_16(1080), 1088); // Rounded up
/// assert_eq!(align_to_16(1), 16);
/// ```
#[must_use]
pub const fn align_to_16(dimension: u32) -> u32 {
    (dimension + 15) & !15
}

/// Create an owned AVC420 bitmap stream from regions and H.264 data
///
/// This is a helper for server-side frame encoding. It creates
/// the bitmap stream structure that can be embedded in a
/// `WireToSurface1Pdu`.
///
/// # Arguments
///
/// * `regions` - List of regions with their encoding parameters
/// * `h264_data` - H.264 encoded data as an Annex B byte stream, which is the
///   format MS-RDPEGFX specifies for `RFX_AVC420_BITMAP_STREAM`
///
/// # Returns
///
/// Encoded `Avc420BitmapStream` as a byte vector
///
/// # Panics
///
/// Panics if a region's quantization parameter is above 63, the most the 6-bit
/// `qp` field holds.
#[must_use]
pub fn encode_avc420_bitmap_stream(regions: &[Avc420Region], h264_data: &[u8]) -> Vec<u8> {
    let rectangles: Vec<ExclusiveRectangle> = regions.iter().map(Avc420Region::to_rectangle).collect();

    let quant_qual_vals: Vec<QuantQuality> = regions.iter().map(Avc420Region::to_quant_quality).collect();

    let stream = Avc420BitmapStream {
        rectangles,
        quant_qual_vals,
        data: h264_data,
    };

    // Calculate size and encode
    let size = stream.size();
    let mut buf = vec![0u8; size];
    let mut cursor = WriteCursor::new(&mut buf);

    // This should not fail as we pre-allocated the exact size
    stream
        .encode(&mut cursor)
        .expect("encode_avc420_bitmap_stream: encoding failed");

    buf
}

/// Maximum number of NAL units permitted in an `RDPGFX_HEVC_BITMAP_STREAM` size table (`2048 / 4`).
pub const MAX_HEVC_NAL_UNITS: usize = 512;

/// Splits an Annex B HEVC byte stream into per-NAL-unit byte lengths for `RDPGFX_HEVC_BITMAP_STREAM`.
///
/// Each returned length includes its leading `00 00 00 01` or `00 00 01` start code, so the lengths sum to `annex_b.len()`.
/// Returns `None` if `annex_b` does not start with a start code, contains a bare start code with no payload bytes, or contains more than [`MAX_HEVC_NAL_UNITS`] NAL units.
#[must_use]
pub fn split_annex_b_nal_sizes(annex_b: &[u8]) -> Option<Vec<u32>> {
    if annex_b.len() < 4 {
        return None;
    }

    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 2 < annex_b.len() {
        let start_code_len = if i + 3 < annex_b.len()
            && annex_b[i] == 0x00
            && annex_b[i + 1] == 0x00
            && annex_b[i + 2] == 0x00
            && annex_b[i + 3] == 0x01
        {
            Some(4)
        } else if annex_b[i] == 0x00 && annex_b[i + 1] == 0x00 && annex_b[i + 2] == 0x01 {
            Some(3)
        } else {
            None
        };

        if let Some(code_len) = start_code_len {
            if starts.len() == MAX_HEVC_NAL_UNITS {
                return None;
            }
            starts.push((i, code_len));
            i += code_len;
        } else {
            i += 1;
        }
    }

    if starts.first().map(|&(offset, _)| offset) != Some(0) {
        return None;
    }

    let mut sizes = Vec::with_capacity(starts.len());
    for (idx, &(start, start_code_len)) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).map_or(annex_b.len(), |&(next, _)| next);
        let len = end.checked_sub(start)?;
        if len <= start_code_len {
            return None;
        }
        sizes.push(u32::try_from(len).ok()?);
    }

    Some(sizes)
}

/// Encodes an `RDPGFX_HEVC_BITMAP_STREAM` payload for `Codec1Type::Hevc420` or `Codec1Type::Hevc444`.
///
/// See [HEVC bitmap stream] for the wire layout beyond [MS-RDPEGFX]:
/// - `RDPGFX_H264_METABLOCK` (`nRect`, `regionRects`, `quantQualityVals`),
/// - `cbNalSizes` (4-byte LE, `4 * nal_count`, in `4..=2048`),
/// - `nalSize` (`[u32; nal_count]` LE, each length including its Annex B start code),
/// - `frameAttributes` (1 byte, present on `V11_3` and `V11_5` only; bit 0 marks a keyframe),
/// - the raw Annex B HEVC byte stream (`sum(nalSize) == hevc_annex_b.len()`).
///
/// Returns `None` if `hevc_annex_b` fails [`split_annex_b_nal_sizes`].
///
/// [MS-RDPEGFX]: <https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0>
/// [HEVC bitmap stream]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-egfx/PROTOCOL.md#hevc-bitmap-stream
#[must_use]
pub fn encode_hevc_bitmap_stream(
    regions: &[Avc420Region],
    hevc_annex_b: &[u8],
    include_frame_attributes: bool,
    is_keyframe: bool,
) -> Option<Vec<u8>> {
    let nal_sizes = split_annex_b_nal_sizes(hevc_annex_b)?;
    let nal_sizes_bytes = nal_sizes.len().checked_mul(4)?;
    let cb_nal_sizes = u32::try_from(nal_sizes_bytes).ok()?;
    let metablock = encode_avc420_bitmap_stream(regions, &[]);
    let attr_len = usize::from(include_frame_attributes);
    let total_len = metablock
        .len() // RDPGFX_H264_METABLOCK
        .checked_add(4 /* cbNalSizes */)?
        .checked_add(nal_sizes_bytes /* nalSize */)?
        .checked_add(attr_len /* frameAttributes */)?
        .checked_add(hevc_annex_b.len() /* hevcBitstream */)?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&metablock);
    out.extend_from_slice(&cb_nal_sizes.to_le_bytes());
    for size in nal_sizes {
        out.extend_from_slice(&size.to_le_bytes());
    }
    if include_frame_attributes {
        out.push(u8::from(is_keyframe));
    }
    out.extend_from_slice(hevc_annex_b);
    Some(out)
}
