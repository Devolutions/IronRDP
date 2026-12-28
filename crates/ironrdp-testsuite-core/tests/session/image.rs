use std::sync::Arc;

use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_session::image::DecodedImage;
use proptest::prelude::*;

fn pixel(image: &DecodedImage, x: usize, y: usize) -> [u8; 4] {
    let offset = (y * usize::from(image.width()) + x) * 4;
    image.data()[offset..offset + 4]
        .try_into()
        .expect("pixel has four channels")
}

/// Every pixel format, top-down and flipped: each pixel of the RGBA source
/// lands in its place with its channels reordered for the format, up to the
/// image's right and bottom edges, and nothing outside the rectangle changes.
#[test]
fn rgba32_lands_in_every_pixel_format() {
    let formats = [
        PixelFormat::ARgb32,
        PixelFormat::XRgb32,
        PixelFormat::ABgr32,
        PixelFormat::XBgr32,
        PixelFormat::BgrA32,
        PixelFormat::BgrX32,
        PixelFormat::RgbA32,
        PixelFormat::RgbX32,
    ];
    let rectangle = InclusiveRectangle {
        left: 1,
        top: 2,
        right: 5,
        bottom: 4,
    };
    let (width, height) = (5, 3);
    let source: Vec<u8> = (0..width * height * 4)
        .map(|i| u8::try_from(i % 251).expect("below u8::MAX"))
        .collect();
    for format in formats {
        for flip in [false, true] {
            let mut image = DecodedImage::new(format, 6, 5);
            image
                .apply_rgba32(&source, &rectangle, flip)
                .expect("rectangle fits the image");
            let [ri, gi, bi, ai] = format.channel_offsets();
            for y in 0..5 {
                for x in 0..6 {
                    let inside = (1..=5).contains(&x) && (2..=4).contains(&y);
                    let expected = if inside {
                        let row = if flip { height - 1 - (y - 2) } else { y - 2 };
                        let i = (row * width + (x - 1)) * 4;
                        let mut pixel = [0; 4];
                        pixel[ri] = source[i];
                        pixel[gi] = source[i + 1];
                        pixel[bi] = source[i + 2];
                        pixel[ai] = source[i + 3];
                        pixel
                    } else {
                        [0; 4]
                    };
                    assert_eq!(pixel(&image, x, y), expected, "{format:?} flip {flip} at ({x}, {y})");
                }
            }
        }
    }
}

// oracle: mutant accept incomplete rows, overlapping pixels or padding beyond the final pixel.
// A 3 by 2 RGBA region has 12 bytes in each row, with a gap only between rows.
#[rstest::rstest]
#[case::missing_last_byte(16, 27)]
#[case::extra_last_byte(16, 29)]
#[case::overlapping_rows(8, 20)]
fn a_strided_region_requires_complete_non_overlapping_rows(#[case] stride: usize, #[case] bytes: usize) {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 3, 2);
    let region = InclusiveRectangle {
        left: 0,
        top: 0,
        right: 2,
        bottom: 1,
    };
    let before = image.data().to_vec();
    let error = image
        .apply_rgba32_strided(&vec![42; bytes], &region, stride)
        .expect_err("source does not fit the two rows");
    assert!(matches!(
        error.kind(),
        ironrdp_session::SessionErrorKind::InvalidBitmapSourceLength
    ));
    assert_eq!(image.data(), before);
}

// oracle: mutant copy padding into the second row or require trailing padding after the final pixel.
#[test]
fn a_strided_region_omits_the_last_rows_padding() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 3, 2);
    let region = InclusiveRectangle {
        left: 0,
        top: 0,
        right: 2,
        bottom: 1,
    };
    let source = [[1; 4], [2; 4], [3; 4], [99; 4], [4; 4], [5; 4], [6; 4]];
    image
        .apply_rgba32_strided(source.as_flattened(), &region, 16)
        .expect("only the first row is padded");
    let pixels = [[1; 4], [2; 4], [3; 4], [4; 4], [5; 4], [6; 4]];
    assert_eq!(image.data(), pixels.as_flattened());
}

proptest! {
    // oracle: mutant an aligned fast path or an odd stride copies padding as pixels.
    // The packed path needs neither a stride nor a padded last row.
    #[test]
    fn strided_pixels_match_packed_pixels(
        (width, height, pixels) in (1u16..=32, 1u16..=24).prop_flat_map(|(w,h)| {
            (Just(w), Just(h), prop::collection::vec(any::<u8>(), usize::from(w) * usize::from(h) * 4))
        }),
        padding in 0usize..=32,
        left in 0u16..=4,
        top in 0u16..=4,
        format in prop::sample::select(vec![PixelFormat::RgbA32, PixelFormat::BgrA32,
            PixelFormat::ARgb32, PixelFormat::XBgr32]),
    ) {
        let region = InclusiveRectangle {
            left,
            top,
            right: left + width - 1,
            bottom: top + height - 1,
        };
        let row_bytes = usize::from(width) * 4;
        let mut padded = Vec::new();
        for row in pixels.chunks_exact(row_bytes) {
            if !padded.is_empty() {
                padded.extend(core::iter::repeat_n(0xa5, padding));
            }
            padded.extend_from_slice(row);
        }
        let mut packed_image = DecodedImage::new(format, width + left + 1, height + top + 1);
        let mut strided_image = DecodedImage::new(format, width + left + 1, height + top + 1);
        let expected = packed_image.apply_rgba32(&pixels, &region, false).unwrap();
        let actual = strided_image.apply_rgba32_strided(&padded, &region, row_bytes + padding).unwrap();
        prop_assert_eq!(actual, expected);
        prop_assert_eq!(strided_image.data(), packed_image.data());
    }
}

// oracle: mutant bringing back what was under a software pointer that has since left the screen
#[test]
fn updates_stay_where_the_pointer_left_the_screen() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 16, 4);
    let pointer = DecodedPointer {
        width: 4,
        height: 4,
        hotspot_x: 0,
        hotspot_y: 0,
        bitmap_data: [9, 9, 9, 255].repeat(16),
    };
    image.update_pointer(Arc::new(pointer)).expect("shows the pointer");
    image.move_pointer(16, 0).expect("moves the pointer off the screen");
    let columns = |left, right| InclusiveRectangle {
        left,
        top: 0,
        right,
        bottom: 3,
    };

    image
        .apply_rgba32(&[1, 1, 1, 255].repeat(8), &columns(0, 1), false)
        .expect("applies");
    image
        .apply_rgba32(&[2, 2, 2, 255].repeat(8), &columns(2, 3), false)
        .expect("applies");
    image.hide_pointer().expect("hides the pointer");

    assert_eq!(
        image.data()[..16],
        [[1; 3], [1; 3], [2; 3], [2; 3]]
            .map(|[r, g, b]| [r, g, b, 255])
            .concat()
    );
}
