//! NSCodec Compressed Bitmap Stream decoding ([\[MS-RDPNSC\] 2.2.2]).
//!
//! The stream arrives in two containers, and both supply its dimensions:
//!
//! - Extended Bitmap Data ([\[MS-RDPBCGR\] 2.2.9.2.1.1]) of a Set Surface Bits or Stream Surface Bits
//!   command, when the client advertised NSCodec in its Bitmap Codecs Capability Set.
//! - A positioned ClearCodec subcodec region ([\[MS-RDPEGFX\] 2.2.4.1.1.3.1]).
//!
//! [\[MS-RDPNSC\] 2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpnsc/412416a7-6721-440d-ac4b-1d1311c85cb5
//! [\[MS-RDPBCGR\] 2.2.9.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/f4ed1422-2eed-4474-bafb-42ab35ad3707
//! [\[MS-RDPEGFX\] 2.2.4.1.1.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/4720bbf2-b369-43d5-8e50-975e4ab7e29d

use ironrdp_core::{DecodeResult, ReadCursor, invalid_field_err};

const HEADER_SIZE: usize = 4 /* LumaPlaneByteCount */
    + 4 /* OrangeChromaPlaneByteCount */
    + 4 /* GreenChromaPlaneByteCount */
    + 4 /* AlphaPlaneByteCount */
    + 1 /* ColorLossLevel */
    + 1 /* ChromaSubsamplingLevel */
    + 2 /* Reserved */;
const RLE_END_DATA_SIZE: usize = 4;

/// Decode an NSCodec compressed bitmap stream of `width` x `height` pixels into top-down BGRA
/// pixels, four bytes per pixel with no row padding.
///
/// The stream uses AYCoCg planes, optionally with 4:2:0 chroma subsampling. Pixels are opaque
/// when the stream carries no alpha plane.
///
/// # Errors
///
/// Returns an error when the header is invalid, the plane lengths disagree with the stream
/// length, or a plane does not decode to the size the dimensions require.
pub fn decode(data: &[u8], width: u16, height: u16) -> DecodeResult<Vec<u8>> {
    #![allow(clippy::similar_names, reason = "Co and Cg are protocol-defined plane names")]

    if data.len() < HEADER_SIZE {
        return Err(invalid_field_err!(
            "bitmapData",
            "NSCodec stream is shorter than its header"
        ));
    }

    let mut header = ReadCursor::new(&data[..HEADER_SIZE]);
    let mut read_len = |field: &'static str| {
        usize::try_from(header.read_u32())
            .map_err(|_| invalid_field_err!(field, "length does not fit in usize", in: header))
    };
    let luma_len = read_len("lumaPlaneByteCount")?;
    let co_len = read_len("orangeChromaPlaneByteCount")?;
    let cg_len = read_len("greenChromaPlaneByteCount")?;
    let alpha_len = read_len("alphaPlaneByteCount")?;
    let color_loss_level = header.read_u8();
    let chroma_subsampling = header.read_u8();

    if !(1..=7).contains(&color_loss_level) {
        return Err(invalid_field_err!("colorLossLevel", "must be in the range 1-7"));
    }
    if chroma_subsampling > 1 {
        return Err(invalid_field_err!("chromaSubsamplingLevel", "must be 0 or 1"));
    }
    if luma_len == 0 || co_len == 0 || cg_len == 0 {
        return Err(invalid_field_err!(
            "planeByteCount",
            "luma and chroma planes must be present"
        ));
    }

    let w = usize::from(width);
    let h = usize::from(height);
    let pixel_count = w
        .checked_mul(h)
        .ok_or_else(|| invalid_field_err!("dimensions", "width * height overflow"))?;
    let (luma_width, chroma_width, chroma_height) = if chroma_subsampling == 0 {
        (w, w, h)
    } else {
        let padded_luma_width = w
            .checked_add(7)
            .ok_or_else(|| invalid_field_err!("dimensions", "padded luma width overflow"))?
            / 8
            * 8;
        let padded_luma_height = h
            .checked_add(1)
            .ok_or_else(|| invalid_field_err!("dimensions", "padded luma height overflow"))?
            / 2
            * 2;
        (padded_luma_width, padded_luma_width / 2, padded_luma_height / 2)
    };
    let luma_size = luma_width
        .checked_mul(h)
        .ok_or_else(|| invalid_field_err!("dimensions", "luma plane size overflow"))?;
    let chroma_size = chroma_width
        .checked_mul(chroma_height)
        .ok_or_else(|| invalid_field_err!("dimensions", "chroma plane size overflow"))?;

    let payload_len = luma_len
        .checked_add(co_len)
        .and_then(|len| len.checked_add(cg_len))
        .and_then(|len| len.checked_add(alpha_len))
        .ok_or_else(|| invalid_field_err!("planeByteCount", "combined plane length overflow"))?;
    let stream_len = HEADER_SIZE
        .checked_add(payload_len)
        .ok_or_else(|| invalid_field_err!("planeByteCount", "combined plane length overflow"))?;
    if data.len() != stream_len {
        return Err(invalid_field_err!(
            "bitmapData",
            "plane lengths do not match stream length"
        ));
    }

    let luma_end = HEADER_SIZE + luma_len;
    let co_end = luma_end + co_len;
    let cg_end = co_end + cg_len;
    let luma = decode_plane(&data[HEADER_SIZE..luma_end], luma_size, "lumaPlaneByteCount")?;
    let co = decode_plane(&data[luma_end..co_end], chroma_size, "orangeChromaPlaneByteCount")?;
    let cg = decode_plane(&data[co_end..cg_end], chroma_size, "greenChromaPlaneByteCount")?;
    let alpha = if alpha_len == 0 {
        None
    } else {
        Some(decode_plane(&data[cg_end..], pixel_count, "alphaPlaneByteCount")?)
    };

    // INVARIANT: neither dimension is zero, because each plane above holds at least one byte.
    let mut pixels = vec![0xFF; pixel_count * 4];
    let upsampled_width = if chroma_subsampling == 0 { 0 } else { chroma_width * 2 };
    let mut upsampled = (vec![0; upsampled_width], vec![0; upsampled_width]);
    for (y, out) in pixels.chunks_exact_mut(w * 4).enumerate() {
        let luma = &luma[y * luma_width..][..w];
        let (co, cg) = if chroma_subsampling == 0 {
            (&co[y * chroma_width..][..w], &cg[y * chroma_width..][..w])
        } else {
            for (plane, row) in [(&co, &mut upsampled.0), (&cg, &mut upsampled.1)] {
                let samples = &plane[y / 2 * chroma_width..][..chroma_width];
                for (pair, sample) in row.chunks_exact_mut(2).zip(samples) {
                    pair.fill(*sample);
                }
            }
            (&upsampled.0[..w], &upsampled.1[..w])
        };

        for (((pixel, &luma), &co), &cg) in out.chunks_exact_mut(4).zip(luma).zip(co).zip(cg) {
            let (red, green, blue) = ycocg_to_rgb(color_loss_level, luma, co, cg);
            pixel.copy_from_slice(&[blue, green, red, 0xFF]);
        }
        if let Some(alpha) = &alpha {
            for (pixel, &alpha) in out.chunks_exact_mut(4).zip(&alpha[y * w..]) {
                pixel[3] = alpha;
            }
        }
    }

    Ok(pixels)
}

fn decode_plane(data: &[u8], expected_len: usize, field: &'static str) -> DecodeResult<Vec<u8>> {
    if data.len() > expected_len {
        return Err(invalid_field_err!(
            field,
            "compressed plane is larger than its raw size"
        ));
    }
    if data.len() == expected_len {
        return Ok(data.to_vec());
    }
    if data.len() < RLE_END_DATA_SIZE {
        return Err(invalid_field_err!(field, "RLE plane is missing its four-byte EndData"));
    }

    let segments_end = data.len() - RLE_END_DATA_SIZE;
    let mut decoded = vec![0; expected_len];
    let mut filled = 0;
    let mut offset = 0;
    while offset < segments_end {
        // INVARIANT: filled <= expected_len
        let value = data[offset];
        offset += 1;

        let run_len = if offset < segments_end && data[offset] == value {
            offset += 1;
            if offset == segments_end {
                return Err(invalid_field_err!(field, "RLE run is missing its length factor"));
            }

            let factor = data[offset];
            offset += 1;
            if factor == u8::MAX {
                if segments_end - offset < 4 {
                    return Err(invalid_field_err!(field, "long RLE run is missing its length factor"));
                }
                let length = usize::try_from(u32::from_le_bytes(
                    data[offset..offset + 4].try_into().expect("4-byte slice"),
                ))
                .map_err(|_| invalid_field_err!(field, "long RLE run length does not fit in usize"))?;
                offset += 4;
                length
            } else {
                usize::from(factor) + 2
            }
        } else {
            // Most segments are single bytes.
            let Some(slot) = decoded.get_mut(filled) else {
                return Err(invalid_field_err!(field, "RLE output exceeds plane size"));
            };
            *slot = value;
            filled += 1;
            continue;
        };

        let new_len = filled
            .checked_add(run_len)
            .ok_or_else(|| invalid_field_err!(field, "RLE output length overflow"))?;
        if new_len > expected_len {
            return Err(invalid_field_err!(field, "RLE output exceeds plane size"));
        }
        decoded[filled..new_len].fill(value);
        filled = new_len;
    }

    if expected_len - filled != RLE_END_DATA_SIZE {
        return Err(invalid_field_err!(field, "RLE output does not fill plane size"));
    }
    decoded[filled..].copy_from_slice(&data[segments_end..]);

    Ok(decoded)
}

fn ycocg_to_rgb(color_loss_level: u8, luma: u8, co: u8, cg: u8) -> (u8, u8, u8) {
    // Combine color-loss recovery (MS-RDPEGDI 3.1.9.1.4) and the AYCoCg inverse
    // transform (MS-RDPEGDI 3.1.9.1.2) without a lossy intermediate division.
    // This is the integer form used by the RDP6 bitmap decoder.
    let chroma_shift = color_loss_level - 1;
    let co = i16::from(co.wrapping_shl(u32::from(chroma_shift)).cast_signed());
    let cg = i16::from(cg.wrapping_shl(u32::from(chroma_shift)).cast_signed());
    let luma = i16::from(luma);
    let t = luma - cg;

    (clamp_u8(t + co), clamp_u8(luma + cg), clamp_u8(t - co))
}

fn clamp_u8(value: i16) -> u8 {
    u8::try_from(value.clamp(0, 255)).expect("value is clamped to u8 range")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(luma: &[u8], co: &[u8], cg: &[u8], alpha: &[u8], color_loss_level: u8, subsampled: bool) -> Vec<u8> {
        let mut data = Vec::with_capacity(HEADER_SIZE + luma.len() + co.len() + cg.len() + alpha.len());
        for plane in [luma, co, cg, alpha] {
            data.extend_from_slice(
                &u32::try_from(plane.len())
                    .expect("test plane length fits")
                    .to_le_bytes(),
            );
        }
        data.extend_from_slice(&[color_loss_level, u8::from(subsampled), 0, 0]);
        data.extend_from_slice(luma);
        data.extend_from_slice(co);
        data.extend_from_slice(cg);
        data.extend_from_slice(alpha);
        data
    }

    // oracle: spec MS-RDPNSC §2.2.2 (a plane whose byte count equals its size is raw)
    // oracle: spec MS-RDPEGDI §3.1.9.1.2 (Y, Co and Cg 0 is black)
    #[test]
    fn decodes_raw_opaque_black_pixel() {
        let data = stream(&[0], &[0], &[0], &[0xFF], 3, false);
        assert_eq!(decode(&data, 1, 1).unwrap(), [0, 0, 0, 0xFF]);
    }

    // oracle: spec MS-RDPNSC §2.2.2.2.1 (run length is RunLengthFactor1 + 2) and §3.1.8.1 (the last four bytes are not encoded)
    #[test]
    fn decodes_rle_plane_with_raw_end_data() {
        let plane = decode_plane(&[0x33, 0x33, 0x02, 1, 2, 3, 4], 8, "test").unwrap();
        assert_eq!(plane, [0x33, 0x33, 0x33, 0x33, 1, 2, 3, 4]);
    }

    // oracle: spec MS-RDPNSC §2.2.2.2.1 (run length is RunLengthFactor1 + 2)
    // oracle: spec MS-RDPEGDI §3.1.9.1.2 (zero chroma gives gray at the luma value)
    #[test]
    fn decodes_rle_luma_plane() {
        let data = stream(&[0x33, 0x33, 0x02, 1, 2, 3, 4], &[0; 8], &[0; 8], &[], 1, false);
        let pixels = decode(&data, 4, 2).unwrap();
        let luma = [0x33, 0x33, 0x33, 0x33, 1, 2, 3, 4];

        for (pixel, luma) in pixels.chunks_exact(4).zip(luma) {
            assert_eq!(pixel, [luma, luma, luma, 0xFF]);
        }
    }

    // oracle: spec MS-RDPNSC §2.2.2.2.1 (RunLengthFactor1 0xFF is followed by a 32-bit RunLengthFactor2)
    #[test]
    fn decodes_long_rle_run() {
        let mut compressed = vec![0x55, 0x55, 0xFF];
        compressed.extend_from_slice(&296u32.to_le_bytes());
        compressed.extend_from_slice(&[1, 2, 3, 4]);
        let plane = decode_plane(&compressed, 300, "test").unwrap();
        assert_eq!(&plane[..296], &[0x55; 296]);
        assert_eq!(&plane[296..], &[1, 2, 3, 4]);
    }

    // oracle: spec MS-RDPNSC §2.2.2.2.1 and §3.1.8.1 (a run of 6 plus 4 end bytes overruns a 9-byte plane)
    #[test]
    fn rejects_rle_overrun() {
        assert!(decode_plane(&[0x33, 0x33, 0x04, 1, 2, 3, 4], 9, "test").is_err());
    }

    // oracle: spec MS-RDPNSC §2.2.2 (the stream starts with a 20-byte header)
    #[test]
    fn rejects_invalid_header() {
        assert!(decode(&[], 1, 1).is_err());
    }

    // oracle: spec MS-RDPNSC §2.2.2 (ColorLossLevel MUST be in the range 1 to 7)
    #[test]
    fn rejects_invalid_color_loss_level() {
        let data = stream(&[0], &[0], &[0], &[], 0, false);
        assert!(decode(&data, 1, 1).is_err());
    }

    // oracle: spec MS-RDPNSC §2.2.2 (the planes hold the byte counts the header gives)
    #[test]
    fn rejects_truncated_payload() {
        let mut data = stream(&[0], &[0], &[0], &[], 1, false);
        data.pop();
        assert!(decode(&data, 1, 1).is_err());
    }

    // oracle: spec MS-RDPNSC §3.1.8.2 (padded planes)
    // oracle: spec MS-RDPEGDI §3.1.9.1.3 (chroma subsampling)
    #[test]
    fn decodes_subsampled_padded_planes() {
        // A 3x3 image with padded 8x3 luma and 4x2 chroma planes. The decoder
        // must address only the original 3x3 image area.
        let data = stream(&[100; 24], &[0; 8], &[0; 8], &[0xFF; 9], 3, true);
        let pixels = decode(&data, 3, 3).unwrap();
        assert_eq!(pixels.len(), 3 * 3 * 4);
        assert!(pixels.chunks_exact(4).all(|pixel| pixel == [100, 100, 100, 0xFF]));
    }

    // oracle: spec MS-RDPEGDI §3.1.9.1.2 (Y 100, Co 10, Cg 0 give red 110, green 100, blue 90)
    #[test]
    fn decodes_no_alpha_bgra_without_channel_swap() {
        let data = stream(&[100], &[10], &[0], &[], 1, false);
        assert_eq!(decode(&data, 1, 1).unwrap(), [90, 100, 110, 0xFF]);
    }

    // oracle: spec MS-RDPEGDI §3.1.9.1.4 (chroma shifts left by ColorLossLevel - 1) and §3.1.9.1.2
    #[test]
    fn restores_chroma_in_a_wrapping_signed_byte() {
        let data = stream(&[93], &[40], &[63], &[], 3, false);
        assert_eq!(decode(&data, 1, 1).unwrap(), [193, 89, 1, 0xFF]);
    }
}
