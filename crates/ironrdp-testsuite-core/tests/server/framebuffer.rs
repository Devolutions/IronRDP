//! `Framebuffer::copy_area`, which the server redraws the areas of a Refresh Rect PDU from.

use core::num::{NonZeroU16, NonZeroUsize};

use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_server::{BitmapUpdate, Framebuffer, PixelFormat};
use proptest::prelude::*;

proptest! {
    // oracle: mutant a copy that takes the row width for the stride, or isn't cut to the frame
    #[test]
    fn copy_area_returns_the_pixels_of_the_area_inside_the_frame(
        width in 1u16..40,
        height in 1u16..40,
        padding in 0usize..8,
        left in 0u16..48,
        top in 0u16..48,
        reach_right in 0u16..48,
        reach_down in 0u16..48,
    ) {
        let stride = usize::from(width) * 4 + padding;
        let data: Vec<u8> = (0u8..251).cycle().take(stride * usize::from(height)).collect();
        let framebuffer: Framebuffer = BitmapUpdate {
            x: 0,
            y: 0,
            width: NonZeroU16::new(width).unwrap(),
            height: NonZeroU16::new(height).unwrap(),
            format: PixelFormat::BgrA32,
            data: data.clone().into(),
            stride: NonZeroUsize::new(stride).unwrap(),
        }
        .try_into()
        .unwrap();
        let area = InclusiveRectangle {
            left,
            top,
            right: left + reach_right,
            bottom: top + reach_down,
        };

        let copy = framebuffer
            .copy_area(&area)
            .map(|copy| {
                let size = (copy.width.get(), copy.height.get(), copy.stride.get());
                (copy.x, copy.y, size, copy.format, copy.data.to_vec())
            });

        let expected = (left < width && top < height).then(|| {
            let columns = area.right.min(width - 1) - left + 1;
            let rows = area.bottom.min(height - 1) - top + 1;
            let pixels: Vec<u8> = (top..top + rows)
                .flat_map(|y| {
                    let start = usize::from(y) * stride + usize::from(left) * 4;
                    data[start..start + usize::from(columns) * 4].iter().copied()
                })
                .collect();
            let size = (columns, rows, usize::from(columns) * 4);
            (left, top, size, PixelFormat::BgrA32, pixels)
        });
        prop_assert_eq!(copy, expected);
    }
}
