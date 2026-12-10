//! RemoteApp windows moved and resized on the client.
//!
//! This is the local move/size of [MS-RDPERP] 1.3.2.5, which native clients use.
//! A drag follows the pointer at once, rather than a round trip later.
//!
//! The client reports `TS_RAIL_CLIENTSTATUS_ALLOWLOCALMOVESIZE` ([MS-RDPERP] 2.2.2.2.2 Client Information PDU).
//! When a person starts dragging a window's title bar or border, the server sends a Server Move/Size Start PDU
//! (2.2.2.7.2).
//! The client then moves or resizes the window itself, following the pointer without sending the pointer's moves.
//! When the button is let go, it sends the window's new rectangle (2.2.2.7.4 Client Window Move PDU), then the
//! button's release, which ends the move on the server.
//! The server answers with a Server Move/Size End PDU (2.2.2.7.3).
//!
//! A move or resize started from the keyboard, with the window menu's Move or Size, does not follow the pointer.
//! It is left to the server.
//!
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp

use ironrdp::pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_rail::pdu::{LocalMoveSizePdu, MinMaxInfoPdu, MoveSizeType, Rectangle, WindowMovePdu};

/// A window's rectangle in desktop coordinates, right and bottom exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl WindowRect {
    pub(crate) fn at(left: i32, top: i32, width: i32, height: i32) -> Self {
        Self {
            left,
            top,
            right: left.saturating_add(width),
            bottom: top.saturating_add(height),
        }
    }

    pub(crate) fn width(&self) -> i32 {
        self.right - self.left
    }

    pub(crate) fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// The rectangle moved right by `dx` and down by `dy`.
    pub(crate) fn moved_by(self, dx: i32, dy: i32) -> Self {
        Self {
            left: self.left.saturating_add(dx),
            top: self.top.saturating_add(dy),
            right: self.right.saturating_add(dx),
            bottom: self.bottom.saturating_add(dy),
        }
    }

    /// The rectangle with `margins` added around it.
    fn grown(self, margins: ResizeMargins) -> Self {
        Self {
            left: self.left.saturating_sub(margins.left),
            top: self.top.saturating_sub(margins.top),
            right: self.right.saturating_add(margins.right),
            bottom: self.bottom.saturating_add(margins.bottom),
        }
    }

    /// The rectangle as a Client Window Move PDU carries it, in the 16-bit range it has.
    fn to_pdu(self) -> Rectangle {
        let narrow = |value: i32| i16::try_from(value).unwrap_or(if value < 0 { i16::MIN } else { i16::MAX });
        Rectangle {
            left: narrow(self.left),
            top: narrow(self.top),
            right: narrow(self.right),
            bottom: narrow(self.bottom),
        }
    }
}

impl From<&ExclusiveRectangle> for WindowRect {
    fn from(rect: &ExclusiveRectangle) -> Self {
        Self {
            left: i32::from(rect.left),
            top: i32::from(rect.top),
            right: i32::from(rect.right),
            bottom: i32::from(rect.bottom),
        }
    }
}

impl From<&InclusiveRectangle> for WindowRect {
    fn from(rect: &InclusiveRectangle) -> Self {
        Self {
            left: i32::from(rect.left),
            top: i32::from(rect.top),
            right: i32::from(rect.right) + 1,
            bottom: i32::from(rect.bottom) + 1,
        }
    }
}

/// A window's resize margins: the invisible borders Windows keeps around a window's frame to grab it by
/// ([MS-RDPERP] 2.2.1.3.1.2.1 New or Existing Window).
/// A window order's offset and size leave them out, and a Client Window Move PDU includes them.
/// FreeRDP's X11 client sends the window's rectangle grown by them.
/// A rectangle sent without them comes back that much smaller on each side.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResizeMargins {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl ResizeMargins {
    fn width(self) -> i32 {
        self.left.saturating_add(self.right)
    }

    fn height(self) -> i32 {
        self.top.saturating_add(self.bottom)
    }
}

/// The smallest and largest size a window is resized to.
/// These are the tracking sizes of the Server Min Max Info PDU ([MS-RDPERP] 2.2.2.7.1), which the server sends
/// before a move or resize starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrackSize {
    min: (i32, i32),
    max: (i32, i32),
}

impl TrackSize {
    pub(crate) fn from_pdu(pdu: &MinMaxInfoPdu) -> Self {
        // Max width, max height, max X, max Y, min track width and height, max track width and height.
        let [_, _, _, _, min_width, min_height, max_width, max_height] = pdu.values.map(i32::from);
        Self {
            min: (min_width.max(1), min_height.max(1)),
            max: (max_width, max_height),
        }
    }

    /// The tracking sizes, which count the window's resize margins, for the window without them.
    fn without(self, margins: ResizeMargins) -> Self {
        let less = |(width, height): (i32, i32)| (width - margins.width(), height - margins.height());
        let (min_width, min_height) = less(self.min);
        Self {
            min: (min_width.max(1), min_height.max(1)),
            max: less(self.max),
        }
    }

    /// `length` within the tracking sizes along one axis.
    /// A maximum below the minimum is no bound.
    fn bound(min: i32, max: i32, length: i32) -> i32 {
        let length = length.max(min);
        if max >= min { length.min(max) } else { length }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The button is down and the window follows the pointer.
    Dragging,
    /// The button was let go and the window's new rectangle sent.
    /// The window stays drawn there until the server places it.
    Sent,
}

/// A window being moved or resized on the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalMoveSize {
    window_id: u32,
    kind: MoveSizeType,
    /// The window's rectangle when the server started the move or resize.
    start: WindowRect,
    /// For a move, the pointer's offset from the window's top-left.
    /// For a resize, where the pointer was in desktop coordinates ([MS-RDPERP] 2.2.2.7.2).
    anchor: (i32, i32),
    track: Option<TrackSize>,
    margins: ResizeMargins,
    current: WindowRect,
    phase: Phase,
}

impl LocalMoveSize {
    /// The move or resize a Server Move/Size Start PDU begins for a window at `rect`, with the pointer at `pointer`.
    /// None for a move or resize the keyboard started, or for an End PDU.
    pub(crate) fn start(
        pdu: &LocalMoveSizePdu,
        rect: WindowRect,
        pointer: (i32, i32),
        track: Option<TrackSize>,
    ) -> Option<Self> {
        let from_keyboard = matches!(pdu.move_size_type, MoveSizeType::KeyMove | MoveSizeType::KeySize);
        if !pdu.is_start || from_keyboard {
            return None;
        }
        let mut started = Self {
            window_id: pdu.window_id,
            kind: pdu.move_size_type,
            start: rect,
            anchor: (i32::from(pdu.x), i32::from(pdu.y)),
            track,
            margins: ResizeMargins::default(),
            current: rect,
            phase: Phase::Dragging,
        };
        // The pointer may have moved on while the start PDU was on its way: the window catches up.
        started.follow(pointer);
        Some(started)
    }

    /// The window's resize margins, which the reported rectangle includes and the tracking sizes count.
    pub(crate) fn with_margins(mut self, margins: ResizeMargins) -> Self {
        self.margins = margins;
        self.track = self.track.map(|track| track.without(margins));
        self
    }

    /// Anchors the drag at `press`, where the client saw the left button pressed.
    /// Then follows the pointer to `pointer`.
    /// The start PDU's anchor is not used: for a move it is an offset from the window's corner with or without its
    /// resize margins.
    pub(crate) fn pressed_at(mut self, press: Option<(i32, i32)>, pointer: (i32, i32)) -> Self {
        if let Some((x, y)) = press {
            self.anchor = if self.is_move() {
                (x - self.start.left, y - self.start.top)
            } else {
                (x, y)
            };
        }
        self.follow(pointer);
        self
    }

    pub(crate) fn window_id(&self) -> u32 {
        self.window_id
    }

    pub(crate) fn is_move(&self) -> bool {
        self.kind == MoveSizeType::Move
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.phase == Phase::Dragging
    }

    /// Where a move draws the window's top-left.
    /// None for a resize, which leaves the window where the server has it and draws the new rectangle's outline.
    pub(crate) fn drawn_at(&self) -> Option<(i32, i32)> {
        self.is_move().then_some((self.current.left, self.current.top))
    }

    /// The outline a resize draws, or none for a move.
    pub(crate) fn outline(&self) -> Option<WindowRect> {
        (!self.is_move()).then_some(self.current)
    }

    /// Follows the pointer to `pointer`, and returns whether the window's rectangle changed.
    pub(crate) fn follow(&mut self, (x, y): (i32, i32)) -> bool {
        let next = if self.is_move() {
            WindowRect::at(
                x - self.anchor.0,
                y - self.anchor.1,
                self.start.width(),
                self.start.height(),
            )
        } else {
            self.resized(x - self.anchor.0, y - self.anchor.1)
        };
        let changed = next != self.current;
        self.current = next;
        changed
    }

    /// Ends the drag with the Client Window Move PDU that reports the window's new rectangle.
    pub(crate) fn finish(&mut self) -> WindowMovePdu {
        self.phase = Phase::Sent;
        WindowMovePdu {
            window_id: self.window_id,
            rectangle: self.current.grown(self.margins).to_pdu(),
        }
    }

    /// The start rectangle with the edges the resize drags moved by (`dx`, `dy`), within the tracking sizes.
    /// The opposite edges stay put.
    fn resized(&self, dx: i32, dy: i32) -> WindowRect {
        let (left, top, right, bottom) = match self.kind {
            MoveSizeType::Left => (true, false, false, false),
            MoveSizeType::Right => (false, false, true, false),
            MoveSizeType::Top => (false, true, false, false),
            MoveSizeType::Bottom => (false, false, false, true),
            MoveSizeType::TopLeft => (true, true, false, false),
            MoveSizeType::TopRight => (false, true, true, false),
            MoveSizeType::BottomLeft => (true, false, false, true),
            MoveSizeType::BottomRight => (false, false, true, true),
            MoveSizeType::Move | MoveSizeType::KeyMove | MoveSizeType::KeySize => (false, false, false, false),
        };
        let (min, max) = self.track.map_or(((1, 1), (-1, -1)), |track| (track.min, track.max));
        let width = |grown: i32| TrackSize::bound(min.0, max.0, grown);
        let height = |grown: i32| TrackSize::bound(min.1, max.1, grown);

        let mut rect = self.start;
        if left {
            rect.left = rect.right - width(self.start.width() - dx);
        } else if right {
            rect.right = rect.left + width(self.start.width() + dx);
        }
        if top {
            rect.top = rect.bottom - height(self.start.height() - dy);
        } else if bottom {
            rect.bottom = rect.top + height(self.start.height() + dy);
        }
        rect
    }
}

/// The input a local move or resize leaves for the server.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RoutedInput {
    /// The Client Window Move PDU that ends a drag.
    /// It is sent before `events`, which hold the button's release: the server takes the window's place from it,
    /// then ends its move.
    pub(crate) window_move: Option<WindowMovePdu>,
    pub(crate) events: Vec<FastPathInputEvent>,
}

/// The pointer and the window moved or resized with it.
#[derive(Debug, Default)]
pub(crate) struct LocalMoves {
    /// The last place a pointer event named, in desktop coordinates.
    pointer: (i32, i32),
    left_held: bool,
    /// Where the left button was last pressed.
    press: Option<(i32, i32)>,
    /// The tracking sizes of the last Server Min Max Info PDU and the window it was for.
    track: Option<(u32, TrackSize)>,
    active: Option<LocalMoveSize>,
}

impl LocalMoves {
    pub(crate) fn set_min_max_info(&mut self, pdu: &MinMaxInfoPdu) {
        self.track = Some((pdu.window_id, TrackSize::from_pdu(pdu)));
    }

    /// Starts the move or resize a Server Move/Size Start PDU asks for, of a window at `rect` with `margins`.
    /// Returns whether it started.
    /// A start that arrives after the button was let go starts nothing: the server had the release and ends its
    /// move itself.
    pub(crate) fn start(&mut self, pdu: &LocalMoveSizePdu, rect: WindowRect, margins: ResizeMargins) -> bool {
        if !self.left_held {
            return false;
        }
        let track = self
            .track
            .filter(|(window_id, _)| *window_id == pdu.window_id)
            .map(|(_, track)| track);
        self.active = LocalMoveSize::start(pdu, rect, self.pointer, track)
            .map(|started| started.with_margins(margins).pressed_at(self.press, self.pointer));
        self.active.is_some()
    }

    pub(crate) fn active(&self) -> Option<&LocalMoveSize> {
        self.active.as_ref()
    }

    /// Forgets the move or resize, returning it.
    pub(crate) fn end(&mut self) -> Option<LocalMoveSize> {
        self.active.take()
    }

    /// Follows the pointer and the left button through the browser's input.
    /// While a window is dragged, the pointer's moves are kept from the server, which would otherwise move the
    /// window again.
    /// The left button's release ends the drag with the window's new rectangle.
    pub(crate) fn route(&mut self, events: &[FastPathInputEvent]) -> RoutedInput {
        let mut routed = RoutedInput::default();
        for event in events {
            if let FastPathInputEvent::MouseEvent(mouse) = event {
                let flags = mouse.flags;
                // A wheel event names no place.
                let is_wheel = flags.intersects(PointerFlags::VERTICAL_WHEEL | PointerFlags::HORIZONTAL_WHEEL);
                if !is_wheel {
                    self.pointer = (i32::from(mouse.x_position), i32::from(mouse.y_position));
                }
                let is_left_button = !is_wheel && flags.contains(PointerFlags::LEFT_BUTTON);
                if is_left_button {
                    self.left_held = flags.contains(PointerFlags::DOWN);
                    if self.left_held {
                        self.press = Some(self.pointer);
                    }
                }
                if let Some(active) = self.active.as_mut().filter(|active| active.is_dragging()) {
                    if flags == PointerFlags::MOVE {
                        active.follow(self.pointer);
                        continue;
                    }
                    if is_left_button && !self.left_held {
                        active.follow(self.pointer);
                        routed.window_move = Some(active.finish());
                    }
                }
            }
            routed.events.push(*event);
        }
        routed
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::input::mouse::MousePdu;

    use super::*;

    fn start_pdu(kind: MoveSizeType, x: i16, y: i16) -> LocalMoveSizePdu {
        LocalMoveSizePdu {
            window_id: 7,
            is_start: true,
            move_size_type: kind,
            x,
            y,
        }
    }

    const WINDOW: WindowRect = WindowRect {
        left: 100,
        top: 50,
        right: 400,
        bottom: 250,
    };

    // oracle: spec MS-RDPERP §2.2.2.7.2 - for RAIL_WMSZ_MOVE, PosX/PosY are the pointer's offset from the window's top-left edge.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_move_keeps_the_pointer_where_it_took_the_title_bar() {
        // Taken 20 px in from the left and 10 down, at (120, 60).
        let mut moving = LocalMoveSize::start(&start_pdu(MoveSizeType::Move, 20, 10), WINDOW, (120, 60), None).unwrap();
        assert_eq!(moving.current, WINDOW);

        assert!(moving.follow((320, 160)));
        assert_eq!(moving.current, WindowRect::at(300, 150, 300, 200));
        assert!(!moving.follow((320, 160)), "the same place is no change");
    }

    // oracle: mutant a window left at its start until the next pointer move.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_catches_up_with_a_pointer_that_moved_before_the_start_arrived() {
        let moving = LocalMoveSize::start(&start_pdu(MoveSizeType::Move, 20, 10), WINDOW, (220, 90), None).unwrap();
        assert_eq!(moving.current, WindowRect::at(200, 80, 300, 200));
    }

    // oracle: spec MS-RDPERP §2.2.2.7.4 - the window rectangle's coordinates are signed.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_may_be_moved_partly_off_the_desktop() {
        let mut moving = LocalMoveSize::start(&start_pdu(MoveSizeType::Move, 20, 10), WINDOW, (120, 60), None).unwrap();
        moving.follow((5, 3));
        assert_eq!(moving.current, WindowRect::at(-15, -7, 300, 200));
    }

    // oracle: reference FreeRDP/FreeRDP@58f2d5aa5e63:client/X11/xf_rail.c reports right and bottom one past the window.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_end_reports_the_new_rectangle() {
        let mut moving = LocalMoveSize::start(&start_pdu(MoveSizeType::Move, 20, 10), WINDOW, (120, 60), None).unwrap();
        moving.follow((140, 70));
        assert!(moving.is_dragging());

        let reported = moving.finish();

        assert!(!moving.is_dragging());
        assert_eq!(
            reported,
            WindowMovePdu {
                window_id: 7,
                rectangle: Rectangle {
                    left: 120,
                    top: 60,
                    right: 420,
                    bottom: 260
                }
            }
        );
    }

    // oracle: spec MS-RDPERP §2.2.2.7.4 - the window rectangle's coordinates are signed 16-bit integers.
    // oracle: reference FreeRDP/FreeRDP@58f2d5aa5e63:client/X11/xf_rail.c clamps them to that range.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_rectangle_past_the_16_bit_range_is_reported_at_its_edge() {
        let far = WindowRect::at(40_000, -40_000, 10, 10).to_pdu();
        assert_eq!((far.left, far.top), (i16::MAX, i16::MIN));
    }

    // oracle: spec MS-RDPERP §2.2.2.7.2 - MoveSizeType names the edge or corner being sized.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_resize_moves_only_the_edges_it_took() {
        // The bottom-right corner, taken at (400, 250) on the desktop.
        let mut resizing = LocalMoveSize::start(
            &start_pdu(MoveSizeType::BottomRight, 400, 250),
            WINDOW,
            (400, 250),
            None,
        )
        .unwrap();
        resizing.follow((450, 230));
        assert_eq!(resizing.current, WindowRect::at(100, 50, 350, 180));

        let mut resizing =
            LocalMoveSize::start(&start_pdu(MoveSizeType::Left, 100, 120), WINDOW, (100, 120), None).unwrap();
        resizing.follow((60, 300));
        assert_eq!(
            resizing.current,
            WindowRect::at(60, 50, 340, 200),
            "the left edge, not the height"
        );

        let mut resizing =
            LocalMoveSize::start(&start_pdu(MoveSizeType::TopRight, 400, 50), WINDOW, (400, 50), None).unwrap();
        resizing.follow((410, 20));
        assert_eq!(resizing.current, WindowRect::at(100, 20, 310, 230));
    }

    // oracle: spec MS-RDPERP §2.2.2.7.1 - MinTrackWidth, MinTrackHeight, MaxTrackWidth and MaxTrackHeight bound the size.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_resize_stays_within_the_tracking_sizes() {
        let track = TrackSize::from_pdu(&MinMaxInfoPdu {
            window_id: 7,
            values: [1920, 1080, 0, 0, 120, 80, 500, 400],
        });
        let mut resizing = LocalMoveSize::start(
            &start_pdu(MoveSizeType::TopLeft, 100, 50),
            WINDOW,
            (100, 50),
            Some(track),
        )
        .unwrap();

        resizing.follow((390, 240));
        assert_eq!(
            resizing.current,
            WindowRect::at(280, 170, 120, 80),
            "at least the smallest size, opposite edges kept"
        );

        resizing.follow((-300, -300));
        assert_eq!(
            resizing.current,
            WindowRect::at(-100, -150, 500, 400),
            "at most the largest"
        );
    }

    // oracle: mutant a resize that turns the window inside out.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_window_never_shrinks_past_one_pixel() {
        let mut resizing =
            LocalMoveSize::start(&start_pdu(MoveSizeType::Right, 400, 100), WINDOW, (400, 100), None).unwrap();
        resizing.follow((0, 100));
        assert_eq!(resizing.current.width(), 1);
    }

    // oracle: spec MS-RDPERP §2.2.2.7.2 - RAIL_WMSZ_KEYMOVE and RAIL_WMSZ_KEYSIZE start a move the keyboard drives, which is left to the server.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_keyboard_move_or_an_end_starts_nothing() {
        assert!(LocalMoveSize::start(&start_pdu(MoveSizeType::KeyMove, 0, 0), WINDOW, (0, 0), None).is_none());
        assert!(LocalMoveSize::start(&start_pdu(MoveSizeType::KeySize, 0, 0), WINDOW, (0, 0), None).is_none());
        let end = LocalMoveSizePdu {
            is_start: false,
            ..start_pdu(MoveSizeType::Move, 0, 0)
        };
        assert!(LocalMoveSize::start(&end, WINDOW, (0, 0), None).is_none());
    }

    fn mouse(flags: PointerFlags, x: u16, y: u16) -> FastPathInputEvent {
        FastPathInputEvent::MouseEvent(MousePdu {
            flags,
            number_of_wheel_rotation_units: 0,
            x_position: x,
            y_position: y,
        })
    }

    fn press(x: u16, y: u16) -> FastPathInputEvent {
        mouse(PointerFlags::LEFT_BUTTON | PointerFlags::DOWN, x, y)
    }

    fn release(x: u16, y: u16) -> FastPathInputEvent {
        mouse(PointerFlags::LEFT_BUTTON, x, y)
    }

    fn pointer_move(x: u16, y: u16) -> FastPathInputEvent {
        mouse(PointerFlags::MOVE, x, y)
    }

    /// Moves started by pressing the title bar at (120, 60), 20 px in and 10 down.
    fn moving() -> LocalMoves {
        let mut moves = LocalMoves::default();
        let routed = moves.route(&[pointer_move(120, 60), press(120, 60)]);
        assert_eq!(
            routed.events.len(),
            2,
            "nothing is held back before the server starts a move"
        );
        assert!(moves.start(&start_pdu(MoveSizeType::Move, 20, 10), WINDOW, ResizeMargins::default()));
        moves
    }

    // oracle: spec MS-RDPERP §1.3.2.5 - the client handles the mouse events itself, then reports the window's place and forwards the button-up.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_drag_keeps_its_pointer_moves_from_the_server_and_ends_with_the_window_s_place() {
        let mut moves = moving();

        let routed = moves.route(&[pointer_move(150, 80), pointer_move(170, 90)]);
        assert_eq!(routed, RoutedInput::default());
        assert_eq!(moves.active().unwrap().drawn_at(), Some((150, 80)));

        let routed = moves.route(&[pointer_move(180, 95), release(180, 95)]);
        assert_eq!(
            routed.window_move,
            Some(WindowMovePdu {
                window_id: 7,
                rectangle: Rectangle {
                    left: 160,
                    top: 85,
                    right: 460,
                    bottom: 285
                }
            })
        );
        assert_eq!(
            routed.events,
            vec![release(180, 95)],
            "the release follows the window's place"
        );
        assert!(
            !moves.active().unwrap().is_dragging(),
            "drawn where it was let go until the server places it"
        );
    }

    // oracle: spec MS-RDPERP §1.3.2.5 - the button-up ends the move.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_release_ends_the_drag_where_it_happens() {
        let mut moves = moving();
        let routed = moves.route(&[release(200, 100)]);
        assert_eq!(routed.window_move.unwrap().rectangle.left, 180);
    }

    // oracle: spec MS-RDPERP §1.3.2.5 - only the move's mouse events are kept from the server.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn after_the_release_the_pointer_reaches_the_server_again() {
        let mut moves = moving();
        moves.route(&[release(120, 60)]);
        let routed = moves.route(&[pointer_move(300, 300)]);
        assert_eq!(routed.events, vec![pointer_move(300, 300)]);
        assert_eq!(routed.window_move, None);
    }

    // oracle: mutant a drag that swallows keys or other buttons, such as the Escape that cancels it on the server.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn keys_and_other_buttons_pass_through_a_drag() {
        let mut moves = moving();
        let key = FastPathInputEvent::KeyboardEvent(ironrdp_pdu::input::fast_path::KeyboardFlags::empty(), 0x01);
        let right = mouse(PointerFlags::RIGHT_BUTTON | PointerFlags::DOWN, 130, 70);
        let routed = moves.route(&[key, right]);
        assert_eq!(routed.events, vec![key, right]);
        assert!(moves.active().unwrap().is_dragging());
    }

    // oracle: mutant a wheel event's (0, 0) taken as the pointer's place.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_wheel_event_moves_nothing() {
        let mut moves = moving();
        let wheel = mouse(PointerFlags::VERTICAL_WHEEL, 0, 0);
        moves.route(&[wheel]);
        let routed = moves.route(&[release(120, 60)]);
        assert_eq!(
            routed.window_move.unwrap().rectangle.left,
            100,
            "the wheel's (0, 0) is not the pointer"
        );
    }

    // oracle: mutant a start that arrives after the button-up keeping every pointer move from the server.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_start_after_the_release_starts_nothing() {
        let mut moves = LocalMoves::default();
        moves.route(&[press(120, 60), release(120, 60)]);
        assert!(!moves.start(&start_pdu(MoveSizeType::Move, 20, 10), WINDOW, ResizeMargins::default()));
        assert!(moves.active().is_none());
        assert_eq!(moves.route(&[pointer_move(130, 70)]).events.len(), 1);
    }

    // oracle: spec MS-RDPERP §2.2.2.7.1 - the Server Min Max Info PDU names the window it is for.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_resize_takes_the_tracking_sizes_sent_for_its_window() {
        let mut moves = LocalMoves::default();
        moves.set_min_max_info(&MinMaxInfoPdu {
            window_id: 8,
            values: [0, 0, 0, 0, 290, 190, 0, 0],
        });
        moves.route(&[press(400, 250)]);
        assert!(moves.start(
            &start_pdu(MoveSizeType::BottomRight, 400, 250),
            WINDOW,
            ResizeMargins::default()
        ));
        moves.route(&[pointer_move(110, 60)]);
        assert_eq!(
            moves.active().unwrap().outline().unwrap().width(),
            10,
            "another window's sizes are not this one's"
        );

        moves.set_min_max_info(&MinMaxInfoPdu {
            window_id: 7,
            values: [0, 0, 0, 0, 290, 190, 0, 0],
        });
        assert!(moves.start(
            &start_pdu(MoveSizeType::BottomRight, 400, 250),
            WINDOW,
            ResizeMargins::default()
        ));
        moves.route(&[pointer_move(110, 60)]);
        assert_eq!(
            moves.active().unwrap().outline(),
            Some(WindowRect::at(100, 50, 290, 190))
        );
        assert_eq!(moves.active().unwrap().drawn_at(), None);
    }

    const MARGINS: ResizeMargins = ResizeMargins {
        left: 7,
        top: 0,
        right: 7,
        bottom: 7,
    };

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - the resize margins extend the window geometry and are not included in it.
    // oracle: reference FreeRDP/FreeRDP@58f2d5aa5e63:client/X11/xf_rail.c reports the window grown by its resize margins.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_reported_rectangle_includes_the_resize_margins() {
        let mut resizing = LocalMoveSize::start(
            &start_pdu(MoveSizeType::BottomRight, 400, 250),
            WINDOW,
            (400, 250),
            None,
        )
        .unwrap()
        .with_margins(MARGINS)
        .pressed_at(Some((400, 250)), (420, 260));
        assert_eq!(
            resizing.current,
            WindowRect::at(100, 50, 320, 210),
            "drawn without them"
        );

        let reported = resizing.finish().rectangle;

        assert_eq!(
            (reported.left, reported.top, reported.right, reported.bottom),
            (93, 50, 427, 267)
        );
    }

    // oracle: mutant tracking sizes applied to the window without its resize margins.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_tracking_sizes_count_the_resize_margins() {
        let track = TrackSize::from_pdu(&MinMaxInfoPdu {
            window_id: 7,
            values: [0, 0, 0, 0, 290, 190, 500, 400],
        });
        let mut resizing = LocalMoveSize::start(
            &start_pdu(MoveSizeType::BottomRight, 400, 250),
            WINDOW,
            (400, 250),
            Some(track),
        )
        .unwrap()
        .with_margins(MARGINS)
        .pressed_at(Some((400, 250)), (400, 250));

        resizing.follow((0, 0));
        assert_eq!(resizing.current, WindowRect::at(100, 50, 276, 183));
        resizing.follow((2000, 2000));
        assert_eq!(resizing.current, WindowRect::at(100, 50, 486, 393));
    }

    // oracle: mutant a move anchored at the start PDU's offset, which may count the left resize margin.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_move_is_anchored_where_the_button_went_down() {
        // The start PDU's offset counts the left margin, the client's press point does not.
        let moving = LocalMoveSize::start(&start_pdu(MoveSizeType::Move, 27, 10), WINDOW, (120, 60), None)
            .unwrap()
            .with_margins(MARGINS)
            .pressed_at(Some((120, 60)), (120, 60));
        assert_eq!(moving.current, WINDOW, "the window does not jump as the drag starts");
    }
}
