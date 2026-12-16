//! The cursors the browser shows, which the client draws itself from the pointer updates RDP sends.
//!
//! The arrow is the client's own default pointer. The other standard cursors are Chromium's own set, drawn at the
//! client's scale when a connection first needs them; a page's custom cursors arrive from CEF as bitmaps.

use anyhow::Context as _;
use bytes::Bytes;
use cef::{CursorInfo, CursorType};

use crate::lottie::Animation;

const MAX_CUSTOM_INPUT_DIMENSION: u32 = 512;
const MAX_RDP_POINTER_DIMENSION: u32 = 32;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    /// The client's own arrow.
    #[default]
    Default,
    Hidden,
    Named(NamedCursor),
    Bitmap {
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        /// Bottom-up 32 bpp BGRA pixels per MS-RDPBCGR section 2.2.9.1.1.4.4.
        bottom_up_bgra: Bytes,
    },
}

/// A standard cursor, drawn from Chromium's own cursor set at the client's scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NamedCursor {
    Hand,
    IBeam,
    VerticalText,
    Crosshair,
    Cell,
    Help,
    ContextMenu,
    Alias,
    Copy,
    NoDrop,
    Move,
    Grab,
    Grabbing,
    ZoomIn,
    ZoomOut,
    ResizeEw,
    ResizeNs,
    ResizeNesw,
    ResizeNwse,
    /// Chromium's spinning throbber, for both the wait and the progress cursors.
    Busy,
}

/// The size of Chromium's cursors, in their own units, which are DIPs.
const CURSOR_UNITS: f32 = 25.0;

impl NamedCursor {
    #[cfg(test)]
    const ALL: [Self; 20] = [
        Self::Hand,
        Self::IBeam,
        Self::VerticalText,
        Self::Crosshair,
        Self::Cell,
        Self::Help,
        Self::ContextMenu,
        Self::Alias,
        Self::Copy,
        Self::NoDrop,
        Self::Move,
        Self::Grab,
        Self::Grabbing,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::ResizeEw,
        Self::ResizeNs,
        Self::ResizeNesw,
        Self::ResizeNwse,
        Self::Busy,
    ];

    /// The cursor's Lottie file and its hotspot in the file's units, from `kCursorResourceData` in Chromium's
    /// `ui/wm/core/cursor_util.cc`.
    fn source(self) -> (&'static str, (f32, f32)) {
        macro_rules! cursor {
            ($file:literal, $x:literal, $y:literal) => {
                (
                    include_str!(concat!("../assets/cursors/", $file, ".json")),
                    ($x, $y),
                )
            };
        }
        match self {
            Self::Hand => cursor!("hand2", 9.0, 3.0),
            Self::IBeam => cursor!("xterm", 12.0, 12.0),
            Self::VerticalText => cursor!("xterm_horiz", 12.0, 12.0),
            Self::Crosshair => cursor!("crosshair", 12.0, 12.0),
            Self::Cell => cursor!("cell", 12.0, 12.0),
            Self::Help => cursor!("help", 4.0, 4.0),
            Self::ContextMenu => cursor!("context_menu", 3.0, 4.0),
            Self::Alias => cursor!("alias", 6.0, 4.0),
            Self::Copy => cursor!("copy", 8.0, 7.0),
            Self::NoDrop => cursor!("nodrop", 8.0, 7.0),
            Self::Move => cursor!("move", 12.0, 12.0),
            Self::Grab => cursor!("fleur", 8.0, 4.0),
            Self::Grabbing => cursor!("hand3", 8.0, 5.0),
            Self::ZoomIn => cursor!("zoom_in", 10.0, 10.0),
            Self::ZoomOut => cursor!("zoom_out", 10.0, 10.0),
            Self::ResizeEw => cursor!("sb_horizontal_double_arrow", 12.0, 12.0),
            Self::ResizeNs => cursor!("sb_vertical_double_arrow", 12.0, 12.0),
            Self::ResizeNesw => cursor!("top_right_corner", 12.0, 13.0),
            Self::ResizeNwse => cursor!("top_left_corner", 12.0, 12.0),
            Self::Busy => cursor!("throbber", 12.0, 12.0),
        }
    }

    /// How many frames the cursor cycles through; one for a still cursor.
    pub fn frames(self) -> usize {
        if self == Self::Busy { BUSY_FRAMES } else { 1 }
    }

    /// Draws frame `frame` at `scale_percent` of the cursor's size in DIPs, shrunk to fit `max_size` pixels a side.
    pub fn render(self, scale_percent: u32, max_size: u16, frame: usize) -> anyhow::Result<CursorShape> {
        let (json, (hot_x, hot_y)) = self.source();
        let animation = Animation::parse(json)?;
        anyhow::ensure!(
            animation.size() == (CURSOR_UNITS, CURSOR_UNITS),
            "unexpected cursor size"
        );
        #[expect(
            clippy::cast_precision_loss,
            reason = "scale percentages and pointer sizes are small"
        )]
        let wanted = (CURSOR_UNITS * scale_percent.clamp(100, 500) as f32 / 100.0).round();
        let size = wanted.min(f32::from(max_size)).max(1.0);
        let scale = size / CURSOR_UNITS;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "size lies within 1..=max_size"
        )]
        let side = size as u32;
        #[expect(clippy::cast_precision_loss, reason = "frame counts are small")]
        let progress = (frame % self.frames()) as f32 / self.frames() as f32;
        let pixmap = animation.render(side, side, scale, progress)?;
        let mut top_down = Vec::with_capacity(pixmap.data().len());
        for pixel in pixmap.pixels() {
            // RDP pointers carry straight alpha.
            let color = pixel.demultiply();
            top_down.extend_from_slice(&[color.blue(), color.green(), color.red(), color.alpha()]);
        }
        // Chromium floors the scaled hotspot.
        #[expect(clippy::cast_possible_truncation, reason = "the hotspot lies within the cursor")]
        let hotspot = |unit: f32| (unit * scale).floor() as i32;
        bitmap(side, side, hotspot(hot_x), hotspot(hot_y), &top_down).context("invalid cursor bitmap")
    }
}

/// How many frames the busy cursor's spin takes; Chromium draws one revolution in about a second.
const BUSY_FRAMES: usize = 12;

/// How long the busy cursor shows each frame.
pub const BUSY_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(80);

impl CursorShape {
    pub fn from_cef(kind: CursorType, custom: Option<&CursorInfo>) -> Self {
        if kind == CursorType::POINTER {
            return Self::Default;
        }
        if kind == CursorType::NONE {
            return Self::Hidden;
        }
        if kind == CursorType::CUSTOM {
            return custom.and_then(Self::from_cef_custom).unwrap_or(Self::Default);
        }
        let named = |cursor| Self::Named(cursor);
        if kind == CursorType::HAND {
            return named(NamedCursor::Hand);
        }
        if kind == CursorType::IBEAM {
            return named(NamedCursor::IBeam);
        }
        if kind == CursorType::VERTICALTEXT {
            return named(NamedCursor::VerticalText);
        }
        if kind == CursorType::CROSS {
            return named(NamedCursor::Crosshair);
        }
        if kind == CursorType::CELL {
            return named(NamedCursor::Cell);
        }
        if kind == CursorType::HELP {
            return named(NamedCursor::Help);
        }
        if kind == CursorType::CONTEXTMENU {
            return named(NamedCursor::ContextMenu);
        }
        if kind == CursorType::ALIAS || kind == CursorType::DND_LINK {
            return named(NamedCursor::Alias);
        }
        if kind == CursorType::COPY || kind == CursorType::DND_COPY {
            return named(NamedCursor::Copy);
        }
        if kind == CursorType::NODROP || kind == CursorType::NOTALLOWED || kind == CursorType::DND_NONE {
            return named(NamedCursor::NoDrop);
        }
        if kind == CursorType::WAIT || kind == CursorType::PROGRESS {
            return named(NamedCursor::Busy);
        }
        if kind == CursorType::ZOOMIN {
            return named(NamedCursor::ZoomIn);
        }
        if kind == CursorType::ZOOMOUT {
            return named(NamedCursor::ZoomOut);
        }
        if kind == CursorType::GRAB {
            return named(NamedCursor::Grab);
        }
        if kind == CursorType::GRABBING {
            return named(NamedCursor::Grabbing);
        }
        if kind == CursorType::EASTRESIZE
            || kind == CursorType::WESTRESIZE
            || kind == CursorType::EASTWESTRESIZE
            || kind == CursorType::COLUMNRESIZE
        {
            return named(NamedCursor::ResizeEw);
        }
        if kind == CursorType::NORTHRESIZE
            || kind == CursorType::SOUTHRESIZE
            || kind == CursorType::NORTHSOUTHRESIZE
            || kind == CursorType::ROWRESIZE
        {
            return named(NamedCursor::ResizeNs);
        }
        if kind == CursorType::NORTHEASTRESIZE
            || kind == CursorType::SOUTHWESTRESIZE
            || kind == CursorType::NORTHEASTSOUTHWESTRESIZE
        {
            return named(NamedCursor::ResizeNesw);
        }
        if kind == CursorType::NORTHWESTRESIZE
            || kind == CursorType::SOUTHEASTRESIZE
            || kind == CursorType::NORTHWESTSOUTHEASTRESIZE
        {
            return named(NamedCursor::ResizeNwse);
        }
        // The panning cursors of middle-button autoscroll, which Chromium has no images for either.
        if kind == CursorType::MOVE
            || kind == CursorType::MIDDLEPANNING
            || kind == CursorType::MIDDLE_PANNING_VERTICAL
            || kind == CursorType::MIDDLE_PANNING_HORIZONTAL
            || kind == CursorType::EASTPANNING
            || kind == CursorType::WESTPANNING
            || kind == CursorType::NORTHPANNING
            || kind == CursorType::SOUTHPANNING
            || kind == CursorType::NORTHEASTPANNING
            || kind == CursorType::NORTHWESTPANNING
            || kind == CursorType::SOUTHEASTPANNING
            || kind == CursorType::SOUTHWESTPANNING
        {
            return named(NamedCursor::Move);
        }
        Self::Default
    }

    fn from_cef_custom(info: &CursorInfo) -> Option<Self> {
        let width = u32::try_from(info.size.width).ok()?;
        let height = u32::try_from(info.size.height).ok()?;
        if info.buffer.is_null()
            || width == 0
            || height == 0
            || MAX_CUSTOM_INPUT_DIMENSION < width
            || MAX_CUSTOM_INPUT_DIMENSION < height
        {
            return None;
        }
        let byte_len = usize::try_from(width)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?
            .checked_mul(4)?;
        // SAFETY: CEF supplies `size.width * size.height` 32 bpp BGRA pixels for the callback duration.
        let pixels = unsafe { std::slice::from_raw_parts(info.buffer.cast::<u8>(), byte_len) };
        Self::from_top_down_bgra(width, height, info.hotspot.x, info.hotspot.y, pixels)
    }

    pub fn from_top_down_bgra(width: u32, height: u32, hot_x: i32, hot_y: i32, bgra: &[u8]) -> Option<Self> {
        if width == 0 || height == 0 || MAX_CUSTOM_INPUT_DIMENSION < width || MAX_CUSTOM_INPUT_DIMENSION < height {
            return None;
        }
        let in_w = usize::try_from(width).ok()?;
        let in_h = usize::try_from(height).ok()?;
        if bgra.len() != in_w.checked_mul(in_h)?.checked_mul(4)? {
            return None;
        }
        if bgra.chunks_exact(4).all(|pixel| pixel[3] == 0) {
            return Some(Self::Hidden);
        }

        let max_dim = width.max(height);
        let (out_w, out_h, scaled_hot_x, scaled_hot_y) = if max_dim <= MAX_RDP_POINTER_DIMENSION {
            (
                width,
                height,
                hot_x.clamp(0, i32::try_from(width - 1).ok()?),
                hot_y.clamp(0, i32::try_from(height - 1).ok()?),
            )
        } else {
            let out_w = ((u64::from(width) * u64::from(MAX_RDP_POINTER_DIMENSION)).div_ceil(u64::from(max_dim)))
                .clamp(1, u64::from(MAX_RDP_POINTER_DIMENSION)) as u32;
            let out_h = ((u64::from(height) * u64::from(MAX_RDP_POINTER_DIMENSION)).div_ceil(u64::from(max_dim)))
                .clamp(1, u64::from(MAX_RDP_POINTER_DIMENSION)) as u32;
            let clamped_x = u64::try_from(hot_x.max(0)).unwrap_or(0).min(u64::from(width - 1));
            let clamped_y = u64::try_from(hot_y.max(0)).unwrap_or(0).min(u64::from(height - 1));
            let sx = ((clamped_x * u64::from(out_w)) / u64::from(width)).min(u64::from(out_w - 1)) as i32;
            let sy = ((clamped_y * u64::from(out_h)) / u64::from(height)).min(u64::from(out_h - 1)) as i32;
            (out_w, out_h, sx, sy)
        };

        let out_w_usize = usize::try_from(out_w).ok()?;
        let out_h_usize = usize::try_from(out_h).ok()?;
        let mut bottom_up = vec![0u8; out_w_usize * out_h_usize * 4];
        for out_row in 0..out_h_usize {
            let src_row = (out_row * in_h) / out_h_usize;
            let dest_row = out_h_usize - 1 - out_row;
            for out_col in 0..out_w_usize {
                let src_col = (out_col * in_w) / out_w_usize;
                let src_offset = (src_row * in_w + src_col) * 4;
                let dest_offset = (dest_row * out_w_usize + out_col) * 4;
                bottom_up[dest_offset..dest_offset + 4].copy_from_slice(&bgra[src_offset..src_offset + 4]);
            }
        }

        Some(Self::Bitmap {
            width: u16::try_from(out_w).ok()?,
            height: u16::try_from(out_h).ok()?,
            hot_x: u16::try_from(scaled_hot_x).ok()?,
            hot_y: u16::try_from(scaled_hot_y).ok()?,
            bottom_up_bgra: Bytes::from(bottom_up),
        })
    }
}

/// A cursor from top-down 32 bpp BGRA pixels, with its hotspot clamped into it.
fn bitmap(width: u32, height: u32, hot_x: i32, hot_y: i32, top_down_bgra: &[u8]) -> Option<CursorShape> {
    let row = usize::try_from(width).ok()?.checked_mul(4)?;
    if row == 0 || top_down_bgra.len() != row.checked_mul(usize::try_from(height).ok()?)? {
        return None;
    }
    let bottom_up: Vec<u8> = top_down_bgra.chunks_exact(row).rev().flatten().copied().collect();
    Some(CursorShape::Bitmap {
        width: u16::try_from(width).ok()?,
        height: u16::try_from(height).ok()?,
        hot_x: u16::try_from(hot_x.clamp(0, i32::try_from(width).ok()? - 1)).ok()?,
        hot_y: u16::try_from(hot_y.clamp(0, i32::try_from(height).ok()? - 1)).ok()?,
        bottom_up_bgra: Bytes::from(bottom_up),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4; 32 bpp pointer XOR masks store bottom-up scan lines.
    #[test]
    fn custom_bgra_cursor_flips_rows_bottom_up_and_clamps_hotspot() {
        let top_row = [0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF];
        let bottom_row = [0x77, 0x88, 0x99, 0xFF, 0xAA, 0xBB, 0xCC, 0x80];
        let mut top_down = Vec::new();
        top_down.extend_from_slice(&top_row);
        top_down.extend_from_slice(&bottom_row);

        let shape = CursorShape::from_top_down_bgra(2, 2, 9, -3, &top_down).expect("valid cursor");
        let CursorShape::Bitmap {
            width,
            height,
            hot_x,
            hot_y,
            bottom_up_bgra,
        } = shape
        else {
            panic!("expected bitmap cursor");
        };
        assert_eq!((width, height), (2, 2));
        assert_eq!((hot_x, hot_y), (1, 0));
        assert_eq!(&bottom_up_bgra[..8], &bottom_row);
        assert_eq!(&bottom_up_bgra[8..], &top_row);
    }

    // oracle: mutant sending an invisible 32 bpp bitmap instead of HidePointer for a fully transparent custom cursor.
    #[test]
    fn transparent_custom_cursor_becomes_hidden_pointer() {
        let clear = vec![0u8; 4 * 4 * 4];
        assert_eq!(
            CursorShape::from_top_down_bgra(4, 4, 0, 0, &clear),
            Some(CursorShape::Hidden)
        );
    }

    // oracle: spec MS-RDPBCGR §2.2.7.2.7; baseline New Pointer clients accept up to 32x32 pointers.
    #[test]
    fn oversized_custom_cursor_scales_within_baseline_rdp_limit() {
        let opaque = [0x10, 0x20, 0x30, 0xFF].repeat(64 * 32);
        let shape = CursorShape::from_top_down_bgra(64, 32, 32, 16, &opaque).expect("scaled cursor");
        let CursorShape::Bitmap {
            width,
            height,
            hot_x,
            hot_y,
            ..
        } = shape
        else {
            panic!("expected bitmap cursor");
        };
        assert_eq!((width, height), (32, 16));
        assert_eq!((hot_x, hot_y), (16, 8));
    }

    // oracle: mutant mapping distinct standard CEF cursor kinds to identical pointer updates.
    #[test]
    fn standard_cef_cursor_types_map_to_distinct_rdp_shapes() {
        let pointer = CursorShape::from_cef(CursorType::POINTER, None);
        let none = CursorShape::from_cef(CursorType::NONE, None);
        let hand = CursorShape::from_cef(CursorType::HAND, None);
        let ibeam = CursorShape::from_cef(CursorType::IBEAM, None);
        assert_eq!(pointer, CursorShape::Default);
        assert_eq!(none, CursorShape::Hidden);
        assert_ne!(hand, pointer);
        assert_ne!(hand, ibeam);
    }

    fn pixels(shape: &CursorShape) -> (u16, u16, u16, u16, Vec<[u8; 4]>) {
        let CursorShape::Bitmap {
            width,
            height,
            hot_x,
            hot_y,
            bottom_up_bgra,
        } = shape
        else {
            panic!("expected a bitmap cursor, got {shape:?}");
        };
        let rows: Vec<&[u8]> = bottom_up_bgra.chunks_exact(usize::from(*width) * 4).rev().collect();
        let top_down = rows
            .concat()
            .chunks_exact(4)
            .map(|p| [p[0], p[1], p[2], p[3]])
            .collect();
        (*width, *height, *hot_x, *hot_y, top_down)
    }

    // oracle: mutant drawing a cursor from the wrong file, at the wrong size, or with its hotspot off its shape.
    #[test]
    fn every_chromium_cursor_draws_at_the_clients_scale_with_its_hotspot_on_the_shape() {
        for cursor in NamedCursor::ALL {
            for (scale, side) in [(100, 25), (125, 31), (150, 38), (200, 50), (300, 75)] {
                let shape = cursor.render(scale, 96, 0).expect("cursor draws");
                let (width, height, hot_x, hot_y, top_down) = pixels(&shape);
                assert_eq!((width, height), (side, side), "{cursor:?} at {scale}%");
                let covered = top_down.iter().filter(|p| p[3] > 128).count();
                assert!(covered > usize::from(side), "{cursor:?} at {scale}% draws too little");
                if cursor == NamedCursor::Busy {
                    // The hotspot is the middle of the spin, which the throbber circles.
                    continue;
                }
                // The hotspot touches the drawing: a point within 2 DIPs of it is covered.
                let reach = i32::from(side) * 2 / 25;
                let near = (-reach..=reach)
                    .flat_map(|dy| (-reach..=reach).map(move |dx| (dx, dy)))
                    .any(|(dx, dy)| {
                        let (x, y) = (i32::from(hot_x) + dx, i32::from(hot_y) + dy);
                        (0..i32::from(side)).contains(&x)
                            && (0..i32::from(side)).contains(&y)
                            && top_down[usize::try_from(y * i32::from(side) + x).expect("inside")][3] > 0
                    });
                assert!(near, "{cursor:?} at {scale}% has its hotspot off the drawing");
            }
        }
    }

    // oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4; the XOR mask's alpha is straight, so a half-covered edge keeps its color.
    #[test]
    fn cursor_edges_carry_straight_alpha() {
        let (_, _, _, _, top_down) = pixels(&NamedCursor::IBeam.render(100, 96, 0).expect("cursor draws"));
        // The I-beam is black on a white outline. A premultiplied edge pixel's channels never exceed its alpha.
        let edge = top_down
            .iter()
            .filter(|p| (40..200).contains(&p[3]))
            .max_by_key(|p| p[0])
            .expect("antialiased edge");
        assert!(edge[0] > edge[3] + 20, "edge {edge:?}");
    }

    #[test]
    #[ignore = "writes previews for a person to look at"]
    fn write_previews() {
        let dir = std::env::var("CURSOR_PREVIEW_DIR").expect("CURSOR_PREVIEW_DIR");
        for cursor in NamedCursor::ALL {
            for scale in [100, 150, 200] {
                let (width, height, hot_x, hot_y, top_down) = pixels(&cursor.render(scale, 96, 0).expect("draws"));
                let header = format!("{width} {height} {hot_x} {hot_y}\n");
                let mut file = header.into_bytes();
                file.extend(top_down.concat());
                std::fs::write(format!("{dir}/{cursor:?}-{scale}.raw"), file).expect("writes");
            }
        }
    }

    // oracle: mutant drawing every frame of the busy cursor at the same angle.
    #[test]
    fn busy_cursor_frames_turn() {
        let first = NamedCursor::Busy.render(100, 96, 0).expect("frame draws");
        let quarter = NamedCursor::Busy
            .render(100, 96, NamedCursor::Busy.frames() / 4)
            .expect("frame draws");
        assert_ne!(first, quarter);
        assert_eq!(
            NamedCursor::Busy
                .render(100, 96, NamedCursor::Busy.frames())
                .expect("frame draws"),
            first
        );
    }
}
