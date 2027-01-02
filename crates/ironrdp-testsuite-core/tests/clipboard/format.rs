use ironrdp_cliprdr_format::bitmap::{
    BitmapError, dib_to_png, dibv5_to_png, png_to_cf_dib, png_to_cf_dibv5, validate_dib, validate_dibv5, validate_png,
};
use ironrdp_cliprdr_format::html::{cf_html_to_plain_html, plain_html_to_cf_html, validate_cf_html};
use png::{BitDepth, ColorType, Encoder};

/// Encodes a tiny synthetic PNG for `png_to_cf_dib`/`png_to_cf_dibv5` regression coverage. `pixel`
/// is one sample tuple repeated across every pixel, laid out per `color_type`/`bit_depth`.
fn encode_test_png(color_type: ColorType, bit_depth: BitDepth, pixel: &[u8]) -> Vec<u8> {
    const WIDTH: u32 = 2;
    const HEIGHT: u32 = 2;

    let mut png_bytes = Vec::new();
    {
        let mut encoder = Encoder::new(&mut png_bytes, WIDTH, HEIGHT);
        encoder.set_color(color_type);
        encoder.set_depth(bit_depth);
        let mut writer = encoder.write_header().unwrap();
        let row: Vec<u8> = pixel.repeat(usize::try_from(WIDTH).unwrap());
        let image: Vec<u8> = row.repeat(usize::try_from(HEIGHT).unwrap());
        writer.write_image_data(&image).unwrap();
    }
    png_bytes
}

#[test]
fn dib_to_png_conversion_1() {
    let input = include_bytes!("../../test_data/pdu/clipboard/cf_dib.pdu");
    assert_eq!(validate_dib(input).unwrap(), input.len());
    let png = dib_to_png(input).unwrap();
    let converted = png_to_cf_dib(&png).unwrap();
    assert_eq!(converted, input);
}

const BITFIELDS_DIB: [u8; 68] = [
    40, 0, 0, 0, // Header size.
    2, 0, 0, 0, // Width.
    2, 0, 0, 0, // Height.
    1, 0, 32, 0, // Planes and bit count.
    3, 0, 0, 0, // BI_BITFIELDS.
    16, 0, 0, 0, // Image size.
    0, 0, 0, 0, 0, 0, 0, 0, // Resolution.
    0, 0, 0, 0, 0, 0, 0, 0, // Color counts.
    0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, // Red, green, and blue masks.
    0, 255, 255, 0, 127, 63, 31, 0, // Bottom row.
    255, 255, 0, 0, 255, 0, 255, 0, // Top row.
];

// oracle: spec MS-WMF §2.1.1.3 "BitCount Enumeration" and §2.2.2.3 "BitmapInfoHeader Object".
#[test]
fn dib_bitfields_preserves_pixels_and_logical_length() {
    let mut input = BITFIELDS_DIB.to_vec();
    input.extend_from_slice(&[0xAA, 0xBB]);
    let png = dib_to_png(&input).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height, info.color_type), (2, 2, ColorType::Rgb));
    assert_eq!(
        &pixels[..info.buffer_size()],
        [0, 255, 255, 255, 0, 255, 255, 255, 0, 31, 63, 127]
    );
    assert_eq!(validate_dib(&input).unwrap(), 68);
}

// oracle: regression Devolutions/IronRDP#1940 requires rejecting non-standard mask orders.
#[rstest::rstest]
#[case::red(40)]
#[case::green(44)]
#[case::blue(48)]
fn dib_bitfields_rejects_non_standard_masks(#[case] offset: usize) {
    let mut input = BITFIELDS_DIB;
    input[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());

    assert!(matches!(dib_to_png(&input), Err(BitmapError::Unsupported(_))));
    assert!(matches!(validate_dib(&input), Err(BitmapError::Unsupported(_))));
}

// oracle: spec MS-WMF §2.1.1.3 "BitCount Enumeration" requires three DWORD masks and complete pixels.
#[test]
fn dib_bitfields_rejects_truncated_masks_and_pixels() {
    for len in 40..BITFIELDS_DIB.len() {
        let input = &BITFIELDS_DIB[..len];
        assert!(matches!(dib_to_png(input), Err(BitmapError::InvalidSize)), "{len}");
        assert!(matches!(validate_dib(input), Err(BitmapError::InvalidSize)), "{len}");
    }
}

// oracle: spec MS-WMF §2.1.1.7 "Compression Enumeration" excludes 24-bit BI_BITFIELDS.
#[test]
fn dib_bitfields_rejects_24_bit_pixels() {
    let mut input = BITFIELDS_DIB;
    input[14..16].copy_from_slice(&24u16.to_le_bytes());

    assert!(matches!(dib_to_png(&input), Err(BitmapError::Unsupported(_))));
    assert!(matches!(validate_dib(&input), Err(BitmapError::Unsupported(_))));
}

#[test]
fn dibv5_to_png_conversion_1() {
    let input = include_bytes!("../../test_data/pdu/clipboard/cf_dibv5.pdu");
    assert_eq!(validate_dibv5(input).unwrap(), input.len());
    let png = dibv5_to_png(input).unwrap();
    let converted = png_to_cf_dibv5(&png).unwrap();
    assert_eq!(converted, input);
}

/// `CF_DIBV5` that Windows 11 synthesized after `Clipboard.SetImage` of `WINDOWS_DIBV5_IMAGE`: a 124-byte
/// `BI_BITFIELDS` header with the standard masks, the three masks again, then 32 bytes of bottom-up pixels.
const WINDOWS_DIBV5: &[u8] = include_bytes!("../../test_data/pdu/clipboard/cf_dibv5_bitfields_windows.pdu");

/// The 4x2 image put on the Windows clipboard, top row first.
#[rustfmt::skip]
const WINDOWS_DIBV5_IMAGE: [[u8; 3]; 8] = [
    [255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255],
    [0, 0, 0], [255, 255, 0], [0, 255, 255], [128, 64, 32],
];

/// `WINDOWS_DIBV5` without the masks repeated after the header.
fn windows_dibv5_without_repeated_masks() -> Vec<u8> {
    let mut input = WINDOWS_DIBV5.to_vec();
    input.drain(124..136);
    input
}

/// Decodes a PNG produced by `dibv5_to_png` into its RGB pixels, top row first.
fn png_rgb(png_bytes: &[u8]) -> Vec<[u8; 3]> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.width, info.height, info.color_type), (4, 2, ColorType::Rgba));
    buf.chunks_exact(4)
        .map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect()
}

// oracle: reference CF_DIBV5 captured from the Windows 11 clipboard after `Clipboard.SetImage` of
// `WINDOWS_DIBV5_IMAGE`.
#[test]
fn dibv5_bitfields_skips_masks_repeated_after_the_header() {
    assert_eq!(png_rgb(&dibv5_to_png(WINDOWS_DIBV5).unwrap()), WINDOWS_DIBV5_IMAGE);
    assert_eq!(validate_dibv5(WINDOWS_DIBV5).unwrap(), WINDOWS_DIBV5.len());
}

// oracle: spec Standard Clipboard Formats §CF_DIBV5 ("a BITMAPV5HEADER structure followed by the bitmap color
// space information and the bitmap bits"; the capture embeds no color profile).
#[test]
fn dibv5_bitfields_reads_pixels_right_after_the_header() {
    let input = windows_dibv5_without_repeated_masks();

    assert_eq!(png_rgb(&dibv5_to_png(&input).unwrap()), WINDOWS_DIBV5_IMAGE);
    assert_eq!(validate_dibv5(&input).unwrap(), input.len());
}

// oracle: mutant skipping bytes that equal the masks without checking that a complete bitmap follows them.
#[test]
fn dibv5_bitfields_keeps_first_pixels_equal_to_the_masks() {
    let mut input = windows_dibv5_without_repeated_masks();
    // Pixels are BGRA, so the masks read as red, green and blue.
    input[124..136].copy_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0]);

    // The bitmap is bottom-up: its first pixels start the bottom row.
    let mut expected = WINDOWS_DIBV5_IMAGE;
    expected[4..7].copy_from_slice(&[[255, 0, 0], [0, 255, 0], [0, 0, 255]]);
    assert_eq!(png_rgb(&dibv5_to_png(&input).unwrap()), expected);
}

/// Reads the first pixel's RGBA bytes out of a PNG produced by `dibv5_to_png`, which always emits
/// 8-bit RGBA (it is generated from the already-normalized, alpha-preserving BGRA `DIBV5` bitmap).
fn first_pixel_rgba(png_bytes: &[u8]) -> [u8; 4] {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    // `dibv5_to_png` always emits Rgba (preserve_alpha = true); assert that rather than silently
    // reading past the first pixel if that ever changes.
    assert_eq!(info.color_type, ColorType::Rgba, "expected an RGBA PNG");
    [buf[0], buf[1], buf[2], buf[3]]
}

#[test]
fn png_to_cf_dibv5_expands_grayscale_to_rgba() {
    // Regression test: `decode_png` used to omit `GRAY_TO_RGB`-equivalent handling, leaving a
    // grayscale source as 2-channel `GrayscaleAlpha` while the conversion downstream assumed
    // 4-channel `Rgba`, silently corrupting the output instead of failing.
    let png = encode_test_png(ColorType::Grayscale, BitDepth::Eight, &[128]);
    let dib = png_to_cf_dibv5(&png).expect("grayscale PNG must convert");
    let roundtrip = dibv5_to_png(&dib).unwrap();
    // Gray 128, no tRNS chunk: Replicated into R/G/B, fully opaque alpha.
    assert_eq!(first_pixel_rgba(&roundtrip), [128, 128, 128, 255]);
}

#[test]
fn png_to_cf_dibv5_strips_16_bit_samples() {
    // Regression test: `decode_png` used to omit `STRIP_16`, leaving 16-bit-per-channel samples
    // 16-bit while the conversion downstream assumed 8-bit, silently misreading the buffer.
    let png = encode_test_png(ColorType::Rgb, BitDepth::Sixteen, &[0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc]);
    let dib = png_to_cf_dibv5(&png).expect("16-bit PNG must convert");
    let roundtrip = dibv5_to_png(&dib).unwrap();
    // STRIP_16 keeps the most-significant byte of each big-endian 16-bit sample.
    assert_eq!(first_pixel_rgba(&roundtrip), [0x12, 0x56, 0x9a, 255]);
}

#[test]
fn html_failure() {
    // Empty
    assert!(cf_html_to_plain_html(&[]).is_err());
    // Garbage
    assert!(cf_html_to_plain_html(&[0x00, 0x01, 0x02, 0x03]).is_err());
    // No headers
    assert!(cf_html_to_plain_html(b"hello world").is_err());
    // Headers with fragment size not found
    assert!(cf_html_to_plain_html(b"Version:0.9\r\n<html>nopers</html>").is_err());
    // Out of bounds headers
    assert!(cf_html_to_plain_html(b"StartFragment:999\r\nEndFragment:9999\r\n<html>nopers</html>").is_err());
}

/// `CF_HTML` the way the Windows 11 Photos app writes it with each copied image.
/// Its markers are `<!--StartFragment -->` and `<!--EndFragment -->`, with a space before `-->`.
fn photos_cf_html(start_marker: &str, end_marker: &str) -> Vec<u8> {
    let fragment = "<p><img src=\"file:///C:/Users/user/Pictures/photo.jpg\"></p>";
    let before = format!("<!DOCTYPE><HTML><HEAD></HEAD><BODY>{start_marker}");
    let after = format!("{end_marker}</BODY></HTML>");
    let header_len =
        "Version:1.0\r\nStartHTML:00000000\r\nEndHTML:00000000\r\nStartFragment:00000000\r\nEndFragment:00000000\r\n"
            .len();
    let start_fragment = header_len + before.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + after.len();
    let mut out = format!(
        "Version:1.0\r\nStartHTML:{header_len:08}\r\nEndHTML:{end_html:08}\r\nStartFragment:{start_fragment:08}\r\nEndFragment:{end_fragment:08}\r\n{before}{fragment}{after}"
    )
    .into_bytes();
    out.push(0); // The clipboard data is null-terminated.
    out
}

#[test]
fn cf_html_with_space_before_marker_end_is_read() {
    // oracle: reference Windows 11 Photos app clipboard (marker form and header layout as it writes them)
    let input = photos_cf_html("<!--StartFragment -->", "<!--EndFragment -->");
    assert_eq!(
        cf_html_to_plain_html(&input).unwrap(),
        "<p><img src=\"file:///C:/Users/user/Pictures/photo.jpg\"></p>"
    );
    assert_eq!(validate_cf_html(&input).unwrap(), input.len() - 1);
}

#[test]
fn cf_html_without_fragment_markers_is_rejected() {
    // oracle: mutant accepting any comment around the fragment offsets
    let input = photos_cf_html("<!--Start Fragment-->", "<!--EndFragment-->");
    assert!(cf_html_to_plain_html(&input).is_err());
    let input = photos_cf_html("<!--StartFragment-->", "<!--EndFragment- ->");
    assert!(cf_html_to_plain_html(&input).is_err());
}

#[test]
fn test_cf_html_to_text() {
    let input = include_bytes!("../../test_data/pdu/clipboard/cf_html.pdu");
    let actual = cf_html_to_plain_html(input).unwrap();

    // Validate that the output is valid HTML
    assert!(actual.starts_with("<b>Remote Desktop Protocol</b>"));
    assert!(actual.ends_with("</sup>"));

    // Validate roundtrip
    let cf_html = plain_html_to_cf_html(actual);
    let roundtrip_html_text = cf_html_to_plain_html(cf_html.as_bytes()).unwrap();
    assert_eq!(actual, roundtrip_html_text);

    // Add some padding (CF_HTML is not null-terminated, we need to work with data which is
    // potentially padded with arbitrary fill bytes).
    let mut cf_html = cf_html.into_bytes();
    cf_html.extend_from_slice(&[0xFF; 10]);
    assert_eq!(validate_cf_html(&cf_html).unwrap(), cf_html.len() - 10);
    let roundtrip_html_text = cf_html_to_plain_html(&cf_html).unwrap();
    assert_eq!(actual, roundtrip_html_text);
}

#[test]
fn html_without_context_is_validated_and_trimmed() {
    let fragment = "<b>Remote Desktop Protocol</b>";
    let template =
        "Version:1.0\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n";
    let start_fragment = template.len() + "<!--StartFragment-->".len();
    let end_fragment = start_fragment + fragment.len();
    let mut cf_html = format!(
        "Version:1.0\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n<!--StartFragment-->{fragment}<!--EndFragment-->"
    )
    .into_bytes();
    let payload_len = cf_html.len();
    cf_html.extend_from_slice(b"allocator padding");

    assert_eq!(validate_cf_html(&cf_html).unwrap(), payload_len);
    assert_eq!(cf_html_to_plain_html(&cf_html).unwrap(), fragment);
}

#[test]
fn html_rejects_missing_or_ambiguous_required_headers() {
    let valid = plain_html_to_cf_html("<b>Remote Desktop Protocol</b>");
    let missing_start_html = valid.replacen("StartHTML:", "Unknown:", 1);
    assert!(validate_cf_html(missing_start_html.as_bytes()).is_err());

    let embedded_end_html = valid.replacen("EndHTML:", "UnknownEndHTML:", 1);
    assert!(validate_cf_html(embedded_end_html.as_bytes()).is_err());

    let duplicate_version = format!("Version:1.0\r\n{valid}");
    assert!(validate_cf_html(duplicate_version.as_bytes()).is_err());
}

// oracle: mutant that only looks at the PNG signature, so that a damaged picture is delivered.
#[test]
fn validate_png_accepts_only_a_complete_picture() {
    let png = encode_test_png(ColorType::Rgba, BitDepth::Eight, &[12, 34, 56, 78]);
    validate_png(&png).expect("complete picture");
    for length in [0, 8, png.len() / 2, png.len() - 1] {
        assert!(validate_png(&png[..length]).is_err(), "{length} bytes");
    }
    let mut damaged = png;
    let data = damaged
        .windows(4)
        .position(|name| name == b"IDAT")
        .expect("picture data")
        + 4;
    damaged[data] ^= 0xff;
    assert!(validate_png(&damaged).is_err());
}

// oracle: mutant that lets a small file describe a picture larger than the bitmap formats allow.
#[rstest::rstest]
#[case::widest(10_000, 1, true)]
#[case::too_wide(10_001, 1, false)]
#[case::too_high(1, 10_001, false)]
fn validate_png_limits_the_dimensions(#[case] width: u32, #[case] height: u32, #[case] valid: bool) {
    let mut png = Vec::new();
    let mut encoder = Encoder::new(&mut png, width, height);
    encoder.set_color(ColorType::Grayscale);
    let mut writer = encoder.write_header().unwrap();
    writer
        .write_image_data(&vec![0; usize::try_from(width * height).unwrap()])
        .unwrap();
    writer.finish().unwrap();
    assert_eq!(validate_png(&png).is_ok(), valid);
}
