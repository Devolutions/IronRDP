//! Decoded pictures: conversion to RGBA and placement on the desktop.

use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_rdpev::pdu::NormalizedRect;

use crate::clock::MediaTime;

/// A decoded picture in tightly packed RGBA rows.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    /// Presentation time.
    pub time: MediaTime,
    pub width: u32,
    pub height: u32,
    /// RGBA rows, tightly packed.
    ///
    /// INVARIANT: `rgba.len() == width * height * 4`. [`compose`] indexes it by row and column, and shows nothing for a
    /// picture that breaks it.
    pub rgba: Vec<u8>,
}

impl core::fmt::Debug for Picture {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Picture")
            .field("time", &self.time)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Memory layout of a picture a decoder returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelLayout {
    /// Luma plane, then interleaved U and V at half resolution.
    Nv12,
    /// Luma plane, then the V plane and the U plane at half resolution.
    Yv12,
    /// Luma plane, then the U plane and the V plane at half resolution.
    I420,
    /// Packed Y0 U Y1 V.
    Yuy2,
    /// Packed B G R X.
    Bgrx,
}

/// A picture in a decoder's layout.
#[derive(Debug, Clone, Copy)]
pub struct RawPicture<'a> {
    pub layout: PixelLayout,
    pub width: usize,
    pub height: usize,
    /// Bytes per row of the first plane; chroma planes of the planar layouts use half of it.
    pub stride: usize,
    pub data: &'a [u8],
}

impl RawPicture<'_> {
    /// Converts the picture to tightly packed RGBA with the BT.601 limited-range matrix, or returns `None` when the
    /// data is too small for the layout.
    pub fn to_rgba(&self) -> Option<Vec<u8>> {
        let Self {
            layout,
            width,
            height,
            stride,
            data,
        } = *self;
        let row_bytes = match layout {
            PixelLayout::Nv12 | PixelLayout::Yv12 | PixelLayout::I420 => width,
            PixelLayout::Yuy2 => width.next_multiple_of(2) * 2,
            PixelLayout::Bgrx => width * 4,
        };
        if stride < row_bytes {
            return None;
        }
        let luma_size = stride.checked_mul(height)?;
        let chroma_rows = height.div_ceil(2);
        let needed = match layout {
            PixelLayout::Nv12 => luma_size + stride * chroma_rows,
            PixelLayout::Yv12 | PixelLayout::I420 => luma_size + (stride / 2) * chroma_rows * 2,
            PixelLayout::Yuy2 | PixelLayout::Bgrx => luma_size,
        };
        if data.len() < needed {
            return None;
        }
        let mut rgba = Vec::with_capacity(width.checked_mul(height)?.checked_mul(4)?);
        for y in 0..height {
            let row = &data[y * stride..][..row_bytes];
            for x in 0..width {
                match layout {
                    PixelLayout::Bgrx => {
                        let pixel = &row[x * 4..][..4];
                        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
                    }
                    PixelLayout::Yuy2 => {
                        let pair = &row[(x / 2) * 4..][..4];
                        let luma = if x % 2 == 0 { pair[0] } else { pair[2] };
                        rgba.extend_from_slice(&yuv_to_rgba(luma, pair[1], pair[3]));
                    }
                    PixelLayout::Nv12 => {
                        let chroma = &data[luma_size + (y / 2) * stride..];
                        let (u, v) = (chroma[(x / 2) * 2], chroma[(x / 2) * 2 + 1]);
                        rgba.extend_from_slice(&yuv_to_rgba(row[x], u, v));
                    }
                    PixelLayout::Yv12 | PixelLayout::I420 => {
                        let chroma_stride = stride / 2;
                        let plane_size = chroma_stride * chroma_rows;
                        let (first, second) = (
                            data[luma_size + (y / 2) * chroma_stride + x / 2],
                            data[luma_size + plane_size + (y / 2) * chroma_stride + x / 2],
                        );
                        let (u, v) = if layout == PixelLayout::I420 {
                            (first, second)
                        } else {
                            (second, first)
                        };
                        rgba.extend_from_slice(&yuv_to_rgba(row[x], u, v));
                    }
                }
            }
        }
        Some(rgba)
    }
}

/// Converts one BT.601 limited-range sample to RGBA.
fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    // 16.16 fixed point: 255/219, 1.596, 0.392, 0.813, 2.017.
    let luma = (i32::from(y) - 16) * 76_309 + (1 << 15);
    let u = i32::from(u) - 128;
    let v = i32::from(v) - 128;
    [
        clamp_channel((luma + 104_597 * v) >> 16),
        clamp_channel((luma - 25_675 * u - 53_279 * v) >> 16),
        clamp_channel((luma + 132_201 * u) >> 16),
        0xFF,
    ]
}

fn clamp_channel(value: i32) -> u8 {
    // The clamped value is its own low byte.
    let [low, ..] = value.clamp(0, 255).to_le_bytes();
    low
}

/// A rectangle with exclusive right and bottom edges, in desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    /// Returns the overlap of two rectangles, or `None` when they do not overlap.
    pub fn intersect(&self, other: &Self) -> Option<Self> {
        let rect = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (!rect.is_empty()).then_some(rect)
    }
}

/// Where a video shows on the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The video window; the picture is scaled to fill it.
    pub window: Rect,
    /// The visible parts of the window, or `None` when all of it is visible.
    pub visible: Option<Vec<Rect>>,
}

/// Scales the `source` part of `picture` to the placement's window, clipped to its visible parts and to a desktop of
/// `desktop_width` by `desktop_height` pixels.
///
/// Returns one tightly packed RGBA update per visible part, with nearest-neighbor scaling.
///
/// The MS-RDPEVOR presenter composes its pictures the same way, but its inputs differ: egfx's decoded frames, padded
/// to whole macroblocks and never cropped, placed by MS-RDPEGT geometry. Sharing one routine needs picture and
/// placement types that both crates accept, which do not exist yet, so the two copies stay separate until they do.
pub fn compose(
    picture: &Picture,
    source: NormalizedRect,
    placement: &Placement,
    desktop_width: u16,
    desktop_height: u16,
) -> Vec<(ExclusiveRectangle, Vec<u8>)> {
    let window = placement.window;
    let (Ok(window_width), Ok(window_height)) = (u64::try_from(window.width()), u64::try_from(window.height())) else {
        return Vec::new();
    };
    if window_width == 0 || window_height == 0 || picture.width == 0 || picture.height == 0 {
        return Vec::new();
    }
    let crop = |fraction: f32, size: u32| -> u64 {
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        #[expect(
            clippy::as_conversions,
            reason = "the product lies in 0..=size, and float casts saturate"
        )]
        #[expect(clippy::cast_possible_truncation, reason = "the product lies in 0..=size")]
        #[expect(clippy::cast_sign_loss, reason = "the product is not negative")]
        let pixels = (fraction * size as f32).round() as u64;
        pixels
    };
    let (source_left, source_right) = (crop(source.left, picture.width), crop(source.right, picture.width));
    let (source_top, source_bottom) = (crop(source.top, picture.height), crop(source.bottom, picture.height));
    if !(source_left < source_right && source_top < source_bottom) {
        return Vec::new();
    }
    let (source_width, source_height) = (source_right - source_left, source_bottom - source_top);
    let desktop = Rect {
        left: 0,
        top: 0,
        right: i32::from(desktop_width),
        bottom: i32::from(desktop_height),
    };
    let whole = [window];
    let visible = placement.visible.as_deref().unwrap_or(&whole);
    let picture_stride = usize::try_from(picture.width).unwrap_or(0) * 4;

    let mut updates = Vec::new();
    for rect in visible
        .iter()
        .filter_map(|rect| rect.intersect(&window))
        .filter_map(|rect| rect.intersect(&desktop))
    {
        let (Ok(left), Ok(top), Ok(right), Ok(bottom)) = (
            u16::try_from(rect.left),
            u16::try_from(rect.top),
            u16::try_from(rect.right),
            u16::try_from(rect.bottom),
        ) else {
            continue;
        };
        let mut data = Vec::with_capacity(usize::from(right - left) * usize::from(bottom - top) * 4);
        for y in rect.top..rect.bottom {
            let offset_y = u64::try_from(y - window.top).unwrap_or(0);
            let source_y = source_top + offset_y * source_height / window_height;
            let row = usize::try_from(source_y).unwrap_or(0) * picture_stride;
            for x in rect.left..rect.right {
                let offset_x = u64::try_from(x - window.left).unwrap_or(0);
                let source_x = source_left + offset_x * source_width / window_width;
                let start = row + usize::try_from(source_x).unwrap_or(0) * 4;
                match picture.rgba.get(start..start + 4) {
                    Some(pixel) => data.extend_from_slice(pixel),
                    None => return Vec::new(),
                }
            }
        }
        updates.push((
            ExclusiveRectangle {
                left,
                top,
                right,
                bottom,
            },
            data,
        ));
    }
    updates
}
