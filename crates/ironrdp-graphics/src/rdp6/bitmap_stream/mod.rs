mod decoder;
mod encoder;

pub use decoder::*;
pub use encoder::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer_from_bmp(bmp_image: &[u8], width: usize, height: usize) -> Vec<u8> {
        let expected_bmp = bmp::from_reader(&mut std::io::Cursor::new(bmp_image)).unwrap();

        let mut expected_buffer = vec![0; width * height * 3];
        for (idx, (x, y)) in expected_bmp.coordinates().enumerate() {
            let pixel = expected_bmp.get_pixel(x, y);

            let offset = idx * 3;
            expected_buffer[offset] = pixel.r;
            expected_buffer[offset + 1] = pixel.g;
            expected_buffer[offset + 2] = pixel.b;
        }

        expected_buffer
    }

    fn assert_decoded_image(pdu: &[u8], expected_bmp: &[u8], width: usize, height: usize) {
        let expected_buffer = buffer_from_bmp(expected_bmp, width, height);

        let mut actual = Vec::new();
        BitmapStreamDecoder::default()
            .decode_bitmap_stream_to_rgb24(pdu, &mut actual, width, height)
            .unwrap();

        assert_eq!(actual.as_slice(), expected_buffer.as_slice());

        // oracle: mutant overwriting the caller's prefix or appending more than one RGBA image.
        let mut rgba = vec![0xAB];
        BitmapStreamDecoder::default()
            .decode_bitmap_stream_to_rgba32(pdu, &mut rgba, width, height)
            .unwrap();
        assert_eq!(rgba[0], 0xAB);
        assert_eq!(rgba.len(), 1 + width * height * 4);
        for (pixel, rgb) in rgba[1..].chunks_exact(4).zip(expected_buffer.chunks_exact(3)) {
            // The RGB components come from the BMP named on each case.
            assert_eq!(&pixel[..3], rgb);
            // oracle: mutant using the encoded alpha instead of an opaque destination.
            assert_eq!(pixel[3], 255);
        }
    }

    // oracle: reference crates/ironrdp-graphics/src/rdp6/test_assets/32x64_rgb_raw.bmp
    #[test]
    fn decode_32x64_rgb_raw() {
        // RGB (No alpha), no RLE
        assert_decoded_image(
            include_bytes!("../test_assets/32x64_rgb_raw.bin"),
            include_bytes!("../test_assets/32x64_rgb_raw.bmp"),
            32,
            64,
        );
    }

    // oracle: reference crates/ironrdp-graphics/src/rdp6/test_assets/64x24_argb_rle.bmp
    #[test]
    fn decode_64x24_argb_rle() {
        // ARGB (With alpha), RLE
        assert_decoded_image(
            include_bytes!("../test_assets/64x24_argb_rle.bin"),
            include_bytes!("../test_assets/64x24_argb_rle.bmp"),
            64,
            24,
        );
    }

    // oracle: reference crates/ironrdp-graphics/src/rdp6/test_assets/64x64_aycocg_rle.bmp
    #[test]
    fn decode_64x64_aycocg_rle() {
        // AYCoCg (With alpha), RLE, no chroma subsampling
        assert_decoded_image(
            include_bytes!("../test_assets/64x64_aycocg_rle.bin"),
            include_bytes!("../test_assets/64x64_aycocg_rle.bmp"),
            64,
            64,
        );
    }

    // oracle: reference crates/ironrdp-graphics/src/rdp6/test_assets/64x64_ycocg_rle_ss.bmp
    #[test]
    fn decode_64x64_ycocg_rle_ss() {
        // AYCoCg (No alpha), RLE, with chroma subsampling
        assert_decoded_image(
            include_bytes!("../test_assets/64x64_ycocg_rle_ss.bin"),
            include_bytes!("../test_assets/64x64_ycocg_rle_ss.bmp"),
            64,
            64,
        );
    }

    // oracle: reference crates/ironrdp-graphics/src/rdp6/test_assets/64x35_ycocg_rle_ss.bmp
    #[test]
    fn decode_64x35_ycocg_rle_ss() {
        // AYCoCg (No alpha), RLE, with chroma subsampling + odd resolution
        assert_decoded_image(
            include_bytes!("../test_assets/64x35_ycocg_rle_ss.bin"),
            include_bytes!("../test_assets/64x35_ycocg_rle_ss.bmp"),
            64,
            35,
        );
    }

    // oracle: reference crates/ironrdp-graphics/src/rdp6/test_assets/64x64_ycocg_raw_ss.bmp
    #[test]
    fn decode_64x64_ycocg_raw_ss() {
        // AYCoCg (No alpha), no RLE, with chroma subsampling
        assert_decoded_image(
            include_bytes!("../test_assets/64x64_ycocg_raw_ss.bin"),
            include_bytes!("../test_assets/64x64_ycocg_raw_ss.bmp"),
            64,
            64,
        );
    }

    fn assert_encoded_image(expected_pdu: &[u8], bmp: &[u8], width: usize, height: usize, rle: bool) {
        let image = buffer_from_bmp(bmp, width, height);

        let mut pdu = vec![0; width * height * 4 + 2];
        let written = BitmapStreamEncoder::new(width, height)
            .encode_bitmap::<RgbChannels>(&image, &mut pdu, rle)
            .unwrap();

        // last byte is padding when !rle
        assert_eq!(&pdu[0..written - 1], &expected_pdu[0..written - 1]);
    }

    fn encode_decode_test(bmp: &[u8], width: usize, height: usize, rle: bool) {
        let image = buffer_from_bmp(bmp, width, height);

        let mut pdu = vec![0; width * height * 4 + 2];
        let written = BitmapStreamEncoder::new(width, height)
            .encode_bitmap::<RgbChannels>(&image, &mut pdu, rle)
            .unwrap();

        let mut actual = Vec::new();
        BitmapStreamDecoder::default()
            .decode_bitmap_stream_to_rgb24(&pdu[..written], &mut actual, width, height)
            .unwrap();

        assert_eq!(&image.as_slice(), &actual.as_slice());
    }

    #[test]
    fn encode_32x64_rgb_raw() {
        // RGB (No alpha), no RLE
        assert_encoded_image(
            include_bytes!("../test_assets/32x64_rgb_raw.bin"),
            include_bytes!("../test_assets/32x64_rgb_raw.bmp"),
            32,
            64,
            false,
        );
    }

    #[test]
    fn encode_decode_32x64_rgb_raw() {
        // RGB (No alpha), no RLE
        encode_decode_test(include_bytes!("../test_assets/32x64_rgb_raw.bmp"), 32, 64, false);
    }

    #[test]
    fn encode_decode_32x64_rgb_rle() {
        // RGB (No alpha), with RLE
        encode_decode_test(include_bytes!("../test_assets/32x64_rgb_raw.bmp"), 32, 64, true);
    }

    #[test]
    fn encode_decode_64x24_rgb_raw() {
        // RGB (No alpha), no RLE
        encode_decode_test(include_bytes!("../test_assets/64x24_argb_rle.bmp"), 32, 64, false);
    }

    #[test]
    fn encode_decode_64x24_rgb_rle() {
        // RGB (No alpha), with RLE
        encode_decode_test(include_bytes!("../test_assets/64x24_argb_rle.bmp"), 32, 64, true);
    }

    #[test]
    fn encode_decode_64x64_rgb_raw() {
        // RGB (No alpha), no RLE
        encode_decode_test(include_bytes!("../test_assets/64x64_aycocg_rle.bmp"), 64, 64, false);
    }

    #[test]
    fn encode_decode_64x64_rgb_rle() {
        // RGB (No alpha), with RLE
        encode_decode_test(include_bytes!("../test_assets/64x64_aycocg_rle.bmp"), 64, 64, true);
    }

    /// An encoded alpha plane is announced in the header ([MS-RDPEGDI] 2.2.2.5.1: NA clear), so a
    /// decoder reads the color planes after it rather than in its place.
    fn encode_decode_alpha_test(rle: bool) {
        let (width, height) = (64, 64);
        let rgb = buffer_from_bmp(include_bytes!("../test_assets/64x64_aycocg_rle.bmp"), width, height);
        let rgba: Vec<u8> = rgb
            .chunks_exact(3)
            .enumerate()
            .flat_map(|(index, pixel)| [pixel[0], pixel[1], pixel[2], u8::try_from(index % 256).unwrap()])
            .collect();

        let mut pdu = vec![0; width * height * 4 + 2];
        let written = BitmapStreamEncoder::new(width, height)
            .encode_bitmap_alpha::<RgbAChannels>(&rgba, &mut pdu, rle)
            .unwrap();
        assert_eq!(pdu[0] & 0x20, 0, "the NA bit must be clear when an alpha plane follows");

        let mut actual = Vec::new();
        BitmapStreamDecoder::default()
            .decode_bitmap_stream_to_rgb24(&pdu[..written], &mut actual, width, height)
            .unwrap();
        assert_eq!(rgb, actual);
    }

    #[test]
    fn encode_decode_64x64_rgba_raw() {
        encode_decode_alpha_test(false);
    }

    #[test]
    fn encode_decode_64x64_rgba_rle() {
        encode_decode_alpha_test(true);
    }
}
