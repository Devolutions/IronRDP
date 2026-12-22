use ironrdp_egfx::decode::{DecodedFrame, Yuv420Frame};
use ironrdp_pdu::geometry::ExclusiveRectangle;

#[test]
fn getters_return_constructor_inputs() {
    let data = vec![0u8; 2 * 3 * 4];
    let frame = DecodedFrame::new(data.clone(), 2, 3);
    assert_eq!(frame.data(), data.as_slice());
    assert_eq!(frame.width(), 2);
    assert_eq!(frame.height(), 3);
}

#[test]
fn into_data_yields_owned_buffer() {
    let data = vec![0xAAu8; 4 * 4 * 4];
    let frame = DecodedFrame::new(data.clone(), 4, 4);
    assert_eq!(frame.into_data(), data);
}

// oracle: mutant planes accepted that are narrower or shorter than the picture
#[test]
fn yuv420_planes_must_cover_the_picture() {
    // A 4x2 picture has 2x1 chroma planes.
    let planes = |luma: usize, chroma: usize| (vec![0u8; luma], vec![0u8; chroma], vec![0u8; chroma]);

    let (y, u, v) = planes(4 * 2, 2);
    assert!(Yuv420Frame::new(4, 2, y, 4, u, v, 2).is_ok());

    let (y, u, v) = planes(4 * 2, 2);
    assert!(
        Yuv420Frame::new(4, 2, y, 3, u, v, 2).is_err(),
        "luma stride narrower than the picture"
    );
    let (y, u, v) = planes(4 * 2, 2);
    assert!(
        Yuv420Frame::new(4, 2, y, 4, u, v, 1).is_err(),
        "chroma stride narrower than the picture"
    );
    let (y, u, v) = planes(4 * 2 - 1, 2);
    assert!(
        Yuv420Frame::new(4, 2, y, 4, u, v, 2).is_err(),
        "luma plane one byte short"
    );
    let (y, u, v) = planes(4 * 2, 1);
    assert!(
        Yuv420Frame::new(4, 2, y, 4, u, v, 2).is_err(),
        "chroma planes one byte short"
    );
}

fn solid(width: u16, height: u16, luma: u8) -> Yuv420Frame {
    let (chroma_width, chroma_height) = (usize::from(width.div_ceil(2)), usize::from(height.div_ceil(2)));
    Yuv420Frame::new(
        width,
        height,
        vec![luma; usize::from(width) * usize::from(height)],
        usize::from(width),
        vec![128; chroma_width * chroma_height],
        vec![128; chroma_width * chroma_height],
        chroma_width,
    )
    .expect("valid planes")
}

fn refill_with(frame: &mut Yuv420Frame, width: u16, height: u16, luma: u8) {
    let (chroma_width, chroma_height) = (usize::from(width.div_ceil(2)), usize::from(height.div_ceil(2)));
    frame
        .refill(
            width,
            height,
            &vec![luma; usize::from(width) * usize::from(height)],
            usize::from(width),
            &vec![128; chroma_width * chroma_height],
            &vec![128; chroma_width * chroma_height],
            chroma_width,
        )
        .expect("valid planes");
}

// oracle: mutant refill reallocates the planes of a same-sized picture
#[test]
fn refill_reuses_the_planes_of_a_same_sized_picture() {
    let mut frame = solid(16, 8, 10);
    let luma = frame.luma_row(0).expect("row").as_ptr();
    let u = frame.u_row(0).expect("row").as_ptr();
    let v = frame.v_row(0).expect("row").as_ptr();

    refill_with(&mut frame, 16, 8, 99);

    assert_eq!(frame.luma_row(0).expect("row").as_ptr(), luma);
    assert_eq!(frame.u_row(0).expect("row").as_ptr(), u);
    assert_eq!(frame.v_row(0).expect("row").as_ptr(), v);
    assert!(frame.luma_row(7).expect("row").iter().all(|&y| y == 99));
}

// oracle: mutant refill keeps the previous dimensions or leaves stale rows
#[test]
fn refill_follows_a_resize_in_both_directions() {
    let mut frame = solid(16, 8, 10);

    refill_with(&mut frame, 32, 16, 20);
    assert_eq!((frame.width(), frame.height()), (32, 16));
    assert_eq!(frame.luma_row(15).expect("last row").len(), 32);
    assert!(frame.luma_row(16).is_none());
    assert_eq!(frame.u_row(7).expect("last chroma row").len(), 16);

    refill_with(&mut frame, 8, 4, 30);
    assert_eq!((frame.width(), frame.height()), (8, 4));
    assert!(frame.luma_row(4).is_none());
    assert!(frame.luma_row(3).expect("row").iter().all(|&y| y == 30));
    assert!(frame.u_row(2).is_none());
}

// oracle: mutant refill writes before it validates
#[test]
fn refill_rejecting_planes_leaves_the_picture_unchanged() {
    let mut frame = solid(4, 2, 10);

    assert!(frame.refill(4, 2, &[0; 7], 4, &[0; 2], &[0; 2], 2).is_err());
    assert!(frame.refill(4, 2, &[0; 8], 3, &[0; 2], &[0; 2], 2).is_err());

    assert_eq!((frame.width(), frame.height()), (4, 2));
    assert_eq!(frame.luma_row(1).expect("row"), &[10; 4]);
}

/// The reverse transform of MS-RDPEGFX 3.3.8.3.1, straight from its matrix.
fn reference_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let (y, u, v) = (i32::from(y), i32::from(u) - 128, i32::from(v) - 128);
    let channel = |value: i32| u8::try_from((value >> 8).clamp(0, 255)).unwrap();
    [
        channel(256 * y + 403 * v),
        channel(256 * y - 48 * u - 120 * v),
        channel(256 * y + 475 * u),
        0xFF,
    ]
}

// oracle: spec MS-RDPEGFX §3.3.8.3.1
#[test]
fn yuv420_regions_convert_like_single_pixels() {
    let (width, height) = (53u16, 5u16);
    let (columns, rows) = (usize::from(width), usize::from(height));
    let (chroma_columns, chroma_rows) = (columns.div_ceil(2), rows.div_ceil(2));
    let noise = |length: usize, factor: usize| -> Vec<u8> {
        (0..length)
            .map(|index| u8::try_from(index * factor % 256).unwrap())
            .collect()
    };
    let y = noise(columns * rows, 97);
    let u = noise(chroma_columns * chroma_rows, 151);
    let v = noise(chroma_columns * chroma_rows, 211);
    let picture = Yuv420Frame::new(width, height, y.clone(), columns, u.clone(), v.clone(), chroma_columns).unwrap();

    // Every row length and start, as each splits into vectorized steps and a remainder differently.
    let mut converted = vec![1; 7];
    for left in 0..width {
        for right in left..=width {
            let region = ExclusiveRectangle {
                left,
                top: 1,
                right,
                bottom: height,
            };
            picture.region_to_rgba_into(&region, &mut converted);
            let expected: Vec<u8> = (1..rows)
                .flat_map(|row| (usize::from(left)..usize::from(right)).map(move |column| (row, column)))
                .flat_map(|(row, column)| {
                    let chroma = row / 2 * chroma_columns + column / 2;
                    reference_rgba(y[row * columns + column], u[chroma], v[chroma])
                })
                .collect();
            assert_eq!(converted, expected, "columns {left}..{right}");
        }
    }
    assert_eq!(picture.to_rgba().data().len(), columns * rows * 4);
}
