//! Microsoft Teams call video drawn over the session image.
//!
//! With Teams WebRTC redirection, the Teams client in the session leaves its video elements empty and the endpoint
//! decodes their video.
//! The [`TeamsVideoEvent`]s carry each element's visibility, object fit, and mirroring, and, once the session's
//! geometry tracking reports it, the element's box and the parts of it the session shows.
//! An element is drawn in its box, clipped to those parts, as Windows App does.
//! On a desktop session image, the elements without geometry yet stack as tiles from the bottom-right corner.
//! In RemoteApp windows, which have no desktop to hold such tiles, only elements with geometry are drawn, each in the
//! window holding its box and clipped to that window.
//! Elements are drawn in the order the session created them, later elements over earlier ones.
//!
//! Elements are laid out and drawn in session pixels, so they follow whatever scaling the front end applies to the
//! session image.

use super::{ElementState, ObjectFit, SessionRect, TeamsVideoEvent, VideoFrame};
use crate::rdp::RdpOutputEvent;

/// Space between tiles and between a tile and the edge of the session image, in session pixels.
pub const TILE_MARGIN: u32 = 8;

/// The narrowest tile, in session pixels, unless the session image is narrower.
pub const MIN_TILE_WIDTH: u32 = 160;

/// Color drawn where a tile shows no picture, as in the black bars of a video element.
const BACKGROUND: u32 = 0;

/// A rectangle in session image pixels; it may extend past the session image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// The part of `self` inside `other`, or `None` when they do not overlap.
    pub fn intersection(self, other: Rect) -> Option<Rect> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = (self.x + i64::from(self.width)).min(other.x + i64::from(other.width));
        let bottom = (self.y + i64::from(self.height)).min(other.y + i64::from(other.height));
        if !(left < right && top < bottom) {
            return None;
        }
        Some(Rect {
            x: left,
            y: top,
            width: u32::try_from(right - left).ok()?,
            height: u32::try_from(bottom - top).ok()?,
        })
    }

    /// The number of pixels the rectangle covers.
    fn area(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Where one element is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub element_id: u64,
    /// The element's box, filled with black where the picture does not cover it.
    pub tile: Rect,
    /// Where the scaled picture lands; with [`ObjectFit::Cover`] it extends past the tile, which clips it.
    pub picture: Rect,
    /// The picture is flipped horizontally, as for a self view.
    pub mirrored: bool,
    /// The parts of the tile the session shows, when the session places the element; `None` for a corner tile, which
    /// shows whole.
    pub visible: Option<Vec<Rect>>,
}

#[derive(Debug)]
struct Element {
    id: u64,
    state: ElementState,
    frame: Option<VideoFrame>,
}

/// Pixels covering one rectangle of the session image, row after row.
struct Canvas<'a> {
    pixels: &'a mut [u32],
    area: Rect,
    /// The top byte written with each pixel: zero for `0RGB` pixels, `0xFF` for opaque `ARGB` ones.
    alpha: u32,
}

/// The Teams video elements of the session and their latest pictures.
#[derive(Debug, Default)]
pub struct TeamsVideoOverlay {
    /// INVARIANT: in the order the elements first appeared, which is their stacking order, and with unique IDs.
    elements: Vec<Element>,
    /// The session desktop coordinates of the session image's top-left pixel.
    desktop_origin: (i32, i32),
}

impl TeamsVideoOverlay {
    /// Sets the session desktop coordinates of the session image's top-left pixel, which a monitor left of or above
    /// the primary one moves away from `(0, 0)`.
    pub fn set_desktop_origin(&mut self, origin: (i32, i32)) {
        self.desktop_origin = origin;
    }

    /// Applies an event and returns whether the drawn picture may have changed.
    ///
    /// A picture for an unknown element is ignored: the client announces every element before its first picture, so
    /// such a picture belongs to an element already removed.
    pub fn apply(&mut self, event: TeamsVideoEvent) -> bool {
        match event {
            TeamsVideoEvent::ElementChanged { element_id, state } => {
                match self.element_mut(element_id) {
                    Some(element) => {
                        // A picture of the stream the element showed before no longer applies.
                        if element.state.stream != state.stream {
                            element.frame = None;
                        }
                        element.state = state;
                    }
                    None => self.elements.push(Element {
                        id: element_id,
                        state,
                        frame: None,
                    }),
                }
                true
            }
            TeamsVideoEvent::Frame { element_id, frame } => {
                if !is_well_formed(&frame) {
                    tracing::debug!(element_id, ?frame, "Ignoring a malformed Teams video frame");
                    return false;
                }
                match self.element_mut(element_id) {
                    Some(element) => {
                        element.frame = Some(frame);
                        element.state.visible
                    }
                    None => {
                        tracing::trace!(element_id, "Ignoring a Teams video frame for an unknown element");
                        false
                    }
                }
            }
            TeamsVideoEvent::ElementRemoved { element_id } => {
                let count = self.elements.len();
                self.elements.retain(|element| element.id != element_id);
                self.elements.len() != count
            }
        }
    }

    /// Forgets every element and returns whether any was known.
    pub fn clear(&mut self) -> bool {
        let had_elements = !self.elements.is_empty();
        self.elements.clear();
        had_elements
    }

    /// Whether any element is known, shown or not.
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// The IDs of the known elements, in stacking order.
    pub fn element_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.elements.iter().map(|element| element.id)
    }

    /// Where the elements with a picture to show are drawn on a desktop session image of `session_size`, in stacking
    /// order.
    #[cfg(feature = "__test")]
    #[doc(hidden)]
    pub fn __test_layout(&self, session_size: (u16, u16)) -> Vec<Placement> {
        self.placements(Some(session_size))
            .into_iter()
            .map(|(placement, _)| placement)
            .collect()
    }

    /// Draws the elements over `target`, a session image of `session_size` in `0RGB` pixels.
    ///
    /// Without `windows`, the image is the desktop, and the elements the session does not place take its corner tiles.
    /// With `windows`, the image is composed from those RemoteApp windows, each listed with its ID and rectangle in
    /// session image pixels, and only the placed elements are drawn, each clipped to the window holding it (see
    /// [`holding_window`]).
    pub fn composite(&self, target: &mut [u32], session_size: (u16, u16), windows: Option<&[(u32, Rect)]>) {
        let session = Rect {
            x: 0,
            y: 0,
            width: u32::from(session_size.0),
            height: u32::from(session_size.1),
        };
        let Some(mut canvas) = Canvas::new(target, session, 0) else {
            return;
        };
        let corner_tiles = windows.is_none().then_some(session_size);
        for (placement, frame) in self.placements(corner_tiles) {
            let clip = match windows {
                None => canvas.area,
                Some(windows) => match holding_window(placement.tile, windows) {
                    Some((_, window)) => window,
                    None => continue,
                },
            };
            canvas.draw(&placement, frame, clip);
        }
    }

    /// Draws over `target`, the pixels of RemoteApp window `window_id`, the placed elements that window holds among
    /// `windows` (see [`holding_window`]), clipped to it.
    ///
    /// `windows` lists each window's ID and rectangle in session image pixels, and `target` covers the rectangle of
    /// `window_id`.
    /// `alpha` is the top byte written with each pixel: zero for `0RGB` pixels, `0xFF` for opaque `ARGB` ones.
    pub fn composite_window(&self, target: &mut [u32], windows: &[(u32, Rect)], window_id: u32, alpha: u8) {
        let Some(&(_, window)) = windows.iter().find(|(id, _)| *id == window_id) else {
            return;
        };
        let Some(mut canvas) = Canvas::new(target, window, u32::from(alpha) << 24) else {
            return;
        };
        for (placement, frame) in self.placements(None) {
            if holding_window(placement.tile, windows).is_some_and(|(id, _)| id == window_id) {
                canvas.draw(&placement, frame, window);
            }
        }
    }

    fn element_mut(&mut self, element_id: u64) -> Option<&mut Element> {
        self.elements.iter_mut().find(|element| element.id == element_id)
    }

    /// The elements with a picture to show and their latest pictures, in stacking order.
    ///
    /// An element the session places takes its box and the parts of it the session shows, and is left out when the
    /// session shows none.
    /// The others take the corner tiles of a desktop session image of `session_size` in order, or are left out without
    /// one.
    fn placements(&self, session_size: Option<(u16, u16)>) -> Vec<(Placement, &VideoFrame)> {
        let mut corner_tiles = session_size.map(tiles);
        let mut placements = Vec::new();
        for element in self.elements.iter().filter(|element| element.state.visible) {
            let Some(frame) = element.frame.as_ref() else {
                continue;
            };
            let (tile, visible) = match &element.state.geometry {
                Some(geometry) if geometry.visible.is_empty() => continue,
                Some(geometry) => {
                    let visible = geometry.visible.iter().map(|area| self.image_rect(area)).collect();
                    (self.image_rect(&geometry.rect), Some(visible))
                }
                None => match corner_tiles.as_mut().and_then(Iterator::next) {
                    Some(tile) => (tile, None),
                    None => continue,
                },
            };
            let placement = Placement {
                element_id: element.id,
                tile,
                picture: fit((frame.width, frame.height), tile, element.state.object_fit),
                mirrored: element.state.mirrored,
                visible,
            };
            placements.push((placement, frame));
        }
        placements
    }

    /// A rectangle in session desktop coordinates, in session image pixels.
    fn image_rect(&self, rect: &SessionRect) -> Rect {
        Rect {
            x: i64::from(rect.left()) - i64::from(self.desktop_origin.0),
            y: i64::from(rect.top()) - i64::from(self.desktop_origin.1),
            width: rect.width(),
            height: rect.height(),
        }
    }
}

impl<'a> Canvas<'a> {
    /// A canvas over `pixels`, or `None` when their number does not match `area`.
    fn new(pixels: &'a mut [u32], area: Rect, alpha: u32) -> Option<Self> {
        let expected = usize::try_from(area.area()).ok()?;
        (expected == pixels.len()).then_some(Self { pixels, area, alpha })
    }

    /// Draws one element, clipped to `clip`.
    fn draw(&mut self, placement: &Placement, frame: &VideoFrame, clip: Rect) {
        let Some(tile) = placement
            .tile
            .intersection(self.area)
            .and_then(|tile| tile.intersection(clip))
        else {
            return;
        };
        let picture = placement.picture;
        // The byte offset in a frame row of the pixel each tile column shows, or `None` where the picture leaves the
        // tile black.
        let columns: Vec<Option<usize>> = (tile.x..tile.x + i64::from(tile.width))
            .map(|x| {
                let column = source_offset(x - picture.x, picture.width, frame.width)?;
                let column = if placement.mirrored {
                    frame.width - 1 - column
                } else {
                    column
                };
                usize::try_from(column).ok().map(|column| column * 4 /* RGBA */)
            })
            .collect();
        let stride = usize::try_from(frame.width)
            .unwrap_or(usize::MAX)
            .saturating_mul(4 /* RGBA */);
        let canvas_width = u64::from(self.area.width);
        // The whole tile without a visible region, else its visible parts.
        let whole = placement.visible.is_none().then_some(tile);
        let parts = placement
            .visible
            .iter()
            .flatten()
            .filter_map(|area| area.intersection(tile));
        for area in whole.into_iter().chain(parts) {
            // The area lies inside the tile, which lies inside the canvas area, so these offsets are not negative.
            let (Ok(first_column), Ok(left), Ok(width)) = (
                usize::try_from(area.x - tile.x),
                u64::try_from(area.x - self.area.x),
                usize::try_from(area.width),
            ) else {
                continue;
            };
            let Some(columns) = columns.get(first_column..).and_then(|columns| columns.get(..width)) else {
                continue;
            };
            for y in area.y..area.y + i64::from(area.height) {
                let row = source_offset(y - picture.y, picture.height, frame.height)
                    .and_then(|row| usize::try_from(row).ok())
                    .map(|row| row.saturating_mul(stride));
                let Some(start) = u64::try_from(y - self.area.y)
                    .ok()
                    .and_then(|top| usize::try_from(top * canvas_width + left).ok())
                else {
                    continue;
                };
                let Some(slots) = self.pixels.get_mut(start..).and_then(|slots| slots.get_mut(..width)) else {
                    continue;
                };
                for (slot, column) in slots.iter_mut().zip(columns) {
                    let pixel = match (row, column) {
                        (Some(row), Some(column)) => {
                            let start = row.saturating_add(*column);
                            match frame.rgba.get(start..start.saturating_add(3)) {
                                Some(&[red, green, blue]) => {
                                    (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue)
                                }
                                _ => BACKGROUND,
                            }
                        }
                        _ => BACKGROUND,
                    };
                    *slot = self.alpha | pixel;
                }
            }
        }
    }
}

/// Whether the event ends the connection whose video elements the front end shows, so that nothing the connection
/// queued before it may follow it.
pub fn ends_session(event: &RdpOutputEvent) -> bool {
    matches!(
        event,
        RdpOutputEvent::ServerRedirected { .. } | RdpOutputEvent::Terminated(_) | RdpOutputEvent::ConnectionFailure(_)
    )
}

/// Whether the front end forgets every video element at the event: the session ended, or a new connection starts
/// without the elements of the previous one.
pub fn ends_elements(event: &RdpOutputEvent) -> bool {
    ends_session(event) || matches!(event, RdpOutputEvent::Connected | RdpOutputEvent::AutoReconnected)
}

/// The RemoteApp window holding an element whose box is `tile`: the one of `windows` it overlaps most, the first
/// listed among equals; `None` when it overlaps none.
///
/// List the windows topmost first, so an element straddling two windows goes to the one in front.
pub fn holding_window(tile: Rect, windows: &[(u32, Rect)]) -> Option<(u32, Rect)> {
    let mut holder: Option<((u32, Rect), u64)> = None;
    for &(id, window) in windows {
        let overlap = tile.intersection(window).map_or(0, Rect::area);
        if 0 < overlap && holder.is_none_or(|(_, best)| best < overlap) {
            holder = Some(((id, window), overlap));
        }
    }
    holder.map(|(window, _)| window)
}

/// The tiles of a session image of `session_size`, one per shown element, in stacking order.
///
/// Tiles are a quarter of the session width, no narrower than [`MIN_TILE_WIDTH`] unless the image is, and 16:9.
/// They stack upwards from the bottom-right corner, then fill the next column to the left; tiles that do not fit
/// the image are clipped by it.
pub fn tiles(session_size: (u16, u16)) -> impl Iterator<Item = Rect> {
    let (session_width, session_height) = (u32::from(session_size.0), u32::from(session_size.1));
    let width = (session_width / 4).max(MIN_TILE_WIDTH.min(session_width)).max(1);
    let height = (width * 9 / 16).max(1);
    let rows = ((session_height.saturating_sub(TILE_MARGIN)) / (height + TILE_MARGIN)).max(1);
    (0u32..).map(move |index| {
        let (column, row) = (index / rows, index % rows);
        Rect {
            x: i64::from(session_width) - i64::from(column + 1) * i64::from(width + TILE_MARGIN),
            y: i64::from(session_height) - i64::from(row + 1) * i64::from(height + TILE_MARGIN),
            width,
            height,
        }
    })
}

/// Where a picture of `frame_size` lands in `tile`, as the CSS `object-fit` property places it.
pub fn fit(frame_size: (u32, u32), tile: Rect, object_fit: ObjectFit) -> Rect {
    let (frame_width, frame_height) = (u64::from(frame_size.0.max(1)), u64::from(frame_size.1.max(1)));
    let (tile_width, tile_height) = (u64::from(tile.width), u64::from(tile.height));
    // The frame is relatively wider than the tile when `frame_width / frame_height > tile_width / tile_height`.
    let wider = tile_width * frame_height < frame_width * tile_height;
    let (width, height) = match object_fit {
        ObjectFit::Fill => (tile_width, tile_height),
        // `contain` matches the wider side, and `cover` the narrower one, keeping the aspect ratio.
        ObjectFit::Contain if wider => (tile_width, frame_height * tile_width / frame_width),
        ObjectFit::Contain => (frame_width * tile_height / frame_height, tile_height),
        ObjectFit::Cover if wider => (frame_width * tile_height / frame_height, tile_height),
        ObjectFit::Cover => (tile_width, frame_height * tile_width / frame_width),
    };
    // A sliver of a picture still shows as one pixel.
    let width = u32::try_from(width.max(1)).unwrap_or(u32::MAX);
    let height = u32::try_from(height.max(1)).unwrap_or(u32::MAX);
    // Centered, as with the default `object-position: 50% 50%`.
    Rect {
        x: tile.x + (i64::from(tile.width) - i64::from(width)) / 2,
        y: tile.y + (i64::from(tile.height) - i64::from(height)) / 2,
        width,
        height,
    }
}

fn is_well_formed(frame: &VideoFrame) -> bool {
    let expected = u64::from(frame.width) * u64::from(frame.height) * 4 /* RGBA */;
    0 < frame.width && 0 < frame.height && u64::try_from(frame.rgba.len()).is_ok_and(|len| len == expected)
}

/// The frame row or column shown at `offset` from the start of a picture of `picture_size` along the same axis, by
/// nearest neighbor, or `None` when `offset` is outside the picture.
fn source_offset(offset: i64, picture_size: u32, frame_size: u32) -> Option<u32> {
    let offset = u64::try_from(offset)
        .ok()
        .filter(|offset| *offset < u64::from(picture_size))?;
    let source = offset * u64::from(frame_size) / u64::from(picture_size.max(1));
    Some(u32::try_from(source).unwrap_or(u32::MAX).min(frame_size - 1))
}
