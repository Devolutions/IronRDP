//! The single actor owning the shared desktop's RemoteApp state.
//!
//! Published applications outlive RDP connections; each connection rebuilds its window and surface state from the
//! applications that are still running.

use core::cmp::Reverse;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use ironrdp_core::Encode as _;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_egfx::pdu::{Avc420Region, PixelFormat, Point};
use ironrdp_egfx::server::{GraphicsPipelineServer, PlanarRegion};
use ironrdp_graphics::diff::{Rect, find_different_rects_sub};
use ironrdp_graphics::rdp6::{BgrAChannels, BitmapEncodeError, BitmapStreamEncoder, RleEncodeError};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_pdu::rdp::capability_sets::RailSupportLevel;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_pdu::window::{
    DesktopOrder, IconInfo, IconSource, MonitoredDesktop, ResizeMargins, ShowState, WindowIcon, WindowOrder,
    WindowOrderBody, WindowPoint, WindowSize, WindowState, WindowStyle, WindowingOrder,
};
use ironrdp_rail::{
    ClientStatusPdu, ClientSystemParameter, ExecutePdu, ExecuteResult, ExecuteResultPdu, GetApplicationIdResponsePdu,
    LocalMoveSizePdu, MinMaxInfoPdu, MoveSizeType, RailPdu, SystemCommand,
};
use ironrdp_server::{
    DesktopSize, EgfxServerMessage, GfxServerHandle, KeyboardEvent, MouseButton, MouseEvent, RGBAPointer, ServerEvent,
    WindowingOrders, WindowingOrdersStatus,
};
use objc2_core_graphics::CGEventFlags;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{debug, info, trace, warn};

use crate::config::{Config, Publication};
use crate::geometry::{Layout, Scale};
use crate::keymap::{KeyboardLayout, PressedKeys, mac_keycode};
use crate::launcher;
use crate::native::menu::{MenuBar, MenuCommand};
use crate::native::{
    self, Bounds, Button, Capture, CaptureFormat, InputEvent, NativeWindow, Permissions, WindowAction,
};
use crate::server::GfxHandler;
use crate::test_pattern::{self, TestPattern};
use crate::video_encoder::{AVC420_QP, EncodedFrame, VideoEncoder};

#[path = "menu_bar.rs"]
mod menu_bar;
#[path = "system_menu.rs"]
mod system_menu;
#[path = "tray.rs"]
mod tray;

const FINDER_BUNDLE_ID: &str = "com.apple.finder";

/// Time after the last application window closes before the connection ends, as Windows RemoteApp does.
const LAST_WINDOW_GRACE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const INTERACTIVE_INTERVAL: Duration = Duration::from_millis(16);
const DOCK_ANIMATION_TIMEOUT: Duration = Duration::from_secs(1);
/// A frame can span several ZGFX segments without making mstsc present each one separately.
const MAX_REGION_BYTES: usize = 480 * 1024;
const MIN_PLANAR_BYTES: usize = 60 * 1024;
/// Bound synchronous encoding to one 4K image per repaint.
const MAX_PLANAR_PIXELS: usize = 3840 * 2160;
/// Keeps at most 2 AVC420 frames in flight so the client decoder stays fed without building a deep queue.
const AVC420_MAX_FRAMES_IN_FLIGHT: u32 = 2;
/// Limit each transport write even when the client suspends frame acknowledgements.
pub(crate) const MAX_STRIPS_PER_BATCH: u32 = 8;
const MAX_STREAMS: usize = 16;
/// Budget one BGRA image per stream; the capture queue and damage history each use additional copies.
const MAX_FRAME_BYTES: u64 = 128 * 1024 * 1024;
/// Bound pending launches by the number of Execute Results we can send together.
const MAX_RAIL_WRITES: usize = 4;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// `WS_VISIBLE | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX`.
const STYLE_DOCUMENT: u32 = 0x10CF_0000;
/// `WS_VISIBLE | WS_POPUP`.
const STYLE_POPUP: u32 = 0x9000_0000;
/// `WS_EX_TOOLWINDOW | WS_EX_TOPMOST`.
const EX_STYLE_POPUP: u32 = 0x0000_0088;
/// `E_ACCESSDENIED`, reported when macOS privacy permissions are missing.
const RAW_ACCESS_DENIED: u32 = 0x8007_0005;
/// `E_INVALIDARG`, reported for launch arguments the server does not accept.
const RAW_INVALID_ARGUMENT: u32 = 0x8007_0057;

/// Messages delivered to the controller.
pub(crate) enum ControllerEvent {
    ServerEvents(mpsc::UnboundedSender<ServerEvent>),
    Rail {
        generation: u64,
        pdu: RailPdu,
    },
    Graphics {
        generation: u64,
        handle: GfxServerHandle,
        resize: watch::Sender<DesktopSize>,
        pointer: Option<watch::Sender<Option<RGBAPointer>>>,
        deadline: Instant,
    },
    Client {
        generation: u64,
        klid: u32,
        layout: anyhow::Result<Layout>,
    },
    Capabilities {
        generation: u64,
        rail: RailSupportLevel,
    },
    Layout {
        generation: u64,
        request: DisplayControlMonitorLayout,
    },
    Keyboard(KeyboardEvent),
    Mouse(MouseEvent, Instant),
    Selected {
        generation: u64,
        pid: i32,
        bundle_id: String,
    },
    Launched {
        generation: u64,
        request: ExecutePdu,
        bundle_id: String,
        result: anyhow::Result<i32>,
    },
    EncodedVideo {
        generation: u64,
        avc_generation: u64,
        window_id: u32,
        surface_id: u16,
        epoch: u64,
        width: u32,
        height: u32,
        result: anyhow::Result<EncodedFrame>,
        elapsed: Duration,
    },
    Snapshot {
        generation: u64,
        snapshot: NativeSnapshot,
    },
}

pub(crate) struct NativeSnapshot {
    windows: anyhow::Result<Vec<NativeWindow>>,
    permissions: Option<Permissions>,
    hidden: Vec<i32>,
    display_required: Option<anyhow::Result<bool>>,
    console_active: bool,
}

#[derive(Clone, Copy)]
struct ScrollConfirm {
    id: u32,
    pid: i32,
    x: u16,
    y: u16,
    at: Instant,
}

struct PendingEncoded {
    surface_id: u16,
    epoch: u64,
    width: u32,
    height: u32,
    frame: EncodedFrame,
}

async fn next_event(
    rx: &mut mpsc::Receiver<ControllerEvent>,
    pending: &mut Option<ControllerEvent>,
    local_drag: bool,
) -> Option<ControllerEvent> {
    use ControllerEvent::Mouse;
    use MouseEvent::{HorizontalScroll, VerticalScroll};

    let mut event = match pending.take() {
        Some(event) => event,
        None => rx.recv().await?,
    };
    // Wheel PDUs use the last pointer position, so even a move ends a run.
    // Never wait for another notch or combine opposite directions at a scroll boundary.
    if matches!(event, Mouse(VerticalScroll { .. } | HorizontalScroll { .. }, _))
        || local_drag && matches!(event, Mouse(MouseEvent::Move { .. }, _))
    {
        while let Ok(next) = rx.try_recv() {
            match (&mut event, &next) {
                // Only local geometry can discard intermediate positions without changing an application drag.
                (Mouse(MouseEvent::Move { .. }, _), Mouse(MouseEvent::Move { .. }, _)) => event = next,
                (Mouse(first, _), Mouse(second, _)) => {
                    if !combine_scroll(first, second) {
                        *pending = Some(next);
                        break;
                    }
                }
                _ => {
                    *pending = Some(next);
                    break;
                }
            }
        }
    }
    Some(event)
}

fn combine_scroll(first: &mut MouseEvent, second: &MouseEvent) -> bool {
    use MouseEvent::{HorizontalScroll, VerticalScroll};
    match (first, second) {
        (VerticalScroll { value }, VerticalScroll { value: delta })
        | (HorizontalScroll { value }, HorizontalScroll { value: delta })
            if value.signum() == delta.signum() && value.checked_add(*delta).is_some() =>
        {
            *value += delta;
            true
        }
        _ => false,
    }
}

struct RestoreScroll {
    window: u32,
    bounds: Bounds,
    deadline: Instant,
    wheel: Option<(MouseEvent, Instant)>,
}

// Cleanup must reach the controller even when the input queue is full.
#[derive(Clone, Copy)]
pub(crate) enum ConnectionEnd {
    Disconnected(u64),
    LostRelease(u64),
}

/// Connection generations: each accepted connection gets the next value.
pub(crate) static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn current_generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

struct PublishedApp {
    bundle_id: String,
    icons: Option<[IconInfo; 3]>,
}

struct RemoteWindow {
    rail_id: u32,
    badge: Option<String>,
    client_cloaked: bool,
    app_hidden: bool,
    owner: Option<u32>,
    native: NativeWindow,
    /// Last bounds sent to the client, which can have a larger work area than the Mac.
    displayed: Bounds,
    resize_margin: Option<u32>,
    /// Keep the client's position when macOS pulls the backing window back on screen.
    client_origin: Option<(i32, i32)>,
    monitor: usize,
    scale: Scale,
    stream: Option<Arc<native::WindowStream>>,
    retry_after: Option<Instant>,
    pending_frame: Option<Capture>,
    avc_encoder: Option<Arc<Mutex<Option<VideoEncoder>>>>,
    /// Monotonic counter incremented whenever the AVC420 encoder state is invalidated.
    avc_generation: u64,
    encoding: bool,
    pending_encoded: Option<PendingEncoded>,
    avc_alpha_applied: bool,
    avc_surface_visible: bool,
    streaming: bool,
    surface: Option<(u16, u32, u32)>,
    /// Keep the scaled image mapped while the replacement surface fills in bounded batches.
    preview: Option<ResizePreview>,
    /// Pixels last sent, for damage detection.
    sent: Vec<u8>,
    /// Whether each horizontal strip of `sent` reached the client.
    valid: Vec<bool>,
    next_strip: usize,
    missing_image_deadline: Option<Instant>,
    announced: Option<ShowState>,
    dock_animation_deadline: Option<Instant>,
    minimize_deadline: Option<Instant>,
    restore: Option<RestorePlacement>,
    /// Last window and work area checked outside a drag, so a fixed-size window is not moved every poll.
    checked_placement: Option<(Bounds, Bounds)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResizePreview {
    surface_id: u16,
    width: u32,
    height: u32,
    /// True once the replacement AVC420 surface has queued its first frame and awaits the swap frame.
    avc_ready: bool,
}

#[derive(Clone, Copy)]
struct RestorePlacement {
    native: Bounds,
    client_origin: Option<(i32, i32)>,
    maximized: bool,
}

impl RemoteWindow {
    fn cloaked(&self) -> bool {
        self.client_cloaked || self.app_hidden
    }

    fn resize_edge(&self, (x, y): (i32, i32)) -> Option<MoveSizeType> {
        use MoveSizeType::*;
        let margin = self.resize_margin?;
        let b = self.displayed;
        let right = b.x.saturating_add_unsigned(b.width);
        let bottom = b.y.saturating_add_unsigned(b.height);
        if !(b.x.saturating_sub_unsigned(margin)..right.saturating_add_unsigned(margin)).contains(&x)
            || !(b.y.saturating_sub_unsigned(margin)..bottom.saturating_add_unsigned(margin)).contains(&y)
        {
            return None;
        }
        match (x < b.x, right <= x, y < b.y, bottom <= y) {
            (true, _, true, _) => Some(TopLeft),
            (_, true, true, _) => Some(TopRight),
            (true, _, _, true) => Some(BottomLeft),
            (_, true, _, true) => Some(BottomRight),
            (true, ..) => Some(Left),
            (_, true, ..) => Some(Right),
            (_, _, true, _) => Some(Top),
            (_, _, _, true) => Some(Bottom),
            _ => None,
        }
    }

    fn place_child(&self, child: &NativeWindow, layout: &Layout, work: Option<Bounds>) -> Bounds {
        let origin = self.displayed;
        let source = self.native.bounds;
        let mut bounds = self.scale.rect(child.bounds);
        bounds.x = origin
            .x
            .saturating_add(self.scale.pixels(child.bounds.x.saturating_sub(source.x)));
        bounds.y = origin
            .y
            .saturating_add(self.scale.pixels(child.bounds.y.saturating_sub(source.y)));
        layout.reachable(bounds, self.monitor, work)
    }

    fn native_point(&self, (x, y): (i32, i32)) -> (u16, u16) {
        let axis = |v: i32, origin: i32, start: i32, length: u32, pixels: u32| {
            let offset = u64::from(v.abs_diff(origin)) * u64::from(length);
            let extent = u64::from(pixels.max(1));
            let points = ((offset + extent / 2) / extent).min(u64::from(length.saturating_sub(1)));
            clamp_point(start.saturating_add_unsigned(u32::try_from(points).expect("inside native window")))
        };
        let b = self.native.bounds;
        (
            axis(x, self.displayed.x, b.x, b.width, self.displayed.width),
            axis(y, self.displayed.y, b.y, b.height, self.displayed.height),
        )
    }

    fn place_document(
        &mut self,
        layout: &Layout,
        native: Bounds,
        work: Option<Bounds>,
        grab: Option<&mut PointerGrab>,
    ) -> Bounds {
        let old = self.native.bounds;
        let moved = (old.x, old.y) != (native.x, native.y);
        let resized = (old.width, old.height) != (native.width, native.height);
        let mut anchor = None;
        let mut resize = None;
        if let Some(grab) = grab {
            if grab.kind.is_none() && (moved || resized) {
                grab.kind = grab.detect(native);
            }
            if grab.kind == Some(MoveSizeType::Move) {
                self.client_origin = Some(grab.origin);
                anchor = Some((grab.anchor, grab.scale));
            } else if grab.released {
                resize = Some(&*grab);
            } else if resized && !grab.local {
                self.client_origin = Some((
                    grab.start
                        .x
                        .saturating_add(grab.scale.pixels(native.x.saturating_sub(grab.native.x))),
                    grab.start
                        .y
                        .saturating_add(grab.scale.pixels(native.y.saturating_sub(grab.native.y))),
                ));
            }
        } else if moved
            && self
                .checked_placement
                .is_some_and(|(checked, work)| checked == old && old == old.fit_inside(work))
        {
            // A new application move supersedes the client position, unlike a pending Mac edge correction.
            self.client_origin = None;
        }
        let base = anchor.map_or(self.scale, |(_, scale)| scale);
        let mut rect = base.rect(native);
        if let Some((x, y)) = self.client_origin {
            rect.x = x;
            rect.y = y;
        }
        // Compare the original footprint throughout a drag, not the result of the previous DPI switch.
        if self.announced.is_none() || self.client_origin.is_some() && (anchor.is_some() || self.displayed != rect) {
            self.monitor = layout.select(rect, self.monitor);
        }
        self.scale = layout.scale(self.monitor);
        if let Some(((x, y), scale)) = anchor
            && scale != self.scale
        {
            rect.x += x - self.scale.pixels(scale.points(x));
            rect.y += y - self.scale.pixels(scale.points(y));
        }
        rect.width = self.scale.length(native.width);
        rect.height = self.scale.length(native.height);
        if let Some(grab) = resize {
            grab.anchor_resize(&mut rect);
        }
        let placed = layout.reachable(rect, self.monitor, work);
        // AXPosition can arrive before AXSize; clamping that intermediate frame must not move the restore point.
        if anchor.is_some() || resize.is_some() {
            self.client_origin = Some((placed.x, placed.y));
        }
        placed
    }

    fn reset_avc_encoder(&mut self) {
        self.avc_encoder = None;
        self.pending_encoded = None;
        self.avc_generation = self.avc_generation.wrapping_add(1);
    }

    fn retire_stream(&mut self) {
        self.stream = None;
        self.pending_frame = None;
        self.reset_avc_encoder();
        self.avc_alpha_applied = false;
        self.retry_after = None;
        self.streaming = false;
        self.missing_image_deadline = None;
    }

    fn clear_surface_state(&mut self) {
        let had_surface = self.surface.is_some();
        self.surface = None;
        self.preview = None;
        self.reset_avc_encoder();
        self.avc_alpha_applied = false;
        self.avc_surface_visible = false;
        self.valid.clear();
        if had_surface && let Some(stream) = &self.stream {
            if stream.format() == CaptureFormat::Avc420 {
                self.retire_stream();
            } else {
                stream.invalidate_video_digest();
            }
        }
    }

    fn has_frame(&self) -> bool {
        if self.pending_frame.is_some() {
            return true;
        }
        let Some(stream) = &self.stream else { return false };
        stream.has_new_frame(|frame| {
            if !self.streaming || self.preview.is_some() || self.surface.is_none() || !self.valid.iter().all(|v| *v) {
                return false;
            }
            // ScreenCaptureKit can repeat complete frames at display rate even when the window is idle.
            self.sent == frame.bgra
        })
    }

    fn minimize(&mut self) {
        self.native.minimized = true;
        self.retire_stream();
        self.sent.clear();
        self.valid.clear();
    }

    fn needs_capture(&self, input: &InputState, grab: Option<&PointerGrab>) -> bool {
        !matches!(
            self.native.id,
            test_pattern::WINDOW_ID | system_menu::WINDOW_ID | menu_bar::WINDOW_ID
        ) && !self.native.minimized
            && !self.cloaked()
            && (self.preview.is_none() || input.pressed_buttons & Button::Left.bit() == 0)
            // During a local drag, mstsc reuses its mapping while the stream keeps the newest frame.
            && !grab.is_some_and(|g| g.window == self.rail_id && g.local && !g.released)
    }

    fn preview_resize(&mut self, gfx: &GfxServerHandle, bounds: Bounds) {
        let Some((surface, width, height)) = self.preview.map(|p| (p.surface_id, p.width, p.height)).or(self.surface)
        else {
            return;
        };
        let mapped = gfx
            .lock()
            .expect("graphics pipeline lock poisoned")
            .map_surface_region_to_scaled_window(
                surface,
                u64::from(self.rail_id),
                width,
                height,
                bounds.width,
                bounds.height,
            );
        if mapped {
            if let Some(preview) = self.preview.as_mut() {
                preview.avc_ready = false;
            } else {
                self.preview = Some(ResizePreview {
                    surface_id: surface,
                    width,
                    height,
                    avc_ready: false,
                });
                self.surface = None;
                self.reset_avc_encoder();
            }
        }
    }

    fn finish_resize(&mut self, gfx: &mut GraphicsPipelineServer, surface: u16, width: u32, height: u32) -> bool {
        // Present the complete replacement in its own frame so mstsc repaints the entire window
        // and resets any prior scaled-window transform to 1:1.
        if let Some(preview) = self.preview
            && gfx.map_surface_region_to_scaled_window(surface, u64::from(self.rail_id), width, height, width, height)
        {
            gfx.delete_surface(preview.surface_id);
            self.preview = None;
            return true;
        }
        false
    }
}

struct PointerGrab {
    window: u32,
    start: Bounds,
    native: Bounds,
    scale: Scale,
    anchor: (i32, i32),
    origin: (i32, i32),
    kind: Option<MoveSizeType>,
    local: bool,
    released: bool,
    forwarded_motion: bool,
    keyboard_preview: Option<Bounds>,
    last_native: (u16, u16),
}

impl PointerGrab {
    fn new(window: &RemoteWindow, (x, y): (i32, i32)) -> Self {
        Self {
            window: window.rail_id,
            native: window.native.bounds,
            start: window.displayed,
            scale: window.scale,
            anchor: (
                x.saturating_sub(window.displayed.x),
                y.saturating_sub(window.displayed.y),
            ),
            origin: (window.displayed.x, window.displayed.y),
            kind: None,
            local: false,
            released: false,
            forwarded_motion: false,
            keyboard_preview: None,
            last_native: window.native_point((x, y)),
        }
    }

    fn detect(&self, now: Bounds) -> Option<MoveSizeType> {
        use MoveSizeType::*;
        let horizontal = self.native.width != now.width;
        let vertical = self.native.height != now.height;
        let left = now.x != self.native.x;
        let top = now.y != self.native.y;
        let edge = self.scale.length(10);
        let x = self.anchor.0.unsigned_abs();
        let y = self.anchor.1.unsigned_abs();
        if (horizontal && edge < if left { x } else { self.start.width.abs_diff(x) })
            || (vertical && edge < if top { y } else { self.start.height.abs_diff(y) })
        {
            return None;
        }
        Some(match (horizontal, vertical, left, top) {
            (true, true, true, true) => TopLeft,
            (true, true, false, true) => TopRight,
            (true, true, true, false) => BottomLeft,
            (true, true, false, false) => BottomRight,
            (true, false, true, _) => Left,
            (true, false, false, _) => Right,
            (false, true, _, true) => Top,
            (false, true, _, false) => Bottom,
            (false, false, _, _) => Move,
        })
    }

    fn track(&mut self, point: (i32, i32)) -> (u16, u16) {
        self.origin = (point.0 - self.anchor.0, point.1 - self.anchor.1);
        if self.kind != Some(MoveSizeType::Move) && !self.local {
            let y = point.1 - self.start.y;
            self.last_native = (
                clamp_point(self.native.x.saturating_add(self.scale.points(point.0 - self.start.x))),
                clamp_point(self.native.y.saturating_add(self.scale.points(y))),
            );
        }
        self.last_native
    }

    // Some clients forward keys instead of running a local window manager loop.
    fn keyboard_step(&mut self, event: &KeyboardEvent, area: Bounds) -> Option<Bounds> {
        let rect = self.keyboard_preview.as_mut()?;
        let KeyboardEvent::Pressed { code, .. } = *event else {
            return None;
        };
        let step = self.scale.pixels(8);
        let (dx, dy) = match code {
            0x01 | 0x1C => {
                self.released = true;
                return (code == 0x1C).then_some(*rect);
            }
            0x48 => (0, -step),
            0x4B => (-step, 0),
            0x4D => (step, 0),
            0x50 => (0, step),
            _ => return None,
        };
        if self.kind == Some(MoveSizeType::KeyMove) {
            rect.x = rect.x.saturating_add(dx);
            rect.y = rect.y.saturating_add(dy);
        } else {
            rect.width = rect.width.saturating_add_signed(dx).max(1);
            rect.height = rect.height.saturating_add_signed(dy).max(1);
        }
        *rect = rect.fit_inside(area);
        None
    }

    fn resize_at(&self, (x, y): (i32, i32)) -> Bounds {
        use MoveSizeType::*;
        let dx = x - self.start.x - self.anchor.0;
        let dy = y - self.start.y - self.anchor.1;
        let mut rect = self.start;
        match self.kind {
            Some(Left | TopLeft | BottomLeft) => {
                rect.width = rect.width.saturating_add_signed(-dx).max(1);
            }
            Some(Right | TopRight | BottomRight) => rect.width = rect.width.saturating_add_signed(dx).max(1),
            _ => {}
        }
        match self.kind {
            Some(Top | TopLeft | TopRight) => {
                rect.height = rect.height.saturating_add_signed(-dy).max(1);
            }
            Some(Bottom | BottomLeft | BottomRight) => rect.height = rect.height.saturating_add_signed(dy).max(1),
            _ => {}
        }
        self.anchor_resize(&mut rect);
        rect
    }

    fn anchor_resize(&self, rect: &mut Bounds) {
        use MoveSizeType::*;
        if matches!(self.kind, Some(Left | TopLeft | BottomLeft)) {
            rect.x = self
                .start
                .x
                .saturating_add_unsigned(self.start.width)
                .saturating_sub_unsigned(rect.width);
        }
        if matches!(self.kind, Some(Top | TopLeft | TopRight)) {
            rect.y = self
                .start
                .y
                .saturating_add_unsigned(self.start.height)
                .saturating_sub_unsigned(rect.height);
        }
    }
}

struct GraphicsWrite {
    epoch: u64,
    deadline: Instant,
    written: oneshot::Receiver<()>,
}

struct Click {
    window: u32,
    button: Button,
    position: (u16, u16),
    received: Instant,
    count: u32,
}

impl Click {
    fn near(&self, (x, y): (u16, u16)) -> bool {
        self.position.0.abs_diff(x) <= 3 && self.position.1.abs_diff(y) <= 3
    }
}

#[derive(Default)]
pub(crate) struct InputState {
    pressed_buttons: u8,
    physical_buttons: u8,
    swapped: bool,
    click: Option<Click>,
    pressed_keys: PressedKeys,
    high_surrogates: [Option<u16>; 2],
    pointer: (u16, u16),
    reported_missing_input: bool,
}

impl Drop for InputState {
    fn drop(&mut self) {
        let mut flags = CGEventFlags::from_bits_retain(u64::MAX);
        for release in mouse_button_release_events(self.pressed_buttons, self.pointer) {
            let modifiers = self.pressed_keys.command_flags(release, None);
            if let Err(error) = native::post_input(release, &mut self.pressed_buttons, 1, modifiers, Some(&mut flags)) {
                warn!(%error, "Could not release held input");
            }
        }
        self.release_keys_with_flags(&mut flags);
    }
}

impl InputState {
    pub(crate) fn release_keys(&mut self) {
        let mut flags = CGEventFlags::from_bits_retain(u64::MAX);
        self.release_keys_with_flags(&mut flags);
    }

    fn release_keys_with_flags(&mut self, flags: &mut CGEventFlags) {
        self.high_surrogates = [None; 2];
        for release in self.pressed_keys.release_events() {
            let modifiers = self.pressed_keys.command_flags(release, None);
            if let Err(error) = native::post_input(release, &mut self.pressed_buttons, 1, modifiers, Some(flags)) {
                warn!(%error, "Could not release held input");
            }
        }
        self.pressed_keys.clear_held();
    }
    fn map_buttons(&mut self, event: &mut MouseEvent, swap: bool) {
        let MouseEvent::Button { button, pressed, .. } = event else {
            return;
        };
        let (bit, opposite) = match button {
            MouseButton::Left => (Button::Left.bit(), MouseButton::Right),
            MouseButton::Right => (Button::Right.bit(), MouseButton::Left),
            _ => return,
        };
        // Keep the mapping through the last release, including clicks consumed by a menu or local drag.
        if self.physical_buttons == 0 {
            self.swapped = swap;
        }
        if *pressed {
            self.physical_buttons |= bit;
        } else {
            self.physical_buttons &= !bit;
        }
        if self.swapped {
            *button = opposite;
        }
    }

    // Releases belong to the original press even when focus or the pointer has moved.
    pub(crate) fn keyboard(&mut self, event: KeyboardEvent) -> Option<InputEvent> {
        let input = match event {
            KeyboardEvent::Pressed { extended1: true, .. } | KeyboardEvent::Released { extended1: true, .. } => {
                debug!("Ignoring the E1 prefix of the unsupported Pause key");
                return None;
            }
            KeyboardEvent::Pressed { code, extended, .. } | KeyboardEvent::Released { code, extended, .. } => {
                let pressed = matches!(event, KeyboardEvent::Pressed { .. });
                let Some(keycode) = mac_keycode(code, extended) else {
                    debug!(code, extended, "Unmapped scancode");
                    return None;
                };
                InputEvent::Key { keycode, pressed }
            }
            KeyboardEvent::UnicodePressed(unit) | KeyboardEvent::UnicodeReleased(unit) => {
                let pressed = matches!(event, KeyboardEvent::UnicodePressed(_));
                // Key-down and key-up each carry their own UTF-16 sequence.
                let pending = &mut self.high_surrogates[usize::from(pressed)];
                if (0xD800..0xDC00).contains(&unit) {
                    *pending = Some(unit);
                    return None;
                }
                let high = pending.take();
                let (units, len) = if (0xDC00..0xE000).contains(&unit) {
                    let Some(high) = high else {
                        warn!("Dropping an unpaired low surrogate");
                        return None;
                    };
                    ([high, unit], 2)
                } else {
                    ([unit, 0], 1)
                };
                InputEvent::Unicode { units, len, pressed }
            }
            KeyboardEvent::Synchronize(flags) => {
                // [MS-RDPBCGR] §2.2.8.1.1.3.1.1.5 resets the server key state to all keys up.
                self.release_keys();
                self.pressed_keys.caps_lock = flags.contains(SynchronizeFlags::CAPS_LOCK);
                return None;
            }
        };
        if matches!(
            input,
            InputEvent::Key { pressed: false, .. } | InputEvent::Unicode { pressed: false, .. }
        ) {
            if self.pressed_keys.release_events().any(|release| release == input) {
                self.post(input);
            }
            return None;
        }
        Some(input)
    }

    pub(crate) fn mouse(&mut self, event: MouseEvent) -> Option<InputEvent> {
        let input = match event {
            MouseEvent::Move { x, y } => {
                self.pointer = (x, y);
                InputEvent::Move {
                    x: f64::from(x),
                    y: f64::from(y),
                }
            }
            MouseEvent::Button { x, y, button, pressed } => {
                self.pointer = (x, y);
                let button = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Right => Button::Right,
                    MouseButton::Middle => Button::Middle,
                    _ => return None,
                };
                InputEvent::Button {
                    x: f64::from(x),
                    y: f64::from(y),
                    button,
                    pressed,
                }
            }
            MouseEvent::VerticalScroll { value } => InputEvent::Scroll {
                pointer: self.pointer,
                vertical: i32::from(value),
                horizontal: 0,
            },
            MouseEvent::HorizontalScroll { value } => InputEvent::Scroll {
                pointer: self.pointer,
                vertical: 0,
                horizontal: i32::from(value),
            },
            _ => return None,
        };
        if let InputEvent::Button {
            button, pressed: false, ..
        } = input
        {
            if self.pressed_buttons & button.bit() != 0 {
                self.post(input);
            }
            return None;
        }
        Some(input)
    }

    pub(crate) fn post(&mut self, input: InputEvent) {
        self.post_target(input, None);
    }

    fn post_target(&mut self, input: InputEvent, shortcut_target: Option<&str>) {
        let flags = self.pressed_keys.command_flags(input, shortcut_target);
        self.inject(input, flags);
    }

    fn post_text(&mut self, text: &str) {
        // Pair each translated press immediately; the client's physical release has no held key to release.
        for ch in text.chars() {
            let mut units = [0; 2];
            let len = ch.encode_utf16(&mut units).len();
            for pressed in [true, false] {
                if !self.inject(InputEvent::Unicode { units, len, pressed }, Some(CGEventFlags::empty())) {
                    return;
                }
            }
        }
    }

    fn inject(&mut self, input: InputEvent, flags: Option<CGEventFlags>) -> bool {
        let count = match (&self.click, input) {
            (Some(click), InputEvent::Button { button, .. }) if click.button == button => click.count,
            _ => 1,
        };
        if let Err(error) = native::post_input(input, &mut self.pressed_buttons, count, flags, None) {
            self.click = None;
            if !self.reported_missing_input {
                warn!(%error, "Input injection failed");
                self.reported_missing_input = true;
            }
            false
        } else {
            self.pressed_keys
                .record(input, flags.is_some_and(|f| f.contains(CGEventFlags::MaskCommand)));
            true
        }
    }
}

pub(crate) struct Controller {
    config: Arc<Config>,
    console_active: fn() -> bool,
    tx: mpsc::Sender<ControllerEvent>,
    events: Option<mpsc::UnboundedSender<ServerEvent>>,
    generation: u64,
    client_status: Option<ClientStatusPdu>,
    client_rail: RailSupportLevel,
    display_request: Option<(Instant, bool)>,
    pending_executes: VecDeque<ExecutePdu>,
    pending_rail: VecDeque<(Instant, oneshot::Receiver<()>)>,
    gfx: Option<GfxServerHandle>,
    pointer: Option<watch::Sender<Option<RGBAPointer>>>,
    pub(crate) gfx_handler: GfxHandler,
    graphics_permit: Arc<Semaphore>,
    pending_graphics: Option<GraphicsWrite>,
    resize: Option<watch::Sender<DesktopSize>>,
    layout: Layout,
    layout_dirty: bool,
    graphics_epoch: u64,
    frame_ack_deadline: Option<Instant>,
    frame_ready: Arc<Notify>,
    next_capture: Option<u32>,
    startup_deadline: Option<Instant>,
    permits: Arc<Semaphore>,
    /// Published applications by process, kept across connections.
    apps: HashMap<i32, PublishedApp>,
    launcher: Option<launcher::Session>,
    test_pattern: Option<TestPattern>,
    next_rail_id: u32,
    /// Indexed by CoreGraphics number, not by the ID sent to the client.
    windows: BTreeMap<u32, RemoteWindow>,
    tray: tray::Tray,
    system_menu: Option<system_menu::SystemMenu>,
    menu_bar: Option<menu_bar::MenuBarWindow>,
    alt_owner: Option<u32>,
    menu: Option<MenuBar>,
    menu_stale: bool,
    menu_press: Option<MenuCommand>,
    pending_insets: HashMap<(i32, u32), Instant>,
    z_order: Vec<u32>,
    marker: Option<u32>,
    local_focus: bool,
    /// Active window last reported to the client.
    active_window: u32,
    desktop_hooked: bool,
    had_window: bool,
    grace_deadline: Option<Instant>,
    input: InputState,
    swap_buttons: bool,
    keyboard_cues: bool,
    client_pointer: (u16, u16),
    grab: Option<PointerGrab>,
    keyboard_layout: Option<KeyboardLayout>,
    feedback_until: Instant,
    scroll_until: Instant,
    pending_minimize: Option<(u32, Instant)>,
    restore_scroll: Option<RestoreScroll>,
    client_area: Option<Bounds>,
    snapshot_in_flight: bool,
    scroll_confirm: Option<ScrollConfirm>,
    console_confirmed_at: Option<Instant>,
    last_pointer_sample: Option<(u16, u16)>,
    next_running_scan: Option<Instant>,
}

impl Controller {
    pub(crate) fn new(config: Arc<Config>, tx: mpsc::Sender<ControllerEvent>, console_active: fn() -> bool) -> Self {
        let (width, height) = native::main_display_size();
        let frame_ready: Arc<Notify> = Arc::default();
        Self {
            config,
            console_active,
            tx,
            events: None,
            generation: 0,
            client_status: None,
            client_rail: RailSupportLevel::empty(),
            display_request: None,
            pending_executes: VecDeque::new(),
            pending_rail: VecDeque::new(),
            gfx: None,
            pointer: None,
            gfx_handler: GfxHandler::new(Arc::clone(&frame_ready)),
            graphics_permit: Arc::new(Semaphore::new(1)),
            pending_graphics: None,
            resize: None,
            layout: Layout::single(width, height, Scale::ONE),
            layout_dirty: false,
            graphics_epoch: 0,
            frame_ack_deadline: None,
            frame_ready,
            next_capture: None,
            startup_deadline: None,
            permits: Arc::new(Semaphore::new(MAX_RAIL_WRITES)),
            apps: HashMap::new(),
            launcher: None,
            test_pattern: None,
            next_rail_id: 1,
            windows: BTreeMap::new(),
            tray: tray::Tray::default(),
            system_menu: None,
            menu_bar: None,
            alt_owner: None,
            menu: None,
            menu_stale: false,
            menu_press: None,
            pending_insets: HashMap::new(),
            z_order: Vec::new(),
            marker: None,
            local_focus: false,
            active_window: MonitoredDesktop::NO_ACTIVE_WINDOW,
            desktop_hooked: false,
            had_window: false,
            grace_deadline: None,
            input: InputState::default(),
            swap_buttons: false,
            keyboard_cues: false,
            client_pointer: (0, 0),
            grab: None,
            keyboard_layout: None,
            feedback_until: Instant::now(),
            scroll_until: Instant::now(),
            pending_minimize: None,
            restore_scroll: None,
            client_area: None,
            snapshot_in_flight: false,
            scroll_confirm: None,
            console_confirmed_at: None,
            last_pointer_sample: None,
            next_running_scan: None,
        }
    }

    pub(crate) async fn run(
        mut self,
        mut rx: mpsc::Receiver<ControllerEvent>,
        mut ended: watch::Receiver<Option<ConnectionEnd>>,
    ) {
        enum Work {
            Event(ControllerEvent),
            FrameReady,
            GraphicsWritten(Result<(), oneshot::error::RecvError>),
            Poll { motion: bool },
            End,
        }

        let mut next_regular = Instant::now();
        let mut next_motion = next_regular;
        let mut pending = None;
        let mut just_polled = false;
        loop {
            let now = Instant::now();
            let local_drag = self.grab.as_ref().is_some_and(|g| g.local && !g.released);
            let tracking = self
                .grab
                .as_ref()
                .is_some_and(|g| !g.released && (g.local || g.origin != (g.start.x, g.start.y)));
            let interactive = tracking
                || now < self.feedback_until
                || self.windows.values().any(|w| {
                    !w.native.minimized
                        && !w.cloaked()
                        && (w.preview.is_some()
                            || w.pending_encoded.is_some()
                            || w.has_frame()
                            || w.missing_image_deadline.is_some())
                });
            // Bound the delay so long gestures still discover new and closed windows.
            let scrolling = now < self.scroll_until && self.grab.is_none();
            let discovery = if local_drag {
                next_regular + 3 * POLL_INTERVAL
            } else if scrolling {
                next_regular.max(self.scroll_until.min(next_regular + 3 * POLL_INTERVAL))
            } else if !tracking
                && self.grab.as_ref().is_some_and(|g| !g.released)
                && let Some(click) = &self.input.click
            {
                // Let the first drag event reach AppKit before a regular poll blocks the input queue.
                next_regular.max(click.received + POLL_INTERVAL)
            } else {
                next_regular
            };
            let queued = pending.is_some() || !rx.is_empty();
            let next = if interactive && (tracking || scrolling || !queued) {
                next_motion
            } else {
                discovery.max(next_motion)
            };
            // Check for AppKit movement between drag events so a full queue cannot delay the handoff to mstsc.
            let alternate = scrolling || tracking && !local_drag;
            let paint_due = alternate && interactive && !just_polled && next <= now;
            let input_due = alternate && just_polled && queued;
            let has_pending_write = self.pending_graphics.is_some();
            let work = tokio::select! {
                Ok(()) = ended.changed() => Work::End,
                res = async {
                    match &mut self.pending_graphics {
                        Some(pending) => (&mut pending.written).await,
                        None => core::future::pending().await,
                    }
                }, if has_pending_write => Work::GraphicsWritten(res),
                // Wake immediately on new capture samples or FrameAcknowledge without waiting for a poll tick.
                () = self.frame_ready.notified() => Work::FrameReady,
                event = next_event(&mut rx, &mut pending, local_drag), if !paint_due => match event {
                    Some(event) => Work::Event(event),
                    None => return,
                },
                _ = tokio::time::sleep_until(next), if !input_due => {
                    let now = Instant::now();
                    let motion = now < discovery;
                    next_motion = now + INTERACTIVE_INTERVAL;
                    Work::Poll { motion }
                }
            };
            just_polled = matches!(work, Work::Poll { .. });
            if let Work::GraphicsWritten(res) = work {
                if let Some(pending) = self.pending_graphics.take()
                    && res.is_err()
                    && pending.epoch == self.gfx_handler.epoch()
                {
                    warn!("Graphics write failed; disconnecting the client");
                    self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                    continue;
                }
                self.pump_video();
                continue;
            }
            if matches!(work, Work::FrameReady) {
                if self.desktop_hooked && !self.layout_dirty {
                    self.pump_video();
                }
                continue;
            }
            // Forwarded motion only records client coordinates.
            // Check the console on regular polls and on release before touching the native window.
            let client_motion = local_drag
                && self.system_menu.is_none()
                && matches!(work, Work::Event(ControllerEvent::Mouse(MouseEvent::Move { .. }, _)));
            let fast_mouse = matches!(
                work,
                Work::Event(ControllerEvent::Mouse(
                    MouseEvent::Move { .. } | MouseEvent::VerticalScroll { .. } | MouseEvent::HorizontalScroll { .. },
                    _
                ))
            );
            let recent_console = fast_mouse
                && self
                    .console_confirmed_at
                    .is_some_and(|at| now.duration_since(at) < POLL_INTERVAL);
            let skip_console = client_motion
                || recent_console
                || matches!(
                    work,
                    Work::Event(ControllerEvent::EncodedVideo { .. } | ControllerEvent::Snapshot { .. })
                );
            // Let the transport finish a pending graphics write while Quartz answers.
            let checking_input = !skip_console
                && self.pending_graphics.is_some()
                && matches!(
                    work,
                    Work::Event(ControllerEvent::Mouse(..) | ControllerEvent::Keyboard(_))
                );
            let ownership = if checking_input {
                let query = self.console_active;
                match tokio::task::spawn_blocking(move || objc2::rc::autoreleasepool(|_| query())).await {
                    Ok(active) => Some(active),
                    Err(error) => {
                        warn!(%error, "Console query failed");
                        Some(false)
                    }
                }
            } else {
                None
            };
            // Retire queued work before dispatch, even if the next client has already connected.
            let end = *ended.borrow();
            match end {
                Some(ConnectionEnd::Disconnected(generation)) => self.adopt(generation + 1),
                Some(ConnectionEnd::LostRelease(generation)) if self.generation <= generation => {
                    self.generation = generation;
                    self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
                    self.generation += 1;
                }
                _ => {}
            }
            if !skip_console && matches!(work, Work::Event(_)) && self.gfx.is_some() {
                let active = ownership.unwrap_or_else(self.console_active);
                if active {
                    self.console_confirmed_at = Some(Instant::now());
                } else {
                    self.console_confirmed_at = None;
                }
                if !self.require_console(active) {
                    continue;
                }
            }
            if self.desktop_hooked && !self.graphics_ready() {
                warn!("RemoteApp graphics channel lost; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                continue;
            }
            match work {
                Work::End | Work::FrameReady | Work::GraphicsWritten(_) => {}
                Work::Event(event) => self.handle(event).await,
                Work::Poll { motion } => {
                    if !motion
                        && self.desktop_hooked
                        && !self.layout_dirty
                        && !self.apps.is_empty()
                        && self.pending_minimize.is_none()
                    {
                        if !self.snapshot_in_flight {
                            self.spawn_snapshot_poll();
                        }
                        next_regular = Instant::now() + POLL_INTERVAL;
                    } else {
                        let started = Instant::now();
                        self.poll(motion).await;
                        if started.elapsed().as_millis() >= 10 {
                            trace!(motion, ms = started.elapsed().as_millis(), "Slow poll");
                        }
                        if !motion {
                            // A slow WindowServer or AX query must not make another desktop poll immediately due.
                            next_regular = Instant::now() + POLL_INTERVAL;
                        }
                    }
                }
            }
            self.flush_rail().await;
            if self.pending_graphics.is_some() || !rx.is_empty() {
                // Let the transport flush graphics and receive acknowledgements between bursts.
                tokio::task::yield_now().await;
            }
        }
    }

    // Finish queued replies before consuming another request, without retrying ambiguous launches.
    async fn flush_rail(&mut self) {
        while let Some((deadline, written)) = self.pending_rail.pop_front() {
            if !matches!(tokio::time::timeout_at(deadline, written).await, Ok(Ok(()))) {
                warn!("RAIL reply failed or timed out; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                break;
            }
        }
    }

    async fn handle(&mut self, event: ControllerEvent) {
        if let Some(restore) = &mut self.restore_scroll
            && restore.wheel.is_some()
        {
            match &event {
                ControllerEvent::Mouse(MouseEvent::VerticalScroll { .. } | MouseEvent::HorizontalScroll { .. }, _) => {}
                ControllerEvent::Mouse(MouseEvent::Move { x, y }, _) if (*x, *y) == self.client_pointer => {}
                ControllerEvent::Rail {
                    pdu: RailPdu::Activate(a),
                    ..
                } if a.enabled && a.window_id == restore.window => {}
                _ => {
                    trace!(
                        window = restore.window,
                        "Cancelling deferred scroll after intervening input"
                    );
                    restore.wheel = None;
                }
            }
        }
        match event {
            ControllerEvent::ServerEvents(sender) => self.events = Some(sender),
            ControllerEvent::Rail { generation, pdu } => {
                self.adopt(generation);
                if generation == self.generation {
                    self.on_rail(pdu).await;
                }
            }
            ControllerEvent::Graphics {
                generation,
                handle,
                resize,
                pointer,
                deadline,
            } => {
                self.adopt(generation);
                if generation == self.generation {
                    self.gfx = Some(handle);
                    self.pointer = pointer;
                    self.pending_graphics = None;
                    self.resize = Some(resize);
                    self.layout_dirty = true;
                    self.frame_ack_deadline = None;
                    self.next_capture = None;
                    self.startup_deadline = Some(deadline);
                    for window in self.windows.values_mut() {
                        window.retire_stream();
                        window.clear_surface_state();
                    }
                }
            }
            ControllerEvent::Client {
                generation,
                klid,
                layout,
            } => {
                self.adopt(generation);
                if generation == self.generation {
                    if self.config.client_keyboard_layout {
                        self.keyboard_layout = KeyboardLayout::resolve(klid);
                    }
                    self.set_layout(layout);
                }
            }
            ControllerEvent::Capabilities { generation, rail } => {
                self.adopt(generation);
                if generation == self.generation {
                    self.client_rail = rail;
                }
            }
            ControllerEvent::Layout { generation, request } => {
                if generation == self.generation {
                    self.set_layout(self.layout.changed(&request));
                }
            }
            ControllerEvent::Keyboard(event)
                if self.desktop_hooked && !self.layout_dirty || matches!(event, KeyboardEvent::Synchronize(_)) =>
            {
                if let Some(grab) = self
                    .grab
                    .as_mut()
                    .filter(|g| !g.released && g.keyboard_preview.is_some())
                    && matches!(event, KeyboardEvent::Pressed { .. } | KeyboardEvent::UnicodePressed(_))
                {
                    let area = self
                        .client_area
                        .filter(|_| self.layout.monitors.len() == 1)
                        .unwrap_or(self.layout.desktop);
                    if let Some(bounds) = grab.keyboard_step(&event, area) {
                        let id = grab.window;
                        self.apply_window_action(id, WindowAction::Move(bounds), false).await;
                    }
                } else if matches!(event, KeyboardEvent::Pressed { code: 1, .. })
                    && let Some((_, item, _)) = self.tray.menu()
                {
                    if let Err(error) = item.cancel() {
                        debug!(%error, "Cannot dismiss status menu");
                    }
                } else if let Some(command) = self.window_shortcut(&event) {
                    self.on_rail(RailPdu::SystemCommand(command)).await;
                } else if let Some(menu) = &mut self.system_menu
                    && matches!(event, KeyboardEvent::Pressed { .. } | KeyboardEvent::UnicodePressed(_))
                {
                    let action = menu.keyboard(&event);
                    self.menu_action(action).await;
                } else {
                    self.on_keyboard(event);
                }
                self.feedback_until = Instant::now() + POLL_INTERVAL;
            }
            ControllerEvent::Mouse(mut event, received) if self.desktop_hooked && !self.layout_dirty => {
                let moving = matches!(event, MouseEvent::Move { .. });
                let scrolling = matches!(
                    event,
                    MouseEvent::VerticalScroll { .. } | MouseEvent::HorizontalScroll { .. }
                );
                self.input.map_buttons(&mut event, self.swap_buttons);
                if let Some(menu) = &mut self.system_menu {
                    if let MouseEvent::Move { x, y } | MouseEvent::Button { x, y, .. } = event {
                        self.client_pointer = (x, y);
                    }
                    let action = menu.mouse(&event, self.layout.point(self.client_pointer));
                    self.menu_action(action).await;
                } else if let Some(grab) = self.grab.as_mut().filter(|g| g.local && !g.released) {
                    if let MouseEvent::Move { x, y } = event {
                        // Some mstsc configurations keep forwarding motion instead of moving the local frame.
                        self.client_pointer = (x, y);
                        grab.forwarded_motion = true;
                        grab.track(self.layout.point(self.client_pointer));
                    } else if let MouseEvent::Button {
                        button: MouseButton::Left,
                        pressed: false,
                        x,
                        y,
                    } = event
                    {
                        self.client_pointer = (x, y);
                        let point = self.layout.point(self.client_pointer);
                        grab.released = true;
                        if grab.kind == Some(MoveSizeType::Move) {
                            grab.track(point);
                        } else {
                            let rect = grab.keyboard_preview.unwrap_or_else(|| grab.resize_at(point));
                            debug!(?rect, "Applying local window rectangle");
                            let window = grab.window;
                            self.apply_window_action(window, WindowAction::Move(rect), false).await;
                        }
                    }
                } else {
                    self.on_mouse(event, received);
                }
                let now = Instant::now();
                if scrolling {
                    trace!(elapsed_ms = now.duration_since(received).as_millis(), "Handled wheel");
                }
                // A busy WindowServer can take longer than one poll to deliver the next scroll frame.
                self.scroll_until = if scrolling && self.restore_scroll.as_ref().is_none_or(|r| r.wheel.is_none()) {
                    now + 3 * POLL_INTERVAL
                } else {
                    now
                };
                // AppKit cannot move a title bar until the first drag event reaches it.
                // Let stream notifications handle click feedback instead of querying AX before that event.
                self.feedback_until = if scrolling
                    || self.grab.as_ref().is_some_and(|g| !g.released)
                    || moving && self.menu.as_ref().is_none_or(|m| m.selected.is_none()) && self.tray.menu().is_none()
                {
                    now
                } else {
                    now + POLL_INTERVAL
                };
            }
            ControllerEvent::Keyboard(_) | ControllerEvent::Mouse(..) => {}
            ControllerEvent::Selected {
                generation,
                pid,
                bundle_id,
            } => {
                if generation == self.generation && self.launcher.is_some() {
                    if native::is_running(pid, &bundle_id) == Some(true) {
                        info!(pid, bundle_id, "Sharing application selected in Mac Apps");
                        self.track_app(generation, pid, bundle_id);
                    } else {
                        warn!(pid, "Selected application exited or changed identity");
                    }
                }
            }
            ControllerEvent::Launched {
                generation,
                request,
                bundle_id,
                result,
            } => self.on_launched(generation, request, bundle_id, result),
            ControllerEvent::EncodedVideo {
                generation,
                avc_generation,
                window_id,
                surface_id,
                epoch,
                width,
                height,
                result,
                elapsed,
            } => self.on_encoded_video(
                generation,
                avc_generation,
                window_id,
                surface_id,
                epoch,
                width,
                height,
                result,
                elapsed,
            ),
            ControllerEvent::Snapshot { generation, snapshot } => {
                self.snapshot_in_flight = false;
                if generation == self.generation && self.desktop_hooked && !self.layout_dirty {
                    self.apply_snapshot(snapshot).await;
                }
            }
        }
    }

    fn set_layout(&mut self, layout: anyhow::Result<Layout>) {
        let layout = match layout {
            Ok(layout) => layout,
            Err(error) => {
                warn!(%error, "Unsupported RemoteApp display layout; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                return;
            }
        };
        if self.layout == layout {
            return;
        }
        if self.desktop_hooked {
            self.end_local_move();
            self.input = InputState::default();
            self.client_area = None;
            self.tray.taskbar = None;
        }
        self.grab = None;
        self.system_menu = None;
        self.menu_bar = None;
        self.alt_owner = None;
        self.menu_press = None;
        for window in self.windows.values_mut() {
            window.retire_stream();
            window.monitor = layout.select(window.displayed, layout.primary);
            window.scale = layout.scale(window.monitor);
            if window.announced.is_some() {
                window.client_origin = Some((window.displayed.x, window.displayed.y));
            }
        }
        self.layout = layout;
        self.layout_dirty = true;
    }

    fn reset_graphics(&mut self) -> anyhow::Result<()> {
        let Some(handle) = &self.gfx else { return Ok(()) };
        let mut gfx = handle.lock().expect("graphics pipeline lock poisoned");
        let size = self.layout.size();
        anyhow::ensure!(gfx.is_ready(), "graphics channel not ready for layout change");
        gfx.resize_with_monitors(size.width, size.height, self.layout.monitors.clone());
        self.graphics_epoch = self.gfx_handler.epoch();
        drop(gfx);
        for window in self.windows.values_mut() {
            window.clear_surface_state();
            window.retire_stream();
        }
        self.send_graphics(Vec::new())?;
        if let Some(tx) = &self.resize {
            tx.send_if_modified(|old| {
                let changed = *old != size;
                *old = size;
                changed
            });
        }
        self.layout_dirty = false;
        Ok(())
    }

    /// Switches to a newer connection, discarding state that belonged to the previous one.
    fn adopt(&mut self, generation: u64) {
        if generation > self.generation {
            self.generation = generation;
            self.reset_connection();
        }
    }

    fn check_console(&mut self) -> bool {
        let started = Instant::now();
        let active = (self.console_active)();
        trace!(us = started.elapsed().as_micros(), "Console query");
        self.require_console(active)
    }

    fn require_console(&mut self, active: bool) -> bool {
        if active {
            return true;
        }
        warn!("Server user no longer owns the active console; disconnecting the client");
        self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
        false
    }

    fn disconnect(&mut self, reason: ProtocolIndependentCode) {
        self.end_connection(ServerEvent::Disconnect(ErrorInfo::ProtocolIndependentCode(reason)));
    }

    fn end_connection(&mut self, event: ServerEvent) {
        if current_generation() == self.generation
            && let Some(events) = &self.events
        {
            let _ = events.send(event);
        }
        self.reset_connection();
    }

    fn reset_connection(&mut self) {
        self.launcher = None;
        self.input = InputState::default();
        self.swap_buttons = false;
        self.keyboard_cues = false;
        self.client_pointer = (0, 0);
        self.grab = None;
        self.keyboard_layout = None;
        self.feedback_until = Instant::now();
        self.scroll_until = self.feedback_until;
        self.pending_minimize = None;
        self.restore_scroll = None;
        self.client_status = None;
        self.client_rail = RailSupportLevel::empty();
        self.display_request = None;
        self.client_area = None;
        self.pending_executes.clear();
        self.pending_rail.clear();
        self.gfx = None;
        self.pointer = None;
        self.pending_graphics = None;
        self.resize = None;
        self.layout_dirty = false;
        self.frame_ack_deadline = None;
        self.next_capture = None;
        self.startup_deadline = None;
        self.desktop_hooked = false;
        self.had_window = false;
        self.grace_deadline = None;
        for window in self.windows.values_mut() {
            window.announced = None;
            window.badge = None;
            window.dock_animation_deadline = None;
            window.minimize_deadline = None;
            window.client_cloaked = false;
            window.app_hidden = false;
            window.client_origin = None;
            window.checked_placement = None;
            window.retire_stream();
            window.clear_surface_state();
            window.sent = Vec::new();
        }
        self.z_order.clear();
        self.marker = None;
        self.local_focus = false;
        self.tray = tray::Tray::default();
        self.system_menu = None;
        self.menu_bar = None;
        self.alt_owner = None;
        self.menu = None;
        self.menu_stale = false;
        self.menu_press = None;
        self.pending_insets.clear();
        self.active_window = MonitoredDesktop::NO_ACTIVE_WINDOW;
        self.snapshot_in_flight = false;
        self.scroll_confirm = None;
        self.console_confirmed_at = None;
        self.last_pointer_sample = None;
        self.next_running_scan = None;
    }

    fn window_shortcut(&mut self, event: &KeyboardEvent) -> Option<ironrdp_rail::SystemCommandPdu> {
        let owner = self.alt_owner.take();
        let KeyboardEvent::Pressed {
            code,
            extended: false,
            extended1: false,
        } = *event
        else {
            return None;
        };
        if !self.config.windows_shortcuts || self.system_menu.is_some() || self.local_focus || self.grab.is_some() {
            return None;
        }
        let window_id = self.active_window;
        if code == 0x38 && (owner == Some(window_id) || self.input.pressed_keys.release_events().next().is_none()) {
            self.alt_owner = Some(window_id);
            return None;
        }
        if owner != Some(window_id) {
            return None;
        }
        let window = self.rail_window(window_id)?;
        if window.native.is_popup()
            || window.cloaked()
            || window.native.minimized
            || window.native.id != test_pattern::WINDOW_ID && !native::is_active(window.native.pid)
        {
            return None;
        }
        let command = match code {
            0x39 => SystemCommand::KeyMenu,
            0x3E => SystemCommand::Close,
            _ => return None,
        };
        Some(ironrdp_rail::SystemCommandPdu { window_id, command })
    }

    pub(crate) fn can_terminate(&self, pid: i32) -> bool {
        self.apps.get(&pid).is_some_and(|app| {
            !app.bundle_id.eq_ignore_ascii_case(FINDER_BUNDLE_ID)
                && !app.bundle_id.eq_ignore_ascii_case(launcher::BUNDLE_ID)
        })
    }

    fn terminate_app(&self, pid: i32) -> bool {
        let Some(app) = self.apps.get(&pid) else {
            return false;
        };
        if !self.can_terminate(pid) {
            return false;
        }
        match native::terminate(pid, &app.bundle_id) {
            Ok(()) => {
                info!(pid, bundle_id = app.bundle_id, "Requested graceful application exit");
                true
            }
            Err(error) => {
                warn!(pid, bundle_id = app.bundle_id, %error, "Application exit failed");
                false
            }
        }
    }

    fn standard_window_count(&self, pid: i32) -> usize {
        self.windows
            .values()
            .filter(|w| {
                w.native.pid == pid
                    && !w.native.is_popup()
                    && !matches!(
                        w.native.id,
                        test_pattern::WINDOW_ID | system_menu::WINDOW_ID | menu_bar::WINDOW_ID
                    )
            })
            .count()
    }

    async fn menu_action(&mut self, action: system_menu::Action) {
        match action {
            system_menu::Action::Keep => {}
            system_menu::Action::Dismiss => self.system_menu = None,
            system_menu::Action::Execute(command) => {
                self.system_menu = None;
                self.on_rail(RailPdu::SystemCommand(command)).await;
            }
            system_menu::Action::Quit(pid) => {
                self.system_menu = None;
                self.terminate_app(pid);
            }
        }
    }

    fn show_system_menu(&mut self, window_id: u32, point: Option<(i32, i32)>) {
        if self.grab.is_some() || self.input.pressed_buttons != 0 {
            return;
        }
        let Some(owner) = self
            .rail_window(window_id)
            .filter(|w| !w.cloaked() && !w.native.is_popup())
        else {
            return;
        };
        let local_move = self
            .client_status
            .is_some_and(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0);
        self.system_menu = Some(system_menu::SystemMenu::new(self, owner, point, local_move));
        debug!(window_id, ?point, "Opening window system menu");
        self.feedback_until = Instant::now() + POLL_INTERVAL;
    }

    async fn on_rail(&mut self, pdu: RailPdu) {
        match pdu {
            RailPdu::ClientStatus(status) => {
                debug!(flags = status.flags, "RAIL client status");
                self.client_status = Some(status);
                if status.flags & ClientStatusPdu::POWER_DISPLAY_REQUEST == 0 {
                    self.display_request = None;
                }
                if status.flags & ClientStatusPdu::Z_ORDER_SYNC == 0 {
                    self.marker = None;
                    self.local_focus = false;
                } else if self.marker.is_none() && self.next_rail_id != MonitoredDesktop::NO_ACTIVE_WINDOW {
                    let window_id_marker = self.next_rail_id;
                    self.next_rail_id += 1;
                    self.marker = Some(window_id_marker);
                    self.send_rail(RailPdu::ZOrderSync(ironrdp_rail::ZOrderSyncPdu { window_id_marker }));
                }
            }
            RailPdu::LanguageImeInfo(profile)
                if self.config.client_keyboard_layout
                    && self.client_rail.contains(RailSupportLevel::LANGUAGE_IME_SYNC_SUPPORTED) =>
            {
                // An input processor owns composition; do not translate through the previous layout.
                self.keyboard_layout = match profile.profile_type {
                    ironrdp_rail::LanguageProfileType::KeyboardLayout => {
                        KeyboardLayout::resolve(profile.keyboard_layout)
                    }
                    ironrdp_rail::LanguageProfileType::InputProcessor => None,
                };
                debug!(
                    klid = profile.keyboard_layout,
                    translated = self.keyboard_layout.is_some(),
                    "Updated client keyboard profile"
                );
            }
            RailPdu::ClientSystemParameters(params) => {
                if let ClientSystemParameter::MouseButtonSwap(swap) = params.parameter {
                    self.swap_buttons = swap;
                } else if let ClientSystemParameter::KeyboardCues(always) = params.parameter {
                    self.keyboard_cues = always;
                } else if let ClientSystemParameter::TaskbarPosition(rect) = params.parameter {
                    self.tray.taskbar = (rect.left < rect.right && rect.top < rect.bottom).then_some(rect);
                } else if let ClientSystemParameter::WorkArea(rect) = params.parameter {
                    if !(rect.left < rect.right && rect.top < rect.bottom) {
                        warn!(?rect, "Ignoring empty or inverted client work area");
                        return;
                    }
                    debug!(?rect, "Received client work area");
                    self.client_area = Some(Bounds {
                        x: i32::from(rect.left),
                        y: i32::from(rect.top),
                        width: u32::from(rect.right - rect.left),
                        height: u32::from(rect.bottom - rect.top),
                    });
                }
            }
            // Execute can arrive immediately after the handshake, before graphics negotiation finishes.
            RailPdu::Execute(request) if !self.desktop_hooked => {
                if self.pending_executes.len() < MAX_RAIL_WRITES {
                    self.pending_executes.push_back(request);
                } else {
                    self.send_execute_result(&request, ExecuteResult::HookNotLoaded, 0);
                }
            }
            _ if !self.desktop_hooked => warn!("Ignoring window control before desktop synchronization"),
            RailPdu::Execute(request) => self.on_execute(request),
            RailPdu::Cloak(request) if self.client_rail.contains(RailSupportLevel::WINDOW_CLOAKING_SUPPORTED) => {
                let Some(window) = self
                    .windows
                    .values_mut()
                    .find(|w| w.announced.is_some() && w.rail_id == request.window_id)
                else {
                    return;
                };
                window.client_cloaked = request.cloaked;
                if request.cloaked {
                    window.retire_stream();
                    if self.grab.as_ref().is_some_and(|g| g.window == request.window_id) {
                        self.end_local_move();
                        self.grab = None;
                        self.input = InputState::default();
                    }
                    self.menu_press = None;
                }
            }
            RailPdu::NotifyEvent(event) => {
                if self.input.pressed_buttons == 0 && self.tray.notify(&self.apps, event) {
                    self.system_menu = None;
                    self.local_focus = false;
                    self.feedback_until = Instant::now() + POLL_INTERVAL;
                }
            }
            RailPdu::GetApplicationIdRequest(request) => {
                let window_id = request.window_id;
                if let Some(pid) = self
                    .rail_window(window_id)
                    .map(|w| w.native.pid)
                    .or_else(|| self.tray.owner(window_id))
                    && let Some(app) = self.apps.get(&pid)
                {
                    let application_id = app.bundle_id.clone();
                    let response = if self
                        .client_status
                        .is_some_and(|s| s.flags & ClientStatusPdu::GET_APPID_RESPONSE_EX != 0)
                        && let Ok(process_id) = u32::try_from(pid)
                        && let Some(process_image_name) = native::process_image_name(pid, &application_id)
                    {
                        RailPdu::GetApplicationIdResponseEx(ironrdp_rail::GetApplicationIdResponseExPdu {
                            window_id,
                            application_id,
                            process_id,
                            process_image_name,
                        })
                    } else {
                        RailPdu::GetApplicationIdResponse(GetApplicationIdResponsePdu {
                            window_id,
                            application_id,
                        })
                    };
                    self.send_rail(response);
                }
            }
            RailPdu::Activate(activate) => {
                // Without a marker the client can only deactivate the last active remote window.
                if self.marker == Some(activate.window_id)
                    || self.marker.is_none()
                        && !activate.enabled
                        && self.active_window == activate.window_id
                        && self.rail_window(activate.window_id).is_some()
                {
                    self.local_focus = true;
                    self.alt_owner = None;
                    self.system_menu = None;
                    // Switching to a local client window can drop key-up events, so release held keys immediately.
                    self.input.release_keys();
                    if let Some(menu) = &self.menu
                        && let Some((index, _)) = menu.selected
                        && !self.menu_stale
                        && let Err(error) = menu.press(index, true)
                    {
                        debug!(%error, "Cannot dismiss application menu on local focus");
                    }
                    if let Some(grab) = self.grab.as_mut().filter(|g| g.keyboard_preview.is_some()) {
                        grab.released = true;
                    }
                } else if activate.enabled
                    && let Some(target) = self
                        .rail_window(activate.window_id)
                        .filter(|w| !w.cloaked() && !w.native.minimized)
                {
                    if target.native.id == menu_bar::WINDOW_ID {
                        self.local_focus = false;
                    } else if target.native.id != system_menu::WINDOW_ID {
                        if self.system_menu.as_ref().is_some_and(|m| m.owner != activate.window_id) {
                            self.system_menu = None;
                        }
                        self.local_focus = false;
                        self.apply_window_action(activate.window_id, WindowAction::Raise, false)
                            .await;
                    }
                }
            }
            RailPdu::SystemMenu(request) => {
                self.show_system_menu(
                    request.window_id,
                    Some((i32::from(request.left), i32::from(request.top))),
                );
            }
            RailPdu::SystemCommand(command) => {
                debug!(?command, "Processing window system command");
                self.system_menu = None;
                let action = match command.command {
                    SystemCommand::Close => WindowAction::Close,
                    SystemCommand::Minimize => WindowAction::Minimize,
                    SystemCommand::Restore => WindowAction::Restore,
                    SystemCommand::Maximize => WindowAction::Maximize,
                    SystemCommand::Move | SystemCommand::Size => {
                        if self.grab.is_none()
                            && self.input.pressed_buttons == 0
                            && self
                                .client_status
                                .is_some_and(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0)
                            && let Some(w) = self
                                .rail_window(command.window_id)
                                .filter(|w| !w.cloaked() && !w.native.minimized && !w.native.is_popup())
                        {
                            let mut grab = PointerGrab::new(w, self.layout.point(self.client_pointer));
                            grab.keyboard_preview = Some(w.displayed);
                            grab.kind = Some(if command.command == SystemCommand::Move {
                                MoveSizeType::KeyMove
                            } else {
                                MoveSizeType::KeySize
                            });
                            self.grab = Some(grab);
                            self.start_local_move();
                        }
                        return;
                    }
                    SystemCommand::KeyMenu => {
                        self.show_system_menu(command.window_id, None);
                        return;
                    }
                    SystemCommand::Default => {
                        if self.rail_window(command.window_id).is_some_and(|w| w.native.minimized) {
                            WindowAction::Restore
                        } else {
                            WindowAction::Raise
                        }
                    }
                };
                self.apply_window_action(command.window_id, action, false).await;
            }
            RailPdu::WindowMove(ironrdp_rail::WindowMovePdu {
                window_id,
                rectangle: rect,
            })
            | RailPdu::SnapArrange(ironrdp_rail::SnapArrangePdu {
                window_id,
                rectangle: rect,
            }) => {
                // Move and Snap include the transparent frame, unlike Window Information orders.
                let margin = self.rail_window(window_id).and_then(|w| w.resize_margin).unwrap_or(0);
                let margin = i32::try_from(margin).expect("bounded resize margin");
                let (Ok(width), Ok(height)) = (
                    u32::try_from(i32::from(rect.right) - i32::from(rect.left) - 2 * margin),
                    u32::try_from(i32::from(rect.bottom) - i32::from(rect.top) - 2 * margin),
                ) else {
                    warn!(window_id, "Ignoring an inverted window move rectangle");
                    return;
                };
                if width == 0 || height == 0 {
                    warn!(window_id, "Ignoring an empty window move rectangle");
                    return;
                }
                // A window larger than the desktop serves no purpose and costs memory per frame.
                let bounds = Bounds {
                    x: i32::from(rect.left) + margin,
                    y: i32::from(rect.top) + margin,
                    width: width.min(self.layout.desktop.width),
                    height: height.min(self.layout.desktop.height),
                };
                debug!(?bounds, window_id, "Received client window rectangle");
                if let Some(grab) = self
                    .grab
                    .as_mut()
                    .filter(|g| g.local && !g.released && g.window == window_id)
                {
                    grab.released = true;
                    grab.origin = (bounds.x, bounds.y);
                }
                self.apply_window_action(
                    window_id,
                    WindowAction::Move(bounds),
                    matches!(pdu, RailPdu::SnapArrange(_)),
                )
                .await;
            }
            other => debug!(?other, "Ignoring RAIL PDU"),
        }
    }

    fn rail_window(&self, window_id: u32) -> Option<&RemoteWindow> {
        self.windows
            .values()
            .find(|window| window.announced.is_some() && window.rail_id == window_id)
    }

    fn send_window_extents(&mut self, window_id: u32) {
        let area = self.layout.desktop;
        let w = i16::try_from(area.width).expect("bounded desktop");
        let h = i16::try_from(area.height).expect("bounded desktop");
        self.send_rail(RailPdu::MinMaxInfo(MinMaxInfoPdu {
            window_id,
            values: [w, h, 0, 0, 1, 1, w, h],
        }));
    }

    fn start_local_move(&mut self) {
        if self
            .client_status
            .is_none_or(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE == 0)
        {
            return;
        }
        let Some(grab) = &mut self.grab else { return };
        let Some(kind) = grab.kind else { return };
        if grab.local {
            return;
        }
        let (x, y) = if kind == MoveSizeType::Move {
            grab.anchor
        } else {
            (grab.start.x + grab.anchor.0, grab.start.y + grab.anchor.1)
        };
        let (Ok(x), Ok(y)) = (i16::try_from(x), i16::try_from(y)) else {
            return;
        };
        let window_id = grab.window;
        // End AppKit's tracking loop before Windows takes over, or it can overwrite the final AXSize.
        if self.input.pressed_buttons & Button::Left.bit() != 0 {
            self.input.post(InputEvent::Button {
                x: f64::from(grab.last_native.0),
                y: f64::from(grab.last_native.1),
                button: Button::Left,
                pressed: false,
            });
        }
        if self.input.pressed_buttons & Button::Left.bit() != 0 {
            self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
            return;
        }
        grab.local = true;
        debug!(window_id, ?kind, x, y, "Starting local move or resize");
        self.send_window_extents(window_id);
        if self.grab.is_some() {
            self.send_rail(RailPdu::LocalMoveSize(LocalMoveSizePdu {
                window_id,
                is_start: true,
                move_size_type: kind,
                x,
                y,
            }));
        }
    }

    fn end_local_move(&mut self) {
        let Some(grab) = self.grab.as_ref().filter(|g| g.local) else {
            return;
        };
        let Some(kind) = grab.kind else { return };
        let rect = self.rail_window(grab.window).map_or(grab.start, |w| w.displayed);
        debug!(window_id = grab.window, ?kind, ?rect, "Ending local move or resize");
        self.send_rail(RailPdu::LocalMoveSize(LocalMoveSizePdu {
            window_id: grab.window,
            is_start: false,
            move_size_type: kind,
            x: i16::try_from(rect.x).expect("bounded desktop"),
            y: i16::try_from(rect.y).expect("bounded desktop"),
        }));
    }

    async fn apply_window_action(&mut self, window_id: u32, action: WindowAction, snap: bool) {
        let Some(entry) = self
            .rail_window(window_id)
            .filter(|w| !w.cloaked() && !matches!(w.native.id, system_menu::WINDOW_ID | menu_bar::WINDOW_ID))
        else {
            warn!(window_id, ?action, "RAIL request names an unknown window");
            return;
        };
        let window = &entry.native;
        let native_id = window.id;
        let restoring = window.minimized && matches!(action, WindowAction::Restore | WindowAction::Maximize);
        let requested = action;
        let restore = entry.restore;
        let client_origin = entry.client_origin;
        let action = if let WindowAction::Move(bounds) = action
            && native_id != test_pattern::WINDOW_ID
            && !window.is_popup()
        {
            let mut size = window.bounds;
            let height = bounds.height;
            if (bounds.width, height) == (entry.scale.length(size.width), entry.scale.length(size.height)) {
                if let Some(entry) = self.windows.get_mut(&native_id) {
                    if snap {
                        entry.restore = Some(RestorePlacement {
                            native: restore.map_or(size, |r| r.native),
                            client_origin: restore.map_or(client_origin, |r| r.client_origin),
                            maximized: false,
                        });
                    }
                    entry.client_origin = Some((bounds.x, bounds.y));
                }
                return;
            }
            size.width = u32::try_from(
                entry
                    .scale
                    .points(i32::try_from(bounds.width).expect("bounded desktop")),
            )
            .expect("positive size")
            .max(1);
            size.height = u32::try_from(entry.scale.points(i32::try_from(height).expect("bounded desktop")))
                .expect("positive size")
                .max(1);
            WindowAction::Move(size)
        } else {
            action
        };
        let action = match (action, restore) {
            (WindowAction::Restore, Some(placement)) if !window.minimized => WindowAction::Move(placement.native),
            (WindowAction::Maximize, Some(placement)) if placement.maximized && !window.minimized => return,
            _ => action,
        };
        let mapped = entry.surface.is_some() || entry.preview.is_some();
        // A quick taskbar toggle otherwise makes Accessibility wait for two consecutive Dock animations.
        // With no other window to uncover, minimize on the client first and let a restore cancel the Dock request.
        if action == WindowAction::Minimize
            && entry.streaming
            && entry.surface.is_some()
            && entry.preview.is_none()
            && !self
                .windows
                .keys()
                .any(|&id| !matches!(id, system_menu::WINDOW_ID | menu_bar::WINDOW_ID) && id != native_id)
            && native_id != test_pattern::WINDOW_ID
            && !window.is_popup()
            && !window.minimized
        {
            let now = Instant::now();
            self.pending_minimize = Some((window_id, now + 3 * POLL_INTERVAL));
            self.restore_scroll = None;
            let entry = self.windows.get_mut(&native_id).expect("known window");
            entry.native.minimized = true;
            entry.minimize_deadline = Some(now + DOCK_ANIMATION_TIMEOUT);
            self.send_show_state(native_id, ShowState::Minimized).await;
            return;
        }
        // AX can block until the Dock finishes minimizing.
        // Show the existing mapping but keep hit testing disabled until a fresh capture.
        let show_cached =
            mapped && action == WindowAction::Restore && restoring && entry.announced == Some(ShowState::Minimized);
        let pending = self.pending_minimize.is_some_and(|(id, _)| id == window_id);
        if pending && action == WindowAction::Minimize {
            return;
        }
        if show_cached {
            let state = if restore.is_some_and(|r| r.maximized) {
                ShowState::Maximized
            } else {
                ShowState::Show
            };
            if pending {
                self.pending_minimize = None;
                let entry = self.windows.get_mut(&native_id).expect("known window");
                entry.native.minimized = false;
                entry.minimize_deadline = None;
                self.send_show_state(native_id, state).await;
                return;
            }
            if !self.send_show_state(native_id, state).await || current_generation() != self.generation {
                return;
            }
        }
        let original = if native_id == test_pattern::WINDOW_ID {
            let Some(pattern) = self.test_pattern.as_mut() else {
                return;
            };
            let original = pattern.native_window().bounds;
            match action {
                WindowAction::Raise | WindowAction::Restore => pattern.activate(),
                WindowAction::Move(bounds) => pattern.set_bounds(bounds),
                WindowAction::Minimize => pattern.minimize(),
                WindowAction::Close => {
                    self.test_pattern = None;
                    self.poll(false).await;
                    return;
                }
                WindowAction::Maximize => {
                    pattern.activate();
                    pattern.set_bounds(Bounds {
                        x: 0,
                        y: 0,
                        width: self.layout.desktop.width,
                        height: self.layout.desktop.height,
                    });
                }
            }
            original
        } else if action == WindowAction::Close
            && !self.windows[&native_id].native.is_popup()
            && self.can_terminate(self.windows[&native_id].native.pid)
            && self.standard_window_count(self.windows[&native_id].native.pid) <= 1
        {
            let pid = self.windows[&native_id].native.pid;
            if self.terminate_app(pid) {
                return;
            }
            let window = &self.windows[&native_id].native;
            match native::window_action(window, action).await {
                Ok(bounds) => bounds,
                Err(error) => {
                    warn!(window_id, ?action, %error, "Window control failed");
                    return;
                }
            }
        } else {
            let window = &self.windows[&native_id].native;
            match native::window_action(window, action).await {
                Ok(bounds) => {
                    if (action == WindowAction::Raise || restoring)
                        && let Some(pattern) = &mut self.test_pattern
                    {
                        pattern.set_focused(false);
                    }
                    bounds
                }
                Err(error) => {
                    if action == WindowAction::Close
                        && !window.is_popup()
                        && self.standard_window_count(window.pid) <= 1
                        && self.terminate_app(window.pid)
                    {
                        return;
                    }
                    warn!(window_id, ?action, %error, "Window control failed");
                    if show_cached {
                        self.send_show_state(native_id, ShowState::Minimized).await;
                    }
                    return;
                }
            }
        };
        if restoring {
            if pending {
                self.pending_minimize = None;
            }
            self.local_focus = false;
        }
        if let Some(entry) = self.windows.get_mut(&native_id) {
            if action == WindowAction::Minimize || restoring {
                let now = Instant::now();
                let deadline = now + DOCK_ANIMATION_TIMEOUT;
                entry.minimize_deadline = (action == WindowAction::Minimize).then_some(deadline);
                entry.dock_animation_deadline = restoring.then_some(deadline);
                if show_cached {
                    self.restore_scroll = Some(RestoreScroll {
                        window: window_id,
                        bounds: entry.displayed,
                        deadline,
                        wheel: None,
                    });
                }
                self.feedback_until = if restoring || !mapped { now + POLL_INTERVAL } else { now };
            }
            if snap || action == WindowAction::Maximize {
                entry.restore = Some(RestorePlacement {
                    native: restore.map_or(original, |r| r.native),
                    client_origin: restore.map_or(client_origin, |r| r.client_origin),
                    maximized: !snap,
                });
            } else if matches!(action, WindowAction::Move(_)) {
                entry.restore = None;
            }
            if action == WindowAction::Maximize {
                entry.client_origin = None;
            } else if matches!(action, WindowAction::Move(_)) {
                entry.checked_placement = None;
                if requested == WindowAction::Restore {
                    entry.client_origin = restore.and_then(|r| r.client_origin);
                } else if let WindowAction::Move(bounds) = requested
                    && !entry.native.is_popup()
                    && native_id != test_pattern::WINDOW_ID
                {
                    entry.client_origin = Some((bounds.x, bounds.y));
                }
            }
            // Update the mapped window before the next AX query can block on the Dock animation.
            if mapped && action == WindowAction::Minimize && !entry.native.minimized {
                entry.minimize();
                self.send_show_state(native_id, ShowState::Minimized).await;
            } else if mapped && restoring && action == WindowAction::Maximize {
                self.send_show_state(native_id, ShowState::Maximized).await;
            }
        }
    }

    async fn send_show_state(&mut self, native_id: u32, state: ShowState) -> bool {
        let entry = self.windows.get_mut(&native_id).expect("known window");
        entry.announced = Some(state);
        entry.dock_animation_deadline =
            (entry.native.minimized && state != ShowState::Minimized).then(|| Instant::now() + DOCK_ANIMATION_TIMEOUT);
        let mut orders = vec![window_state_order(entry, false, true)];
        // mstsc leaves the last minimized window dark until it is active and ahead of the local marker.
        if state != ShowState::Minimized
            && (self.active_window == MonitoredDesktop::NO_ACTIVE_WINDOW || self.active_window == entry.rail_id)
        {
            self.local_focus = false;
            self.active_window = entry.rail_id;
            self.z_order.retain(|&id| id != entry.rail_id);
            self.z_order.insert(0, entry.rail_id);
            orders.push(self.desktop_order());
        }
        self.write_window_orders(orders, Instant::now() + WRITE_TIMEOUT).await
    }

    fn on_execute(&mut self, request: ExecutePdu) {
        let alias = request.executable.trim_start_matches("||").to_owned();
        let Some(publication) = self.config.publications.get(&alias.to_ascii_lowercase()).cloned() else {
            warn!(alias, "Rejecting an unpublished application");
            self.send_execute_result(&request, ExecuteResult::NotInAllowlist, 0);
            return;
        };
        let expansion = ExecutePdu::EXPAND_WORKING_DIRECTORY | ExecutePdu::EXPAND_ARGUMENTS;
        debug!(flags = request.flags, "Received application launch request");
        if !request.arguments.is_empty() || !request.working_directory.is_empty() || request.flags & !expansion != 0 {
            warn!(
                alias,
                flags = request.flags,
                "Rejecting launch arguments, working directory, or flags"
            );
            self.send_execute_result(&request, ExecuteResult::Fail, RAW_INVALID_ARGUMENT);
            return;
        }
        self.local_focus = false;
        if publication != Publication::TestPattern && !Permissions::query().screen_capture {
            warn!(alias, "Refusing to launch without Screen Recording permission");
            self.send_execute_result(&request, ExecuteResult::Fail, RAW_ACCESS_DENIED);
            return;
        }
        match publication {
            Publication::TestPattern => {
                if let Some(pattern) = &mut self.test_pattern {
                    pattern.activate();
                    info!(alias, "Reusing the open test pattern window");
                } else {
                    self.test_pattern = Some(TestPattern::new());
                    info!(alias, "Opened the test pattern window");
                }
                self.send_execute_result(&request, ExecuteResult::Ok, 0);
            }
            Publication::Launcher => {
                let session = self
                    .launcher
                    .get_or_insert_with(|| launcher::Session::new(self.tx.clone(), self.generation, MAX_RAIL_WRITES));
                if let Err(error) = session.requests.try_send(request) {
                    warn!(%error, "Mac Apps cannot accept another request");
                    self.send_execute_result(&error.into_inner(), ExecuteResult::Fail, 0);
                }
            }
            Publication::Bundle(bundle_id) => {
                let tx = self.tx.clone();
                let generation = self.generation;
                tokio::task::spawn_local(async move {
                    let result = native::launch(&bundle_id).await;
                    let _ = tx
                        .send(ControllerEvent::Launched {
                            generation,
                            request,
                            bundle_id,
                            result,
                        })
                        .await;
                });
            }
        }
    }

    fn track_app(&mut self, generation: u64, pid: i32, bundle_id: String) {
        let icons = native::application_icons(pid);
        if icons.is_none() {
            debug!(pid, "Application icon unavailable");
        }
        self.apps.insert(pid, PublishedApp { bundle_id, icons });
        if generation == self.generation
            && let Some(pattern) = &mut self.test_pattern
        {
            pattern.set_focused(false);
        }
    }

    fn poll_running_apps(&mut self, now: Instant) {
        if !self.config.publish_running || !self.desktop_hooked || !Permissions::query().screen_capture {
            return;
        }
        self.adopt_running_apps(now, native::running_regular_applications, native::application_icons);
    }

    fn adopt_running_apps(
        &mut self,
        now: Instant,
        running: impl FnOnce() -> Vec<(i32, String)>,
        mut icons: impl FnMut(i32) -> Option<[IconInfo; 3]>,
    ) {
        if !self.config.publish_running || !self.desktop_hooked {
            return;
        }
        if self.next_running_scan.is_some_and(|deadline| now < deadline) {
            return;
        }
        self.next_running_scan = Some(now + Duration::from_secs(1));
        for (pid, bundle_id) in running() {
            if pid <= 0
                || bundle_id.is_empty()
                || bundle_id.eq_ignore_ascii_case(launcher::BUNDLE_ID)
                || self.apps.contains_key(&pid)
            {
                continue;
            }
            let app_icons = icons(pid);
            if app_icons.is_none() {
                debug!(pid, "Application icon unavailable");
            }
            info!(pid, bundle_id, "Adopting running macOS application");
            self.apps.insert(
                pid,
                PublishedApp {
                    bundle_id,
                    icons: app_icons,
                },
            );
        }
    }

    fn on_launched(&mut self, generation: u64, request: ExecutePdu, bundle_id: String, result: anyhow::Result<i32>) {
        let alias = request.executable.trim_start_matches("||");
        match result {
            Ok(pid) => {
                info!(alias, pid, "Launched published application");
                self.track_app(generation, pid, bundle_id);
                if generation == self.generation {
                    self.send_execute_result(&request, ExecuteResult::Ok, 0);
                }
            }
            Err(error) => {
                warn!(alias, %error, "Launch failed");
                if generation == self.generation {
                    self.send_execute_result(&request, ExecuteResult::Fail, 0);
                }
            }
        }
    }

    fn send_execute_result(&mut self, request: &ExecutePdu, result: ExecuteResult, raw_result: u32) {
        let pdu = RailPdu::ExecuteResult(ExecuteResultPdu {
            flags: request.flags,
            result,
            raw_result,
            executable: request.executable.clone(),
        });
        self.send_rail(pdu);
    }

    fn send_rail(&mut self, pdu: RailPdu) {
        let Some(events) = &self.events else {
            warn!("Server events are unavailable");
            self.reset_connection();
            return;
        };
        let payload = match ironrdp_core::encode_vec(&pdu) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(%error, "Failed to encode RAIL reply; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                return;
            }
        };
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            warn!("RAIL output is backlogged; disconnecting the client");
            self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            return;
        };
        let generation = self.generation;
        let (completion, written) = oneshot::channel();
        let sent = events.send(ServerEvent::StaticChannelWithCompletion {
            name: ironrdp_pdu::gcc::ChannelName::from_static(&crate::rail::CHANNEL),
            payload,
            completion,
            permit,
            is_current: Box::new(move || current_generation() == generation),
        });
        if sent.is_err() {
            warn!("Server event loop is gone");
            self.reset_connection();
            return;
        }
        self.pending_rail.push_back((Instant::now() + WRITE_TIMEOUT, written));
    }

    fn on_keyboard(&mut self, event: KeyboardEvent) {
        let Some(input) = self.input.keyboard(event) else {
            return;
        };
        if self.local_focus
            || self
                .rail_window(self.active_window)
                .is_some_and(|w| w.cloaked() || w.native.minimized)
        {
            return;
        }
        if let Some(pattern) = self.test_pattern.as_mut()
            && pattern.is_focused()
        {
            if !self
                .windows
                .get(&test_pattern::WINDOW_ID)
                .is_some_and(RemoteWindow::cloaked)
            {
                pattern.on_key(input);
            }
            return;
        }
        let Some((&pid, app)) = self.apps.iter().find(|(pid, _)| native::is_active(**pid)) else {
            debug!("Ignoring keyboard input without a focused published application");
            return;
        };
        if self
            .z_order
            .iter()
            .filter_map(|id| self.rail_window(*id))
            .find(|w| w.native.pid == pid && !w.native.minimized)
            .is_some_and(RemoteWindow::cloaked)
        {
            return;
        }
        if let Some(layout) = &mut self.keyboard_layout
            && let Some(text) = layout.translate(&self.input.pressed_keys, pid, input)
        {
            self.input.post_text(&text);
            return;
        }
        self.input
            .post_target(input, self.config.windows_shortcuts.then_some(app.bundle_id.as_str()));
    }

    fn on_mouse(&mut self, mut event: MouseEvent, received: Instant) {
        if let MouseEvent::Move { x, y } | MouseEvent::Button { x, y, .. } = event {
            self.client_pointer = (x, y);
        }
        let (cx, cy) = self.client_pointer;
        let point = self.layout.point(self.client_pointer);
        if let MouseEvent::Button {
            button: MouseButton::Left,
            pressed,
            ..
        } = event
            && self.menu_button(point, pressed)
        {
            self.input.click = None;
            return;
        }
        let target = self.window_at(point.0, point.1);
        if self.input.pressed_buttons == 0 {
            let click = matches!(
                event,
                MouseEvent::Button {
                    button: MouseButton::Left,
                    pressed: true,
                    ..
                }
            );
            if let Some(window) = target
                && let Some(kind) = window.resize_edge(point)
            {
                if click
                    && window.streaming
                    && self.tray.menu().is_none()
                    && self.menu.as_ref().is_none_or(|m| m.selected.is_none())
                {
                    let mut grab = PointerGrab::new(window, point);
                    grab.kind = Some(kind);
                    self.grab = Some(grab);
                    self.start_local_move();
                }
                self.input.click = None;
                return;
            }
            if target.is_some_and(|w| w.native.id == menu_bar::WINDOW_ID)
                && let Some(bar) = &self.menu_bar
            {
                let index = bar.hit(point);
                let selected = bar.strip.menu.selected.map(|(i, _)| i);
                if click {
                    self.local_focus = false;
                }
                if !self.menu_stale
                    && let Some(i) = index
                    && bar.strip.menu.items[i].enabled
                    && (click || matches!(event, MouseEvent::Move { .. }) && selected.is_some() && selected != index)
                    && let Err(error) = bar.strip.menu.press(i, selected == index)
                {
                    debug!(%error, "Cannot activate application menu");
                }
                self.input.click = None;
                return;
            }
            if click
                && target.is_none_or(|w| !w.native.is_menu())
                && let Some((_, item, _)) = self.tray.menu()
            {
                if let Err(error) = item.cancel() {
                    debug!(%error, "Cannot dismiss status menu");
                }
                self.input.click = None;
                return;
            }
            if click
                && target.is_none_or(|w| !w.native.is_menu())
                && let Some(menu) = &self.menu
                && let Some((index, _)) = menu.selected
            {
                if !self.menu_stale
                    && let Err(error) = menu.press(index, true)
                {
                    debug!(%error, "Cannot dismiss application menu");
                }
                self.input.click = None;
                return;
            }
        }
        // Hold only a wheel burst for this document until the first fresh capture.
        if self.input.pressed_buttons == 0
            && let Some(window) = target
            && !window.streaming
            && matches!(
                event,
                MouseEvent::VerticalScroll { .. } | MouseEvent::HorizontalScroll { .. }
            )
        {
            let window_id = window.rail_id;
            self.input.click = None;
            if let Some(restore) = &mut self.restore_scroll
                && restore.window == window_id
                && self.active_window == restore.window
                && !self.local_focus
                && Instant::now() < restore.deadline
            {
                if let Some((first, _)) = &mut restore.wheel
                    && combine_scroll(first, &event)
                {
                    return;
                }
                trace!(window_id, "Holding scroll until the restored window has a fresh frame");
                restore.wheel = Some((event, received));
            }
            return;
        }
        let mapped = target.map_or(self.input.pointer, |window| window.native_point(point));
        let hover = if self.input.pressed_buttons == 0
            && matches!(event, MouseEvent::Move { .. })
            && let Some(window) = target.filter(|w| w.native.is_menu())
            && let Some(menu) = &self.menu
        {
            let Some(hover) = menu.hover_point(&window.native, mapped) else {
                trace!("No safe hover point on the menu row");
                return;
            };
            hover
        } else {
            mapped
        };
        let grab = match event {
            MouseEvent::Button {
                button: MouseButton::Left,
                pressed: true,
                ..
            } => target.map(|window| PointerGrab::new(window, point)),
            _ => None,
        };
        let target = target.map(|w| (w.native.id, w.native.pid, w.rail_id));
        // Keep the press transform through mouse-up, even outside the window or over a different one.
        let (x, y) = if self.input.pressed_buttons & Button::Left.bit() != 0
            && let Some(active) = &mut self.grab
        {
            active.track(point)
        } else {
            hover
        };
        if let MouseEvent::Move { x: px, y: py } | MouseEvent::Button { x: px, y: py, .. } = &mut event {
            *px = x;
            *py = y;
        }
        self.input.pointer = (x, y);
        let Some(input) = self.input.mouse(event) else {
            return;
        };
        let previous = match input {
            InputEvent::Move { .. } if self.input.click.as_ref().is_some_and(|click| click.near((cx, cy))) => None,
            _ => self.input.click.take(),
        };
        if let Some((test_pattern::WINDOW_ID, _, _)) = target
            && !(self.input.pressed_buttons != 0 && matches!(input, InputEvent::Move { .. }))
        {
            if let Some(pattern) = &mut self.test_pattern
                && !pattern.minimized()
            {
                if matches!(input, InputEvent::Button { pressed: true, .. }) {
                    self.local_focus = false;
                }
                pattern.on_pointer(input);
            }
            return;
        }
        if self.input.pressed_buttons == 0 {
            let Some((id, pid, window)) = target else {
                debug!(x, y, "Ignoring pointer input outside published windows");
                return;
            };
            let Some(entry) = self.windows.get(&id) else { return };
            if !entry.streaming {
                debug!(id, "Ignoring input until the first complete frame");
                return;
            }
            let raise = matches!(input, InputEvent::Button { .. } | InputEvent::Scroll { .. });
            let cached_scroll = matches!(input, InputEvent::Scroll { .. })
                && hover == mapped
                && self.scroll_confirm.is_some_and(|confirmed| {
                    confirmed.id == id
                        && confirmed.pid == pid
                        && confirmed.x.abs_diff(x) <= 4
                        && confirmed.y.abs_diff(y) <= 4
                        && received.duration_since(confirmed.at) < Duration::from_millis(500)
                });
            if !cached_scroll {
                let start = Instant::now();
                let confirmed =
                    native::confirm_target(&entry.native, x, y, raise, |other| self.apps.contains_key(&other))
                        .and_then(|hit| {
                            if hover != mapped {
                                native::menu::confirm_hover(pid, mapped.0, y, &hit)?;
                            }
                            Ok(())
                        });
                trace!(us = start.elapsed().as_micros(), "Pointer query");
                if let Err(error) = confirmed {
                    self.scroll_confirm = None;
                    if raise {
                        warn!(id, pid, x, y, %error, "Ignoring pointer input with an unconfirmed target");
                    }
                    return;
                }
                if matches!(input, InputEvent::Scroll { .. }) {
                    self.scroll_confirm = Some(ScrollConfirm {
                        id,
                        pid,
                        x,
                        y,
                        at: received,
                    });
                }
            }
            if let InputEvent::Button { button, .. } = input {
                self.scroll_confirm = None;
                self.local_focus = false;
                // Use receipt time, not dispatch time: a slow capture can queue two unrelated presses together.
                let count = previous
                    .filter(|last| {
                        last.window == window
                            && last.button == button
                            && last.near((cx, cy))
                            && received.duration_since(last.received).as_secs_f64()
                                <= objc2_app_kit::NSEvent::doubleClickInterval()
                    })
                    .map_or(1, |last| last.count.saturating_add(1));
                self.input.click = Some(Click {
                    window,
                    button,
                    position: (cx, cy),
                    received,
                    count,
                });
                if let Some(pattern) = &mut self.test_pattern {
                    pattern.set_focused(false);
                }
            }
        }
        let shortcut_target = target
            .filter(|_| self.config.windows_shortcuts)
            .and_then(|(_, pid, _)| self.apps.get(&pid))
            .map(|app| app.bundle_id.as_str());
        let start = Instant::now();
        self.input.post_target(input, shortcut_target);
        trace!(us = start.elapsed().as_micros(), "Post input");
        if grab.is_some() && self.input.pressed_buttons & Button::Left.bit() != 0 {
            self.grab = grab;
        }
    }

    fn menu_button(&mut self, point: (i32, i32), pressed: bool) -> bool {
        let previous = self.menu_press.take();
        if self.input.pressed_buttons != 0 {
            return false;
        }
        let Some(window) = self.window_at(point.0, point.1).filter(|w| w.native.is_menu()) else {
            return false;
        };
        let status = self.tray.menu().filter(|(pid, ..)| *pid == window.native.pid);
        let menu = self.menu.as_ref().filter(|m| m.selected.is_some() || self.menu_stale);
        if status.is_none() && menu.is_none() {
            return false;
        }
        // Never replay an uncertain menu action as a Quartz click on a possibly different command.
        if status.is_none() && self.menu_stale || !window.streaming || !pressed && previous.is_none() {
            return true;
        }
        let command = if let Some((_, item, _)) = status {
            item.command(&window.native, window.native_point(point))
        } else {
            menu.expect("checked above")
                .command(&window.native, window.native_point(point))
        };
        match command {
            Ok(command) if pressed => self.menu_press = Some(command),
            Ok(command) => {
                if let Some(previous) = previous
                    && let Err(error) = command.release(previous)
                {
                    debug!(%error, "Cannot select menu item");
                }
            }
            Err(error) => debug!(%error, "Ignoring unconfirmed menu item"),
        }
        true
    }

    fn update_pointer(&self, sample: impl FnOnce(&NativeWindow, u16, u16, u32) -> Option<RGBAPointer>) {
        let Some(pointer) = &self.pointer else { return };
        let (x, y) = self.layout.point(self.client_pointer);
        let shape = self
            .window_at(x, y)
            .filter(|window| {
                !matches!(
                    window.native.id,
                    test_pattern::WINDOW_ID | system_menu::WINDOW_ID | menu_bar::WINDOW_ID
                ) && !window.native.minimized
                    && window.resize_edge((x, y)).is_none()
            })
            .and_then(|window| {
                let (x, y) = window.native_point((x, y));
                sample(&window.native, x, y, window.scale.percent())
            });
        pointer.send_if_modified(|previous| {
            let unchanged = match (&*previous, &shape) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.width == b.width
                        && a.height == b.height
                        && a.hot_x == b.hot_x
                        && a.hot_y == b.hot_y
                        && a.data == b.data
                }
                _ => false,
            };
            if unchanged {
                return false;
            }
            trace!(?shape, "RemoteApp pointer changed");
            *previous = shape;
            true
        });
    }

    fn window_at(&self, x: i32, y: i32) -> Option<&RemoteWindow> {
        self.z_order
            .iter()
            .filter_map(|id| self.rail_window(*id))
            .filter(|window| window.announced != Some(ShowState::Minimized) && !window.cloaked())
            .find(|window| {
                let b = window.displayed;
                window.resize_edge((x, y)).is_some()
                    || x >= b.x
                        && y >= b.y
                        && i64::from(x) < i64::from(b.x) + i64::from(b.width)
                        && i64::from(y) < i64::from(b.y) + i64::from(b.height)
            })
    }

    async fn refresh_applications(&mut self, mut running: impl FnMut(i32, &str) -> Option<bool>) {
        // Retry an incomplete AppKit snapshot before dispatching input or capturing windows.
        for retry in [false, true] {
            let mut missing = false;
            self.apps.retain(|pid, app| match running(*pid, &app.bundle_id) {
                Some(true) => true,
                Some(false) => {
                    info!(
                        bundle_id = app.bundle_id,
                        pid, "Published application exited or changed identity"
                    );
                    false
                }
                None if !retry => {
                    debug!(pid, "Application identity unavailable; retrying");
                    missing = true;
                    true
                }
                None => {
                    info!(
                        bundle_id = app.bundle_id,
                        pid, "Application no longer identifiable; unpublishing"
                    );
                    false
                }
            });
            if !missing {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    fn active_menu_pid(&self, current: &[NativeWindow], can_position: bool) -> Option<i32> {
        if !can_position || self.local_focus {
            return None;
        }
        current
            .iter()
            .find(|w| !w.minimized && !w.is_popup() && w.id != test_pattern::WINDOW_ID && native::is_active(w.pid))
            .map(|w| w.pid)
            .or_else(|| self.apps.keys().copied().find(|&pid| native::is_active(pid)))
    }

    fn refresh_menu(&mut self, pid: Option<i32>, read: impl FnOnce(i32) -> anyhow::Result<MenuBar>) {
        let next = match pid.map(read).transpose() {
            Ok(menu) => menu,
            Err(error) => {
                trace!(%error, "Application menu unavailable");
                // Keep the current floating bar across a single missed Accessibility read to avoid flicker.
                if !self.menu_stale
                    && let Some(pid) = pid
                    && self.menu.as_ref().is_some_and(|bar| bar.pid == pid)
                {
                    self.menu_stale = true;
                    self.menu_press = None;
                    return;
                }
                None
            }
        };
        if self.menu != next {
            self.menu_press = None;
        }
        self.menu_stale = false;
        self.menu = next;
    }

    async fn poll(&mut self, motion_tick: bool) {
        // Leave the latest sample in its stream until the transport can accept another frame.
        if motion_tick && !self.graphics_writable(Instant::now()) {
            return;
        }
        // The client already has the surface, so a local preview needs neither native geometry nor pixels.
        if motion_tick
            && self.desktop_hooked
            && !self.layout_dirty
            && (self.resize.is_none() || self.graphics_epoch == self.gfx_handler.epoch())
            && let Some(grab) = self.grab.as_ref().filter(|g| g.local && !g.released)
            && let Some(window) = self.rail_window(grab.window)
            && !window.native.is_popup()
            && !window.native.minimized
            && !window.cloaked()
            && window.native.id != test_pattern::WINDOW_ID
        {
            if grab.forwarded_motion || grab.keyboard_preview.is_some() {
                let native = window.native.clone();
                let mut orders = Vec::new();
                self.update_window_geometry(&[native], &mut orders);
                if !orders.is_empty() && self.write_window_orders(orders, Instant::now() + WRITE_TIMEOUT).await {
                    self.send_resize_preview();
                }
            }
            return;
        }
        self.refresh_applications(native::is_running).await;
        let now = Instant::now();
        self.poll_running_apps(now);
        let scrolling = now < self.scroll_until;
        // Stream-only ticks check the console before submitting pixels.
        // Do not make a second WindowServer round trip before taking the newest frame.
        if motion_tick
            && self.desktop_hooked
            && self.grab.is_none()
            && !self.layout_dirty
            && self.graphics_epoch == self.gfx_handler.epoch()
            && (scrolling
                || self
                    .windows
                    .values()
                    .any(|w| w.missing_image_deadline.is_some() || w.pending_encoded.is_some() || w.has_frame()))
            && self.windows.values().all(|w| {
                w.native.minimized
                    || w.cloaked()
                    || w.native.id == menu_bar::WINDOW_ID && !self.menu_bar.as_ref().is_some_and(|m| m.dirty)
                    || w.stream.is_some() && self.apps.contains_key(&w.native.pid)
            })
            && objc2_core_graphics::CGPreflightScreenCaptureAccess()
        {
            if self.frame_ack_deadline.is_none() {
                self.pump_video();
            }
            return;
        }
        if self.gfx.is_some() && !self.check_console() {
            return;
        }
        let graphics_ready = self.graphics_ready();
        if self.client_status.is_none() || !graphics_ready {
            if self.startup_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                warn!(
                    generation = self.generation,
                    pending_executes = self.pending_executes.len(),
                    rail_ready = self.client_status.is_some(),
                    graphics_ready,
                    "RemoteApp channel startup timed out"
                );
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            }
            return;
        }
        self.startup_deadline = None;
        if self.events.is_none() || !self.graphics_writable(Instant::now()) {
            return;
        }
        if self.layout_dirty || self.resize.is_some() && self.graphics_epoch != self.gfx_handler.epoch() {
            if let Err(error) = self.reset_graphics() {
                warn!(%error, "Failed to apply RemoteApp layout");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            }
            return;
        }

        let now = Instant::now();
        let pids: Vec<i32> = self.apps.keys().copied().collect();
        if self
            .client_status
            .is_some_and(|s| s.flags & ClientStatusPdu::POWER_DISPLAY_REQUEST != 0)
            && self.display_request.is_none_or(|(next, _)| next <= now)
        {
            let active = native::display_required(&pids).unwrap_or_else(|error| {
                warn!(%error, "Cannot verify display power assertions; withdrawing display request");
                false
            });
            let previous = self.display_request.replace((now + Duration::from_secs(1), active));
            if previous.is_none_or(|(_, old)| old != active) {
                debug!(active, "Synchronizing display power request");
                self.send_rail(RailPdu::PowerDisplayRequest(ironrdp_rail::PowerDisplayRequestPdu {
                    active,
                }));
                if self.client_status.is_none() {
                    return;
                }
            }
        }
        // Only a window once shown counts while off screen, as minimized; apps own many hidden windows.
        let mut current = match native::list_windows(&pids) {
            Ok(windows) => windows,
            Err(error) => {
                warn!(%error, "Window enumeration failed; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
                return;
            }
        };
        // Once AppKit moves the pressed document, hand off to the client before querying menus and sheets.
        if self.input.pressed_buttons & Button::Left.bit() != 0
            && self
                .client_status
                .is_some_and(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0)
            && let Some(grab) = self.grab.as_ref().filter(|g| !g.local && g.kind.is_none())
            && let Some(window) = self.rail_window(grab.window).filter(|w| !w.native.is_popup())
            && let Some(moved) = current
                .iter()
                .find(|w| w.id == window.native.id && w.pid == window.native.pid && !w.minimized)
            && moved.bounds != grab.native
            && let Some(kind) = grab.detect(moved.bounds)
        {
            self.grab.as_mut().expect("pressed document").kind = Some(kind);
            self.start_local_move();
            return;
        }
        current.retain(|window| {
            !window.minimized
                || self
                    .windows
                    .get(&window.id)
                    .is_some_and(|old| old.native.pid == window.pid && !old.native.is_popup())
        });
        if let Some((id, deadline)) = self.pending_minimize.take()
            && let Some(window) = current.iter().find(|w| {
                self.windows
                    .get(&w.id)
                    .is_some_and(|old| old.rail_id == id && old.native.pid == w.pid)
            })
        {
            let entry = self.windows.get_mut(&window.id).expect("known window");
            if now < deadline && !window.minimized && !entry.cloaked() {
                self.pending_minimize = Some((id, deadline));
                return;
            }
            entry.minimize_deadline = None;
            if window.minimized || entry.cloaked() {
                entry.minimize();
            } else if entry.announced == Some(ShowState::Minimized) {
                // Stopping capture can remove the sharing button while AX is enumerating the app's windows.
                match native::window_action(window, WindowAction::Minimize).await {
                    Ok(_) => {
                        entry.minimize();
                        entry.minimize_deadline = Some(Instant::now() + DOCK_ANIMATION_TIMEOUT);
                        return;
                    }
                    Err(error) => warn!(window_id = id, %error, "Cannot minimize the document in the Dock"),
                }
            }
        }
        // The Dock can block every AX query on the only document, including a queued restore.
        // Wait for WindowServer to finish the transition before asking for menus or status items.
        if let [window] = current.as_slice()
            && let Some(entry) = self.windows.get(&window.id)
            && entry.native.pid == window.pid
            && entry.native.minimized
            && (entry.minimize_deadline.is_some_and(|deadline| now < deadline) && !window.minimized
                || entry.dock_animation_deadline.is_some_and(|deadline| now < deadline)
                    && (window.minimized || window.bounds != entry.native.bounds))
        {
            return;
        }
        let permissions = (!pids.is_empty()).then(Permissions::query);
        let can_position = permissions.is_some_and(|permissions| permissions.accessibility);
        if can_position {
            for &pid in &pids {
                if let Err(error) = native::reconcile_windows(pid, &mut current) {
                    trace!(pid, %error, "Accessibility window reconciliation unavailable");
                    // During a Dock animation the app can stop answering AX entirely.
                    // Don't follow a timeout with more AX requests for menus, tray icons and the pointer.
                    if self.windows.values().any(|w| {
                        w.native.pid == pid
                            && w.minimize_deadline
                                .or(w.dock_animation_deadline)
                                .is_some_and(|d| now < d)
                    }) {
                        return;
                    }
                }
            }
            // WindowServer lists new sharing controls before AX exposes their button.
            // AX also drops them before the closing animation finishes.
            let now = Instant::now();
            self.pending_insets
                .retain(|&(pid, id), _| current.iter().any(|w| w.pid == pid && w.id == id));
            let pending: Vec<_> = current
                .iter()
                .filter(|w| !self.windows.contains_key(&w.id) && !w.is_popup() && w.is_title_bar_inset(&current))
                .filter(|w| {
                    now < *self
                        .pending_insets
                        .entry((w.pid, w.id))
                        .or_insert(now + 3 * POLL_INTERVAL)
                })
                .map(|w| w.id)
                .collect();
            current.retain(|w| !pending.contains(&w.id));
        }
        let hidden: Vec<_> = pids
            .into_iter()
            .filter(|&pid| current.iter().any(|w| w.pid == pid && w.minimized) && native::is_hidden(pid))
            .collect();
        let cloaks = self.sync_hidden_apps(&mut current, &hidden);
        if let Some(window) = current.iter().filter(|w| !w.minimized).nth(MAX_STREAMS) {
            warn!(
                id = window.id,
                limit = MAX_STREAMS,
                "Too many visible windows; disconnecting the client"
            );
            self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            return;
        }
        // AXFocusedWindow stops reporting a sheet's parent when another document takes focus.
        for previous in self.windows.values() {
            let native = &previous.native;
            if let Some(owner) = native.owner
                && current.iter().any(|other| other.id == owner && other.pid == native.pid)
                && let Some(window) = current.iter_mut().find(|w| w.id == native.id && w.pid == native.pid)
            {
                window.owner.get_or_insert(owner);
            }
        }
        if let Some(pattern) = &mut self.test_pattern {
            if !pattern.minimized() && current.iter().all(|window| window.minimized) {
                pattern.set_focused(true);
            }
            if pattern.is_focused() {
                current.insert(0, pattern.native_window());
            } else {
                current.push(pattern.native_window());
            }
        }

        if self.config.menu_bar
            && self.grab.is_none()
            && (!motion_tick && !scrolling
                || current.iter().any(|w| {
                    w.layer != 0
                        || !w.minimized
                            && self
                                .windows
                                .get(&w.id)
                                .is_some_and(|old| old.native.minimized && old.native.bounds == w.bounds)
                }))
        {
            let active_pid = self.active_menu_pid(&current, can_position);
            self.refresh_menu(active_pid, |pid| MenuBar::read(pid, &current));
        }
        let deadline = Instant::now() + WRITE_TIMEOUT;
        let tray = if scrolling {
            Vec::new()
        } else {
            self.tray.refresh(
                &self.apps,
                &mut self.next_rail_id,
                can_position,
                current.iter().any(NativeWindow::is_menu),
                self.client_rail.contains(RailSupportLevel::SHELL_INTEGRATION_SUPPORTED)
                    && self
                        .client_status
                        .is_some_and(|s| s.flags & ClientStatusPdu::SUPPRESS_ICON_ORDERS == 0),
            )
        };
        let mut orders = self.window_orders(&current);
        let index = orders.len() - usize::from(!self.desktop_hooked);
        orders.splice(index..index, tray);
        if self.input.pressed_buttons & Button::Left.bit() != 0 {
            self.start_local_move();
        }
        if self.events.is_none() {
            return;
        }
        if let Err(error) = self.update_streams(
            permissions.is_some_and(|permissions| permissions.screen_capture),
            native::WindowStream::start_capture,
        ) {
            warn!(%error, "Cannot stream RemoteApp windows; disconnecting the client");
            self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            return;
        }
        // Surface deletions must precede the corresponding RAIL deletions.
        let deleting = orders.iter().any(|order| {
            matches!(
                order,
                WindowingOrder::Window(WindowOrder {
                    body: WindowOrderBody::Deleted,
                    ..
                })
            )
        });
        let updated = !orders.is_empty();
        if deleting {
            if let Err(error) = self.flush_pending_graphics(deadline).await {
                warn!(%error, "Could not delete graphics surfaces; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                return;
            }
            if self.client_status.is_none() {
                return;
            }
        }
        // Until mstsc receives Min Max Info, snapping moves the window but preserves its initial size.
        let mut new_documents = Vec::new();
        if self
            .client_status
            .is_some_and(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0)
        {
            for order in &orders {
                if let WindowingOrder::Window(WindowOrder {
                    window_id,
                    is_new: true,
                    ..
                }) = order
                    && self.rail_window(*window_id).is_some_and(|w| !w.native.is_popup())
                {
                    new_documents.push(*window_id);
                }
            }
        }
        for orders in window_order_batches(orders) {
            if !self.write_window_orders(orders, deadline).await {
                return;
            }
        }
        for cloak in cloaks {
            debug!(
                window_id = cloak.window_id,
                cloaked = cloak.cloaked,
                "Synchronizing application visibility"
            );
            self.send_rail(RailPdu::Cloak(cloak));
            self.flush_rail().await;
            if self.client_status.is_none() {
                return;
            }
        }
        for window_id in new_documents {
            self.send_window_extents(window_id);
            self.flush_rail().await;
            if self.client_status.is_none() {
                return;
            }
        }
        if updated && !deleting && !self.send_resize_preview() {
            return;
        }
        if !self.desktop_hooked && !self.check_console() {
            return;
        }
        if !self.desktop_hooked {
            self.desktop_synchronized();
            if !self.desktop_hooked {
                return;
            }
        }
        self.update_grace(Instant::now(), !current.is_empty() || !self.tray.is_empty());
        if can_position && !motion_tick && !scrolling && self.input.pressed_buttons == 0 && self.grab.is_none() {
            match native::work_area() {
                Ok(area) => self.fit_windows(area),
                Err(error) => trace!(%error, "Main display work area unavailable"),
            }
        }
        // Sampling the cursor performs another Accessibility hit-test and a full window enumeration.
        // During a local move or resize, the client owns the cursor.
        if !motion_tick
            && !scrolling
            && !self.grab.as_ref().is_some_and(|grab| grab.local)
            && self.last_pointer_sample != Some(self.client_pointer)
        {
            self.last_pointer_sample = Some(self.client_pointer);
            self.update_pointer(native::pointer_shape);
        }

        if self.frame_ack_deadline.is_none() {
            self.pump_video();
        }
    }

    /// Runs the blocking WindowServer and Accessibility snapshot off the network thread.
    fn spawn_snapshot_poll(&mut self) {
        let now = Instant::now();
        let pids: Vec<i32> = self.apps.keys().copied().collect();
        let known_documents: Vec<(i32, u32)> = self
            .windows
            .iter()
            .filter(|(_, w)| !w.native.is_popup())
            .map(|(&id, w)| (w.native.pid, id))
            .collect();
        let dock_animating_pids: Vec<i32> = self
            .windows
            .values()
            .filter(|w| {
                w.minimize_deadline
                    .or(w.dock_animation_deadline)
                    .is_some_and(|d| now < d)
            })
            .map(|w| w.native.pid)
            .collect();
        let need_display_req = self
            .client_status
            .is_some_and(|s| s.flags & ClientStatusPdu::POWER_DISPLAY_REQUEST != 0)
            && self.display_request.is_none_or(|(next, _)| next <= now);
        let console_query = self.console_active;
        let generation = self.generation;
        let tx = self.tx.clone();
        self.snapshot_in_flight = true;

        tokio::task::spawn_blocking(move || {
            let snapshot = objc2::rc::autoreleasepool(|_| {
                let console_active = console_query();
                if !console_active {
                    return NativeSnapshot {
                        windows: Ok(Vec::new()),
                        permissions: None,
                        hidden: Vec::new(),
                        display_required: None,
                        console_active: false,
                    };
                }
                let display_required = need_display_req.then(|| native::display_required(&pids));
                let permissions = (!pids.is_empty()).then(Permissions::query);
                let can_position = permissions.is_some_and(|p| p.accessibility);
                let windows = native::list_windows(&pids).map(|mut current| {
                    current.retain(|window| !window.minimized || known_documents.contains(&(window.pid, window.id)));
                    if can_position {
                        for &pid in &pids {
                            if let Err(error) = native::reconcile_windows(pid, &mut current) {
                                trace!(pid, %error, "Accessibility window reconciliation unavailable");
                                if dock_animating_pids.contains(&pid) {
                                    break;
                                }
                            }
                        }
                    }
                    current
                });
                let hidden = windows
                    .as_ref()
                    .map(|current| {
                        pids.iter()
                            .copied()
                            .filter(|&pid| {
                                current.iter().any(|w| w.pid == pid && w.minimized) && native::is_hidden(pid)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                NativeSnapshot {
                    windows,
                    permissions,
                    hidden,
                    display_required,
                    console_active: true,
                }
            });
            let _ = tx.blocking_send(ControllerEvent::Snapshot { generation, snapshot });
        });
    }

    async fn apply_snapshot(&mut self, snapshot: NativeSnapshot) {
        self.refresh_applications(native::is_running).await;
        self.poll_running_apps(Instant::now());
        if self.gfx.is_some() {
            if snapshot.console_active {
                self.console_confirmed_at = Some(Instant::now());
            } else {
                self.console_confirmed_at = None;
            }
            if !self.require_console(snapshot.console_active) {
                return;
            }
        }
        if self.client_status.is_none() || !self.graphics_ready() || self.events.is_none() {
            return;
        }
        if self.layout_dirty || self.resize.is_some() && self.graphics_epoch != self.gfx_handler.epoch() {
            if !self.graphics_writable(Instant::now()) {
                return;
            }
            if let Err(error) = self.reset_graphics() {
                warn!(%error, "Failed to apply RemoteApp layout");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            }
            return;
        }

        let now = Instant::now();
        let scrolling = now < self.scroll_until;
        if let Some(result) = snapshot.display_required {
            let active = result.unwrap_or_else(|error| {
                warn!(%error, "Cannot verify display power assertions; withdrawing display request");
                false
            });
            let previous = self.display_request.replace((now + Duration::from_secs(1), active));
            if previous.is_none_or(|(_, old)| old != active) {
                debug!(active, "Synchronizing display power request");
                self.send_rail(RailPdu::PowerDisplayRequest(ironrdp_rail::PowerDisplayRequestPdu {
                    active,
                }));
                if self.client_status.is_none() {
                    return;
                }
            }
        }

        let mut current = match snapshot.windows {
            Ok(windows) => windows,
            Err(error) => {
                warn!(%error, "Window enumeration failed; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
                return;
            }
        };
        current.retain(|window| self.apps.contains_key(&window.pid));
        if self.input.pressed_buttons & Button::Left.bit() != 0
            && self
                .client_status
                .is_some_and(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0)
            && let Some(grab) = self.grab.as_ref().filter(|g| !g.local && g.kind.is_none())
            && let Some(window) = self.rail_window(grab.window).filter(|w| !w.native.is_popup())
            && let Some(moved) = current
                .iter()
                .find(|w| w.id == window.native.id && w.pid == window.native.pid && !w.minimized)
            && moved.bounds != grab.native
            && let Some(kind) = grab.detect(moved.bounds)
        {
            self.grab.as_mut().expect("pressed document").kind = Some(kind);
            self.start_local_move();
            return;
        }
        if let [window] = current.as_slice()
            && let Some(entry) = self.windows.get(&window.id)
            && entry.native.pid == window.pid
            && entry.native.minimized
            && (entry.minimize_deadline.is_some_and(|deadline| now < deadline) && !window.minimized
                || entry.dock_animation_deadline.is_some_and(|deadline| now < deadline)
                    && (window.minimized || window.bounds != entry.native.bounds))
        {
            return;
        }

        let permissions = snapshot.permissions;
        let can_position = permissions.is_some_and(|p| p.accessibility);
        if can_position {
            self.pending_insets
                .retain(|&(pid, id), _| current.iter().any(|w| w.pid == pid && w.id == id));
            let pending: Vec<_> = current
                .iter()
                .filter(|w| !self.windows.contains_key(&w.id) && !w.is_popup() && w.is_title_bar_inset(&current))
                .filter(|w| {
                    now < *self
                        .pending_insets
                        .entry((w.pid, w.id))
                        .or_insert(now + 3 * POLL_INTERVAL)
                })
                .map(|w| w.id)
                .collect();
            current.retain(|w| !pending.contains(&w.id));
        }

        let cloaks = self.sync_hidden_apps(&mut current, &snapshot.hidden);
        if let Some(window) = current.iter().filter(|w| !w.minimized).nth(MAX_STREAMS) {
            warn!(
                id = window.id,
                limit = MAX_STREAMS,
                "Too many visible windows; disconnecting the client"
            );
            self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            return;
        }
        for previous in self.windows.values() {
            let native = &previous.native;
            if let Some(owner) = native.owner
                && current.iter().any(|other| other.id == owner && other.pid == native.pid)
                && let Some(window) = current.iter_mut().find(|w| w.id == native.id && w.pid == native.pid)
            {
                window.owner.get_or_insert(owner);
            }
        }
        if let Some(pattern) = &mut self.test_pattern {
            if !pattern.minimized() && current.iter().all(|window| window.minimized) {
                pattern.set_focused(true);
            }
            if pattern.is_focused() {
                current.insert(0, pattern.native_window());
            } else {
                current.push(pattern.native_window());
            }
        }
        if self.config.menu_bar && self.grab.is_none() && !scrolling {
            let active_pid = self.active_menu_pid(&current, can_position);
            self.refresh_menu(active_pid, |pid| MenuBar::read(pid, &current));
        }
        let deadline = Instant::now() + WRITE_TIMEOUT;
        let tray = if scrolling {
            Vec::new()
        } else {
            self.tray.refresh(
                &self.apps,
                &mut self.next_rail_id,
                can_position,
                current.iter().any(NativeWindow::is_menu),
                self.client_rail.contains(RailSupportLevel::SHELL_INTEGRATION_SUPPORTED)
                    && self
                        .client_status
                        .is_some_and(|s| s.flags & ClientStatusPdu::SUPPRESS_ICON_ORDERS == 0),
            )
        };
        let mut orders = self.window_orders(&current);
        let index = orders.len() - usize::from(!self.desktop_hooked);
        orders.splice(index..index, tray);
        if self.input.pressed_buttons & Button::Left.bit() != 0 {
            self.start_local_move();
        }
        if self.events.is_none() {
            return;
        }
        if let Err(error) = self.update_streams(
            permissions.is_some_and(|p| p.screen_capture),
            native::WindowStream::start_capture,
        ) {
            warn!(%error, "Cannot stream RemoteApp windows; disconnecting the client");
            self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            return;
        }
        let deleting = orders.iter().any(|order| {
            matches!(
                order,
                WindowingOrder::Window(WindowOrder {
                    body: WindowOrderBody::Deleted,
                    ..
                })
            )
        });
        let updated = !orders.is_empty();
        if deleting {
            if let Err(error) = self.flush_pending_graphics(deadline).await {
                warn!(%error, "Could not delete graphics surfaces; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                return;
            }
            if self.client_status.is_none() {
                return;
            }
        }
        let mut new_documents = Vec::new();
        if self
            .client_status
            .is_some_and(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0)
        {
            for order in &orders {
                if let WindowingOrder::Window(WindowOrder {
                    window_id,
                    is_new: true,
                    ..
                }) = order
                    && self.rail_window(*window_id).is_some_and(|w| !w.native.is_popup())
                {
                    new_documents.push(*window_id);
                }
            }
        }
        for orders in window_order_batches(orders) {
            if !self.write_window_orders(orders, deadline).await {
                return;
            }
        }
        for cloak in cloaks {
            debug!(
                window_id = cloak.window_id,
                cloaked = cloak.cloaked,
                "Synchronizing application visibility"
            );
            self.send_rail(RailPdu::Cloak(cloak));
            self.flush_rail().await;
            if self.client_status.is_none() {
                return;
            }
        }
        for window_id in new_documents {
            self.send_window_extents(window_id);
            self.flush_rail().await;
            if self.client_status.is_none() {
                return;
            }
        }
        if updated && !deleting && !self.send_resize_preview() {
            return;
        }
        self.update_grace(Instant::now(), !current.is_empty() || !self.tray.is_empty());
        if can_position && !scrolling && self.input.pressed_buttons == 0 && self.grab.is_none() {
            match native::work_area() {
                Ok(area) => self.fit_windows(area),
                Err(error) => trace!(%error, "Main display work area unavailable"),
            }
        }
        if !scrolling
            && !self.grab.as_ref().is_some_and(|grab| grab.local)
            && self.last_pointer_sample != Some(self.client_pointer)
        {
            self.last_pointer_sample = Some(self.client_pointer);
            self.update_pointer(native::pointer_shape);
        }
        if self.frame_ack_deadline.is_none() {
            self.pump_video();
        }
    }

    // Send the scaled frame after the window order, or mstsc can briefly restore the old size.
    fn send_resize_preview(&mut self) -> bool {
        if !self.graphics_writable(Instant::now()) {
            // Leave the queued preview mapping in the EGFX output queue until the in-flight write completes.
            return self.client_status.is_some();
        }
        if let Err(error) = self.send_graphics(Vec::new()) {
            warn!(%error, "Could not present resize preview; disconnecting the client");
            self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            return false;
        }
        true
    }

    async fn write_window_orders(&mut self, orders: Vec<WindowingOrder>, deadline: Instant) -> bool {
        if current_generation() != self.generation {
            self.reset_connection();
            return false;
        }
        let Some(events) = &self.events else { return false };
        let (request, completion) = WindowingOrders::new(orders);
        if events.send(ServerEvent::WindowingOrders(request)).is_err() {
            warn!("Server event loop is gone");
            self.reset_connection();
            return false;
        }
        let result = tokio::time::timeout_at(deadline, completion).await;
        if !matches!(result, Ok(Ok(Ok(WindowingOrdersStatus::Written)))) {
            warn!(?result, "Window synchronization failed");
            self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
            return false;
        }
        true
    }

    fn sync_hidden_apps(&mut self, current: &mut Vec<NativeWindow>, hidden: &[i32]) -> Vec<ironrdp_rail::CloakPdu> {
        let supported = self
            .client_status
            .is_some_and(|s| s.flags & ClientStatusPdu::BIDIRECTIONAL_CLOAK != 0);
        let mut changes = Vec::new();
        current.retain(|native| {
            // A hidden app can still present an on-screen menu from its status item.
            let cloaked = native.minimized && hidden.contains(&native.pid);
            if cloaked && !supported {
                return false;
            }
            let Some(window) = self
                .windows
                .get_mut(&native.id)
                .filter(|w| w.native.pid == native.pid && w.announced.is_some())
            else {
                return !cloaked;
            };
            if window.app_hidden != cloaked {
                window.app_hidden = cloaked;
                if cloaked {
                    window.retire_stream();
                }
                if supported && !window.client_cloaked {
                    changes.push(ironrdp_rail::CloakPdu {
                        window_id: window.rail_id,
                        cloaked,
                    });
                }
            }
            true
        });
        changes
    }

    fn fit_windows(&mut self, area: Bounds) {
        for window in self.windows.values_mut() {
            let native = &window.native;
            if window.cloaked() || native.minimized || native.is_popup() || native.id == test_pattern::WINDOW_ID {
                window.checked_placement = None;
                continue;
            }
            let placement = (native.bounds, area);
            if window.checked_placement == Some(placement) {
                continue;
            }
            window.checked_placement = Some(placement);
            if let Err(error) = native::fit_window(native, area) {
                warn!(window_id = window.rail_id, %error, "Could not fit window to main display");
            }
        }
    }

    fn desktop_synchronized(&mut self) {
        self.desktop_hooked = true;
        self.poll_running_apps(Instant::now());
        while let Some(request) = self.pending_executes.pop_front() {
            self.on_execute(request);
        }
    }

    fn window_orders(&mut self, current: &[NativeWindow]) -> Vec<WindowingOrder> {
        if self.system_menu.as_ref().is_some_and(|menu| {
            self.rail_window(menu.owner).is_none_or(|w| {
                w.cloaked()
                    || !current
                        .iter()
                        .any(|n| n.id == w.native.id && n.pid == w.native.pid && n.minimized == w.native.minimized)
            })
        }) {
            self.system_menu = None;
        }
        let menu_monitor = self
            .menu
            .as_ref()
            .and_then(|bar| {
                bar.window
                    .and_then(|id| self.windows.get(&id))
                    .or_else(|| {
                        current
                            .iter()
                            .find(|w| !w.minimized && !w.is_popup() && w.pid == bar.pid)
                            .and_then(|w| self.windows.get(&w.id))
                    })
                    .map(|w| w.monitor)
            })
            .unwrap_or(self.layout.primary);
        menu_bar::MenuBarWindow::sync(
            &mut self.menu_bar,
            self.menu.as_ref(),
            menu_monitor,
            &self.layout,
            self.client_area,
            self.local_focus,
        );
        let mut with_menus;
        let current = if self.system_menu.is_some() || self.menu_bar.is_some() {
            with_menus = current.to_vec();
            if let Some(bar) = &self.menu_bar {
                with_menus.insert(0, bar.window.clone());
            }
            if let Some(menu) = &self.system_menu {
                with_menus.insert(0, menu.window.clone());
            }
            with_menus.as_slice()
        } else {
            current
        };
        let mut orders = Vec::new();
        if !self.desktop_hooked {
            orders.push(WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
                MonitoredDesktop {
                    hooked: true,
                    arc_began: true,
                    ..MonitoredDesktop::default()
                },
            )));
        }

        let removed: Vec<_> = self
            .windows
            .iter()
            .filter_map(|(&id, window)| {
                (!current
                    .iter()
                    .any(|native| native.id == id && native.pid == window.native.pid))
                .then_some(id)
            })
            .collect();
        for id in removed {
            if let Some(window) = self.windows.remove(&id) {
                if let Some(parent) = window.native.owner.and_then(|owner| self.windows.get_mut(&owner)) {
                    parent.checked_placement = None;
                }
                if window.announced.is_none() {
                    continue;
                }
                if let Some(handle) = &self.gfx {
                    let mut gfx = handle.lock().expect("graphics pipeline lock poisoned");
                    if let Some((surface, _, _)) = window.surface {
                        gfx.delete_surface(surface);
                    }
                    if let Some(preview) = window.preview {
                        gfx.delete_surface(preview.surface_id);
                    }
                }
                orders.push(WindowingOrder::Window(WindowOrder {
                    window_id: window.rail_id,
                    is_new: false,
                    body: WindowOrderBody::Deleted,
                }));
            }
        }

        for native in current {
            // AppKit can shift a document to fit a sheet and shift it back when the sheet closes.
            // Neither adjustment is an application request to move the client window.
            if !matches!(native.id, system_menu::WINDOW_ID | menu_bar::WINDOW_ID)
                && let Some(parent) = native.owner.and_then(|owner| self.windows.get_mut(&owner))
                && parent.announced.is_some()
            {
                parent.checked_placement = None;
                parent
                    .client_origin
                    .get_or_insert((parent.displayed.x, parent.displayed.y));
            }
            if self.windows.contains_key(&native.id) {
                continue;
            }
            if self.next_rail_id == MonitoredDesktop::NO_ACTIVE_WINDOW {
                warn!("RAIL window ID space exhausted");
                continue;
            }
            self.windows.insert(
                native.id,
                RemoteWindow {
                    rail_id: self.next_rail_id,
                    badge: None,
                    client_cloaked: false,
                    app_hidden: false,
                    owner: None,
                    native: native.clone(),
                    displayed: native.bounds,
                    resize_margin: None,
                    client_origin: None,
                    monitor: self.layout.primary,
                    scale: self.layout.scale(self.layout.primary),
                    stream: None,
                    pending_frame: None,
                    avc_encoder: None,
                    avc_generation: 0,
                    encoding: false,
                    pending_encoded: None,
                    avc_alpha_applied: false,
                    avc_surface_visible: false,
                    retry_after: None,
                    streaming: false,
                    surface: None,
                    preview: None,
                    sent: Vec::new(),
                    valid: Vec::new(),
                    next_strip: 0,
                    missing_image_deadline: None,
                    announced: None,
                    dock_animation_deadline: None,
                    minimize_deadline: None,
                    restore: None,
                    checked_placement: None,
                },
            );
            self.next_rail_id += 1;
        }
        self.update_window_geometry(current, &mut orders);
        self.finish_window_orders(current, &mut orders);
        orders
    }

    fn update_window_geometry(&mut self, current: &[NativeWindow], orders: &mut Vec<WindowingOrder>) {
        // A sheet can own another sheet, as when Go to Folder opens over Save.
        let mut by_owner: Vec<_> = current.iter().collect();
        by_owner.sort_by_cached_key(|window| {
            core::iter::successors(window.owner, |id| current.iter().find(|w| w.id == *id)?.owner)
                .take(current.len())
                .count()
        });
        for native in by_owner {
            let owner = native
                .owner
                .and_then(|id| self.windows.get(&id))
                .filter(|window| window.native.pid == native.pid)
                .map(|w| {
                    (
                        w.rail_id,
                        w.monitor,
                        w.scale,
                        w.place_child(native, &self.layout, self.client_area),
                    )
                });
            let Some(entry) = self.windows.get_mut(&native.id) else {
                continue;
            };
            // CoreGraphics marks every hidden application's window off screen, even if it isn't minimized.
            if entry.app_hidden {
                continue;
            }
            // WindowServer reports the Dock animation as a series of resizes that mstsc can retain.
            // Bound the wait in case the app really changed size while minimized.
            let now = Instant::now();
            if !native.minimized && entry.minimize_deadline.is_some_and(|deadline| now < deadline) {
                continue;
            }
            entry.minimize_deadline = None;
            if entry.native.minimized
                && entry.dock_animation_deadline.is_some_and(|deadline| now < deadline)
                && (native.minimized || entry.native.bounds != native.bounds)
                && entry.announced != Some(ShowState::Minimized)
            {
                continue;
            }
            if !native.minimized {
                if entry.native.minimized {
                    if entry.native.bounds == native.bounds {
                        entry.dock_animation_deadline = None;
                    } else {
                        entry
                            .dock_animation_deadline
                            .get_or_insert(now + DOCK_ANIMATION_TIMEOUT);
                    }
                }
                if entry.dock_animation_deadline.is_some_and(|deadline| now < deadline) {
                    continue;
                }
            }
            entry.dock_animation_deadline = None;
            let show_state = if native.minimized {
                ShowState::Minimized
            } else if entry.restore.is_some_and(|r| r.maximized) {
                ShowState::Maximized
            } else {
                ShowState::Show
            };
            let mut bounds = match entry.checked_placement {
                Some((checked, area)) if checked != native.bounds && !native.minimized && !native.is_popup() => {
                    native.bounds.fit_inside(area)
                }
                _ => native.bounds,
            };
            if native.minimized && entry.announced.is_some() {
                // Keep the mapped image's geometry while the app is in the Dock.
                bounds = entry.displayed;
            } else if native.id == system_menu::WINDOW_ID {
                bounds = native.bounds;
            } else if native.id == menu_bar::WINDOW_ID {
                if let Some(bar) = &self.menu_bar {
                    entry.monitor = bar.monitor;
                    entry.scale = bar.scale;
                }
                bounds = native.bounds;
            } else if native.is_menu()
                && let Some((_, _, root)) = self.tray.menu().filter(|(pid, ..)| *pid == native.pid)
            {
                entry.monitor = self.layout.primary;
                entry.scale = self.layout.scale(entry.monitor);
                let primary = &self.layout.monitors[entry.monitor];
                let primary = Bounds {
                    x: primary.left,
                    y: primary.top,
                    width: primary.right.abs_diff(primary.left) + 1,
                    height: primary.bottom.abs_diff(primary.top) + 1,
                };
                let area = self.client_area.map_or(primary, |area| area.fit_inside(primary));
                bounds = self
                    .tray
                    .place_menu(area, entry.scale.rect(root), entry.scale.rect(bounds));
            } else if let Some(bar) = &self.menu_bar
                && let Some(placed) = bar.place_dropdown(native, &self.layout, self.client_area)
            {
                entry.monitor = bar.monitor;
                entry.scale = bar.scale;
                bounds = placed;
            } else if let Some((_, monitor, scale, placed)) = owner {
                entry.monitor = monitor;
                entry.scale = scale;
                bounds = placed;
            } else if native.id != test_pattern::WINDOW_ID {
                if native.is_popup() {
                    bounds = entry.scale.rect(bounds);
                } else {
                    let grab = self.grab.as_mut().filter(|grab| grab.window == entry.rail_id);
                    bounds = entry.place_document(&self.layout, bounds, self.client_area, grab);
                }
            }
            let owner = owner.map(|(id, ..)| id);
            entry.native.bounds = native.bounds;
            let properties_changed =
                entry.announced != Some(show_state) || entry.native != *native || entry.owner != owner;
            let grab = self
                .grab
                .as_ref()
                .filter(|g| g.window == entry.rail_id && g.kind.is_some());
            let finishing = grab.is_some_and(|g| g.released);
            if let Some(grab) = grab.filter(|g| {
                !g.released
                    && !native.minimized
                    && (g.local
                        || self.input.pressed_buttons & Button::Left.bit() != 0
                            && self
                                .client_status
                                .is_some_and(|s| s.flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0))
            }) {
                if let Some(preview) = grab.keyboard_preview {
                    bounds = preview;
                } else {
                    if grab.kind != Some(MoveSizeType::Move) {
                        entry.retire_stream();
                        bounds = grab
                            .resize_at(self.layout.point(self.client_pointer))
                            .fit_inside(self.layout.desktop);
                    }
                    if !grab.forwarded_motion {
                        continue;
                    }
                }
            }
            if !properties_changed && entry.displayed == bounds && !finishing {
                continue;
            }
            let is_new = entry.announced.is_none();
            if native.minimized {
                entry.minimize();
            }
            let old = entry.displayed;
            if (old.width, old.height) != (bounds.width, bounds.height)
                && !native.minimized
                && native.id != test_pattern::WINDOW_ID
            {
                if native.is_popup() {
                    entry.retire_stream();
                } else if let Some(handle) = &self.gfx {
                    entry.preview_resize(handle, bounds);
                }
            }
            entry.displayed = bounds;
            entry.native = native.clone();
            entry.owner = owner;
            entry.announced = Some(show_state);
            let required = ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE | ClientStatusPdu::WINDOW_RESIZE_MARGIN;
            entry.resize_margin = self
                .client_status
                .filter(|s| {
                    s.flags & required == required && !native.is_popup() && native.id != test_pattern::WINDOW_ID
                })
                .map(|_| {
                    if show_state == ShowState::Show {
                        entry.scale.length(4)
                    } else {
                        0
                    }
                });
            orders.push(window_state_order(entry, is_new, properties_changed));
            if is_new
                && !native.is_popup()
                && self
                    .client_status
                    .is_some_and(|status| status.flags & ClientStatusPdu::SUPPRESS_ICON_ORDERS == 0)
                && let Some([small, large, hidpi]) = self.apps.get(&native.pid).and_then(|app| app.icons.as_ref())
            {
                let (small, large) = if entry.scale.percent() >= 150
                    && self
                        .client_status
                        .is_some_and(|s| s.flags & ClientStatusPdu::HIGH_DPI_ICONS != 0)
                {
                    (large, hidpi)
                } else {
                    (small, large)
                };
                for (big, icon) in [(false, small), (true, large)] {
                    orders.push(WindowingOrder::Window(WindowOrder {
                        window_id: entry.rail_id,
                        is_new: false,
                        body: WindowOrderBody::Icon(WindowIcon {
                            big,
                            overlay: false,
                            icon: IconSource::Icon(icon.clone()),
                        }),
                    }));
                }
            }
        }
    }

    fn finish_window_orders(&mut self, current: &[NativeWindow], orders: &mut Vec<WindowingOrder>) {
        for window in self
            .windows
            .values_mut()
            .filter(|w| w.announced.is_some() && !w.native.is_popup())
        {
            let badge = self.tray.badges.get(&window.native.pid);
            if window.badge.as_ref() == badge {
                continue;
            }
            if let Some(label) = badge {
                let icon = match native::menu::badge_icon(label) {
                    Ok(icon) => icon,
                    Err(error) => {
                        warn!(%error, "Could not render Dock badge");
                        continue;
                    }
                };
                orders.push(WindowingOrder::Window(WindowOrder {
                    window_id: window.rail_id,
                    is_new: false,
                    body: WindowOrderBody::Icon(WindowIcon {
                        big: false,
                        overlay: true,
                        icon: IconSource::Icon(icon),
                    }),
                }));
            }
            debug!(
                window_id = window.rail_id,
                present = badge.is_some(),
                "Updating taskbar overlay"
            );
            window.badge = badge.cloned();
            orders.push(WindowingOrder::Window(WindowOrder {
                window_id: window.rail_id,
                is_new: false,
                body: WindowOrderBody::State(Box::new(WindowState {
                    overlay_description: badge.cloned(),
                    icon_overlay_null: badge.is_none(),
                    ..WindowState::default()
                })),
            }));
        }

        let lost_grab = self.grab.as_ref().is_some_and(|g| {
            self.rail_window(g.window)
                .is_none_or(|w| w.native.minimized || w.cloaked())
        });
        if lost_grab && self.input.pressed_buttons != 0 {
            // UNTESTED: Hide the app mid-drag and verify the mouse button is released on the Mac.
            // Otherwise the next motion can drag over another application.
            self.input = InputState::default();
        }
        // A quick drag can end before its first geometry poll.
        if lost_grab
            || self.input.pressed_buttons & Button::Left.bit() == 0
                && self.grab.as_ref().is_some_and(|g| !g.local || g.released)
        {
            self.end_local_move();
            self.grab = None;
        }
        let mut ids: Vec<_> = topmost_first_window_ids(current)
            .into_iter()
            .filter_map(|id| self.windows.get(&id).map(|window| window.rail_id))
            .collect();
        if let Some(marker) = self.marker {
            ids.insert(if self.local_focus { 0 } else { ids.len() }, marker);
        }
        let active = current
            .iter()
            .find(|window| {
                !self.local_focus
                    && !matches!(window.id, system_menu::WINDOW_ID | menu_bar::WINDOW_ID)
                    && self.windows.get(&window.id).is_some_and(|w| {
                        matches!(w.announced, Some(ShowState::Show | ShowState::Maximized)) && !w.cloaked()
                    })
            })
            .and_then(|native| self.windows.get(&native.id))
            .map_or(MonitoredDesktop::NO_ACTIVE_WINDOW, |window| window.rail_id);
        if !self.desktop_hooked || ids != self.z_order || active != self.active_window {
            self.scroll_confirm = None;
            self.z_order = ids;
            self.active_window = active;
            orders.push(self.desktop_order());
        }

        if !self.desktop_hooked {
            orders.push(WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
                MonitoredDesktop {
                    arc_completed: true,
                    ..MonitoredDesktop::default()
                },
            )));
        }
    }

    fn desktop_order(&self) -> WindowingOrder {
        WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
            active_window_id: Some(self.active_window),
            z_order: Some(self.z_order.clone()),
            ..MonitoredDesktop::default()
        }))
    }

    fn update_grace(&mut self, now: Instant, any_window: bool) {
        if any_window {
            self.had_window = true;
            if self.grace_deadline.take().is_some() {
                info!("A window reappeared; keeping the connection");
            }
            return;
        }
        if !self.had_window {
            return;
        }
        match self.grace_deadline {
            None => {
                info!(
                    seconds = LAST_WINDOW_GRACE.as_secs(),
                    "Last application window closed; starting grace period"
                );
                self.grace_deadline = Some(now + LAST_WINDOW_GRACE);
            }
            Some(deadline) if now >= deadline => {
                info!("Grace period expired; disconnecting the client without ending applications");
                self.end_connection(ServerEvent::UserRequestedDisconnect);
            }
            Some(_) => {}
        }
    }

    fn graphics_ready(&self) -> bool {
        self.gfx
            .as_ref()
            .is_some_and(|gfx| gfx.lock().expect("graphics pipeline lock poisoned").is_ready())
    }

    fn update_streams(&mut self, allowed: bool, start: impl Fn(&Arc<native::WindowStream>)) -> anyhow::Result<()> {
        let now = Instant::now();
        let avc420_supported = self
            .gfx
            .as_ref()
            .is_some_and(|gfx| gfx.lock().expect("graphics pipeline lock poisoned").supports_avc420());
        let mut bytes = 0;
        for (&id, window) in &mut self.windows {
            if window.native.minimized
                || window.cloaked()
                || matches!(
                    id,
                    test_pattern::WINDOW_ID | system_menu::WINDOW_ID | menu_bar::WINDOW_ID
                )
            {
                continue;
            }
            anyhow::ensure!(allowed, "window {id}: Screen Recording permission lost");
            let pixels = window.displayed;
            anyhow::ensure!(
                (1..=8192).contains(&pixels.width) && (1..=8192).contains(&pixels.height),
                "window {id}: unsupported capture dimensions {}x{}",
                pixels.width,
                pixels.height
            );
            bytes += u64::from(pixels.width) * u64::from(pixels.height) * 4;
            anyhow::ensure!(
                bytes <= MAX_FRAME_BYTES,
                "window {id}: frame budget exceeded ({bytes} bytes)"
            );
            let target = (id, window.native.pid, pixels);
            let format = if avc420_supported && VideoEncoder::supports_window(pixels.width, pixels.height) {
                CaptureFormat::Avc420
            } else {
                CaptureFormat::Bgra
            };
            if window
                .stream
                .as_ref()
                .is_some_and(|stream| !stream.matches(target, format))
            {
                window.retire_stream();
            }
            if !window.needs_capture(&self.input, self.grab.as_ref()) {
                continue;
            }
            if let Some(error) = window.stream.as_ref().and_then(|stream| stream.failure()) {
                warn!(id, %error, "Retrying interrupted window stream");
                window.retire_stream();
                window.retry_after = Some(now + POLL_INTERVAL);
            }
            if window.stream.is_none() && window.retry_after.is_none_or(|retry| retry <= now) {
                let stream = native::WindowStream::new(target, format, Arc::clone(&self.frame_ready));
                debug!(
                    id,
                    ?pixels,
                    ?format,
                    scale = window.scale.percent(),
                    "Starting window stream"
                );
                start(&stream);
                window.stream = Some(stream);
            }
        }
        Ok(())
    }

    /// Drives the zero-copy AVC420 video pipeline and falls back to BGRA updates for non-AVC windows.
    fn pump_video(&mut self) {
        if current_generation() != self.generation {
            self.reset_connection();
            return;
        }
        if !self.desktop_hooked || self.layout_dirty || self.events.is_none() || !self.graphics_ready() {
            return;
        }
        let now = Instant::now();
        // Check capture deadlines for AVC420 streams that have not produced an initial frame yet.
        for (&id, window) in &mut self.windows {
            if window
                .stream
                .as_ref()
                .is_none_or(|s| s.format() != CaptureFormat::Avc420)
            {
                continue;
            }
            if !window.needs_capture(&self.input, self.grab.as_ref()) || window.streaming {
                window.missing_image_deadline = None;
            } else if *window
                .missing_image_deadline
                .get_or_insert(now + native::CAPTURE_TIMEOUT)
                <= now
            {
                warn!(
                    id,
                    "No complete window frame before capture deadline; disconnecting the client"
                );
                self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
                return;
            }
        }

        let writable = self.graphics_writable(now);
        if self.events.is_none() {
            return;
        }

        // Prioritize the active window so background updates cannot starve scrolling or typing.
        let mut window_ids: Vec<u32> = self.windows.keys().copied().collect();
        window_ids.sort_by_key(|id| self.windows[id].rail_id != self.active_window);

        // Flush already-encoded AVC420 access units in exact encode order before starting new encodes.
        let mut flushed_avc = false;
        if writable && let Some(handle) = self.gfx.clone() {
            let epoch = self.gfx_handler.epoch();
            let mut gfx = handle.lock().expect("graphics pipeline lock poisoned");
            if gfx.surface_ids().next().is_none() {
                for window in self.windows.values_mut() {
                    window.clear_surface_state();
                }
            }
            // Retry any AVC420 replacement swap that was deferred by frame backpressure.
            for &id in &window_ids {
                let Some(window) = self.windows.get_mut(&id) else {
                    continue;
                };
                if window.preview.is_some_and(|preview| preview.avc_ready)
                    && let Some((surface_id, width, height)) = window.surface
                    && window.finish_resize(&mut gfx, surface_id, width, height)
                {
                    flushed_avc = true;
                }
            }
            for &id in &window_ids {
                let Some(window) = self.windows.get_mut(&id) else {
                    continue;
                };
                let Some(pending) = window.pending_encoded.take() else {
                    continue;
                };
                if pending.epoch != epoch || window.surface != Some((pending.surface_id, pending.width, pending.height))
                {
                    continue;
                }
                if gfx.should_backpressure() {
                    window.pending_encoded = Some(pending);
                    continue;
                }
                let (Ok(w), Ok(h)) = (
                    u16::try_from(pending.width.next_multiple_of(16)),
                    u16::try_from(pending.height.next_multiple_of(16)),
                ) else {
                    gfx.delete_surface(pending.surface_id);
                    if let Some(preview) = window.preview.take() {
                        gfx.delete_surface(preview.surface_id);
                    }
                    window.clear_surface_state();
                    continue;
                };
                let region = Avc420Region::full_frame(w, h, AVC420_QP);
                // Bundle initial opacity into frame 0 so a new ARgb surface appears atomically with rounded
                // corners and zero transparent blink (MS-RDPEGFX 3.3.5.1).
                let captured_alpha = (!window.avc_alpha_applied)
                    .then(|| window.stream.as_ref().and_then(|s| s.take_alpha()))
                    .flatten();
                let fallback_opaque = if captured_alpha.is_none()
                    && !window.avc_surface_visible
                    && let (Ok(vis_w), Ok(vis_h)) = (usize::try_from(pending.width), usize::try_from(pending.height))
                {
                    Some(vec![0xFF; vis_w.saturating_mul(vis_h)])
                } else {
                    None
                };
                let submit = match captured_alpha.as_deref().or(fallback_opaque.as_deref()) {
                    Some(alpha) => {
                        if let (Ok(right), Ok(bottom)) = (u16::try_from(pending.width), u16::try_from(pending.height)) {
                            let alpha_rect = ExclusiveRectangle {
                                left: 0,
                                top: 0,
                                right,
                                bottom,
                            };
                            gfx.try_send_avc420_frame_with_alpha(
                                pending.surface_id,
                                &pending.frame.annex_b,
                                &[region],
                                alpha,
                                alpha_rect,
                                0,
                            )
                        } else {
                            gfx.try_send_avc420_frame(pending.surface_id, &pending.frame.annex_b, &[region], 0)
                        }
                    }
                    None => gfx.try_send_avc420_frame(pending.surface_id, &pending.frame.annex_b, &[region], 0),
                };
                match submit {
                    Ok(_) => {
                        // Swap to the newly painted replacement surface in its own scaled-window frame
                        // so mstsc presents it immediately and resets any prior resize scale transform.
                        if let Some(preview) = window.preview.as_mut() {
                            preview.avc_ready = true;
                            window.finish_resize(&mut gfx, pending.surface_id, pending.width, pending.height);
                        }
                        if captured_alpha.is_some() {
                            window.avc_alpha_applied = true;
                            debug!(
                                window = window.native.id,
                                width = pending.width,
                                height = pending.height,
                                "Applied atomic initial opacity on ARgb AVC420 frame"
                            );
                        }
                        if captured_alpha.is_some() || fallback_opaque.is_some() {
                            window.avc_surface_visible = true;
                        }
                        window.streaming = true;
                        window.missing_image_deadline = None;
                        flushed_avc = true;
                    }
                    Err(ironrdp_egfx::server::FrameSubmissionError::Backpressured { .. }) => {
                        if let Some(alpha) = captured_alpha
                            && let Some(stream) = &window.stream
                        {
                            stream.restore_alpha(alpha);
                        }
                        window.pending_encoded = Some(pending);
                    }
                    Err(error) => {
                        debug!(?error, window = window.native.id, "AVC420 frame submission rejected");
                        gfx.delete_surface(pending.surface_id);
                        if let Some(preview) = window.preview.take() {
                            gfx.delete_surface(preview.surface_id);
                        }
                        window.clear_surface_state();
                    }
                }
            }
            // If the one-shot screenshot finished after frame 0, apply the real macOS corner opacity once.
            for &id in &window_ids {
                let Some(window) = self.windows.get_mut(&id) else {
                    continue;
                };
                if !window.streaming || window.avc_alpha_applied {
                    continue;
                }
                let Some((surface_id, width, height)) = window.surface else {
                    continue;
                };
                let Some(stream) = window
                    .stream
                    .as_ref()
                    .filter(|s| s.format() == CaptureFormat::Avc420 && s.has_alpha())
                else {
                    continue;
                };
                if gfx.should_backpressure() {
                    break;
                }
                let Some(alpha) = stream.take_alpha() else {
                    continue;
                };
                let (Ok(right), Ok(bottom)) = (u16::try_from(width), u16::try_from(height)) else {
                    continue;
                };
                let region = ExclusiveRectangle {
                    left: 0,
                    top: 0,
                    right,
                    bottom,
                };
                match gfx.try_send_alpha_region(surface_id, &alpha, region, 0) {
                    Ok(_) => {
                        window.avc_alpha_applied = true;
                        window.avc_surface_visible = true;
                        debug!(
                            window = window.native.id,
                            width, height, "Applied deferred one-shot window opacity to ARgb AVC420 surface"
                        );
                    }
                    Err(ironrdp_egfx::server::FrameSubmissionError::Backpressured { .. }) => {
                        stream.restore_alpha(alpha);
                        break;
                    }
                    Err(error) => {
                        debug!(?error, window = window.native.id, "AVC420 alpha submission rejected");
                        window.avc_alpha_applied = true;
                    }
                }
            }
            if gfx.has_pending_output() {
                let result = self.flush_gfx_output(gfx);
                if let Err(error) = result {
                    warn!(%error, "Could not submit AVC420 frame; disconnecting the client");
                    self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                    return;
                }
            }
        }

        // Kick off off-thread hardware VideoToolbox encodes for any AVC420 stream with a fresh CVPixelBuffer.
        if let Some(handle) = self.gfx.clone() {
            let epoch = self.gfx_handler.epoch();
            let mut gfx = handle.lock().expect("graphics pipeline lock poisoned");
            if gfx.supports_avc420() && gfx.max_frames_in_flight() > AVC420_MAX_FRAMES_IN_FLIGHT {
                gfx.set_max_frames_in_flight(AVC420_MAX_FRAMES_IN_FLIGHT);
            }
            if gfx.surface_ids().next().is_none() {
                for window in self.windows.values_mut() {
                    window.clear_surface_state();
                }
            }
            let mut encoding_count =
                u32::try_from(self.windows.values().filter(|w| w.encoding).count()).unwrap_or(u32::MAX);
            for &id in &window_ids {
                let Some(window) = self.windows.get_mut(&id) else {
                    continue;
                };
                if window.encoding
                    || window.pending_encoded.is_some()
                    || !window.needs_capture(&self.input, self.grab.as_ref())
                {
                    continue;
                }
                let Some(stream) = window
                    .stream
                    .as_ref()
                    .filter(|s| s.format() == CaptureFormat::Avc420 && s.has_video_frame())
                else {
                    continue;
                };
                if gfx.should_backpressure()
                    || gfx.frames_in_flight().saturating_add(encoding_count) >= gfx.max_frames_in_flight()
                {
                    break;
                }
                let Some(frame) = stream.take_video() else {
                    continue;
                };
                let (Ok(aligned_w), Ok(aligned_h)) =
                    (u16::try_from(frame.aligned_width), u16::try_from(frame.aligned_height))
                else {
                    continue;
                };
                let surface_id = match window.surface {
                    Some((sid, w, h)) if (w, h) == (frame.width, frame.height) => sid,
                    previous => {
                        if let Some((sid, _, _)) = previous {
                            gfx.delete_surface(sid);
                        }
                        let Some(sid) = gfx.create_surface_with_format(aligned_w, aligned_h, PixelFormat::ARgb) else {
                            continue;
                        };
                        if let Some(preview) = window.preview.as_mut() {
                            preview.avc_ready = false;
                        } else {
                            gfx.map_surface_to_window(sid, u64::from(window.rail_id), frame.width, frame.height);
                        }
                        window.surface = Some((sid, frame.width, frame.height));
                        window.reset_avc_encoder();
                        window.avc_alpha_applied = false;
                        window.avc_surface_visible = false;
                        sid
                    }
                };
                let encoder = Arc::clone(window.avc_encoder.get_or_insert_with(|| Arc::new(Mutex::new(None))));
                let avc_generation = window.avc_generation;
                window.encoding = true;
                encoding_count = encoding_count.saturating_add(1);
                let tx = self.tx.clone();
                let generation = self.generation;
                tokio::task::spawn_blocking(move || {
                    let start = Instant::now();
                    let result = objc2::rc::autoreleasepool(|_| {
                        let mut guard = encoder
                            .lock()
                            .map_err(|_| anyhow::anyhow!("VideoToolbox encoder lock poisoned"))?;
                        let needs_init = guard
                            .as_ref()
                            .is_none_or(|enc| enc.dimensions() != (frame.aligned_width, frame.aligned_height));
                        if needs_init {
                            *guard = Some(VideoEncoder::new(frame.aligned_width, frame.aligned_height)?);
                        }
                        guard
                            .as_mut()
                            .expect("encoder initialized above")
                            .encode(frame.buffer.as_pixel_buffer())
                    });
                    let _ = tx.blocking_send(ControllerEvent::EncodedVideo {
                        generation,
                        avc_generation,
                        window_id: id,
                        surface_id,
                        epoch,
                        width: frame.width,
                        height: frame.height,
                        result,
                        elapsed: start.elapsed(),
                    });
                });
            }
        }

        // Still service non-AVC windows (BGRA streams, test pattern, system menu) when transport is idle.
        let has_bgra_work = self.windows.values().any(|w| {
            w.needs_capture(&self.input, self.grab.as_ref())
                && w.stream.as_ref().is_none_or(|s| s.format() == CaptureFormat::Bgra)
                && (w.pending_frame.is_some()
                    || w.stream.as_ref().is_some_and(|s| s.has_new_frame(|_| false))
                    || !w.streaming)
        }) || self.system_menu.is_some()
            || self.menu_bar.as_ref().is_some_and(|m| m.dirty)
            || self.test_pattern.as_ref().is_some_and(|p| !p.minimized());
        if has_bgra_work && self.pending_graphics.is_none() && self.frame_ack_deadline.is_none() {
            self.update_pixels();
        }
        if flushed_avc {
            self.flush_restore_scroll();
        }
    }

    #[expect(clippy::too_many_arguments, reason = "mirrors ControllerEvent::EncodedVideo fields")]
    fn on_encoded_video(
        &mut self,
        generation: u64,
        avc_generation: u64,
        window_id: u32,
        surface_id: u16,
        epoch: u64,
        width: u32,
        height: u32,
        result: anyhow::Result<EncodedFrame>,
        elapsed: Duration,
    ) {
        if let Some(window) = self.windows.get_mut(&window_id) {
            window.encoding = false;
        }
        if generation != self.generation || epoch != self.gfx_handler.epoch() {
            return;
        }
        let frame = match result {
            Ok(frame) => frame,
            Err(error) => {
                warn!(window_id, %error, "Hardware H.264 encode failed; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
                return;
            }
        };
        trace!(
            window_id,
            key = frame.is_key_frame,
            bytes = frame.annex_b.len(),
            ms = elapsed.as_millis(),
            "Encoded AVC420 frame"
        );
        if let Some(window) = self.windows.get_mut(&window_id)
            && window.avc_generation == avc_generation
            && window.surface == Some((surface_id, width, height))
        {
            window.pending_encoded = Some(PendingEncoded {
                surface_id,
                epoch,
                width,
                height,
                frame,
            });
        }
        self.pump_video();
    }

    fn flush_restore_scroll(&mut self) {
        if let Some(restore) = self.restore_scroll.take() {
            let Some(window) = self.rail_window(restore.window) else {
                return;
            };
            if Instant::now() >= restore.deadline
                || self.active_window != restore.window
                || self.local_focus
                || window.cloaked()
                || window.displayed != restore.bounds
                || window.announced == Some(ShowState::Minimized)
            {
                trace!(
                    window = restore.window,
                    "Discarding expired or displaced restore target"
                );
                return;
            }
            if !window.streaming {
                self.restore_scroll = Some(restore);
            } else if let Some((event, received)) = restore.wheel {
                let (x, y) = self.layout.point(self.client_pointer);
                if self.window_at(x, y).is_some_and(|w| w.rail_id == restore.window) {
                    self.on_mouse(event, received);
                    self.scroll_until = Instant::now() + 3 * POLL_INTERVAL;
                }
            }
        }
    }

    fn update_pixels(&mut self) {
        let captures: anyhow::Result<Vec<_>> = self
            .windows
            .values_mut()
            .filter(|w| w.needs_capture(&self.input, self.grab.as_ref()))
            .filter_map(|w| {
                let frame = w
                    .stream
                    .as_ref()
                    .and_then(|stream| stream.take())
                    .or_else(|| w.pending_frame.take())?;
                Some(Ok(frame))
            })
            .collect();
        let captures = captures.and_then(|mut frames| {
            if let Some(menu) = &mut self.menu_bar
                && let Some(window) = self.windows.get_mut(&menu_bar::WINDOW_ID)
                && let Some(frame) = menu.capture(window)?
            {
                frames.push(frame);
            }
            if let Some(menu) = &mut self.system_menu
                && let Some(window) = self.windows.get_mut(&system_menu::WINDOW_ID)
                && let Some(frame) = menu.capture(window)?
            {
                frames.push(frame);
            }
            Ok(frames)
        });
        self.finish_capture(Instant::now(), captures);
    }

    fn finish_capture(&mut self, now: Instant, result: anyhow::Result<Vec<Capture>>) {
        if current_generation() != self.generation {
            self.reset_connection();
            return;
        }
        if !self.check_console() {
            return;
        }
        let mut captures = match result {
            Ok(captures) => captures,
            Err(error) => {
                warn!(%error, "Window capture failed; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
                return;
            }
        };
        // A sheet can disappear between discovery and capture without taking down the session.
        for (&id, window) in &mut self.windows {
            if captures.iter().any(|capture| capture.id == id) {
                window.streaming = true;
                window.pending_frame = None;
            }
            if !window.needs_capture(&self.input, self.grab.as_ref()) || window.streaming {
                window.missing_image_deadline = None;
            } else if *window
                .missing_image_deadline
                .get_or_insert(now + native::CAPTURE_TIMEOUT)
                <= now
            {
                warn!(
                    id,
                    "No complete window frame before capture deadline; disconnecting the client"
                );
                self.disconnect(ProtocolIndependentCode::RpcInitiatedDisconnect);
                return;
            }
        }
        if !self.graphics_writable(now) {
            return;
        }
        if let Some(pattern) = &self.test_pattern
            && !pattern.minimized()
            && self.windows.get(&test_pattern::WINDOW_ID).is_some_and(|w| !w.cloaked())
        {
            captures.insert(0, pattern.render());
        }
        // Resume at the first deferred window regardless of callback order.
        if let Some(next) = self.next_capture.take() {
            captures.sort_unstable_by_key(|capture| capture.id.wrapping_sub(next));
        }
        let start = Instant::now();
        if let Err(error) = self.send_graphics(captures) {
            warn!(%error, "Could not submit window pixels; disconnecting the client");
            self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
            return;
        }
        if start.elapsed().as_millis() >= 3 {
            trace!(ms = start.elapsed().as_millis(), "Encoded graphics");
        }
        self.flush_restore_scroll();
    }

    fn graphics_writable(&mut self, now: Instant) -> bool {
        if let Some(pending) = &mut self.pending_graphics {
            match pending.written.try_recv() {
                Ok(()) => {}
                Err(oneshot::error::TryRecvError::Closed) if pending.epoch != self.gfx_handler.epoch() => {}
                Err(oneshot::error::TryRecvError::Empty) if now < pending.deadline => return false,
                Err(error) => {
                    warn!(%error, "Graphics write failed or timed out; disconnecting the client");
                    self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                    return false;
                }
            }
            self.pending_graphics = None;
        }
        // A full frame window blocks pixels, not surface deletions or RAIL orders.
        // Explicit acknowledgement suspension disables EGFX backpressure.
        if self.gfx.as_ref().is_some_and(|gfx| {
            gfx.lock()
                .expect("graphics pipeline lock poisoned")
                .should_backpressure()
        }) {
            if *self.frame_ack_deadline.get_or_insert(now + WRITE_TIMEOUT) <= now {
                warn!("Frame acknowledgements stalled; disconnecting the client");
                self.disconnect(ProtocolIndependentCode::ServerDeniedConnection);
                return false;
            }
        } else {
            self.frame_ack_deadline = None;
        }
        self.graphics_permit.available_permits() != 0
    }

    async fn flush_pending_graphics(&mut self, deadline: Instant) -> anyhow::Result<()> {
        if let Some(pending) = self.pending_graphics.take() {
            let wait_until = deadline.min(pending.deadline);
            match tokio::time::timeout_at(wait_until, pending.written).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) if pending.epoch != self.gfx_handler.epoch() => {}
                Ok(Err(_)) => anyhow::bail!("pending graphics write failed"),
                Err(_) => anyhow::bail!("timed out waiting for pending graphics write"),
            }
        }
        // Wait for the transport task to release the single write permit after signaling completion.
        match tokio::time::timeout_at(deadline, self.graphics_permit.acquire()).await {
            Ok(Ok(permit)) => drop(permit),
            Ok(Err(_)) => anyhow::bail!("graphics write semaphore closed"),
            Err(_) => anyhow::bail!("timed out waiting for graphics write permit"),
        }
        if current_generation() != self.generation {
            self.reset_connection();
            return Ok(());
        }
        self.send_graphics(Vec::new())
    }

    fn send_graphics(&mut self, captures: Vec<Capture>) -> anyhow::Result<()> {
        let Some(handle) = self.gfx.clone() else { return Ok(()) };
        let mut gfx = handle.lock().expect("graphics pipeline lock poisoned");
        // CapsAdvertise clears every surface and restarts numbering (MS-RDPEGFX 3.2.5.18).
        // Invalidate all mappings under the pipeline lock before any surface number can be reused.
        if gfx.surface_ids().next().is_none() {
            for window in self.windows.values_mut() {
                window.clear_surface_state();
            }
        }
        let mut remaining = MAX_STRIPS_PER_BATCH;
        for capture in captures {
            if remaining == 0 || gfx.should_backpressure() {
                self.next_capture.get_or_insert(capture.id);
                if let Some(window) = self.windows.get_mut(&capture.id) {
                    window.pending_frame = Some(capture);
                }
                continue;
            }
            if let Some(window) = self.windows.get_mut(&capture.id) {
                Self::present(&mut gfx, window, &capture, &mut remaining);
                if window.preview.is_some() || window.sent != capture.bgra || !window.valid.iter().all(|v| *v) {
                    window.pending_frame = Some(capture);
                }
            }
        }
        if !gfx.has_pending_output() {
            return Ok(());
        }
        self.flush_gfx_output(gfx)
    }

    fn flush_gfx_output(&mut self, gfx: std::sync::MutexGuard<'_, GraphicsPipelineServer>) -> anyhow::Result<()> {
        let permit = Arc::clone(&self.graphics_permit).try_acquire_owned()?;
        let _ = gfx.channel_id().context("graphics channel closed")?;
        let handler = self.gfx_handler.clone();
        let epoch = handler.epoch();
        drop(gfx);
        let generation = self.generation;
        let (completion, written) = oneshot::channel();
        self.events
            .as_ref()
            .context("server event loop unavailable")?
            .send(ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion {
                completion,
                permit,
                is_current: Box::new(move || current_generation() == generation && handler.epoch() == epoch),
            }))
            .map_err(|_| anyhow::anyhow!("server event loop stopped"))?;
        self.pending_graphics = Some(GraphicsWrite {
            epoch,
            deadline: Instant::now() + WRITE_TIMEOUT,
            written,
        });
        Ok(())
    }

    fn present(gfx: &mut GraphicsPipelineServer, window: &mut RemoteWindow, capture: &Capture, remaining: &mut u32) {
        let (Ok(width), Ok(height)) = (u16::try_from(capture.width), u16::try_from(capture.height)) else {
            return;
        };

        let surface = match window.surface {
            Some((surface, w, h)) if (w, h) == (capture.width, capture.height) => surface,
            previous => {
                if let Some((surface, _, _)) = previous {
                    gfx.delete_surface(surface);
                }
                let Some(surface) = gfx.create_surface_with_format(width, height, PixelFormat::ARgb) else {
                    return;
                };
                if window.preview.is_none() {
                    gfx.map_surface_to_window(surface, u64::from(window.rail_id), capture.width, capture.height);
                }
                window.surface = Some((surface, capture.width, capture.height));
                window.valid.clear();
                surface
            }
        };

        let w = usize::from(width);
        let row = w * 4;
        let rows_per_strip = (MAX_REGION_BYTES / row).max(1);
        let height_rows = usize::from(height);
        let strips = height_rows.div_ceil(rows_per_strip);
        if window.sent.len() != capture.bgra.len() || window.valid.len() != strips {
            window.sent = vec![0; capture.bgra.len()];
            window.valid = vec![false; strips];
            window.next_strip = 0;
        }
        let slots = match gfx.max_frames_in_flight() {
            0 => *remaining,
            limit => (*remaining).min(limit.saturating_sub(gfx.frames_in_flight())),
        };
        let mut slots = usize::try_from(slots).expect("bounded frame count");
        let diff = |sent: &[u8], pixels: &[u8]| {
            let h = pixels.len() / row;
            find_different_rects_sub::<4>(sent, row, w, h, pixels, row, w, h, 0, 0)
        };
        let budget = usize::try_from(*remaining).expect("bounded strip count") * MAX_REGION_BYTES;
        let mut packed = Vec::new();
        let mut submit = |gfx: &mut GraphicsPipelineServer, rect: Rect| {
            let data = packed_region(&capture.bgra, row, &rect, &mut packed);
            if let Err(error) = gfx.try_send_bgra_region(surface, data, region(&rect), 0) {
                debug!(?error, "Window update deferred");
                return false;
            }
            *remaining -= 1;
            trace!(window = capture.id, bytes = data.len(), "Sent window region");
            true
        };
        let complete = window.valid.iter().all(|&valid| valid);
        if MIN_PLANAR_BYTES < capture.bgra.len()
            && (!window.valid.contains(&true) || (complete && window.preview.is_none()))
        {
            if complete && window.sent == capture.bgra {
                return;
            }
            let rects = if complete {
                diff(&window.sent, &capture.bgra)
            } else {
                vec![Rect::new(0, 0, w, height_rows)]
            };
            let sent = complete.then_some(window.sent.as_slice());
            if let Some(paint) = planar_repaint(&rects, row, sent, &capture.bgra, budget) {
                if let Err(error) = gfx.try_send_planar_update(surface, paint.copy, paint.regions, 0) {
                    debug!(?error, "Window update deferred");
                    return;
                }
                *remaining -= u32::try_from(paint.bytes.div_ceil(MAX_REGION_BYTES)).expect("bounded strip count");
                window.sent.copy_from_slice(&capture.bgra);
                window.valid.fill(true);
                window.finish_resize(gfx, surface, capture.width, capture.height);
                return;
            }
            // A narrow scrolling column can span dozens of full-width strips.
            // Split it by its own width only when the entire repaint fits in one batch.
            let chunk_rows = |rect: &Rect| (MAX_REGION_BYTES / (rect.width * 4)).max(1);
            let frames: usize = rects.iter().map(|rect| rect.height.div_ceil(chunk_rows(rect))).sum();
            if frames < strips && frames <= slots {
                for rect in rects {
                    let rows = chunk_rows(&rect);
                    for offset in (0..rect.height).step_by(rows) {
                        let part = Rect::new(rect.x, rect.y + offset, rect.width, rows.min(rect.height - offset));
                        if !submit(gfx, part) {
                            window.valid.fill(false);
                            return;
                        }
                    }
                }
                window.sent.copy_from_slice(&capture.bgra);
                return;
            }
        }
        // Continually changing upper rows must not starve the rest of a large window.
        let start = window.next_strip;
        for strip in (start..strips).chain(0..start) {
            if window.preview.is_some() && window.valid[strip] {
                break;
            }
            let row_start = strip * rows_per_strip;
            let row_end = (row_start + rows_per_strip).min(height_rows);
            let range = row_start * row..row_end * row;
            let pixels = &capture.bgra[range.clone()];
            let sent = &mut window.sent[range];
            if window.valid[strip] && sent == pixels {
                continue;
            }
            if slots == 0 || gfx.should_backpressure() {
                break;
            }
            let rects = if window.valid[strip] {
                diff(sent, pixels)
            } else {
                Vec::new()
            };
            // Send a strip in one frame if its individual edits would exhaust the acknowledgement window.
            // Otherwise a busy left edge could indefinitely starve updates on the right.
            let whole = [Rect::new(0, 0, w, row_end - row_start)];
            let rects = if rects.is_empty() || slots < rects.len() {
                &whole[..]
            } else {
                &rects
            };
            for rect in rects {
                if !submit(gfx, rect.clone().add_xy(0, row_start)) {
                    window.valid[strip] = false;
                    return;
                }
                slots -= 1;
            }
            sent.copy_from_slice(pixels);
            window.valid[strip] = true;
            window.next_strip = (strip + 1) % strips;
        }

        // The replacement fills top to bottom, so its last strip completes the image.
        if window.valid[strips - 1] {
            window.finish_resize(gfx, surface, capture.width, capture.height);
        }
    }
}

fn region(rect: &Rect) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left: u16::try_from(rect.x).expect("tile inside window"),
        top: u16::try_from(rect.y).expect("tile inside window"),
        right: u16::try_from(rect.x + rect.width).expect("tile inside window"),
        bottom: u16::try_from(rect.y + rect.height).expect("tile inside window"),
    }
}

fn packed_region<'a>(pixels: &'a [u8], stride: usize, rect: &Rect, packed: &'a mut Vec<u8>) -> &'a [u8] {
    let rows = &pixels[rect.y * stride..(rect.y + rect.height) * stride];
    let width = rect.width * 4;
    if width == stride {
        return rows;
    }
    packed.clear();
    packed.reserve_exact(width * rect.height);
    for line in rows.chunks_exact(stride) {
        packed.extend_from_slice(&line[rect.x * 4..][..width]);
    }
    packed
}

struct PlanarRepaint {
    copy: Option<(ExclusiveRectangle, Point)>,
    regions: Vec<PlanarRegion>,
    bytes: usize,
}

fn planar_repaint(
    rects: &[Rect],
    stride: usize,
    sent: Option<&[u8]>,
    pixels: &[u8],
    budget: usize,
) -> Option<PlanarRepaint> {
    // Group nearby changes under one frame acknowledgement, but don't encode a large unchanged gap.
    let left = rects.iter().map(|r| r.x).min()?;
    let top = rects.iter().map(|r| r.y).min()?;
    let width = rects.iter().map(|r| r.x + r.width).max()? - left;
    let height = rects.iter().map(|r| r.y + r.height).max()? - top;
    let changed = rects.iter().map(|r| r.width * r.height).sum::<usize>();
    if MAX_PLANAR_PIXELS < changed {
        return None;
    }
    let budget = budget.min(changed * 4);
    if changed * 2 < width * height || MAX_PLANAR_PIXELS < width * height {
        return planar_regions(rects, stride, sent, pixels, budget);
    }
    let rect = Rect::new(left, top, width, height);
    if let Some(sent) = sent
        && MAX_REGION_BYTES < changed * 4
        && pixels.len() / 4 <= MAX_PLANAR_PIXELS
        && let Some(paint) = scroll_repaint(&rect, stride, sent, pixels, changed, budget)
    {
        return Some(paint);
    }
    planar_regions(&[rect], stride, sent, pixels, budget)
}

fn planar_regions(
    rects: &[Rect],
    stride: usize,
    sent: Option<&[u8]>,
    pixels: &[u8],
    budget: usize,
) -> Option<PlanarRepaint> {
    if 64 < rects.len() {
        return None;
    }
    let encode = |parts: &[Rect]| {
        let mut regions = Vec::with_capacity(parts.len());
        let mut bytes = 0;
        for rect in parts {
            let (tile, size) = planar_tile(rect, stride, sent, pixels, budget.checked_sub(bytes)?)?;
            bytes += size;
            regions.push(tile);
        }
        Some(PlanarRepaint {
            copy: None,
            regions,
            bytes,
        })
    };
    // Share a large repaint with one worker, but keep both halves in a single acknowledged frame.
    let area = rects.iter().map(|r| r.width * r.height).sum::<usize>();
    if area < 1024 * 1024 {
        return encode(rects);
    }
    let halves;
    let (first, second) = if let [rect] = rects {
        let mid = rect.height / 2;
        halves = [
            Rect::new(rect.x, rect.y, rect.width, mid),
            Rect::new(rect.x, rect.y + mid, rect.width, rect.height - mid),
        ];
        halves.split_at(1)
    } else {
        let (split, _) = rects
            .iter()
            .scan(0, |total, rect| {
                *total += rect.width * rect.height;
                Some(*total)
            })
            .enumerate()
            .take(rects.len() - 1)
            .min_by_key(|&(_, total)| total.abs_diff(area / 2))?;
        rects.split_at(split + 1)
    };
    std::thread::scope(|scope| {
        let worker = match std::thread::Builder::new().spawn_scoped(scope, || encode(first)) {
            Ok(worker) => worker,
            Err(error) => {
                warn!(%error, "Cannot start Planar worker; encoding inline");
                return encode(rects);
            }
        };
        let bottom = encode(second);
        let mut paint = worker.join().expect("Planar encoder panicked")?;
        let bottom = bottom?;
        paint.bytes += bottom.bytes;
        if budget < paint.bytes {
            return None;
        }
        paint.regions.extend(bottom.regions);
        Some(paint)
    })
}

fn scroll_repaint(
    rect: &Rect,
    stride: usize,
    sent: &[u8],
    pixels: &[u8],
    changed: usize,
    budget: usize,
) -> Option<PlanarRepaint> {
    let Rect { x, y, width, height } = *rect;
    if width < 64 || height < 64 {
        return None;
    }
    // Only unique runs vote for a displacement, so flat backgrounds cannot dominate the result.
    let mut votes = vec![0usize; height * 2];
    let mut rows = HashMap::with_capacity(height);
    for column in 1..=8 {
        rows.clear();
        let start = y * stride + (x + column * width / 9) * 4;
        for i in 0..height {
            let at = start + i * stride;
            rows.entry(&sent[at..at + 16])
                .and_modify(|v| *v = None)
                .or_insert(Some(i));
        }
        for i in 0..height {
            let at = start + i * stride;
            if let Some(&Some(old)) = rows.get(&pixels[at..at + 16])
                && old != i
            {
                votes[height + old - i] += 1;
            }
        }
    }
    let (index, &count) = votes.iter().enumerate().max_by_key(|(_, count)| *count)?;
    let distance = index.abs_diff(height);
    trace!(count, distance, width, height, "Scroll candidate");
    if count < 16 || height <= 2 * distance {
        return None;
    }
    let src = y + index.saturating_sub(height);
    let dst = y + height.saturating_sub(index);
    // A single coincidental match in a fixed toolbar or sidebar can make the copy more expensive than a repaint.
    // Score each band by the runs the copy fixes minus those it would damage.
    let mut columns = vec![0i32; width.div_ceil(16)];
    let mut bands = vec![0i32; (height - distance).div_ceil(8)];
    for (i, band) in (0..height - distance).step_by(8).zip(&mut bands) {
        for (col, column) in (x..x + width).step_by(16).zip(&mut columns) {
            let end = (col + 16).min(x + width);
            let span = |row| row * stride + col * 4..row * stride + end * 4;
            let new = &pixels[span(dst + i)];
            let gain = i32::from(new == &sent[span(src + i)]) - i32::from(new == &sent[span(dst + i)]);
            *band += gain;
            *column += gain;
        }
    }
    let best_span = |scores: &[i32]| {
        let (mut start, mut score, mut best, mut span) = (0, 0, 0, None);
        for (i, gain) in scores.iter().enumerate() {
            score += gain;
            if best < score {
                best = score;
                span = Some((start, i + 1));
            } else if score <= 0 {
                start = i + 1;
                score = 0;
            }
        }
        span
    };
    let (left, right) = best_span(&columns)?;
    let (top, bottom) = best_span(&bands)?;
    let (x, width) = (x + left * 16, (right * 16).min(width) - left * 16);
    let overlap = (bottom * 8).min(height - distance) - top * 8;
    let (src, dst) = (src + top * 8, dst + top * 8);
    // Verify every pixel against the predicted client image, including fixed headers, overlays and opacity.
    let mut predicted = sent.to_vec();
    for i in 0..overlap {
        let read = (src + i) * stride + x * 4;
        let write = (dst + i) * stride + x * 4;
        predicted[write..write + width * 4].copy_from_slice(&sent[read..read + width * 4]);
    }
    let w = stride / 4;
    let h = pixels.len() / stride;
    let repairs = find_different_rects_sub::<4>(&predicted, stride, w, h, pixels, stride, w, h, 0, 0);
    let area = repairs.iter().map(|r| r.width * r.height).sum::<usize>();
    trace!(area, changed, ?repairs, "Scroll repairs");
    if changed * 2 < area * 3 {
        return None;
    }
    let source = region(&Rect::new(x, src, width, overlap));
    let destination = Point {
        x: source.left,
        y: u16::try_from(dst).expect("inside window"),
    };
    let copy_bytes = 8 /* Header */ + 4 /* Surface IDs */ + 8 /* RectSrc */ + 2 /* DestPtsCount */ + 4 /* DestPt */;
    let mut paint = planar_regions(
        &repairs,
        stride,
        Some(&predicted),
        pixels,
        budget.checked_sub(copy_bytes)?,
    )?;
    paint.copy = Some((source, destination));
    paint.bytes += copy_bytes;
    trace!(distance, changed, area, bytes = paint.bytes, "Sending scroll copy");
    Some(paint)
}

fn planar_tile(
    rect: &Rect,
    stride: usize,
    sent: Option<&[u8]>,
    pixels: &[u8],
    budget: usize,
) -> Option<(PlanarRegion, usize)> {
    let Rect { width, height, .. } = *rect;
    // The encoder scans the same pixels three times, once per color plane.
    let mut packed = Vec::new();
    let source = packed_region(pixels, stride, rect, &mut packed);
    // Planar preserves window opacity, so only a first paint or an opacity change needs the Alpha codec.
    let needs_alpha = sent.is_none_or(|sent| {
        source.chunks_exact(width * 4).enumerate().any(|(y, row)| {
            let start = (rect.y + y) * stride + rect.x * 4;
            let previous = &sent[start..start + row.len()];
            previous
                .chunks_exact(4)
                .zip(row.chunks_exact(4))
                .fold(0u8, |diff, (old, new)| diff | (old[3] ^ new[3]))
                != 0
        })
    });
    // Raw opacity alone can exceed the write budget even when it encodes as a single run.
    let alpha: Option<Vec<_>> = needs_alpha.then(|| source.chunks_exact(4).map(|p| p[3]).collect());
    let alpha_bytes = alpha
        .as_ref()
        .map_or(0, |values| ironrdp_graphics::alpha::encode(values).len());
    let capacity = budget.min(width * height * 4).checked_sub(alpha_bytes)?;
    if capacity == 0 {
        return None;
    }
    let mut color = vec![0; capacity];
    let mut encoder = BitmapStreamEncoder::new(width, height);
    match encoder.encode_bitmap::<BgrAChannels>(source, &mut color, true) {
        Ok(len) => {
            color.truncate(len);
            let tile = PlanarRegion {
                destination: region(rect),
                bitmap_data: color,
                alpha,
            };
            Some((tile, len + alpha_bytes))
        }
        Err(BitmapEncodeError::Rle(RleEncodeError::BufferTooSmall)) => None,
        Err(error) => {
            warn!(%error, "Cannot encode Planar repaint; using uncompressed pixels");
            None
        }
    }
}

fn clamp_point(point: i32) -> u16 {
    u16::try_from(point.max(0)).unwrap_or(u16::MAX)
}

fn window_order_batches(orders: Vec<WindowingOrder>) -> Vec<Vec<WindowingOrder>> {
    // Fit one Fast-Path update even when the client cannot reassemble fragments.
    const BUDGET: usize = 16_374 /* MAX_FASTPATH_UPDATE_SIZE */ - 2 /* numberOrders */;
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut bytes = 0;
    for order in orders {
        let size = order.size();
        if BUDGET < bytes + size && !batch.is_empty() {
            batches.push(core::mem::take(&mut batch));
            bytes = 0;
        }
        batch.push(order);
        bytes += size;
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

fn window_state_order(window: &RemoteWindow, is_new: bool, properties_changed: bool) -> WindowingOrder {
    let native = &window.native;
    let bounds = window.displayed;
    let offset = WindowPoint {
        x: bounds.x,
        y: bounds.y,
    };
    let size = WindowSize {
        width: bounds.width,
        height: bounds.height,
    };
    let rect = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: u16::try_from(bounds.width).unwrap_or(u16::MAX),
        bottom: u16::try_from(bounds.height).unwrap_or(u16::MAX),
    };
    let popup = native.is_popup();
    let margins = window
        .resize_margin
        .map(|size| ResizeMargins { start: size, end: size });
    // TitleInfo allows 520 bytes of UTF-16; keep the full native title for Accessibility matching.
    let title = properties_changed.then(|| {
        let mut units = 0;
        native
            .title
            .as_deref()
            .unwrap_or_default()
            .chars()
            .take_while(|ch| {
                units += ch.len_utf16();
                units <= 260
            })
            .collect()
    });
    WindowingOrder::Window(WindowOrder {
        window_id: window.rail_id,
        is_new,
        body: WindowOrderBody::State(Box::new(WindowState {
            owner_window_id: properties_changed.then_some(window.owner.unwrap_or(0)),
            style: properties_changed.then_some(WindowStyle {
                style: if popup { STYLE_POPUP } else { STYLE_DOCUMENT },
                extended_style: if popup { EX_STYLE_POPUP } else { 0 },
            }),
            show_state: window.announced.filter(|_| properties_changed),
            title,
            client_offset: Some(offset),
            client_area_size: Some(size),
            resize_margin_x: margins,
            resize_margin_y: margins,
            window_offset: Some(offset),
            client_delta: Some(WindowPoint { x: 0, y: 0 }),
            window_size: Some(size),
            window_rects: Some(vec![rect.clone()]),
            visible_offset: Some(offset),
            visibility_rects: Some(vec![rect]),
            ..WindowState::default()
        })),
    })
}

fn topmost_first_window_ids(current: &[NativeWindow]) -> Vec<u32> {
    let mut windows: Vec<_> = current.iter().collect();
    windows.sort_by_key(|window| Reverse(window.layer));
    windows.into_iter().map(|window| window.id).collect()
}

fn mouse_button_release_events(pressed_buttons: u8, pointer: (u16, u16)) -> Vec<InputEvent> {
    let (x, y) = (f64::from(pointer.0), f64::from(pointer.1));
    [Button::Left, Button::Right, Button::Middle]
        .into_iter()
        .filter_map(|button| {
            (pressed_buttons & button.bit() != 0).then_some(InputEvent::Button {
                x,
                y,
                button,
                pressed: false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_dvc::pdu::{DrdynvcDataPdu, DrdynvcServerPdu};
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::pdu::{CapabilitiesV107Flags, CapabilitySet};

    use super::*;
    use crate::native::menu::MenuItem;

    pub(super) fn controller() -> Controller {
        let config = Config {
            bind: ([127, 0, 0, 1], 0).into(),
            cert: Default::default(),
            key: Default::default(),
            username: String::new(),
            password: String::new(),
            desktop: None,
            publish_running: false,
            windows_shortcuts: false,
            client_keyboard_layout: false,
            menu_bar: false,
            clipboard_text: false,
            clipboard_rich: false,
            clipboard_files: false,
            publications: BTreeMap::new(),
        };
        Controller::new(Arc::new(config), mpsc::channel(1).0, || true)
    }

    // oracle: mutant queued wheel events trigger redundant hit tests or cross a reversal or pointer move.
    #[tokio::test]
    async fn wheel_bursts_preserve_distance_direction_and_target() {
        let (tx, mut rx) = mpsc::channel(8);
        for event in [
            MouseEvent::VerticalScroll { value: 120 },
            MouseEvent::VerticalScroll { value: 120 },
            MouseEvent::VerticalScroll { value: -120 },
            MouseEvent::Move { x: 3, y: 4 },
            MouseEvent::VerticalScroll { value: -120 },
            MouseEvent::HorizontalScroll { value: -60 },
        ] {
            tx.try_send(ControllerEvent::Mouse(event, Instant::now())).unwrap();
        }
        drop(tx);
        let mut pending = None;
        let mut input = InputState::default();
        let mut received = Vec::new();
        while let Some(ControllerEvent::Mouse(event, _)) = next_event(&mut rx, &mut pending, false).await {
            if let Some(InputEvent::Scroll {
                pointer,
                vertical,
                horizontal,
            }) = input.mouse(event)
            {
                received.push((pointer, vertical, horizontal));
            }
        }
        assert_eq!(
            received,
            [((0, 0), 240, 0), ((0, 0), -120, 0), ((3, 4), -120, 0), ((3, 4), 0, -60)]
        );
    }

    // oracle: reference mstsc forwarded queued positions past the end of a one-second Preview drag.
    #[tokio::test]
    async fn local_drag_uses_the_latest_position_without_crossing_mouse_up() {
        let (tx, mut rx) = mpsc::channel(5);
        let release = MouseEvent::Button {
            button: MouseButton::Left,
            pressed: false,
            x: 130,
            y: 60,
        };
        for event in [
            MouseEvent::Move { x: 10, y: 5 },
            MouseEvent::Move { x: 45, y: 20 },
            MouseEvent::Move { x: 120, y: 55 },
            release,
            MouseEvent::Move { x: 200, y: 70 },
        ] {
            tx.try_send(ControllerEvent::Mouse(event, Instant::now())).unwrap();
        }
        drop(tx);
        let mut pending = None;
        assert!(matches!(
            next_event(&mut rx, &mut pending, true).await,
            Some(ControllerEvent::Mouse(MouseEvent::Move { x: 120, y: 55 }, _))
        ));
        assert!(matches!(
            next_event(&mut rx, &mut pending, true).await,
            Some(ControllerEvent::Mouse(MouseEvent::Button { pressed: false, .. }, _))
        ));
        assert!(matches!(
            next_event(&mut rx, &mut pending, false).await,
            Some(ControllerEvent::Mouse(MouseEvent::Move { x: 200, y: 70 }, _))
        ));
    }

    // oracle: mutant a reconnect inherits a previous client's layout or loses early Caps Lock synchronization
    #[tokio::test]
    async fn keyboard_layout_and_caps_lock_belong_to_one_connection() {
        let mut controller = controller();
        Arc::get_mut(&mut controller.config).unwrap().client_keyboard_layout = true;
        let layout = || ControllerEvent::Client {
            generation: 1,
            klid: 0x0407,
            layout: Ok(Layout::single(1440, 900, Scale::ONE)),
        };
        controller.handle(layout()).await;
        controller
            .handle(ControllerEvent::Keyboard(KeyboardEvent::Synchronize(
                SynchronizeFlags::CAPS_LOCK,
            )))
            .await;
        let y = InputEvent::Key {
            keycode: 0x10,
            pressed: true,
        };
        let keys = &controller.input.pressed_keys;
        let german = controller.keyboard_layout.as_mut().unwrap();
        assert_eq!(german.translate(keys, 42, y).as_deref(), Some("Z"));
        // oracle: spec MS-RDPERP §2.2.2.10.1 Language Profile Information PDU
        let mut profile = ironrdp_rail::LanguageImeInfoPdu {
            profile_type: ironrdp_rail::LanguageProfileType::KeyboardLayout,
            language_id: 0x0409,
            language_profile_clsid: ironrdp_rail::RailGuid::NULL,
            profile_guid: ironrdp_rail::RailGuid::NULL,
            keyboard_layout: 0x0409,
        };
        controller.on_rail(RailPdu::LanguageImeInfo(profile)).await;
        let unchanged = controller.keyboard_layout.as_mut().unwrap();
        assert_eq!(
            unchanged.translate(&controller.input.pressed_keys, 42, y).as_deref(),
            Some("Z")
        );
        controller
            .handle(ControllerEvent::Capabilities {
                generation: 1,
                rail: RailSupportLevel::LANGUAGE_IME_SYNC_SUPPORTED,
            })
            .await;
        controller.on_rail(RailPdu::LanguageImeInfo(profile)).await;
        let us = controller.keyboard_layout.as_mut().unwrap();
        assert_eq!(
            us.translate(&controller.input.pressed_keys, 42, y).as_deref(),
            Some("Y")
        );
        profile.profile_type = ironrdp_rail::LanguageProfileType::InputProcessor;
        controller.on_rail(RailPdu::LanguageImeInfo(profile)).await;
        assert!(controller.keyboard_layout.is_none());
        controller.handle(layout()).await;
        assert!(controller.keyboard_layout.is_some());
        controller.adopt(2);
        controller.handle(layout()).await;
        assert!(controller.keyboard_layout.is_none());
        assert!(!controller.input.pressed_keys.caps_lock);
    }

    // oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 Fast-Path Keyboard Event (Pause sequence)
    #[test]
    fn pause_does_not_press_control() {
        let mut controller = controller();
        let pattern = TestPattern::new();
        let before = pattern.render().bgra;
        controller.test_pattern = Some(pattern);
        for (code, extended1) in [(0x1D, true), (0x45, false)] {
            controller.on_keyboard(KeyboardEvent::Pressed {
                code,
                extended: false,
                extended1,
            });
        }
        assert!(controller.test_pattern.as_ref().unwrap().render().bgra == before);
    }

    // oracle: mutant a second low surrogate reuses a completed pair and produces a phantom key press
    #[test]
    fn unicode_press_consumes_its_high_surrogate_once() {
        let mut controller = controller();
        controller.test_pattern = Some(TestPattern::new());
        let before = controller.test_pattern.as_ref().unwrap().render();
        controller.on_keyboard(KeyboardEvent::UnicodePressed(0xD83E));
        controller.on_keyboard(KeyboardEvent::UnicodePressed(0xDDEA));
        let after_pair = controller.test_pattern.as_ref().unwrap().render();
        assert!(before.bgra != after_pair.bgra);
        controller.on_keyboard(KeyboardEvent::UnicodePressed(0xDDEA));
        assert!(controller.test_pattern.as_ref().unwrap().render().bgra == after_pair.bgra);
    }

    // oracle: spec MS-RDPERP §3.3.5.2.5.1 Processing Activate PDU
    #[tokio::test]
    async fn activating_the_test_pattern_routes_keys_without_a_click() {
        let mut controller = controller();
        let mut pattern = TestPattern::new();
        pattern.set_focused(false);
        let before = pattern.render();
        let native = pattern.native_window();
        controller.test_pattern = Some(pattern);
        controller.window_orders(&[window(42, 0), native]);
        controller.desktop_synchronized();
        let window_id = controller.windows[&test_pattern::WINDOW_ID].rail_id;
        controller
            .on_rail(RailPdu::Activate(ironrdp_rail::ActivatePdu {
                window_id,
                enabled: true,
            }))
            .await;
        controller.on_keyboard(KeyboardEvent::UnicodePressed(65));
        assert!(controller.test_pattern.unwrap().render().bgra != before.bgra);
    }

    // oracle: mutant hovering over the test pattern diverts keyboard input from the active document
    #[test]
    fn only_a_click_focuses_the_test_pattern_under_the_pointer() {
        let mut controller = controller();
        let mut pattern = TestPattern::new();
        pattern.set_focused(false);
        let native = pattern.native_window();
        let before = pattern.render();
        controller.test_pattern = Some(pattern);
        controller.window_orders(&[window(42, 0), native]);
        controller.on_mouse(MouseEvent::Move { x: 150, y: 150 }, Instant::now());
        controller.on_keyboard(KeyboardEvent::UnicodePressed(65));
        assert!(controller.test_pattern.as_ref().unwrap().render().bgra == before.bgra);
        controller.on_mouse(
            MouseEvent::Button {
                x: 150,
                y: 150,
                button: MouseButton::Left,
                pressed: true,
            },
            Instant::now(),
        );
        let clicked = controller.test_pattern.as_ref().unwrap().render();
        controller.on_keyboard(KeyboardEvent::UnicodePressed(65));
        assert!(controller.test_pattern.unwrap().render().bgra != clicked.bgra);
    }

    // oracle: spec MS-RDPERP §3.3.5.2.1.1 and §3.3.5.2.10.1 Sending Power Display Request PDU
    #[tokio::test]
    async fn display_request_reports_the_initial_state_only_to_supporting_clients() {
        let (mut controller, _, mut events) = connected_controller();
        controller.desktop_synchronized();
        controller.poll(false).await;
        assert!(events.try_recv().is_err());
        controller
            .on_rail(RailPdu::ClientStatus(ClientStatusPdu {
                flags: ClientStatusPdu::POWER_DISPLAY_REQUEST,
            }))
            .await;
        controller.poll(false).await;
        let ServerEvent::StaticChannelWithCompletion { payload, .. } = events.try_recv().expect("power state") else {
            panic!("expected RAIL response");
        };
        assert_eq!(
            decode::<RailPdu>(&payload).unwrap(),
            RailPdu::PowerDisplayRequest(ironrdp_rail::PowerDisplayRequestPdu { active: false })
        );
    }

    // oracle: spec MS-RDPERP §3.3.5.2.5.1 Processing Activate PDU
    #[tokio::test]
    async fn deactivation_without_a_marker_stops_keyboard_input_until_reactivation() {
        let mut controller = controller();
        controller.test_pattern = Some(TestPattern::new());
        let current = [controller.test_pattern.as_ref().unwrap().native_window()];
        controller.window_orders(&current);
        controller.desktop_synchronized();
        let window_id = controller.active_window;
        let activate = |enabled| RailPdu::Activate(ironrdp_rail::ActivatePdu { window_id, enabled });
        let before = controller.test_pattern.as_ref().unwrap().render().bgra;
        controller.on_rail(activate(false)).await;
        controller.on_keyboard(KeyboardEvent::UnicodePressed(65));
        assert!(controller.test_pattern.as_ref().unwrap().render().bgra == before);
        controller.on_rail(activate(true)).await;
        controller.on_keyboard(KeyboardEvent::UnicodePressed(65));
        assert!(controller.test_pattern.unwrap().render().bgra != before);
    }

    // oracle: spec MS-RDPERP §3.2.5.2.9.2 Processing Z-Order Sync Information PDU
    #[tokio::test]
    async fn activating_a_local_app_moves_the_marker_ahead_of_remote_windows() {
        let (mut controller, _, mut events) = connected_controller();
        controller
            .on_rail(RailPdu::ClientStatus(ClientStatusPdu {
                flags: ClientStatusPdu::Z_ORDER_SYNC,
            }))
            .await;
        let ServerEvent::StaticChannelWithCompletion { payload, .. } = events.try_recv().expect("Z-order response")
        else {
            panic!("missing marker");
        };
        let RailPdu::ZOrderSync(marker) = decode::<RailPdu>(&payload).unwrap() else {
            panic!("wrong reply")
        };
        let current = [window(44, 0)];
        controller.window_orders(&current);
        controller.desktop_synchronized();
        controller
            .on_rail(RailPdu::Activate(ironrdp_rail::ActivatePdu {
                window_id: marker.window_id_marker,
                enabled: false,
            }))
            .await;
        let orders = controller.window_orders(&current);
        let [WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(d))] = orders.as_slice() else {
            panic!("expected desktop order")
        };
        assert_eq!(
            d.z_order.as_deref(),
            Some([marker.window_id_marker, controller.windows[&44].rail_id].as_slice())
        );
        assert_eq!(d.active_window_id, Some(MonitoredDesktop::NO_ACTIVE_WINDOW));
    }

    // oracle: spec MS-RDPERP §3.3.5.2.9.1 and §3.2.5.2.10.1 Window Cloak State Change PDU
    #[tokio::test]
    async fn cloak_disables_hit_testing_without_deleting_or_echoing_the_window() {
        let (mut controller, _, mut events) = connected_controller();
        let current = [window(42, 0)];
        controller.window_orders(&current);
        controller.desktop_synchronized();
        let window_id = controller.window_at(0, 0).unwrap().rail_id;
        let cloak = |cloaked| RailPdu::Cloak(ironrdp_rail::CloakPdu { window_id, cloaked });
        // oracle: spec MS-RDPERP §2.2.2.12.1 Window Cloak State Change PDU
        controller.on_rail(cloak(true)).await;
        assert_eq!(controller.window_at(0, 0).unwrap().rail_id, window_id);
        controller.client_rail = RailSupportLevel::WINDOW_CLOAKING_SUPPORTED;
        controller.on_rail(cloak(true)).await;
        assert!(!controller.window_orders(&current).iter().any(|order| matches!(
            order,
            WindowingOrder::Window(WindowOrder {
                body: WindowOrderBody::Deleted,
                ..
            })
        )));
        assert!(controller.window_at(0, 0).is_none());
        controller.on_rail(cloak(false)).await;
        controller.window_orders(&current);
        assert_eq!(controller.window_at(0, 0).unwrap().rail_id, window_id);
        assert!(events.try_recv().is_err());
    }

    // oracle: spec MS-RDPERP §3.3.5.2.9.2 Sending Window Cloak State Change PDU
    #[tokio::test]
    async fn hiding_an_application_preserves_the_window_only_for_bidirectional_clients() {
        let (mut controller, _, _) = connected_controller();
        let mut current = vec![window(42, 0)];
        controller.window_orders(&current);
        controller.desktop_synchronized();
        let window_id = controller.active_window;
        controller.client_status = Some(ClientStatusPdu {
            flags: ClientStatusPdu::BIDIRECTIONAL_CLOAK,
        });
        current[0].minimized = true;
        let cloak = |cloaked| ironrdp_rail::CloakPdu { window_id, cloaked };
        assert_eq!(controller.sync_hidden_apps(&mut current, &[1]), [cloak(true)]);
        assert!(
            controller
                .window_orders(&current)
                .iter()
                .all(|o| matches!(o, WindowingOrder::Desktop(_)))
        );
        assert!(controller.window_at(0, 0).is_none());
        assert!(controller.sync_hidden_apps(&mut current, &[1]).is_empty());
        current[0].minimized = false;
        assert_eq!(controller.sync_hidden_apps(&mut current, &[]), [cloak(false)]);
        controller.window_orders(&current);
        assert_eq!(controller.window_at(0, 0).unwrap().rail_id, window_id);

        controller.client_status = Some(ClientStatusPdu { flags: 0 });
        current[0].minimized = true;
        assert!(controller.sync_hidden_apps(&mut current, &[1]).is_empty());
        assert!(controller.window_orders(&current).iter().any(|o| matches!(
            o,
            WindowingOrder::Window(WindowOrder { window_id: id, body: WindowOrderBody::Deleted, .. }) if *id == window_id
        )));
    }

    // oracle: spec MS-RDPERP §3.3.5.2.6.5 Processing Window Snap PDU
    #[tokio::test]
    async fn snapping_between_halves_preserves_the_unsnapped_window() {
        let mut controller = controller();
        controller.layout = Layout::single(1440, 900, Scale::ONE);
        controller.test_pattern = Some(TestPattern::new());
        let window = controller.test_pattern.as_ref().unwrap().native_window();
        controller.window_orders(core::slice::from_ref(&window));
        controller.desktop_synchronized();
        let window_id = controller.windows[&window.id].rail_id;
        for left in [0, 720] {
            controller
                .on_rail(RailPdu::SnapArrange(ironrdp_rail::SnapArrangePdu {
                    window_id,
                    rectangle: ironrdp_rail::Rectangle {
                        left,
                        top: 0,
                        right: left + 720,
                        bottom: 864,
                    },
                }))
                .await;
            let snapped = controller.test_pattern.as_ref().unwrap().native_window();
            assert_eq!(
                snapped.bounds,
                Bounds {
                    x: i32::from(left),
                    y: 0,
                    width: 720,
                    height: 864
                }
            );
            controller.window_orders(&[snapped]);
        }
        controller
            .on_rail(RailPdu::SystemCommand(ironrdp_rail::SystemCommandPdu {
                window_id,
                command: SystemCommand::Restore,
            }))
            .await;
        assert_eq!(controller.test_pattern.unwrap().native_window().bounds, window.bounds);
    }

    // oracle: spec MS-RDPERP §2.2.2.4.1 SPI_SETMOUSEBUTTONSWAP
    #[tokio::test]
    async fn swapped_primary_click_completes_even_if_the_preference_changes_mid_click() {
        let mut controller = controller();
        controller.layout = Layout::single(1440, 900, Scale::ONE);
        controller.test_pattern = Some(TestPattern::new());
        let window = controller.test_pattern.as_ref().unwrap().native_window();
        controller.window_orders(&[window]);
        controller.desktop_synchronized();
        controller.show_system_menu(controller.active_window, Some((160, 190)));
        for pressed in [true, false] {
            controller
                .on_rail(RailPdu::ClientSystemParameters(
                    ironrdp_rail::ClientSystemParametersPdu {
                        parameter: ClientSystemParameter::MouseButtonSwap(pressed),
                    },
                ))
                .await;
            controller
                .handle(ControllerEvent::Mouse(
                    MouseEvent::Button {
                        button: MouseButton::Right,
                        pressed,
                        x: 200,
                        y: 274,
                    },
                    Instant::now(),
                ))
                .await;
        }
        assert!(controller.test_pattern.unwrap().minimized());
    }

    // oracle: spec MS-RDPERP §2.2.2.6.2 Client System Menu PDU and §3.3.5.2.5.2
    #[tokio::test]
    async fn system_menu_opens_at_the_requested_point_and_escape_dismisses_it() {
        let mut controller = controller();
        controller.layout = Layout::single(1440, 900, Scale::ONE);
        controller.test_pattern = Some(TestPattern::new());
        let window = controller.test_pattern.as_ref().unwrap().native_window();
        controller.window_orders(&[window]);
        controller.desktop_synchronized();
        let window_id = controller.window_at(130, 130).unwrap().rail_id;
        controller
            .on_rail(RailPdu::SystemMenu(ironrdp_rail::SystemMenuPdu {
                window_id,
                left: 160,
                top: 190,
            }))
            .await;
        let current = [controller.test_pattern.as_ref().unwrap().native_window()];
        let orders = controller.window_orders(&current);
        let Some(WindowingOrder::Window(WindowOrder {
            is_new: true,
            body: WindowOrderBody::State(state),
            ..
        })) = orders.first()
        else {
            panic!("missing system menu");
        };
        assert_eq!(state.owner_window_id, Some(window_id));
        assert_eq!(state.window_offset, Some(WindowPoint { x: 160, y: 190 }));
        // oracle: spec MS-RDPERP §2.2.1.3.3.2.1 ActiveWindowId identifies the active server window.
        assert_eq!(controller.active_window, window_id);
        controller
            .handle(ControllerEvent::Keyboard(KeyboardEvent::Pressed {
                code: 1,
                extended: false,
                extended1: false,
            }))
            .await;
        controller.window_orders(&current);
        assert_eq!(controller.window_at(160, 190).unwrap().rail_id, window_id);
    }

    // oracle: reference Windows 11 mstsc forwards Alt+Space as key events instead of SC_KEYMENU.
    #[tokio::test]
    async fn windows_shortcuts_open_the_window_menu_from_raw_alt_space() {
        let mut controller = controller();
        Arc::get_mut(&mut controller.config).unwrap().windows_shortcuts = true;
        controller.test_pattern = Some(TestPattern::new());
        let current = [controller.test_pattern.as_ref().unwrap().native_window()];
        controller.window_orders(&current);
        controller.desktop_synchronized();
        for code in [0x38, 0x39] {
            controller
                .handle(ControllerEvent::Keyboard(KeyboardEvent::Pressed {
                    code,
                    extended: false,
                    extended1: false,
                }))
                .await;
        }
        let orders = controller.window_orders(&current);
        assert!(
            orders
                .iter()
                .any(|order| matches!(order, WindowingOrder::Window(WindowOrder { is_new: true, .. })))
        );
        // oracle: reference English Windows system menu, Alt+Space then N minimizes the window.
        controller
            .handle(ControllerEvent::Keyboard(KeyboardEvent::Pressed {
                code: 0x31,
                extended: false,
                extended1: false,
            }))
            .await;
        assert!(controller.test_pattern.unwrap().minimized());
    }

    // oracle: reference mstsc sends two left Alt presses before F4 when the document regains focus.
    #[tokio::test]
    async fn repeated_alt_does_not_lose_the_close_shortcut() {
        let mut controller = controller();
        Arc::get_mut(&mut controller.config).unwrap().windows_shortcuts = true;
        controller.test_pattern = Some(TestPattern::new());
        let window = controller.test_pattern.as_ref().unwrap().native_window();
        controller.window_orders(&[window]);
        controller.desktop_synchronized();
        let press = |code| KeyboardEvent::Pressed {
            code,
            extended: false,
            extended1: false,
        };
        controller.handle(ControllerEvent::Keyboard(press(0x38))).await;
        let alt = controller.input.keyboard(press(0x38)).unwrap();
        controller.input.pressed_keys.record(alt, false);
        controller.handle(ControllerEvent::Keyboard(press(0x38))).await;
        controller.handle(ControllerEvent::Keyboard(press(0x3E))).await;
        controller.input.pressed_keys = PressedKeys::default();
        assert!(controller.test_pattern.is_none());
    }

    // oracle: spec MS-RDPERP §2.2.2.6.3 Client System Command PDU and §2.2.1.3.1.2.1 New or Existing Window
    #[tokio::test]
    async fn repeated_maximize_preserves_the_original_window_across_reconnect() {
        let mut controller = controller();
        controller.layout = Layout::single(1440, 900, Scale::ONE);
        controller.test_pattern = Some(TestPattern::new());
        let (id, original) = snapshot(&mut controller);
        let command = |command| RailPdu::SystemCommand(ironrdp_rail::SystemCommandPdu { window_id: id, command });
        controller.on_rail(command(SystemCommand::Maximize)).await;
        let (max_id, maximized) = snapshot(&mut controller);
        assert_eq!(max_id, id);
        assert_eq!(maximized.show_state, Some(ShowState::Maximized));
        assert_eq!(
            maximized.window_size,
            Some(WindowSize {
                width: 1440,
                height: 900
            })
        );

        controller.on_rail(command(SystemCommand::Maximize)).await;
        controller.reset_connection();
        let (same_id, reconnected) = snapshot(&mut controller);
        assert_eq!(same_id, id);
        assert_eq!(reconnected.show_state, Some(ShowState::Maximized));
        assert_eq!(reconnected.window_size, maximized.window_size);
        controller.on_rail(command(SystemCommand::Restore)).await;
        let (restored_id, restored) = snapshot(&mut controller);
        assert_eq!(restored_id, id);
        assert_eq!(restored.show_state, Some(ShowState::Show));
        assert_eq!(restored.window_offset, original.window_offset);
        assert_eq!(restored.window_size, original.window_size);

        fn snapshot(controller: &mut Controller) -> (u32, Box<WindowState>) {
            let window = controller.test_pattern.as_ref().unwrap().native_window();
            let orders = controller.window_orders(&[window]);
            controller.desktop_synchronized();
            orders
                .into_iter()
                .find_map(|order| match order {
                    WindowingOrder::Window(WindowOrder {
                        window_id,
                        body: WindowOrderBody::State(state),
                        ..
                    }) => Some((window_id, state)),
                    _ => None,
                })
                .expect("missing window state")
        }
    }

    // oracle: spec MS-RDPERP §3.3.5.1.8 Constructing Desktop Information Orders
    #[test]
    fn empty_desktop_still_completes_synchronization() {
        let orders = controller().window_orders(&[]);
        assert!(matches!(
            orders.first(),
            Some(WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
                MonitoredDesktop {
                    hooked: true,
                    arc_began: true,
                    ..
                }
            )))
        ));
        assert_eq!(
            orders.last(),
            Some(&WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
                MonitoredDesktop {
                    arc_completed: true,
                    ..MonitoredDesktop::default()
                }
            )))
        );
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.1 Common Header (WindowId)
    #[test]
    fn reused_native_number_does_not_revive_a_deleted_rail_window() {
        let mut controller = controller();
        let first = controller.window_orders(&[window(42, 0)]);
        let old_id = created_id(&first);
        controller.desktop_hooked = true;
        let deletion = controller.window_orders(&[]);
        assert!(deletion.iter().any(|order| matches!(order,
            WindowingOrder::Window(WindowOrder { window_id, body: WindowOrderBody::Deleted, .. }) if *window_id == old_id
        )));
        let replacement = controller.window_orders(&[window(42, 0)]);
        assert_ne!(created_id(&replacement), old_id);
        assert!(controller.rail_window(old_id).is_none());

        fn created_id(orders: &[WindowingOrder]) -> u32 {
            orders
                .iter()
                .find_map(|order| match order {
                    WindowingOrder::Window(window) if window.is_new => Some(window.window_id),
                    _ => None,
                })
                .expect("missing new window")
        }
    }

    // oracle: reference TextEdit shifts its window six points to fit a wider Print sheet on the Mac.
    #[test]
    fn fitting_a_sheet_does_not_move_the_client_document() {
        for (origin, expected_parent, expected_sheet) in
            [(None, (74, 103), (0, 135)), (Some((755, 50)), (755, 50), (675, 82))]
        {
            let mut controller = controller();
            controller.layout = Layout::single(1728, 806, Scale::ONE);
            let mut doc = window(42, 0);
            doc.bounds = Bounds {
                x: 74,
                y: 103,
                width: 620,
                height: 430,
            };
            controller.window_orders(core::slice::from_ref(&doc));
            controller.fit_windows(controller.layout.desktop);
            controller.windows.get_mut(&42).unwrap().client_origin = origin;
            controller.window_orders(core::slice::from_ref(&doc));
            let mut sheet = window(43, 0);
            sheet.owner = Some(42);
            sheet.bounds = Bounds {
                x: 0,
                y: 135,
                width: 780,
                height: 525,
            };
            doc.bounds.x = 80;
            controller.window_orders(&[sheet, doc.clone()]);
            let parent = controller.windows[&42].displayed;
            let child = controller.windows[&43].displayed;
            assert_eq!((parent.x, parent.y), expected_parent);
            assert_eq!((child.x, child.y), expected_sheet);
            assert_eq!(
                controller.windows[&43].native_point((child.x + 643, child.y + 493)),
                (643, 628)
            );
            controller.fit_windows(controller.layout.desktop);
            doc.bounds.x = 74;
            controller.window_orders(&[doc]);
            assert_eq!(controller.windows[&42].displayed, parent, "origin: {origin:?}");
        }
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 New or Existing Window (OwnerWindowId)
    // oracle: mutant a reconnect announces Go to Folder before the Save sheet it belongs to
    #[test]
    fn nested_sheets_reference_already_announced_owners() {
        let mut folder = window(3, 0);
        folder.owner = Some(2);
        let mut save = window(2, 0);
        save.owner = Some(1);
        let mut announced = Vec::new();
        for order in controller().window_orders(&[folder, save, window(1, 0)]) {
            if let WindowingOrder::Window(WindowOrder {
                window_id,
                body: WindowOrderBody::State(state),
                ..
            }) = order
            {
                announced.push((window_id, state));
            }
        }
        let [(document_id, document), (save_id, save), (_, folder)] = announced.as_slice() else {
            panic!("expected the document and both sheets");
        };
        assert_eq!(document.title.as_deref(), Some("1"));
        assert_eq!(save.owner_window_id, Some(*document_id));
        assert_eq!(folder.owner_window_id, Some(*save_id));
    }

    fn connected_controller() -> (Controller, GraphicsPipelineClient, mpsc::UnboundedReceiver<ServerEvent>) {
        connected_controller_with_compression(ironrdp_graphics::zgfx::CompressionMode::Never)
    }

    fn connected_controller_with_compression(
        compression: ironrdp_graphics::zgfx::CompressionMode,
    ) -> (Controller, GraphicsPipelineClient, mpsc::UnboundedReceiver<ServerEvent>) {
        struct Client;
        impl GraphicsPipelineHandler for Client {
            fn capabilities(&self) -> Vec<CapabilitySet> {
                vec![CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::AVC_DISABLED,
                }]
            }
        }

        let mut controller = controller();
        controller.generation = current_generation();
        controller.client_status = Some(ClientStatusPdu { flags: 0 });
        let (events, rx) = mpsc::unbounded_channel();
        controller.events = Some(events);
        let mut gfx = GraphicsPipelineServer::with_compression(Box::new(controller.gfx_handler.clone()), compression);
        gfx.start(1).unwrap();
        let mut client = GraphicsPipelineClient::new(Box::new(Client), None);
        let initial = encode_vec(client.start(1).unwrap()[0].as_ref()).unwrap();
        for message in gfx.process(1, &initial).unwrap() {
            client.process(1, &encode_vec(message.as_ref()).unwrap()).unwrap();
        }
        controller.gfx = Some(Arc::new(Mutex::new(gfx)));
        (controller, client, rx)
    }

    // oracle: mutant focus changes restart a background document or a reused window number keeps its old stream.
    #[test]
    fn window_stream_follows_identity_and_pixel_size_not_focus_or_position() {
        let mut controller = controller();
        let mut active = window(42, 0);
        controller.window_orders(&[active.clone(), window(43, 0)]);
        controller.update_streams(true, |_| {}).unwrap();
        let first = Arc::downgrade(controller.windows[&42].stream.as_ref().unwrap());
        let other = Arc::downgrade(controller.windows[&43].stream.as_ref().unwrap());
        active.bounds.x += 10;
        controller.window_orders(&[window(43, 0), active.clone()]);
        controller.update_streams(true, |_| panic!("stream restarted")).unwrap();
        active.bounds.width += 1;
        controller.window_orders(&[active.clone()]);
        controller.update_streams(true, |_| {}).unwrap();
        assert!(first.upgrade().is_none());
        assert!(other.upgrade().is_none());
        let resized = Arc::downgrade(controller.windows[&42].stream.as_ref().unwrap());
        active.pid += 1;
        controller.window_orders(&[active]);
        controller.update_streams(true, |_| {}).unwrap();
        assert!(resized.upgrade().is_none());
        assert!(controller.update_streams(false, |_| {}).is_err());
    }

    // oracle: reference AppKit reused the 133 by 69 point Open Recent popup for the 268 by 534 point Edit menu.
    // oracle: mutant a capture failure on the old submenu delays the replacement menu's first frame.
    #[test]
    fn a_reused_popup_starts_capture_without_waiting_for_the_old_stream_retry() {
        let mut controller = controller();
        let mut popup = window(43, 101);
        popup.bounds.width = 133;
        popup.bounds.height = 69;
        controller.window_orders(core::slice::from_ref(&popup));
        controller.windows.get_mut(&43).unwrap().retry_after = Some(Instant::now() + Duration::from_secs(1));
        popup.bounds.width = 268;
        popup.bounds.height = 534;
        controller.window_orders(&[popup]);
        let started = core::cell::Cell::new(false);
        controller.update_streams(true, |_| started.set(true)).unwrap();
        assert!(started.get());
    }

    // oracle: mutant without incoming input, a stalled stream stays alive after disconnect.
    #[tokio::test]
    async fn disconnect_cancels_a_stalled_capture_without_waiting_for_input() {
        let (mut controller, _client, _output) = connected_controller();
        let (_tx, rx) = mpsc::channel(1);
        let (end, ended) = watch::channel(None);
        controller.window_orders(&[window(42, 0)]);
        controller.update_streams(true, |_| {}).unwrap();
        let stream = Arc::downgrade(controller.windows[&42].stream.as_ref().unwrap());
        end.send_replace(Some(ConnectionEnd::Disconnected(controller.generation)));
        tokio::select! {
            _ = controller.run(rx, ended) => panic!("controller stopped"),
            () = tokio::time::sleep(POLL_INTERVAL) => assert!(stream.upgrade().is_none()),
        }
    }

    // oracle: mutant a console switch during capture sends the previous desktop's pixels
    #[tokio::test]
    async fn losing_the_console_discards_the_outstanding_capture() {
        let (mut controller, _client, mut output) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        controller.desktop_synchronized();
        controller.console_active = || false;
        controller.finish_capture(
            Instant::now(),
            Ok(vec![Capture {
                id: 42,
                width: 1,
                height: 1,
                bgra: vec![1, 2, 3, 0],
            }]),
        );
        assert!(matches!(output.try_recv(), Ok(ServerEvent::Disconnect(_))));
        assert!(output.try_recv().is_err());
    }

    // oracle: mutant a stalled capture blocks cleanup when a full input queue loses the only key release
    #[tokio::test]
    async fn lost_key_release_ends_the_backlogged_connection() {
        use ironrdp_server::RdpServerInputHandler as _;

        let (mut controller, _client, mut output) = connected_controller();
        controller.desktop_synchronized();
        let (tx, rx) = mpsc::channel(1);
        let (end, ended) = watch::channel(None);
        let mut input = crate::server::Input(tx, end);
        input.mouse(MouseEvent::Move { x: 10, y: 20 });
        input.keyboard(KeyboardEvent::Released {
            code: 0x2A,
            extended: false,
            extended1: false,
        });
        tokio::select! {
            _ = controller.run(rx, ended) => panic!("controller stopped"),
            event = tokio::time::timeout(Duration::from_secs(1), output.recv()) => {
                assert!(matches!(event, Ok(Some(ServerEvent::Disconnect(_)))));
            }
        }
    }

    // oracle: mutant a transient AppKit lookup failure removes a live publication or keeps an unidentified one
    #[tokio::test]
    async fn missing_appkit_snapshot_keeps_only_reconfirmed_publications() {
        use ironrdp_rail::GetApplicationIdRequestPdu;

        let (mut controller, _client, mut rx) = connected_controller();
        let mut documents = [window(42, 0), window(43, 0), window(44, 0)];
        for (document, pid) in documents.iter_mut().zip(1..) {
            document.pid = pid;
            controller.apps.insert(
                pid,
                PublishedApp {
                    bundle_id: format!("org.example.App{pid}"),
                    icons: None,
                },
            );
        }
        controller.window_orders(&documents);
        controller.desktop_synchronized();
        let mut live = [None, Some(true)].into_iter();
        controller
            .refresh_applications(|pid, _| match pid {
                1 => live.next().flatten(),
                2 => None,
                _ => Some(false),
            })
            .await;
        for document in &documents {
            let window_id = controller.windows[&document.id].rail_id;
            controller
                .on_rail(RailPdu::GetApplicationIdRequest(GetApplicationIdRequestPdu {
                    window_id,
                }))
                .await;
        }
        let ServerEvent::StaticChannelWithCompletion { payload, .. } = rx.try_recv().unwrap() else {
            panic!("expected a response for the live application");
        };
        assert_eq!(
            decode::<RailPdu>(&payload).unwrap(),
            RailPdu::GetApplicationIdResponse(GetApplicationIdResponsePdu {
                window_id: controller.windows[&42].rail_id,
                application_id: "org.example.App1".into(),
            })
        );
        assert!(rx.try_recv().is_err());
    }

    // oracle: spec MS-RDPERP §3.3.5.2.7.1 Processing the Get Application ID PDU
    #[tokio::test]
    async fn application_id_belongs_to_the_announced_window() {
        use ironrdp_rail::GetApplicationIdRequestPdu;

        let (mut controller, _client, mut rx) = connected_controller();
        controller.apps.insert(
            1,
            PublishedApp {
                bundle_id: "org.example.Fixture".into(),
                icons: None,
            },
        );
        controller.window_orders(&[window(42, 0)]);
        controller.desktop_synchronized();
        let window_id = controller.windows[&42].rail_id;
        let request = RailPdu::GetApplicationIdRequest(GetApplicationIdRequestPdu { window_id });
        controller.on_rail(request.clone()).await;
        let ServerEvent::StaticChannelWithCompletion { payload, .. } = rx.try_recv().unwrap() else {
            panic!("expected an application ID response");
        };
        assert_eq!(
            decode::<RailPdu>(&payload).unwrap(),
            RailPdu::GetApplicationIdResponse(GetApplicationIdResponsePdu {
                window_id,
                application_id: "org.example.Fixture".into(),
            })
        );
        controller.window_orders(&[]);
        controller.window_orders(&[window(42, 0)]);
        controller.on_rail(request).await;
        assert!(rx.try_recv().is_err());
    }

    // oracle: spec MS-RDPERP §3.3.5.1.6 Constructing Window Information Orders and §2.2.1.3.1.2.2 Window Icon
    #[tokio::test]
    async fn reconnect_respects_the_new_clients_icon_preference() {
        let mut controller = controller();
        let icons = [16u16, 32, 48].map(|size| IconInfo {
            cache_entry: IconInfo::NO_CACHE_ENTRY,
            cache_id: IconInfo::NO_CACHE_ID,
            bpp: 32,
            width: size,
            height: size,
            bits_mask: Vec::new(),
            color_table: Vec::new(),
            bits_color: vec![0xff; usize::from(size).pow(2) * 4],
        });
        controller.apps.insert(
            1,
            PublishedApp {
                bundle_id: "org.example.Fixture".into(),
                icons: Some(icons),
            },
        );
        let documents = [window(1, 0), window(2, 1)];
        controller
            .on_rail(RailPdu::ClientStatus(ClientStatusPdu {
                flags: ClientStatusPdu::SUPPRESS_ICON_ORDERS,
            }))
            .await;
        assert!(icons_sent(controller.window_orders(&documents)).is_empty());
        controller.reset_connection();
        controller
            .on_rail(RailPdu::ClientStatus(ClientStatusPdu { flags: 0 }))
            .await;
        let sent = icons_sent(controller.window_orders(&documents));
        let id = controller.windows[&1].rail_id;
        assert_eq!(sent, [(id, false, 16), (id, true, 32)]);

        fn icons_sent(orders: Vec<WindowingOrder>) -> Vec<(u32, bool, u16)> {
            orders
                .into_iter()
                .filter_map(|order| {
                    let WindowingOrder::Window(WindowOrder {
                        window_id,
                        body: WindowOrderBody::Icon(icon),
                        ..
                    }) = order
                    else {
                        return None;
                    };
                    let IconSource::Icon(info) = icon.icon else {
                        panic!("no icon cache negotiated");
                    };
                    Some((window_id, icon.big, info.width))
                })
                .collect()
        }
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 and §2.2.1.3.1.2.2 Window Icon
    #[test]
    fn dock_badge_is_an_overlay_on_the_document_not_its_popups() {
        let mut controller = controller();
        let windows = [window(1, 0), window(2, 1)];
        controller.window_orders(&windows);
        controller.desktop_synchronized();
        let id = controller.windows[&1].rail_id;
        controller.tray.badges.insert(1, "12".into());
        let orders = controller.window_orders(&windows);
        let [WindowingOrder::Window(icon), WindowingOrder::Window(description)] = orders.as_slice() else {
            panic!("expected one overlay and description");
        };
        assert_eq!((icon.window_id, description.window_id), (id, id));
        assert!(matches!(
            icon.body,
            WindowOrderBody::Icon(WindowIcon { overlay: true, .. })
        ));
        assert!(
            matches!(&description.body, WindowOrderBody::State(s) if s.overlay_description.as_deref() == Some("12"))
        );
        assert!(controller.window_orders(&windows).is_empty());
        controller.tray.badges.clear();
        let orders = controller.window_orders(&windows);
        assert!(matches!(orders.as_slice(), [WindowingOrder::Window(WindowOrder {
            window_id, body: WindowOrderBody::State(s), ..
        })] if *window_id == id && s.icon_overlay_null));
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 New or Existing Window (TitleInfo)
    #[test]
    fn long_titles_keep_complete_unicode_characters_at_the_wire_limit() {
        let mut document = window(1, 0);
        let prefix = "A".repeat(259);
        document.title = Some(format!("{prefix}🧪"));
        let orders = controller().window_orders(&[document]);
        let WindowingOrder::Window(WindowOrder {
            body: WindowOrderBody::State(state),
            ..
        }) = &orders[1]
        else {
            panic!("missing window state");
        };
        assert_eq!(state.title.as_ref(), Some(&prefix));
    }

    // oracle: mutant one large snapshot exceeds a client's single Fast-Path update limit
    #[test]
    fn large_snapshot_fits_without_reordering_or_losing_window_orders() {
        let windows: Vec<_> = (1..=32)
            .map(|id| NativeWindow {
                title: Some("A".repeat(256)),
                ..window(id, 0)
            })
            .collect();
        let orders = controller().window_orders(&windows);
        let batches = window_order_batches(orders.clone());
        for batch in &batches {
            let bytes =
                2 /* numberOrders */ + batch.iter().map(|order| encode_vec(order).unwrap().len()).sum::<usize>();
            assert!(bytes <= 16_374, "{bytes} bytes");
        }
        assert_eq!(batches.into_iter().flatten().collect::<Vec<_>>(), orders);
    }

    fn execute(executable: &str) -> RailPdu {
        RailPdu::Execute(ExecutePdu {
            flags: 0,
            executable: executable.into(),
            working_directory: String::new(),
            arguments: String::new(),
        })
    }

    // oracle: spec MS-RDPERP §2.2.2.3.2 Server Execute Result PDU and §3.3.5.2.2.2 Sending Execute Result PDU
    #[tokio::test]
    async fn delayed_writes_preserve_each_execute_result() {
        let (mut controller, _client, mut output) = connected_controller();
        controller.desktop_synchronized();
        let (tx, rx) = mpsc::channel(8);
        let (_end, ended) = watch::channel(None);
        for i in 0..8 {
            tx.try_send(ControllerEvent::Rail {
                generation: controller.generation,
                pdu: execute(&format!("||unpublished{i}")),
            })
            .unwrap();
        }
        tokio::select! {
            biased;
            _ = controller.run(rx, ended) => panic!("controller stopped"),
            () = async {
                for i in 0..8 {
                    let Ok(Some(ServerEvent::StaticChannelWithCompletion { payload, completion, .. })) =
                        tokio::time::timeout(Duration::from_secs(1), output.recv()).await
                    else {
                        panic!("missing Execute Result {i}");
                    };
                    assert!(matches!(
                        decode::<RailPdu>(&payload).unwrap(),
                        RailPdu::ExecuteResult(ExecuteResultPdu { result: ExecuteResult::NotInAllowlist, executable, .. })
                            if executable == format!("||unpublished{i}")
                    ));
                    completion.send(()).unwrap();
                }
            } => {}
        }
    }

    // oracle: mutant a discarded Execute Result leaves the client waiting for a launch that already succeeded
    #[tokio::test]
    async fn discarded_execute_result_ends_the_connection() {
        let (mut controller, _client, mut output) = connected_controller();
        Arc::get_mut(&mut controller.config)
            .unwrap()
            .publications
            .insert("pattern".into(), Publication::TestPattern);
        controller.desktop_synchronized();
        let (tx, rx) = mpsc::channel(1);
        let (_end, ended) = watch::channel(None);
        tx.try_send(ControllerEvent::Rail {
            generation: controller.generation,
            pdu: execute("||pattern"),
        })
        .unwrap();
        tokio::select! {
            _ = controller.run(rx, ended) => panic!("controller stopped"),
            result = tokio::time::timeout(Duration::from_secs(1), async {
                assert!(matches!(output.recv().await, Some(ServerEvent::StaticChannelWithCompletion { .. })));
                output.recv().await
            }) => assert!(matches!(result, Ok(Some(ServerEvent::Disconnect(_))))),
        }
    }

    // oracle: spec MS-RDPERP §1.3.2.4 RAIL Virtual Channel Messages and §3.3.5.2.2.1 Processing Execute PDU
    #[tokio::test]
    async fn execute_after_handshake_survives_pending_desktop_sync() {
        let (mut controller, _client, mut rx) = connected_controller();
        Arc::get_mut(&mut controller.config)
            .unwrap()
            .publications
            .insert("pattern".into(), Publication::TestPattern);
        controller.on_rail(execute("||pattern")).await;
        assert!(rx.try_recv().is_err());

        controller.desktop_synchronized();
        let ServerEvent::StaticChannelWithCompletion { payload, .. } = rx.try_recv().unwrap() else {
            panic!("expected an Execute Result");
        };
        assert!(matches!(
            decode::<RailPdu>(&payload).unwrap(),
            RailPdu::ExecuteResult(ExecuteResultPdu { result: ExecuteResult::Ok, executable, .. }) if executable == "||pattern"
        ));
    }

    // oracle: spec MS-RDPERP §2.2.2.3.1 Client Execute PDU and §2.2.2.3.2 Server Execute Result PDU
    #[test]
    fn expanding_empty_launch_fields_preserves_the_alias_and_flags() {
        let (mut controller, _client, mut rx) = connected_controller();
        Arc::get_mut(&mut controller.config)
            .unwrap()
            .publications
            .insert("pattern".into(), Publication::TestPattern);
        let flags = ExecutePdu::EXPAND_WORKING_DIRECTORY | ExecutePdu::EXPAND_ARGUMENTS;
        controller.on_execute(ExecutePdu {
            flags,
            executable: "||pattern".into(),
            working_directory: String::new(),
            arguments: String::new(),
        });
        let ServerEvent::StaticChannelWithCompletion { payload, .. } = rx.try_recv().unwrap() else {
            panic!("expected an Execute Result");
        };
        assert!(matches!(
            decode::<RailPdu>(&payload).unwrap(),
            RailPdu::ExecuteResult(ExecuteResultPdu { result: ExecuteResult::Ok, flags: echoed, executable, .. })
                if echoed == flags && executable == "||pattern"
        ));
    }

    // oracle: mutant reconnecting during last-window grace disconnects a new client before its first launch
    #[test]
    fn empty_reconnect_does_not_inherit_last_window_grace() {
        let (mut controller, _client, mut rx) = connected_controller();
        let now = Instant::now();
        controller.desktop_synchronized();
        controller.update_grace(now, true);
        controller.update_grace(now, false);
        controller.reset_connection();
        controller.desktop_synchronized();
        controller.update_grace(now, false);
        controller.update_grace(now + Duration::from_secs(21), false);
        assert!(rx.try_recv().is_err());

        let later = now + Duration::from_secs(22);
        controller.update_grace(later, true);
        controller.update_grace(later, false);
        controller.update_grace(later + Duration::from_secs(20), false);
        // oracle: reference mstsc shows an administrative disconnect dialog after a provider-initiated close.
        assert!(matches!(rx.try_recv(), Ok(ServerEvent::UserRequestedDisconnect)));
    }

    // oracle: mutant repeated samples flood the display queue or leave a stale cursor after the window closes
    #[test]
    fn pointer_tracks_only_changes_over_published_windows() {
        let mut controller = controller();
        let (tx, mut rx) = watch::channel(None);
        controller.pointer = Some(tx);
        controller.window_orders(&[window(42, 0)]);
        let shape = |hot_x| RGBAPointer {
            cache_index: 0,
            width: 2,
            height: 1,
            hot_x,
            hot_y: 0,
            data: vec![255; 8],
        };
        controller.update_pointer(|_, _, _, _| Some(shape(0)));
        assert_eq!(rx.borrow_and_update().as_ref().unwrap().hot_x, 0);
        controller.update_pointer(|_, _, _, _| Some(shape(0)));
        assert!(!rx.has_changed().unwrap());
        controller.update_pointer(|_, _, _, _| Some(shape(1)));
        assert!(rx.has_changed().unwrap());
        controller.window_orders(&[]);
        controller.update_pointer(|_, _, _, _| panic!("sampled outside published windows"));
        assert!(rx.borrow_and_update().is_none());
    }

    // oracle: mutant a graphics handle without a capability exchange holds the only connection indefinitely
    #[tokio::test]
    async fn incomplete_graphics_negotiation_disconnects_without_launching() {
        let (mut controller, _client, mut rx) = connected_controller();
        let mut gfx = GraphicsPipelineServer::new(Box::new(controller.gfx_handler.clone()));
        gfx.start(1).unwrap();
        controller
            .handle(ControllerEvent::Graphics {
                generation: current_generation(),
                handle: Arc::new(Mutex::new(gfx)),
                resize: watch::channel(controller.layout.size()).0,
                pointer: None,
                deadline: Instant::now(),
            })
            .await;
        controller
            .on_rail(RailPdu::Execute(ExecutePdu {
                flags: 0,
                executable: "||fixture".into(),
                working_directory: String::new(),
                arguments: String::new(),
            }))
            .await;

        controller.poll(false).await;
        controller.poll(false).await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ServerEvent::Disconnect(ErrorInfo::ProtocolIndependentCode(
                ProtocolIndependentCode::ServerDeniedConnection
            )))
        ));
        assert!(rx.try_recv().is_err());
        assert!(controller.pending_executes.is_empty());
    }

    // oracle: mutant closing the graphics channel leaves the only client controlling a frozen desktop
    #[tokio::test]
    async fn losing_graphics_after_desktop_sync_ends_the_connection() {
        let (mut controller, _client, mut output) = connected_controller();
        controller.desktop_synchronized();
        controller.gfx.as_ref().unwrap().lock().unwrap().close(1);
        let (_tx, rx) = mpsc::channel(1);
        let (_end, ended) = watch::channel(None);
        tokio::select! {
            _ = controller.run(rx, ended) => panic!("controller stopped"),
            event = tokio::time::timeout(Duration::from_secs(1), output.recv()) => {
                assert!(matches!(event, Ok(Some(ServerEvent::Disconnect(_)))));
            }
        }
    }

    // oracle: reference mstsc took up to 330 ms to show a keystroke on the idle capture schedule.
    #[tokio::test]
    async fn a_keypress_repaints_on_the_next_poll_without_waiting_for_an_idle_capture() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let pattern = TestPattern::new();
        controller.window_orders(&[pattern.native_window()]);
        controller.desktop_synchronized();
        controller.test_pattern = Some(pattern);
        controller.update_pixels();
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let before = client.drain_window_updates();

        controller
            .handle(ControllerEvent::Keyboard(KeyboardEvent::UnicodePressed(65)))
            .await;
        controller.poll(false).await;
        deliver_graphics(&mut client, &gfx, rx.try_recv().expect("missing keyboard feedback"));
        let after = client.drain_window_updates();
        assert!(after[0].data != before[0].data);
    }

    // oracle: mutant a discarded snapshot lets the server send pixels for an unannounced window
    #[tokio::test]
    async fn discarded_desktop_snapshot_disconnects_before_pixels() {
        let (mut controller, _client, mut rx) = connected_controller();
        controller.test_pattern = Some(TestPattern::new());
        tokio::join!(controller.poll(false), async {
            let request = rx.recv().await.unwrap();
            assert!(matches!(request, ServerEvent::WindowingOrders(_)));
            drop(request);
        });
        assert!(matches!(rx.try_recv(), Ok(ServerEvent::Disconnect(_))));
        assert!(rx.try_recv().is_err());
    }

    // oracle: mutant a failed capture leaves input enabled against a stale desktop
    #[test]
    fn lost_capture_stops_input_and_disconnects_without_sending_more_pixels() {
        let (mut controller, _client, mut rx) = connected_controller();
        controller.desktop_synchronized();
        controller.test_pattern = Some(TestPattern::new());
        controller.window_orders(&[controller.test_pattern.as_ref().unwrap().native_window()]);
        controller.finish_capture(Instant::now(), Err(anyhow::anyhow!("capture timed out")));
        assert!(matches!(rx.try_recv(), Ok(ServerEvent::Disconnect(_))));
        assert!(rx.try_recv().is_err());
        assert!(!controller.desktop_hooked);
    }

    // oracle: reference AppKit sheet dismissal can lose its final screenshot while other windows still capture
    // oracle: mutant a visible window without images leaves the client controlling stale pixels indefinitely
    #[test]
    fn missing_images_only_expire_a_continuously_visible_window() {
        let (mut controller, _client, mut rx) = connected_controller();
        let start = Instant::now();
        let mut document = window(42, 0);
        controller.window_orders(core::slice::from_ref(&document));
        controller.desktop_synchronized();
        controller.finish_capture(start, Ok(Vec::new()));
        document.minimized = true;
        controller.window_orders(core::slice::from_ref(&document));
        controller.finish_capture(start + Duration::from_secs(6), Ok(Vec::new()));
        document.minimized = false;
        controller.window_orders(&[document]);
        controller.finish_capture(start + Duration::from_secs(7), Ok(Vec::new()));
        assert!(rx.try_recv().is_err());
        controller.finish_capture(start + Duration::from_secs(13), Ok(Vec::new()));
        assert!(matches!(rx.try_recv(), Ok(ServerEvent::Disconnect(_))));
    }

    // oracle: mutant a stalled transport queues every capture when the client suspends acknowledgements
    // oracle: spec MS-RDPEGFX §3.2.5.13 Processing an RDPGFX_FRAME_ACKNOWLEDGE_PDU message
    #[test]
    fn suspended_acknowledgements_do_not_bypass_transport_backpressure() {
        use ironrdp_egfx::pdu::{FrameAcknowledgePdu, GfxPdu, QueueDepth};

        let (mut controller, _client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let capture = |value| Capture {
            id: 42,
            width: 1,
            height: 1,
            bgra: vec![value; 4],
        };
        controller.finish_capture(Instant::now(), Ok(vec![capture(0)]));
        let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { completion, permit, .. }) =
            rx.try_recv().unwrap()
        else {
            panic!("missing first graphics write");
        };
        let gfx = controller.gfx.clone().unwrap();
        let _ = gfx.lock().unwrap().drain_output();
        drop(permit);
        completion.send(()).unwrap();
        let suspend = encode_vec(&GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
            frame_id: 0,
            queue_depth: QueueDepth::Suspend,
            total_frames_decoded: 1,
        }))
        .unwrap();
        gfx.lock().unwrap().process(1, &suspend).unwrap();
        for value in 1..=64 {
            controller.finish_capture(Instant::now(), Ok(vec![capture(value)]));
        }
        assert_eq!(gfx.lock().unwrap().frames_in_flight(), 0);
        assert_eq!(rx.len(), 1, "only the stalled write should be pending");
        let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { completion, permit, .. }) =
            rx.try_recv().unwrap()
        else {
            panic!("missing transport completion");
        };
        let _ = gfx.lock().unwrap().drain_output();
        drop(permit);
        completion.send(()).unwrap();
        controller.finish_capture(Instant::now(), Ok(vec![capture(64)]));
        assert!(matches!(
            rx.try_recv(),
            Ok(ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { .. }))
        ));
    }

    // oracle: mutant a client stops acknowledging frames and retains control of a partial desktop
    #[test]
    fn only_continuous_frame_backpressure_expires_the_connection() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        controller.desktop_synchronized();
        let gfx = controller.gfx.clone().unwrap();
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        let start = Instant::now();
        let capture = |controller: &mut Controller, seconds| {
            let image = Capture {
                id: 42,
                width: 1,
                height: 1,
                bgra: vec![seconds; 4],
            };
            controller.finish_capture(start + Duration::from_secs(u64::from(seconds)), Ok(vec![image]));
        };
        capture(&mut controller, 0);
        let replies = receive_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        capture(&mut controller, 1);
        send_graphics_replies(&gfx, replies);
        capture(&mut controller, 5);
        let _withheld = receive_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        capture(&mut controller, 6);
        capture(&mut controller, 9);
        assert!(rx.try_recv().is_err());
        capture(&mut controller, 12);
        assert!(matches!(
            rx.try_recv(),
            Ok(ServerEvent::Disconnect(ErrorInfo::ProtocolIndependentCode(
                ProtocolIndependentCode::ServerDeniedConnection
            )))
        ));
    }

    // oracle: mutant a stalled graphics write leaves input enabled against a frozen window
    #[tokio::test]
    async fn stalled_graphics_write_disconnects_and_cancels_the_pending_pixels() {
        let (mut controller, _client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        controller.desktop_synchronized();
        let capture = || Capture {
            id: 42,
            width: 1,
            height: 1,
            bgra: vec![0; 4],
        };
        controller.finish_capture(Instant::now(), Ok(vec![capture()]));
        let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { completion, .. }) = rx.try_recv().unwrap()
        else {
            panic!("missing graphics write");
        };
        // oracle: mutant a blocked repaint stalls the transport again by querying WindowServer.
        controller.console_active = || panic!("motion tick queried the desktop before the write completed");
        controller.poll(true).await;
        controller.console_active = || true;
        controller.finish_capture(Instant::now() + Duration::from_secs(6), Ok(vec![capture()]));
        assert!(matches!(rx.try_recv(), Ok(ServerEvent::Disconnect(_))));
        assert!(completion.is_closed());
        assert!(!controller.desktop_hooked);
    }

    // oracle: reference mstsc requested 200% desktop and 180% device scale for a 3456x1912 desktop.
    #[tokio::test]
    async fn retina_document_and_pointer_share_one_scale() {
        let mut controller = controller();
        let mut info =
            ironrdp_server::ConnectionInfo::new(0, ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED, String::new());
        info.desktop_scale_factor = Some(200);
        info.device_scale_factor = Some(180);
        info.client_desktop_size = DesktopSize {
            width: 3456,
            height: 1912,
        };
        controller.set_layout(Layout::initial(&info));
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 100,
            y: 50,
            width: 620,
            height: 430,
        };
        controller.window_orders(&[doc]);
        let displayed = controller.windows[&42].displayed;
        assert_eq!((displayed.width, displayed.height), (1240, 860));
        controller.client_pointer = (480, 130);
        controller.pointer = Some(watch::channel(None).0);
        let mut hit = None;
        controller.update_pointer(|_, x, y, _| {
            hit = Some((x, y));
            None
        });
        assert_eq!(hit, Some((240, 65)));
    }

    // oracle: reference WindowServer briefly stretched a minimizing document to 883x343 on its way to the Dock.
    #[tokio::test]
    async fn minimizing_does_not_resize_the_client_to_a_dock_frame() {
        let mut controller = controller();
        controller.test_pattern = Some(TestPattern::new());
        let mut frame = controller.test_pattern.as_ref().unwrap().native_window();
        controller.window_orders(core::slice::from_ref(&frame));
        controller.desktop_synchronized();
        controller
            .on_rail(RailPdu::SystemCommand(ironrdp_rail::SystemCommandPdu {
                window_id: controller.active_window,
                command: SystemCommand::Minimize,
            }))
            .await;
        frame.bounds.width = 883;
        frame.bounds.height = 343;
        assert!(controller.window_orders(&[frame]).is_empty());
        let minimized = controller.test_pattern.as_ref().unwrap().native_window();
        let orders = controller.window_orders(&[minimized]);
        assert!(orders.iter().any(|order| matches!(
            order,
            WindowingOrder::Window(WindowOrder { body: WindowOrderBody::State(state), .. })
                if state.show_state == Some(ShowState::Minimized)
        )));
        // oracle: reference mstsc sends Activate before Restore, while the document is still in the Dock.
        controller
            .on_rail(RailPdu::Activate(ironrdp_rail::ActivatePdu {
                window_id: controller.windows[&test_pattern::WINDOW_ID].rail_id,
                enabled: true,
            }))
            .await;
        assert!(controller.test_pattern.as_ref().unwrap().minimized());
    }

    // oracle: mutant mstsc waits for the Dock animation even though the restored window still has a mapped image.
    #[tokio::test]
    async fn restoring_shows_the_mapped_window_before_the_dock_finishes() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let pattern = TestPattern::new();
        controller.window_orders(&[pattern.native_window()]);
        controller.desktop_synchronized();
        controller.finish_capture(Instant::now(), Ok(vec![pattern.render()]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let _ = client.drain_window_updates();
        controller.test_pattern = Some(pattern);
        let id = controller.active_window;
        // oracle: reference mstsc waited over 600 ms for the Mac Dock to finish minimizing Preview.
        let first = tokio::select! {
            () = controller.apply_window_action(id, WindowAction::Minimize, false) => panic!("minimize waited for a poll"),
            event = rx.recv() => event,
        };
        assert!(matches!(first, Some(ServerEvent::WindowingOrders(_))));
        let entry = controller.rail_window(id).unwrap();
        assert_eq!(entry.announced, Some(ShowState::Minimized));
        assert!(!entry.streaming);
        let mut animating = entry.native.clone();
        animating.minimized = false;
        controller.window_orders(&[animating]);
        assert_eq!(
            controller.rail_window(id).unwrap().announced,
            Some(ShowState::Minimized)
        );
        let minimized = controller.test_pattern.as_ref().unwrap().native_window();
        controller.marker = Some(99);
        controller.local_focus = true;
        controller.window_orders(core::slice::from_ref(&minimized));
        let first = tokio::select! {
            () = controller.apply_window_action(id, WindowAction::Restore, false) => panic!("restore waited for a poll"),
            event = rx.recv() => event,
        };
        assert!(matches!(first, Some(ServerEvent::WindowingOrders(_))));
        assert_eq!(controller.rail_window(id).unwrap().announced, Some(ShowState::Show));
        // oracle: reference mstsc left the last document dark until the active desktop order arrived.
        assert_eq!(controller.active_window, id);
        // oracle: spec MS-RDPERP §3.2.5.2.9.2.
        assert_eq!(controller.z_order, [id, 99]);
        // oracle: reference reversing Preview's minimize after 125 ms blocked the native restore for 600 ms.
        assert!(controller.test_pattern.as_ref().unwrap().minimized());
        assert!(controller.window_orders(&[minimized]).is_empty());
        assert!(!controller.rail_window(id).unwrap().streaming);
    }

    // oracle: mutant hit testing skips the visible cached image and routes input to the document behind it.
    #[test]
    fn cached_restore_blocks_input_to_the_document_behind_it() {
        let mut controller = controller();
        let mut doc = window(42, 0);
        let behind = window(43, 0);
        controller.window_orders(&[doc.clone(), behind.clone()]);
        let id = controller.windows[&42].rail_id;
        doc.minimized = true;
        controller.window_orders(&[doc, behind]);
        assert_eq!(controller.window_at(0, 0).unwrap().native.id, 43);
        let entry = controller.windows.get_mut(&42).unwrap();
        entry.announced = Some(ShowState::Show);
        entry.dock_animation_deadline = Some(Instant::now() + DOCK_ANIMATION_TIMEOUT);
        controller.z_order.retain(|&window| window != id);
        controller.z_order.insert(0, id);
        assert_eq!(controller.window_at(0, 0).unwrap().native.id, 42);
    }

    // oracle: reference mstsc restored Preview after 125 ms, but the two Dock animations blocked input for 1.4 s.
    #[tokio::test]
    async fn a_quick_restore_of_the_only_document_avoids_both_dock_animations() {
        let (mut controller, _client, mut events) = connected_controller();
        controller.window_orders(&[NativeWindow {
            pid: -1,
            ..window(42, 0)
        }]);
        controller.desktop_synchronized();
        let entry = controller.windows.get_mut(&42).unwrap();
        entry.surface = Some((1, 1, 1));
        entry.streaming = true;
        let id = entry.rail_id;
        for (action, state) in [
            (WindowAction::Minimize, ShowState::Minimized),
            (WindowAction::Restore, ShowState::Show),
        ] {
            tokio::select! {
                () = controller.apply_window_action(id, action, false) => panic!("missing {action:?} order"),
                event = events.recv() => assert!(matches!(event, Some(ServerEvent::WindowingOrders(_)))),
            }
            assert_eq!(controller.windows[&42].announced, Some(state));
        }
        // oracle: mutant restarting capture after a cancelled minimize drops input to a still-live document.
        assert!(controller.window_at(0, 0).is_some_and(|w| w.streaming));
        // oracle: reference mstsc stalled for 894 ms on the first resize after a cancelled minimize.
        let mut resized = controller.windows[&42].native.clone();
        resized.bounds.width = 2;
        assert!(controller.window_orders(&[resized]).iter().any(|order| matches!(
            order,
            WindowingOrder::Window(WindowOrder { body: WindowOrderBody::State(state), .. })
                if state.window_size == Some(WindowSize { width: 2, height: 1 })
        )));
    }

    // oracle: reference AppKit restored a 496x332 document while WindowServer reported intermediate Dock frames.
    #[test]
    fn restoring_a_document_does_not_publish_the_dock_animation() {
        let mut controller = controller();
        controller.layout = Layout::single(1728, 911, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 100,
            y: 314,
            width: 496,
            height: 332,
        };
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        let mut minimized = doc.clone();
        minimized.minimized = true;
        controller.window_orders(&[minimized]);
        for (width, height) in [(61, 48), (1106, 333), (1064, 333)] {
            let mut frame = doc.clone();
            frame.bounds.width = width;
            frame.bounds.height = height;
            assert!(controller.window_orders(&[frame]).is_empty());
        }
        let orders = controller.window_orders(&[doc]);
        assert!(orders.iter().any(|order| matches!(
            order,
            WindowingOrder::Window(WindowOrder { body: WindowOrderBody::State(state), .. })
                if state.show_state == Some(ShowState::Show)
                    && state.window_size == Some(WindowSize { width: 496, height: 332 })
        )));
    }

    // oracle: reference mstsc restored a 480x332-point document at (100, 314) after maximizing to 1728x685.
    #[test]
    fn intermediate_maximized_size_does_not_pin_the_restored_window_to_the_edge() {
        let mut controller = controller();
        controller.layout = Layout::single(1728, 911, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 100,
            y: 314,
            width: 480,
            height: 332,
        };
        controller.window_orders(core::slice::from_ref(&doc));
        let original = controller.windows[&42].displayed;
        let mut intermediate = doc.clone();
        intermediate.bounds.width = 1728;
        intermediate.bounds.height = 685;
        controller.window_orders(&[intermediate]);
        controller.window_orders(&[doc]);
        assert_eq!(controller.windows[&42].displayed, original);
    }

    // oracle: reference mstsc dragged a 620x430 TextEdit window to the corner of a 3456x1816 work area.
    #[tokio::test]
    async fn client_drag_survives_native_edge_correction() {
        let mut controller = controller();
        controller
            .on_rail(RailPdu::ClientSystemParameters(
                ironrdp_rail::ClientSystemParametersPdu {
                    parameter: ClientSystemParameter::WorkArea(ironrdp_rail::SystemParameterRectangle {
                        left: 0,
                        top: 0,
                        right: 3456,
                        bottom: 1816,
                    }),
                },
            ))
            .await;
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 280,
            y: 110,
            width: 620,
            height: 430,
        };
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        let work = Bounds {
            x: 0,
            y: 30,
            width: 1728,
            height: 686,
        };
        controller.fit_windows(work);
        controller.client_pointer = (420, 125);
        controller.grab = Some(PointerGrab::new(&controller.windows[&42], (420, 125)));
        controller.input.pressed_buttons = Button::Left.bit();
        controller.client_pointer = (2976, 1401);
        controller.grab.as_mut().unwrap().track((2976, 1401));
        doc.bounds.x = 2836;
        doc.bounds.y = 1368;
        let orders = controller.window_orders(core::slice::from_ref(&doc));
        controller.input.pressed_buttons = 0;
        let Some(WindowingOrder::Window(WindowOrder {
            body: WindowOrderBody::State(state),
            ..
        })) = orders.first()
        else {
            panic!("missing window position");
        };
        assert_eq!(state.window_offset, Some(WindowPoint { x: 2836, y: 1386 }));
        doc.bounds.x = 1108;
        doc.bounds.y = 286;
        assert!(controller.window_orders(core::slice::from_ref(&doc)).is_empty());
        assert!(controller.window_at(1200, 300).is_none());
        let (tx, _rx) = watch::channel(None);
        controller.pointer = Some(tx);
        let mut sample = None;
        controller.update_pointer(|_, x, y, _| {
            sample = Some((x, y));
            None
        });
        assert_eq!(sample, Some((1248, 301)));
        controller.fit_windows(work);
        // oracle: mutant retaining a client position forever hides later application moves.
        doc.bounds.x = 350;
        doc.bounds.y = 160;
        let orders = controller.window_orders(&[doc]);
        let Some(WindowingOrder::Window(WindowOrder {
            body: WindowOrderBody::State(state),
            ..
        })) = orders.first()
        else {
            panic!("missing application move");
        };
        assert_eq!(state.window_offset, Some(WindowPoint { x: 350, y: 160 }));
    }

    // oracle: reference mstsc forwards arrows and Enter instead of completing KeyMove with a Window Move PDU.
    #[tokio::test]
    async fn forwarded_keys_finish_a_keyboard_move_and_cancel_a_resize() {
        let (mut controller, _, mut events) = connected_controller();
        controller.layout = Layout::single(1440, 900, Scale::ONE);
        controller.client_status = Some(ClientStatusPdu {
            flags: ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE,
        });
        controller.test_pattern = Some(TestPattern::new());
        let window = controller.test_pattern.as_ref().unwrap().native_window();
        controller.window_orders(core::slice::from_ref(&window));
        controller.desktop_synchronized();
        let window_id = controller.windows[&window.id].rail_id;
        let command = |command| RailPdu::SystemCommand(ironrdp_rail::SystemCommandPdu { window_id, command });
        let key = |code| {
            ControllerEvent::Keyboard(KeyboardEvent::Pressed {
                code,
                extended: code == 0x4D,
                extended1: false,
            })
        };
        controller.on_rail(command(SystemCommand::Move)).await;
        controller.handle(key(0x4D)).await;
        controller.handle(key(0x1C)).await;
        let moved = controller.test_pattern.as_ref().unwrap().native_window();
        controller.window_orders(core::slice::from_ref(&moved));
        assert!(window.bounds.x < moved.bounds.x);
        assert!(controller.grab.is_none());
        while events.try_recv().is_ok() {}
        controller.on_rail(command(SystemCommand::Size)).await;
        controller.handle(key(0x4D)).await;
        controller.window_orders(core::slice::from_ref(&moved));
        assert!(moved.bounds.width < controller.windows[&window.id].displayed.width);
        controller.handle(key(0x01)).await;
        controller.window_orders(core::slice::from_ref(&moved));
        assert_eq!(controller.windows[&window.id].displayed, moved.bounds);
        assert!(controller.grab.is_none());
    }

    // oracle: spec MS-RDPERP §3.2.5.1.6 and §2.2.2.7.4 include the margins only in the client rectangle.
    #[tokio::test]
    async fn negotiated_resize_border_starts_a_local_resize_without_growing_the_window() {
        let (mut controller, _, mut events) = connected_controller();
        controller.layout = Layout::single(1920, 1080, Scale::ONE);
        controller.client_status = Some(ClientStatusPdu {
            flags: ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE | ClientStatusPdu::WINDOW_RESIZE_MARGIN,
        });
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 100,
            y: 50,
            width: 620,
            height: 430,
        };
        let orders = controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        let state = orders
            .iter()
            .find_map(|order| match order {
                WindowingOrder::Window(WindowOrder {
                    body: WindowOrderBody::State(state),
                    ..
                }) => Some(state),
                _ => None,
            })
            .unwrap();
        let margin = i16::try_from(state.resize_margin_x.unwrap().end).unwrap();
        assert!(0 < margin);
        assert_eq!(state.resize_margin_y, state.resize_margin_x);
        assert_eq!(state.window_size.unwrap().width, 620);
        controller.windows.get_mut(&42).unwrap().streaming = true;
        controller
            .handle(ControllerEvent::Mouse(
                MouseEvent::Button {
                    button: MouseButton::Left,
                    pressed: true,
                    x: 720,
                    y: 480,
                },
                Instant::now(),
            ))
            .await;
        let mut reply = || {
            let ServerEvent::StaticChannelWithCompletion { payload, .. } = events.try_recv().unwrap() else {
                panic!("expected local resize");
            };
            decode::<RailPdu>(&payload).unwrap()
        };
        assert!(matches!(reply(), RailPdu::MinMaxInfo(_)));
        let RailPdu::LocalMoveSize(start) = reply() else {
            panic!("missing resize start")
        };
        assert!(start.is_start);
        assert_eq!(start.move_size_type, MoveSizeType::BottomRight);
        controller
            .on_rail(RailPdu::WindowMove(ironrdp_rail::WindowMovePdu {
                window_id: start.window_id,
                rectangle: ironrdp_rail::Rectangle {
                    left: 100 - margin,
                    top: 50 - margin,
                    right: 720 + margin,
                    bottom: 480 + margin,
                },
            }))
            .await;
        controller.window_orders(core::slice::from_ref(&doc));
        assert_eq!(controller.windows[&42].displayed, doc.bounds);
        assert!(matches!(
            reply(),
            RailPdu::LocalMoveSize(LocalMoveSizePdu { is_start: false, .. })
        ));
    }

    // oracle: reference mstsc forwarded pointer motion while Preview stayed at its native position.
    #[tokio::test]
    async fn forwarded_motion_moves_the_client_frame_between_desktop_snapshots() {
        let (mut controller, _client, mut events) = connected_controller();
        controller.layout = Layout::single(1920, 1080, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds.width = 620;
        doc.bounds.height = 430;
        controller.window_orders(&[doc]);
        controller.desktop_synchronized();
        let mut grab = PointerGrab::new(&controller.windows[&42], (140, 15));
        grab.kind = Some(MoveSizeType::Move);
        grab.local = true;
        controller.grab = Some(grab);
        controller
            .handle(ControllerEvent::Mouse(
                MouseEvent::Move { x: 340, y: 95 },
                Instant::now(),
            ))
            .await;
        // oracle: reference Quartz stalled Preview's client-only drag for a display interval per move.
        controller.console_active = || panic!("client-only motion waited for WindowServer");
        let first = tokio::select! {
            () = controller.poll(true) => panic!("no geometry update"),
            event = events.recv() => event,
        };
        assert!(matches!(first, Some(ServerEvent::WindowingOrders(_))));
        let placed = controller.windows[&42].displayed;
        assert_eq!((placed.x, placed.y), (200, 80));
    }

    // oracle: spec MS-RDPERP §3.2.5.2.7.3 and §3.3.5.2.6.3 (Window Move ends a local gesture).
    #[tokio::test]
    async fn local_window_move_can_end_without_a_second_mouse_up() {
        let (mut controller, mut client, mut events) = connected_controller();
        controller.layout = Layout::single(1920, 1080, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds.width = 620;
        doc.bounds.height = 430;
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        let mut grab = PointerGrab::new(&controller.windows[&42], (140, 15));
        grab.kind = Some(MoveSizeType::Move);
        grab.local = true;
        let window_id = grab.window;
        controller.grab = Some(grab);
        // oracle: mutant a pending repaint blocks local movement or gets lost at release.
        controller.windows.get_mut(&42).unwrap().pending_frame = Some(Capture {
            id: 42,
            width: 620,
            height: 430,
            bgra: [40, 30, 20, 255].repeat(620 * 430),
        });
        controller.update_pixels();
        assert!(
            !core::iter::from_fn(|| events.try_recv().ok())
                .any(|e| matches!(e, ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { .. })))
        );
        controller
            .on_rail(RailPdu::WindowMove(ironrdp_rail::WindowMovePdu {
                window_id,
                rectangle: ironrdp_rail::Rectangle {
                    left: 500,
                    top: 200,
                    right: 1120,
                    bottom: 630,
                },
            }))
            .await;
        controller.window_orders(&[doc]);
        let placed = controller.windows[&42].displayed;
        assert_eq!((placed.x, placed.y), (500, 200));
        assert!(controller.grab.is_none());
        controller.update_pixels();
        let pixels = core::iter::from_fn(|| events.try_recv().ok())
            .find(|e| matches!(e, ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { .. })))
            .expect("missing repaint after release");
        deliver_graphics(&mut client, controller.gfx.as_ref().unwrap(), pixels);
        assert_eq!(
            client.drain_window_updates().last().unwrap().data[..4],
            [20, 30, 40, 255]
        );
    }

    // oracle: reference a 620x430-point document spans 1240x860 at 200% and 930x645 at 150%.
    #[test]
    fn crossing_to_a_left_monitor_keeps_the_grabbed_point_until_removal() {
        use ironrdp_displaycontrol::pdu::{DeviceScaleFactor, MonitorLayoutEntry};

        let mut controller = controller();
        let primary = MonitorLayoutEntry::new_primary(1920, 1080)
            .unwrap()
            .with_desktop_scale_factor(200)
            .unwrap()
            .with_device_scale_factor(DeviceScaleFactor::Scale180Percent);
        let left = MonitorLayoutEntry::new_secondary(1600, 1080)
            .unwrap()
            .with_position(-1600, 0)
            .unwrap()
            .with_desktop_scale_factor(150)
            .unwrap()
            .with_device_scale_factor(DeviceScaleFactor::Scale140Percent);
        let request = DisplayControlMonitorLayout::new(&[left, primary.clone()]).unwrap();
        controller.set_layout(controller.layout.changed(&request));
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 100,
            y: 50,
            width: 620,
            height: 430,
        };
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        let mut grab = PointerGrab::new(&controller.windows[&42], (480, 130));
        grab.kind = Some(MoveSizeType::Move);
        grab.track((-340, 130));
        controller.grab = Some(grab);
        controller.input.pressed_buttons = Button::Left.bit();
        controller.window_orders(core::slice::from_ref(&doc));
        assert_eq!(controller.windows[&42].displayed.width, 1240);
        controller.grab.as_mut().unwrap().track((-900, 130));
        controller.input.pressed_buttons = 0;
        controller.window_orders(core::slice::from_ref(&doc));
        let placed = controller.windows[&42].displayed;
        assert_eq!((placed.width, placed.height), (930, 645));
        assert_eq!((placed.x, placed.y), (-1110, 107));
        assert_eq!(
            controller.windows[&42].native_point(controller.layout.point((700, 130))),
            (240, 65)
        );
        assert!(controller.window_orders(core::slice::from_ref(&doc)).is_empty());
        let removed = DisplayControlMonitorLayout::new(&[primary]).unwrap();
        controller.set_layout(controller.layout.changed(&removed));
        controller.window_orders(&[doc]);
        let placed = controller.windows[&42].displayed;
        assert_eq!((placed.x, placed.width, placed.height), (0, 1240, 860));
    }

    // oracle: reference TextEdit clamps a corner resize to a minimum of 115x46 points.
    #[test]
    fn constrained_top_left_resize_keeps_the_opposite_corner() {
        let mut controller = controller();
        controller.layout = Layout::single(1600, 900, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 100,
            y: 100,
            width: 620,
            height: 430,
        };
        controller.window_orders(core::slice::from_ref(&doc));
        let mut grab = PointerGrab::new(&controller.windows[&42], (102, 102));
        grab.kind = Some(MoveSizeType::TopLeft);
        grab.local = true;
        grab.released = true;
        controller.grab = Some(grab);
        controller.windows.get_mut(&42).unwrap().client_origin = Some((700, 510));
        doc.bounds.width = 115;
        doc.bounds.height = 46;
        controller.window_orders(&[doc]);
        let b = controller.windows[&42].displayed;
        assert_eq!((b.x, b.y), (605, 484));
    }

    // oracle: reference TextEdit reached (947,281) during a drag but only (910,261) fits on the Mac.
    #[test]
    fn drag_preview_stops_at_the_edge_before_release() {
        let mut controller = controller();
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 212,
            y: 59,
            width: 818,
            height: 455,
        };
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        controller.fit_windows(Bounds {
            x: 0,
            y: 30,
            width: 1728,
            height: 686,
        });
        doc.bounds.x = 947;
        doc.bounds.y = 281;
        controller.input.pressed_buttons = Button::Left.bit();
        let orders = controller.window_orders(core::slice::from_ref(&doc));
        controller.input.pressed_buttons = 0;
        let WindowingOrder::Window(WindowOrder {
            body: WindowOrderBody::State(state),
            ..
        }) = &orders[0]
        else {
            panic!("missing window position");
        };
        assert_eq!(state.window_offset, Some(WindowPoint { x: 910, y: 261 }));
        doc.bounds.x = 910;
        doc.bounds.y = 261;
        assert!(controller.window_orders(&[doc]).is_empty());
    }

    // oracle: mutant mstsc receives the scaled preview while its window still has the previous size
    #[tokio::test]
    async fn a_live_resize_sends_the_window_size_before_the_preview() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut pattern = TestPattern::new();
        let mut bounds = pattern.native_window().bounds;
        controller.window_orders(&[pattern.native_window()]);
        controller.desktop_synchronized();
        controller.finish_capture(Instant::now(), Ok(vec![pattern.render()]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let _ = client.drain_window_updates();

        bounds.width += 100;
        pattern.set_bounds(bounds);
        controller.test_pattern = Some(pattern);
        controller.input.pressed_buttons = Button::Left.bit();
        let first = tokio::select! {
            () = controller.poll(true) => panic!("resize did not wait for the window order"),
            event = rx.recv() => event,
        };
        controller.input.pressed_buttons = 0;
        assert!(matches!(first, Some(ServerEvent::WindowingOrders(_))));
    }

    // oracle: mutant a geometry update reapplies the window's show state and frame style during a drag
    #[test]
    fn a_resize_updates_geometry_without_reshowing_the_window() {
        let mut controller = controller();
        let mut doc = window(42, 0);
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        doc.bounds.width = 800;
        let orders = controller.window_orders(&[doc]);
        let WindowingOrder::Window(WindowOrder {
            body: WindowOrderBody::State(state),
            ..
        }) = &orders[0]
        else {
            panic!("missing window size");
        };
        assert_eq!(state.window_size.as_ref().unwrap().width, 800);
        assert!(state.show_state.is_none() && state.style.is_none());
    }

    // oracle: reference TextEdit has a 620 by 430 point document that must not resize when the menu bar appears.
    // oracle: mutant splicing the menu into the document changes its height or shifts clicks, or a single failed AX read drops the bar.
    #[test]
    fn floating_menu_bar_docks_above_the_document_without_resizing_it() {
        let mut controller = controller();
        controller.layout = Layout::single(3456, 1918, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 90,
            y: 82,
            width: 620,
            height: 430,
        };
        controller.menu = Some(MenuBar {
            window: Some(42),
            pid: doc.pid,
            zoom: None,
            items: vec![MenuItem {
                title: "File".into(),
                width: 42,
                enabled: true,
            }],
            selected: None,
        });
        controller.window_orders(core::slice::from_ref(&doc));
        let w = &controller.windows[&42];
        assert_eq!(w.displayed.height, 430);
        assert_eq!(w.native_point((100, 98)), (100, 98));
        assert_eq!(w.native_point((709, 511)), (709, 511));
        let bar = &controller.windows[&menu_bar::WINDOW_ID];
        assert!(bar.native.is_popup());
        assert_eq!((bar.displayed.x, bar.displayed.y, bar.displayed.height), (0, 0, 24));
        // oracle: mutant a single failed Accessibility read flickers the floating menu bar off.
        controller.refresh_menu(Some(doc.pid), |_| anyhow::bail!("menu unavailable"));
        controller.window_orders(core::slice::from_ref(&doc));
        assert!(controller.windows.contains_key(&menu_bar::WINDOW_ID));
        controller.refresh_menu(None, |_| panic!("inactive application"));
        controller.window_orders(&[doc]);
        assert!(!controller.windows.contains_key(&menu_bar::WINDOW_ID));
    }

    // oracle: mutant a transient menu lookup failure flickers the floating bar off or leaves a stale bar indefinitely.
    #[test]
    fn a_missed_menu_read_keeps_the_floating_menu_bar_for_one_poll_before_clearing() {
        let mut controller = controller();
        let mut doc = window(42, 0);
        doc.bounds.width = 620;
        doc.bounds.height = 430;
        controller.menu = Some(MenuBar {
            window: Some(doc.id),
            pid: doc.pid,
            zoom: None,
            items: vec![MenuItem {
                title: "File".into(),
                width: 42,
                enabled: true,
            }],
            selected: None,
        });
        controller.window_orders(core::slice::from_ref(&doc));
        assert!(controller.windows.contains_key(&menu_bar::WINDOW_ID));

        controller.refresh_menu(Some(doc.pid), |_| anyhow::bail!("AXMenuBar unavailable"));
        controller.window_orders(core::slice::from_ref(&doc));
        assert!(controller.windows.contains_key(&menu_bar::WINDOW_ID));
        assert!(controller.menu_stale);

        controller.refresh_menu(Some(doc.pid), |_| anyhow::bail!("AXMenuBar unavailable"));
        controller.window_orders(core::slice::from_ref(&doc));
        assert!(!controller.windows.contains_key(&menu_bar::WINDOW_ID));
    }

    // oracle: mutant repeated native frames trigger desktop polls, or a changed pixel is dropped when the menu bar is open.
    #[test]
    fn only_changed_native_frames_wake_the_renderer_after_a_complete_paint() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut doc = window(42, 0);
        doc.bounds.width = 128;
        doc.bounds.height = 96;
        controller.menu = Some(MenuBar {
            window: Some(doc.id),
            pid: doc.pid,
            zoom: None,
            items: vec![MenuItem {
                title: "File".into(),
                width: 42,
                enabled: true,
            }],
            selected: None,
        });
        controller.window_orders(&[doc]);
        controller.update_streams(true, |_| {}).unwrap();
        let stream = controller.windows[&42].stream.clone().unwrap();
        let frame = |last| {
            let mut bgra = [10, 20, 30, 255].repeat(128 * 96);
            *bgra.last_mut().unwrap() = last;
            Capture {
                id: 42,
                width: 128,
                height: 96,
                bgra,
            }
        };
        stream.publish(1, frame(255));
        assert!(controller.windows[&42].has_frame());
        controller.update_pixels();
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let _ = client.drain_window_updates();

        stream.publish(2, frame(255));
        assert!(!controller.windows[&42].has_frame());
        stream.publish(3, frame(128));
        assert!(controller.windows[&42].has_frame());
        controller.update_pixels();
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        assert_eq!(client.drain_window_updates().last().unwrap().data.last(), Some(&128));
    }

    // oracle: mutant the floating menu bar stays dirty after painting, or remains visible when local focus leaves RemoteApp.
    #[test]
    fn floating_menu_bar_paints_once_and_hides_on_local_focus() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut doc = window(42, 0);
        doc.bounds.width = 128;
        doc.bounds.height = 96;
        controller.menu = Some(MenuBar {
            window: Some(doc.id),
            pid: doc.pid,
            zoom: None,
            items: vec![MenuItem {
                title: "File".into(),
                width: 42,
                enabled: true,
            }],
            selected: None,
        });
        controller.window_orders(core::slice::from_ref(&doc));
        assert!(controller.menu_bar.as_ref().unwrap().dirty);
        controller.update_pixels();
        assert!(!controller.menu_bar.as_ref().unwrap().dirty);
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        assert!(!client.drain_window_updates().is_empty());

        controller.local_focus = true;
        controller.window_orders(&[doc]);
        assert!(controller.menu_bar.is_none());
        assert!(!controller.windows.contains_key(&menu_bar::WINDOW_ID));
    }

    // oracle: mutant the floating menu bar downgrades document windows from H.264 to BGRA capture.
    #[test]
    fn floating_menu_bar_keeps_document_on_h264_capture() {
        let mut controller = controller();
        controller.generation = current_generation();
        let (events, _rx) = mpsc::unbounded_channel();
        controller.events = Some(events);
        let mut gfx_server = GraphicsPipelineServer::new(Box::new(controller.gfx_handler.clone()));
        gfx_server.start(1).unwrap();
        let advertise = encode_vec(&ironrdp_egfx::pdu::GfxPdu::CapabilitiesAdvertise(
            ironrdp_egfx::pdu::CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::empty(),
            }]),
        ))
        .unwrap();
        let _ = gfx_server.process(1, &advertise).unwrap();
        controller.gfx = Some(Arc::new(Mutex::new(gfx_server)));

        let mut doc = window(42, 0);
        doc.bounds.width = 640;
        doc.bounds.height = 480;
        controller.menu = Some(MenuBar {
            window: Some(doc.id),
            pid: doc.pid,
            zoom: None,
            items: vec![MenuItem {
                title: "File".into(),
                width: 42,
                enabled: true,
            }],
            selected: None,
        });
        controller.window_orders(&[doc]);
        controller.update_streams(true, |_| {}).unwrap();
        assert!(controller.windows[&menu_bar::WINDOW_ID].stream.is_none());
        assert_eq!(
            controller.windows[&42].stream.as_ref().unwrap().format(),
            CaptureFormat::Avc420
        );
    }

    // oracle: spec MS-RDPEGFX §2.2.4.4 (windows below VideoToolbox's uncropped 192x96 minimum use BGRA)
    #[test]
    fn small_windows_fall_back_to_bgra_when_avc420_is_negotiated() {
        let (mut controller, _client, _rx) = connected_avc_controller();

        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        };
        let mut floating_controls = window(43, 0);
        floating_controls.owner = Some(42);
        floating_controls.bounds = Bounds {
            x: 16,
            y: 12,
            width: 132,
            height: 40,
        };
        controller.window_orders(&[doc, floating_controls]);
        controller.update_streams(true, |_| {}).unwrap();

        assert_eq!(
            controller.windows[&42].stream.as_ref().unwrap().format(),
            CaptureFormat::Avc420
        );
        assert_eq!(
            controller.windows[&43].stream.as_ref().unwrap().format(),
            CaptureFormat::Bgra
        );
    }

    // oracle: reference TextEdit File is at (113, 31) on the Mac regardless of the document position.
    // oracle: mutant a menu opens at the Mac screen origin or its submenu loses its offset from the floating bar.
    #[test]
    fn native_dropdown_follows_the_floating_bar_label_and_keeps_submenu_offsets() {
        let mut controller = controller();
        controller.layout = Layout::single(1920, 1080, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 90,
            y: 82,
            width: 620,
            height: 430,
        };
        let mut file = window(43, 101);
        file.owner = Some(42);
        file.bounds = Bounds {
            x: 113,
            y: 31,
            width: 271,
            height: 414,
        };
        let mut submenu = window(44, 101);
        submenu.owner = Some(42);
        submenu.bounds = Bounds {
            x: 380,
            y: 79,
            width: 200,
            height: 90,
        };
        controller.menu = Some(MenuBar {
            window: Some(42),
            pid: doc.pid,
            zoom: Some(Bounds {
                x: 144,
                y: 90,
                width: 16,
                height: 16,
            }),
            items: vec![
                MenuItem {
                    title: "TextEdit".into(),
                    width: 73,
                    enabled: true,
                },
                MenuItem {
                    title: "File".into(),
                    width: 42,
                    enabled: true,
                },
            ],
            selected: Some((1, file.bounds)),
        });
        controller.window_orders(core::slice::from_ref(&doc));
        controller.window_orders(&[submenu, file, doc]);
        let file = &controller.windows[&43];
        assert_eq!((file.displayed.x, file.displayed.y), (73, 24));
        assert_eq!(file.native_point((80, 36)), (120, 43));
        // oracle: reference TextEdit starts window tiling at (153, 96) even under File > Open Recent.
        controller.on_mouse(MouseEvent::Move { x: 113, y: 89 }, Instant::now());
        let (x, y) = controller.input.pointer;
        assert_eq!(y, 96);
        assert!((113..384).contains(&x) && !(144..160).contains(&x));
        let submenu = controller.windows[&44].displayed;
        assert_eq!((submenu.x, submenu.y), (340, 72));
    }

    // oracle: reference TextEdit's 268 by 534 point Edit menu on a 1728x911 desktop.
    // oracle: mutant a dropdown near the right or bottom edge overflows the work area or covers the bar.
    #[test]
    fn tall_dropdown_fits_within_work_area_below_the_floating_menu_bar() {
        let mut controller = controller();
        controller.layout = Layout::single(1728, 911, Scale::ONE);
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 1050,
            y: 425,
            width: 650,
            height: 455,
        };
        let mut edit = window(43, 101);
        edit.owner = Some(doc.id);
        edit.bounds = Bounds {
            x: 155,
            y: 31,
            width: 268,
            height: 534,
        };
        controller.menu = Some(MenuBar {
            window: Some(doc.id),
            pid: doc.pid,
            zoom: None,
            items: vec![MenuItem {
                title: "Edit".into(),
                width: 44,
                enabled: true,
            }],
            selected: Some((0, edit.bounds)),
        });
        controller.window_orders(&[edit, doc]);
        let dropdown = controller.windows[&43].displayed;
        assert_eq!((dropdown.x, dropdown.y), (0, 24));
        assert!(0 <= dropdown.y && dropdown.y + 534 <= 911);
        assert!(0 <= dropdown.x && dropdown.x + 268 <= 1728);
    }

    // oracle: mutant closing Finder or the RemoteApp launcher terminates a system process, or SystemMenu omits Quit for normal apps.
    #[test]
    fn graceful_termination_and_system_menu_quit_exclude_finder_and_launcher() {
        let mut controller = controller();
        controller.apps.insert(
            10,
            PublishedApp {
                bundle_id: "com.apple.Safari".into(),
                icons: None,
            },
        );
        controller.apps.insert(
            11,
            PublishedApp {
                bundle_id: FINDER_BUNDLE_ID.into(),
                icons: None,
            },
        );
        controller.apps.insert(
            12,
            PublishedApp {
                bundle_id: launcher::BUNDLE_ID.into(),
                icons: None,
            },
        );

        assert!(controller.can_terminate(10));
        assert!(!controller.can_terminate(11));
        assert!(!controller.can_terminate(12));
        assert!(!controller.can_terminate(999));

        let mut safari = window(42, 0);
        safari.pid = 10;
        let mut finder = window(43, 0);
        finder.pid = 11;
        controller.window_orders(&[safari, finder]);

        let press_q = KeyboardEvent::Pressed {
            code: 0x10,
            extended: false,
            extended1: false,
        };
        let mut safari_menu = system_menu::SystemMenu::new(&controller, &controller.windows[&42], None, false);
        assert!(matches!(safari_menu.keyboard(&press_q), system_menu::Action::Quit(10)));
        let mut finder_menu = system_menu::SystemMenu::new(&controller, &controller.windows[&43], None, false);
        assert!(matches!(finder_menu.keyboard(&press_q), system_menu::Action::Keep));
    }

    // oracle: spec MS-RDPEGFX §3.3.5.1 (only the Alpha codec updates opacity on a mapped window).
    #[test]
    fn window_opacity_survives_a_single_frame_budget_and_alpha_only_changes() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let gfx = controller.gfx.clone().unwrap();
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        for edge in [0, 128, 255] {
            let capture = Capture {
                id: 42,
                width: 3,
                height: 1,
                bgra: vec![0, 0, 0, edge, 10, 20, 30, 64, 40, 50, 60, 255],
            };
            controller.finish_capture(Instant::now(), Ok(vec![capture]));
            deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
            let updates = client.drain_window_updates();
            let row = &updates.last().expect("missing opacity update").data;
            assert_eq!(row, &[0, 0, 0, edge, 30, 20, 10, 64, 60, 50, 40, 255]);
        }
    }

    // oracle: reference mstsc painted a 2236 x 1420 App Store window from top to bottom over two seconds.
    // oracle: mutant a compressible Retina window waits for acknowledgements before painting its lower rows.
    // oracle: spec MS-RDPEGFX §3.3.5.1 (color updates preserve mapped window opacity).
    #[test]
    fn a_compressible_repaint_reaches_the_last_row_in_one_frame_without_losing_opacity() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let gfx = controller.gfx.clone().unwrap();
        let image = |pixel: [u8; 4]| {
            let mut bgra = pixel.repeat(2236 * 1420);
            // A detailed color plane fits alongside compressed opacity, but not a raw alpha plane.
            for row in bgra.chunks_exact_mut(2236 * 4).step_by(2) {
                for pixel in row.chunks_exact_mut(4).skip(1).step_by(2) {
                    pixel[0] = 90;
                }
            }
            bgra[3] = 0;
            Capture {
                id: 42,
                width: 2236,
                height: 1420,
                bgra,
            }
        };
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        controller.finish_capture(Instant::now(), Ok(vec![image([0, 0, 0, 128])]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let corners = |client: &mut GraphicsPipelineClient| {
            let updates = client.drain_window_updates();
            let top = updates
                .iter()
                .rfind(|u| u.region.left == 0 && u.region.top == 0)
                .unwrap();
            let bottom = updates
                .iter()
                .rfind(|u| u.region.right == 2236 && u.region.bottom == 1420)
                .unwrap();
            (
                *top.data.first_chunk::<4>().unwrap(),
                *bottom.data.last_chunk::<4>().unwrap(),
            )
        };
        assert_eq!(corners(&mut client), ([0, 0, 0, 0], [0, 0, 0, 128]));
        let mut repaint = image([10, 20, 30, 128]);
        repaint.bgra.last_chunk_mut::<4>().unwrap()[0] = 40;
        controller.finish_capture(Instant::now(), Ok(vec![repaint]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        assert_eq!(corners(&mut client), ([30, 20, 10, 0], [30, 20, 40, 128]));
    }

    // oracle: mutant a scroll resends the overlapping image or displays a copy before correcting stale pixels.
    // oracle: spec MS-RDPEGFX §3.3.5.5 (SRCCOPY includes opacity).
    #[test]
    fn scrolling_reuses_pixels_and_delivers_the_corrected_image_in_one_frame() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let gfx = controller.gfx.clone().unwrap();
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        let mut screen = vec![0; 768 * 640 * 4];
        let mut paint = |offset: usize| {
            let mut bgra = Vec::with_capacity(screen.len());
            for y in 0..640 {
                for x in 0..768 {
                    let line = if x < 192 || y < 128 { y } else { y + offset };
                    let color = u8::try_from((line * (x + 1) + line / 7) % 127).unwrap();
                    let alpha = if line % 113 == 0 { 128 } else { 255 };
                    bgra.extend_from_slice(&[color, color, color, alpha]);
                }
            }
            // One matching run in the fixed toolbar must not drag the whole toolbar and sidebar into the copy.
            if offset != 0 {
                bgra.copy_within(offset * 768 * 4..offset * 768 * 4 + 64, 0);
            }
            bgra[300 * 768 * 4 + 194 * 4..][..4].copy_from_slice(&[10, 10, 10, 255]);
            let capture = Capture {
                id: 42,
                width: 768,
                height: 640,
                bgra: bgra.clone(),
            };
            controller.finish_capture(Instant::now(), Ok(vec![capture]));
            let event = rx.try_recv().unwrap();
            let (replies, bytes) = receive_graphics_with_bytes(&mut client, &gfx, event);
            send_graphics_replies(&gfx, replies);
            for update in client.drain_window_updates() {
                let r = update.region;
                let stride = usize::from(r.right - r.left) * 4;
                for (y, row) in update.data.chunks_exact(stride).enumerate() {
                    let start = ((usize::from(r.top) + y) * 768 + usize::from(r.left)) * 4;
                    screen[start..start + stride].copy_from_slice(row);
                }
            }
            assert!(screen == bgra, "stale pixels after scrolling to {offset}");
            bytes
        };
        let first = paint(0);
        assert!(paint(37) < first / 3);
        assert!(paint(0) < first / 3);
    }

    // oracle: spec MS-RDPEGFX §3.3.5.23 Processing an RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU message
    #[test]
    fn live_resize_previews_the_previous_image_before_the_next_capture() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut doc = window(42, 0);
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        let pixel = Capture {
            id: 42,
            width: 1,
            height: 1,
            bgra: vec![3, 2, 1, 128],
        };
        controller.finish_capture(Instant::now(), Ok(vec![pixel]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let _ = client.drain_window_updates();
        assert!(controller.graphics_writable(Instant::now()));
        controller.input.pressed_buttons = Button::Left.bit();
        doc.bounds.width = 3;
        doc.bounds.height = 2;
        controller.window_orders(&[doc]);
        controller.send_graphics(Vec::new()).unwrap();
        deliver_graphics(&mut client, &gfx, rx.try_recv().expect("missing live resize preview"));
        let updates = client.drain_window_updates();
        let preview = updates.last().unwrap();
        assert_eq!((preview.width, preview.height), (3, 2));
        assert_eq!(preview.data, [1, 2, 3, 128].repeat(6));

        // A long resize uses the preview until the new stream starts.
        let now = Instant::now();
        controller.finish_capture(now, Ok(Vec::new()));
        controller.finish_capture(now + Duration::from_secs(6), Ok(Vec::new()));
        assert!(rx.try_recv().is_err(), "resize disconnected while showing the preview");
    }

    // oracle: reference mstsc showed blank lower rows or a stretched title bar without a full native-scale repaint.
    #[test]
    fn resize_keeps_the_preview_until_all_rows_are_ready() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut doc = window(42, 0);
        controller.window_orders(core::slice::from_ref(&doc));
        controller.desktop_synchronized();
        let image = |width, height, value| Capture {
            id: 42,
            width,
            height,
            bgra: vec![value; usize::try_from(width * height * 4).unwrap()],
        };
        controller.finish_capture(Instant::now(), Ok(vec![image(1, 1, 0)]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let _ = client.drain_window_updates();
        assert!(controller.graphics_writable(Instant::now()));
        controller.input.pressed_buttons = Button::Left.bit();
        doc.bounds.width = 256;
        doc.bounds.height = 61;
        controller.window_orders(&[doc]);
        controller.input.pressed_buttons = 0;
        controller.send_graphics(Vec::new()).unwrap();
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let _ = client.drain_window_updates();
        // The replacement fills the frame queue, so the mapping must wait for its acknowledgement.
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        controller.finish_capture(Instant::now(), Ok(vec![image(256, 61, 77)]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        assert!(client.drain_window_updates().is_empty());
        // A stationary window need not produce another sample after resizing.
        controller.update_pixels();
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let updates = client.drain_window_updates();
        assert_eq!(updates.last().unwrap().data, [77; 4].repeat(256 * 61));
        assert_eq!(gfx.lock().unwrap().surface_ids().count(), 1);
    }

    // oracle: spec MS-RDPEGFX §3.2.5.10 Sending an RDPGFX_DELETE_SURFACE_PDU message
    // oracle: mutant a resize or close leaves a mapped surface allocated on the client
    #[tokio::test]
    async fn resizing_then_closing_a_window_releases_the_clients_surfaces() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut previous = None;
        for width in 1..=20 {
            let mut document = window(42, 0);
            document.bounds.width = width;
            controller.window_orders(&[document]);
            let capture = Capture {
                id: 42,
                width,
                height: 1,
                bgra: vec![0; usize::try_from(width).unwrap() * 4],
            };
            controller.finish_capture(Instant::now(), Ok(vec![capture]));
            deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
            let surfaces: Vec<_> = gfx.lock().unwrap().surface_ids().collect();
            assert_eq!(surfaces.len(), 1);
            if let Some(id) = previous {
                assert!(client.get_surface(id).is_none());
            }
            assert_eq!(u32::from(client.drain_window_updates()[0].width), width);
            previous = Some(surfaces[0]);
        }
        tokio::join!(controller.poll(false), async {
            deliver_graphics(&mut client, &gfx, rx.recv().await.unwrap());
            assert!(matches!(rx.recv().await, Some(ServerEvent::WindowingOrders(_))));
        });
        assert!(client.get_surface(previous.unwrap()).is_none());
        assert_eq!(gfx.lock().unwrap().surface_ids().count(), 0);
    }

    // oracle: mutant a caret repaint sends the entire window width or misses the clipped right edge.
    #[test]
    fn isolated_edits_leave_the_unchanged_middle_of_the_window_alone() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let gfx = controller.gfx.clone().unwrap();
        let mut pixels = [0, 0, 0, 255].repeat(513 * 7);
        let mut paint = |pixels: &[u8]| {
            let capture = Capture {
                id: 42,
                width: 513,
                height: 7,
                bgra: pixels.to_vec(),
            };
            controller.finish_capture(Instant::now(), Ok(vec![capture]));
            deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
            client.drain_window_updates()
        };
        let _ = paint(&pixels);
        pixels[..4].copy_from_slice(&[1, 2, 3, 255]);
        pixels.last_chunk_mut::<4>().unwrap().copy_from_slice(&[4, 5, 6, 255]);
        let updates = paint(&pixels);
        assert!(updates.iter().all(|u| u.region.right <= 256 || u.region.left > 256));
        let left = updates.iter().find(|u| u.region.left == 0).unwrap();
        assert_eq!(left.data[..4], [3, 2, 1, 255]);
        let right = updates.iter().find(|u| u.region.right == 513).unwrap();
        assert_eq!(right.data.last_chunk::<4>().unwrap(), &[6, 5, 4, 255]);

        // A single available frame must still deliver both edits before the next capture.
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        pixels[..4].copy_from_slice(&[0, 0, 0, 255]);
        pixels.last_chunk_mut::<4>().unwrap().copy_from_slice(&[0, 0, 0, 255]);
        let updates = paint(&pixels);
        let update = updates.last().unwrap();
        assert_eq!(update.data, pixels);
    }

    // oracle: mutant the bottom of a scrolling column lags behind the top despite enough room for both
    #[test]
    fn scrolling_a_narrow_column_updates_the_whole_column_in_one_batch() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let gfx = controller.gfx.clone().unwrap();
        let mut pixels = vec![0; 1200 * 686 * 4];
        let mut paint = |pixels: &[u8]| {
            let capture = Capture {
                id: 42,
                width: 1200,
                height: 686,
                bgra: pixels.to_vec(),
            };
            controller.finish_capture(Instant::now(), Ok(vec![capture]));
            deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
            client.drain_window_updates()
        };
        let _ = paint(&pixels);
        for row in pixels.chunks_exact_mut(1200 * 4) {
            row[64 * 4..65 * 4].copy_from_slice(&[1, 2, 3, 255]);
        }
        let updates = paint(&pixels);
        let mut seen = [false; 686];
        for update in updates {
            let rect = update.region;
            assert!(rect.left <= 64 && 64 < rect.right);
            let stride = usize::from(rect.right - rect.left) * 4;
            for (y, row) in update.data.chunks_exact(stride).enumerate() {
                let start = usize::from(64 - rect.left) * 4;
                assert_eq!(row[start..start + 4], [3, 2, 1, 255]);
                seen[usize::from(rect.top) + y] = true;
            }
        }
        assert!(seen.into_iter().all(|painted| painted));
    }

    // oracle: mutant a sidebar and a scrollbar consume separate frame slots, leaving the bottom stale.
    #[test]
    fn disjoint_scroll_damage_reaches_both_edges_in_one_frame() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let gfx = controller.gfx.clone().unwrap();
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        let blank = || Capture {
            id: 42,
            width: 1024,
            height: 768,
            bgra: [0, 0, 0, 255].repeat(1024 * 768),
        };
        controller.finish_capture(Instant::now(), Ok(vec![blank()]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let _ = client.drain_window_updates();
        let mut capture = blank();
        for row in capture.bgra.chunks_exact_mut(1024 * 4) {
            row[..4].copy_from_slice(&[1, 2, 3, 255]);
            row.last_chunk_mut::<4>().unwrap().copy_from_slice(&[4, 5, 6, 128]);
        }
        controller.finish_capture(Instant::now(), Ok(vec![capture]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        let updates = client.drain_window_updates();
        assert!(
            updates
                .iter()
                .any(|u| u.region.left == 0 && u.data[..4] == [3, 2, 1, 255])
        );
        assert!(updates.iter().any(|u| u.region.right == 1024
            && u.region.bottom == 768
            && u.data.last_chunk::<4>() == Some(&[6, 5, 4, 128])));
    }

    fn connected_avc_controller() -> (Controller, GraphicsPipelineClient, mpsc::UnboundedReceiver<ServerEvent>) {
        struct AvcClient;
        impl GraphicsPipelineHandler for AvcClient {
            fn capabilities(&self) -> Vec<CapabilitySet> {
                vec![CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::empty(),
                }]
            }
        }

        let mut controller = controller();
        controller.generation = current_generation();
        controller.client_status = Some(ClientStatusPdu { flags: 0 });
        let (events, rx) = mpsc::unbounded_channel();
        controller.events = Some(events);
        let mut gfx_server = GraphicsPipelineServer::new(Box::new(controller.gfx_handler.clone()));
        gfx_server.start(1).unwrap();
        let mut client = GraphicsPipelineClient::new(Box::new(AvcClient), None);
        let _ = client.start(1).unwrap();
        let advertise = encode_vec(&ironrdp_egfx::pdu::GfxPdu::CapabilitiesAdvertise(
            ironrdp_egfx::pdu::CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::empty(),
            }]),
        ))
        .unwrap();
        for message in gfx_server.process(1, &advertise).unwrap() {
            client.process(1, &encode_vec(message.as_ref()).unwrap()).unwrap();
        }
        gfx_server.set_max_frames_in_flight(1);
        controller.gfx = Some(Arc::new(Mutex::new(gfx_server)));
        controller.desktop_synchronized();
        (controller, client, rx)
    }

    // oracle: spec MS-RDPEGFX §2.2.4.4 (AVC420 uses 16-aligned surfaces, never drops an encoded P-frame under backpressure)
    #[tokio::test]
    async fn avc420_stream_preserves_encoded_frames_across_backpressure() {
        let (mut controller, mut client, mut rx) = connected_avc_controller();
        let gfx = controller.gfx.clone().unwrap();

        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 0,
            y: 0,
            width: 310,
            height: 230,
        };
        controller.window_orders(&[doc]);
        controller.update_streams(true, |_| {}).unwrap();
        assert_eq!(
            controller.windows[&42].stream.as_ref().unwrap().format(),
            CaptureFormat::Avc420
        );

        let sid = gfx
            .lock()
            .unwrap()
            .create_surface_with_format(320, 240, PixelFormat::ARgb)
            .unwrap();
        let entry = controller.windows.get_mut(&42).unwrap();
        entry.surface = Some((sid, 310, 230));
        let avc_generation = entry.avc_generation;
        let epoch = controller.gfx_handler.epoch();

        // Deliver frame 0 (IDR) so the single flight slot is occupied.
        controller.on_encoded_video(
            controller.generation,
            avc_generation,
            42,
            sid,
            epoch,
            310,
            230,
            Ok(EncodedFrame {
                annex_b: vec![0, 0, 0, 1, 0x65, 0x88],
                is_key_frame: true,
            }),
            Duration::from_millis(5),
        );
        let first_batch = rx.try_recv().expect("IDR batch sent");
        // Complete transport write while withholding the client's FrameAcknowledge (EGFX backpressure).
        let ack_replies = receive_graphics(&mut client, &gfx, first_batch);

        // Frame 1 (P-frame) arrives under backpressure: must stay queued, never dropped.
        controller.on_encoded_video(
            controller.generation,
            avc_generation,
            42,
            sid,
            epoch,
            310,
            230,
            Ok(EncodedFrame {
                annex_b: vec![0, 0, 0, 1, 0x41, 0x9a],
                is_key_frame: false,
            }),
            Duration::from_millis(4),
        );
        assert!(controller.windows[&42].pending_encoded.is_some());
        assert!(rx.try_recv().is_err());

        // Deliver the client's FrameAcknowledge, releasing backpressure.
        send_graphics_replies(&gfx, ack_replies);
        controller.pump_video();
        assert!(controller.windows[&42].pending_encoded.is_none());
        assert!(
            rx.try_recv().is_ok(),
            "queued P-frame must be sent once backpressure clears"
        );
    }

    // oracle: mutant keeping avc_encoder across retire_stream or accepting stale P-frames desyncs H.264 decoding
    #[test]
    fn retire_stream_resets_avc_encoder_and_discards_stale_encoded_frames() {
        let (mut controller, _client, mut rx) = connected_avc_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 0,
            y: 0,
            width: 310,
            height: 230,
        };
        controller.window_orders(&[doc]);
        let sid = {
            let mut pipeline = gfx.lock().unwrap();
            let sid = pipeline
                .create_surface_with_format(320, 240, PixelFormat::ARgb)
                .unwrap();
            let _ = pipeline.drain_output();
            sid
        };
        let entry = controller.windows.get_mut(&42).unwrap();
        entry.surface = Some((sid, 310, 230));
        entry.avc_encoder = Some(Arc::new(Mutex::new(None)));
        entry.encoding = true;
        let stale_gen = entry.avc_generation;
        let epoch = controller.gfx_handler.epoch();

        // Retiring the stream must drop the encoder and advance its generation.
        entry.retire_stream();
        assert!(entry.avc_encoder.is_none());
        assert_ne!(entry.avc_generation, stale_gen);

        // A stale P-frame from the retired encoder completes on the same surface dimensions.
        controller.on_encoded_video(
            controller.generation,
            stale_gen,
            42,
            sid,
            epoch,
            310,
            230,
            Ok(EncodedFrame {
                annex_b: vec![0, 0, 0, 1, 0x41, 0x9a],
                is_key_frame: false,
            }),
            Duration::from_millis(3),
        );
        assert!(!controller.windows[&42].encoding);
        assert!(controller.windows[&42].pending_encoded.is_none());
        assert_eq!(gfx.lock().unwrap().frames_in_flight(), 0);
        assert!(
            rx.try_recv().is_err(),
            "stale P-frame from retired encoder must not be sent"
        );
    }

    // oracle: mutant deleting preview before AVC420 submission succeeds drops the resize preview under backpressure
    #[test]
    fn avc420_backpressured_frame_preserves_resize_preview_until_submitted() {
        let (mut controller, mut client, mut rx) = connected_avc_controller();
        let gfx = controller.gfx.clone().unwrap();
        let mut doc = window(42, 0);
        doc.bounds = Bounds {
            x: 0,
            y: 0,
            width: 310,
            height: 230,
        };
        controller.window_orders(&[doc]);
        let (preview_sid, replacement_sid) = {
            let mut pipeline = gfx.lock().unwrap();
            let preview_sid = pipeline
                .create_surface_with_format(256, 208, PixelFormat::ARgb)
                .unwrap();
            let replacement_sid = pipeline
                .create_surface_with_format(320, 240, PixelFormat::ARgb)
                .unwrap();
            (preview_sid, replacement_sid)
        };
        let epoch = controller.gfx_handler.epoch();

        // Occupy the single in-flight frame slot on the preview surface.
        {
            let entry = controller.windows.get_mut(&42).unwrap();
            entry.surface = Some((preview_sid, 250, 200));
        }
        let gen0 = controller.windows[&42].avc_generation;
        controller.on_encoded_video(
            controller.generation,
            gen0,
            42,
            preview_sid,
            epoch,
            250,
            200,
            Ok(EncodedFrame {
                annex_b: vec![0, 0, 0, 1, 0x65, 0x88],
                is_key_frame: true,
            }),
            Duration::from_millis(5),
        );
        let first_batch = rx.try_recv().expect("preview frame sent");
        let ack_replies = receive_graphics(&mut client, &gfx, first_batch);

        // Simulate an in-progress resize whose replacement IDR arrives while backpressured.
        let preview = ResizePreview {
            surface_id: preview_sid,
            width: 250,
            height: 200,
            avc_ready: false,
        };
        {
            let entry = controller.windows.get_mut(&42).unwrap();
            entry.preview = Some(preview);
            entry.surface = Some((replacement_sid, 310, 230));
            entry.reset_avc_encoder();
        }
        let gen1 = controller.windows[&42].avc_generation;
        controller.on_encoded_video(
            controller.generation,
            gen1,
            42,
            replacement_sid,
            epoch,
            310,
            230,
            Ok(EncodedFrame {
                annex_b: vec![0, 0, 0, 1, 0x65, 0x99],
                is_key_frame: true,
            }),
            Duration::from_millis(5),
        );
        assert_eq!(
            controller.windows[&42].preview,
            Some(preview),
            "preview must remain mapped while replacement submission is backpressured"
        );
        assert!(controller.windows[&42].pending_encoded.is_some());

        // Once FrameAcknowledge arrives, the replacement IDR submits; with a 1-frame window the
        // swap frame waits for that IDR's acknowledgement before retiring the preview.
        send_graphics_replies(&gfx, ack_replies);
        controller.pump_video();
        assert!(controller.windows[&42].pending_encoded.is_none());
        assert_eq!(
            controller.windows[&42].preview,
            Some(ResizePreview {
                avc_ready: true,
                ..preview
            })
        );
        let replacement_batch = rx.try_recv().expect("replacement IDR sent");
        let replacement_acks = receive_graphics(&mut client, &gfx, replacement_batch);

        // Once the replacement IDR is acknowledged, finish_resize sends a 1:1 scaled mapping
        // for the unpadded (310x230) region wrapped in StartFrame..EndFrame and deletes preview_sid.
        send_graphics_replies(&gfx, replacement_acks);
        controller.pump_video();
        assert!(controller.windows[&42].preview.is_none());
        let swap_batch = rx.try_recv().expect("swap frame sent");
        let swap_pdus = decode_graphics_batch(&gfx, swap_batch);
        assert!(
            swap_pdus.iter().any(|pdu| matches!(
                pdu,
                ironrdp_egfx::pdu::GfxPdu::MapSurfaceToScaledWindow(map)
                    if map.surface_id == replacement_sid
                        && map.mapped_width == 310
                        && map.mapped_height == 230
                        && map.target_width == 310
                        && map.target_height == 230
            )),
            "expected 1:1 unpadded MapSurfaceToScaledWindow swap, got {swap_pdus:?}"
        );
        assert!(
            swap_pdus.iter().any(|pdu| matches!(
                pdu,
                ironrdp_egfx::pdu::GfxPdu::DeleteSurface(del) if del.surface_id == preview_sid
            )),
            "expected preview surface deletion, got {swap_pdus:?}"
        );
    }

    // oracle: mutant calling send_graphics while graphics_permit is busy fails with no permits available
    #[tokio::test]
    async fn flush_pending_graphics_waits_for_in_flight_write_before_surface_deletion() {
        let (mut controller, _client, mut rx) = connected_controller();
        let gfx = controller.gfx.clone().unwrap();
        let sid = gfx
            .lock()
            .unwrap()
            .create_surface_with_format(64, 64, PixelFormat::ARgb)
            .unwrap();
        // Start an initial write that holds the sole graphics write permit.
        controller.send_graphics(Vec::new()).unwrap();
        let first = rx.try_recv().expect("initial CreateSurface batch queued");
        assert!(controller.pending_graphics.is_some());

        // Queue a surface deletion while the previous graphics write is still in flight.
        gfx.lock().unwrap().delete_surface(sid);

        // Complete the first write concurrently so flush_pending_graphics unblocks cleanly.
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            if let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { completion, permit, .. }) = first {
                drop(permit);
                let _ = completion.send(());
            }
        });

        controller
            .flush_pending_graphics(Instant::now() + Duration::from_secs(1))
            .await
            .expect("surface deletion must wait for the in-flight graphics write");
        assert!(
            rx.try_recv().is_ok(),
            "DeleteSurface batch must be flushed once the previous write completes"
        );
        assert!(controller.client_status.is_some());
    }

    // oracle: mutant a changing first strip starves the bottom rows or the other window
    #[test]
    fn busy_windows_repaint_to_the_last_row_one_frame_at_a_time() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0), window(43, 0)]);
        let gfx = controller.gfx.clone().unwrap();
        gfx.lock().unwrap().set_max_frames_in_flight(1);
        for value in 1..=4 {
            // Vary color deltas and opacity so neither plane compresses enough to bypass strip rotation.
            let mut bgra = Vec::with_capacity(256 * 481 * 4);
            for y in (1..=u8::MAX).cycle().take(481) {
                for x in 0..=u8::MAX {
                    let color = x.wrapping_mul(y).wrapping_add(value);
                    bgra.extend_from_slice(&[color, color, color, x]);
                }
            }
            let captures = [42, 43]
                .into_iter()
                .map(|id| Capture {
                    id,
                    width: 256,
                    height: 481,
                    bgra: bgra.clone(),
                })
                .collect();
            controller.finish_capture(Instant::now(), Ok(captures));
            deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());
        }
        // A newly mapped surface can include blank rows in its first compositor update.
        let windows: std::collections::BTreeSet<_> = client
            .drain_window_updates()
            .into_iter()
            .filter(|update| update.region.bottom == 481 && update.data[update.data.len() - 4] != 0)
            .map(|update| update.window_id)
            .collect();
        assert_eq!(windows.len(), 2);
    }

    fn deliver_graphics(client: &mut GraphicsPipelineClient, gfx: &GfxServerHandle, event: ServerEvent) {
        send_graphics_replies(gfx, receive_graphics(client, gfx, event));
    }

    fn send_graphics_replies(gfx: &GfxServerHandle, replies: Vec<ironrdp_dvc::DvcMessage>) {
        for reply in replies {
            let responses = gfx
                .lock()
                .unwrap()
                .process(1, &encode_vec(reply.as_ref()).unwrap())
                .unwrap();
            assert!(
                responses.is_empty(),
                "FrameAcknowledge replies must not drain queued server EGFX output"
            );
        }
    }

    fn receive_graphics(
        client: &mut GraphicsPipelineClient,
        gfx: &GfxServerHandle,
        event: ServerEvent,
    ) -> Vec<ironrdp_dvc::DvcMessage> {
        receive_graphics_with_bytes(client, gfx, event).0
    }

    fn receive_graphics_with_bytes(
        client: &mut GraphicsPipelineClient,
        gfx: &GfxServerHandle,
        event: ServerEvent,
    ) -> (Vec<ironrdp_dvc::DvcMessage>, usize) {
        let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion {
            completion,
            permit,
            is_current,
        }) = event
        else {
            panic!("expected a graphics write");
        };
        assert!(is_current());
        let (channel_id, output) = {
            let mut gfx = gfx.lock().unwrap();
            (gfx.channel_id().unwrap(), gfx.drain_output())
        };
        let messages =
            ironrdp_dvc::encode_dvc_messages(channel_id, output, ironrdp_svc::ChannelFlags::empty()).unwrap();
        let bytes: usize = messages.iter().map(|m| m.encode_unframed_pdu().unwrap().len()).sum();
        let mut replies = Vec::new();
        let mut payload = Vec::new();
        let mut length = 0;
        for message in messages {
            let packet = decode::<DrdynvcServerPdu>(&message.encode_unframed_pdu().unwrap()).unwrap();
            match packet {
                DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirst(first)) => {
                    length = usize::try_from(first.length()).unwrap();
                    payload = first.into_data();
                }
                DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(data)) => payload.extend_from_slice(data.data()),
                _ => panic!("expected graphics data"),
            }
            if payload.len() < length {
                continue;
            }
            replies.extend(client.process(1, &payload).unwrap());
            payload.clear();
            length = 0;
        }
        assert!(payload.is_empty());
        drop(permit);
        completion.send(()).unwrap();
        (replies, bytes)
    }

    fn decode_graphics_batch(gfx: &GfxServerHandle, event: ServerEvent) -> Vec<ironrdp_egfx::pdu::GfxPdu> {
        let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion {
            completion,
            permit,
            is_current,
        }) = event
        else {
            panic!("expected a graphics write");
        };
        assert!(is_current());
        let (channel_id, output) = {
            let mut gfx = gfx.lock().unwrap();
            (gfx.channel_id().unwrap(), gfx.drain_output())
        };
        let messages =
            ironrdp_dvc::encode_dvc_messages(channel_id, output, ironrdp_svc::ChannelFlags::empty()).unwrap();
        let mut decompressor = ironrdp_graphics::zgfx::Decompressor::new();
        let mut pdus = Vec::new();
        let mut payload = Vec::new();
        let mut length = 0;
        for message in messages {
            let packet = decode::<DrdynvcServerPdu>(&message.encode_unframed_pdu().unwrap()).unwrap();
            match packet {
                DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirst(first)) => {
                    length = usize::try_from(first.length()).unwrap();
                    payload = first.into_data();
                }
                DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(data)) => payload.extend_from_slice(data.data()),
                _ => panic!("expected graphics data"),
            }
            if payload.len() < length {
                continue;
            }
            let mut decoded = Vec::new();
            decompressor.decompress(&payload, &mut decoded).unwrap();
            let mut cursor = ironrdp_core::ReadCursor::new(&decoded);
            while !cursor.is_empty() {
                pdus.push(<ironrdp_egfx::pdu::GfxPdu as ironrdp_core::Decode>::decode(&mut cursor).unwrap());
            }
            payload.clear();
            length = 0;
        }
        assert!(payload.is_empty());
        drop(permit);
        completion.send(()).unwrap();
        pdus
    }

    // oracle: spec MS-RDPEGFX §3.2.5.18 Processing an RDPGFX_CAPS_ADVERTISE_PDU message
    #[test]
    fn graphics_reset_retires_an_unwritten_batch_before_surface_ids_restart() {
        let (mut controller, mut client, mut rx) = connected_controller();
        controller.window_orders(&[window(42, 0)]);
        let capture = || Capture {
            id: 42,
            width: 1,
            height: 1,
            bgra: vec![1, 2, 3, 0],
        };
        controller.finish_capture(Instant::now(), Ok(vec![capture()]));
        {
            let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { is_current, .. }) = rx.try_recv().unwrap()
            else {
                panic!("missing initial graphics write");
            };
            assert!(is_current());
            let advertise = encode_vec(&client.request_protocol_reset().unwrap()).unwrap();
            let mut gfx = controller.gfx.as_ref().unwrap().lock().unwrap();
            for message in gfx.process(1, &advertise).unwrap() {
                client.process(1, &encode_vec(message.as_ref()).unwrap()).unwrap();
            }
            assert!(!is_current());
        }
        controller.finish_capture(Instant::now(), Ok(vec![capture()]));
        assert!(matches!(
            rx.try_recv(),
            Ok(ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion { .. }))
        ));
    }

    // oracle: spec MS-RDPEGFX §3.1.9.1.2 (ZGFX sliding history order must match wire order)
    // oracle: mutant draining DeleteSurface during FrameAcknowledge or compressing stale pre-reset batches desynchronizes ZGFX
    #[test]
    fn zgfx_history_stays_in_sync_across_frame_ack_delete_surface_and_readvertise() {
        let (mut controller, mut client, mut rx) =
            connected_controller_with_compression(ironrdp_graphics::zgfx::CompressionMode::Auto);
        let gfx = controller.gfx.clone().unwrap();

        let doc = window(42, 0);
        let popup = window(43, 0);
        controller.window_orders(&[doc.clone(), popup]);
        let paint = |id: u32, shade: u8| Capture {
            id,
            width: 32,
            height: 32,
            bgra: [shade, shade.wrapping_add(17), shade.wrapping_add(53), 255].repeat(32 * 32),
        };

        // Frame 0: paint both windows and deliver to client, holding back the second frame's ack.
        controller.finish_capture(Instant::now(), Ok(vec![paint(42, 10), paint(43, 20)]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().unwrap());

        // Frame 1: repaint window 42 (leaving a FlushWithCompletion pending on rx while holding the sole permit).
        controller.finish_capture(Instant::now(), Ok(vec![paint(42, 30), paint(43, 20)]));
        let frame1_event = rx.try_recv().expect("frame 1 flush queued");
        let frame1_replies = receive_graphics(&mut client, &gfx, frame1_event);

        // Frame 2: repaint window 42 again (now queued on rx, not yet drained on the connection task).
        controller.finish_capture(Instant::now(), Ok(vec![paint(42, 40), paint(43, 20)]));
        let frame2_event = rx.try_recv().expect("frame 2 flush queued");

        // Close window 43 while frame 2's FlushWithCompletion is still in flight: DeleteSurface queues in gfx.
        controller.window_orders(&[doc]);

        // Frame 1's FrameAcknowledge arrives before frame 2 flushes; it must not steal DeleteSurface out of order.
        send_graphics_replies(&gfx, frame1_replies);

        // Now deliver frame 2 (which carries both frame 2 and DeleteSurface in wire order) under ZGFX Auto mode.
        deliver_graphics(&mut client, &gfx, frame2_event);

        // Next, queue frame 3 without draining it, then trigger a mid-session CapabilitiesAdvertise reset.
        controller.finish_capture(Instant::now(), Ok(vec![paint(42, 50)]));
        let stale_event = rx.try_recv().expect("frame 3 flush queued");
        let ServerEvent::Egfx(EgfxServerMessage::FlushWithCompletion {
            is_current,
            permit,
            completion,
        }) = stale_event
        else {
            panic!("expected FlushWithCompletion");
        };
        assert!(is_current());
        let advertise = encode_vec(&client.request_protocol_reset().unwrap()).unwrap();
        let confirm_messages = gfx.lock().unwrap().process(1, &advertise).unwrap();
        assert!(!is_current());
        drop(permit);
        drop(completion);
        for message in confirm_messages {
            client.process(1, &encode_vec(message.as_ref()).unwrap()).unwrap();
        }

        // Post-reset repaint must decompress cleanly with the same client ZGFX history.
        controller.finish_capture(Instant::now(), Ok(vec![paint(42, 60)]));
        deliver_graphics(&mut client, &gfx, rx.try_recv().expect("post-reset flush"));
    }

    // oracle: spec MS-RDPEGFX §3.2.5.18 Processing an RDPGFX_CAPS_ADVERTISE_PDU message
    // oracle: spec MS-RDPEGFX §2.2.2.20 RDPGFX_MAP_SURFACE_TO_WINDOW_PDU
    #[test]
    fn graphics_readvertisement_repaints_unchanged_windows() {
        let (mut controller, mut client, mut rx) = connected_controller();
        let orders = controller.window_orders(&[window(42, 0), window(43, 0)]);
        let ids: BTreeMap<_, _> = orders
            .iter()
            .filter_map(|order| {
                let WindowingOrder::Window(window) = order else {
                    return None;
                };
                let WindowOrderBody::State(state) = &window.body else {
                    return None;
                };
                Some((state.title.as_deref()?, u64::from(window.window_id)))
            })
            .collect();
        for (round, native_ids) in [[42, 43], [43, 42]].into_iter().enumerate() {
            if round != 0 {
                let advertise = encode_vec(&client.request_protocol_reset().unwrap()).unwrap();
                let mut gfx = controller.gfx.as_ref().unwrap().lock().unwrap();
                for message in gfx.process(1, &advertise).unwrap() {
                    client.process(1, &encode_vec(message.as_ref()).unwrap()).unwrap();
                }
            }
            assert!(client.is_active());
            let captures = native_ids
                .into_iter()
                .map(|id| Capture {
                    id,
                    width: 1,
                    height: 1,
                    bgra: vec![1, 2, u8::try_from(id).unwrap(), 128],
                })
                .collect();
            controller.finish_capture(Instant::now(), Ok(captures));
            deliver_graphics(&mut client, controller.gfx.as_ref().unwrap(), rx.try_recv().unwrap());
            let pixels: BTreeMap<_, _> = client
                .drain_window_updates()
                .into_iter()
                .map(|update| (update.window_id, update.data))
                .collect();
            assert_eq!(pixels[&ids["42"]], [42, 2, 1, 128]);
            assert_eq!(pixels[&ids["43"]], [43, 2, 1, 128]);
        }
    }

    // oracle: spec Apple Developer Documentation, NSWindow.Level §Discussion
    // oracle: spec MS-RDPERP §2.2.1.3.3.2.1 Actively Monitored Desktop
    // oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdprail.c
    #[test]
    fn higher_level_windows_are_first_in_rail_z_order() {
        let windows = [window(1, 0), window(2, 25)];

        assert_eq!(topmost_first_window_ids(&windows), [2, 1]);
    }

    // oracle: reference Quartz HID and combined session state retain virtual key 0 after a Unicode press
    #[test]
    fn disconnect_releases_held_unicode_and_physical_keys() {
        let mut pressed = PressedKeys::default();
        pressed.record(
            InputEvent::Key {
                keycode: 0x38,
                pressed: true,
            },
            false,
        );
        let unicode = |pressed| InputEvent::Unicode {
            units: [0xD83E, 0xDDEA],
            len: 2,
            pressed,
        };
        pressed.record(unicode(true), false);
        assert!(pressed.release_events().any(|event| event == unicode(false)));

        pressed.record(unicode(false), false);
        assert_eq!(
            pressed.release_events().collect::<Vec<_>>(),
            vec![InputEvent::Key {
                keycode: 0x38,
                pressed: false,
            }]
        );
    }

    // oracle: spec MS-RDPBCGR §2.2.8.1.1.3.1.1.5 Synchronize Event (TS_SYNC_EVENT) resets server key state to all keys up.
    #[test]
    fn synchronize_releases_held_keys_and_updates_caps_lock() {
        let mut input = InputState::default();
        input.pressed_keys.record(
            InputEvent::Key {
                keycode: 0x3A,
                pressed: true,
            },
            false,
        );
        input.pressed_keys.record(
            InputEvent::Unicode {
                units: [0x0041, 0],
                len: 1,
                pressed: true,
            },
            false,
        );
        input.high_surrogates[1] = Some(0xD83E);

        assert!(
            input
                .keyboard(KeyboardEvent::Synchronize(SynchronizeFlags::CAPS_LOCK))
                .is_none()
        );
        assert!(input.pressed_keys.release_events().next().is_none());
        assert_eq!(input.high_surrogates, [None; 2]);
        assert!(input.pressed_keys.caps_lock);

        assert!(
            input
                .keyboard(KeyboardEvent::Synchronize(SynchronizeFlags::empty()))
                .is_none()
        );
        assert!(!input.pressed_keys.caps_lock);
    }

    // oracle: spec MS-RDPERP §3.3.5.2.5.1 Processing Activate PDU when focus switches to a local client window.
    #[tokio::test]
    async fn local_focus_releases_held_keys() {
        let mut controller = controller();
        controller.desktop_synchronized();
        controller.marker = Some(99);
        controller.alt_owner = Some(42);
        controller.input.pressed_keys.record(
            InputEvent::Key {
                keycode: 0x3A,
                pressed: true,
            },
            false,
        );

        controller
            .on_rail(RailPdu::Activate(ironrdp_rail::ActivatePdu {
                window_id: 99,
                enabled: true,
            }))
            .await;

        assert!(controller.local_focus);
        assert!(controller.alt_owner.is_none());
        assert!(controller.input.pressed_keys.release_events().next().is_none());
    }

    #[test]
    // oracle: scaffold
    fn pressed_mouse_buttons_generate_release_events() {
        assert_eq!(
            mouse_button_release_events(0b111, (12, 34)),
            vec![
                InputEvent::Button {
                    x: 12.0,
                    y: 34.0,
                    button: Button::Left,
                    pressed: false,
                },
                InputEvent::Button {
                    x: 12.0,
                    y: 34.0,
                    button: Button::Right,
                    pressed: false,
                },
                InputEvent::Button {
                    x: 12.0,
                    y: 34.0,
                    button: Button::Middle,
                    pressed: false,
                },
            ]
        );
    }

    // oracle: mutant running apps are adopted without --publish-running, before desktop sync, or including the launcher
    #[test]
    fn publish_running_adopts_only_eligible_dock_apps_after_sync() {
        let mut controller = controller();
        let now = Instant::now();
        controller.desktop_hooked = true;
        controller.adopt_running_apps(now, || vec![(10, "com.apple.TextEdit".into())], |_| None);
        assert!(controller.apps.is_empty());

        Arc::get_mut(&mut controller.config).unwrap().publish_running = true;
        controller.desktop_hooked = false;
        controller.adopt_running_apps(now, || vec![(10, "com.apple.TextEdit".into())], |_| None);
        assert!(controller.apps.is_empty());

        controller.desktop_hooked = true;
        let mut icon_lookups = Vec::new();
        controller.adopt_running_apps(
            now,
            || {
                vec![
                    (0, "com.apple.Invalid".into()),
                    (11, String::new()),
                    (12, launcher::BUNDLE_ID.into()),
                    (13, "com.apple.TextEdit".into()),
                    (14, "com.apple.finder".into()),
                ]
            },
            |pid| {
                icon_lookups.push(pid);
                None
            },
        );
        assert_eq!(icon_lookups, vec![13, 14]);
        assert_eq!(controller.apps.len(), 2);
        assert_eq!(controller.apps[&13].bundle_id, "com.apple.TextEdit");
        assert_eq!(controller.apps[&14].bundle_id, "com.apple.finder");

        // Within the 1s throttle window, no scan runs.
        controller.adopt_running_apps(
            now + Duration::from_millis(500),
            || panic!("throttled scan should not run"),
            |_| None,
        );

        // After the throttle window, already-adopted PIDs are not re-fetched while newly launched ones are added.
        controller.adopt_running_apps(
            now + Duration::from_secs(1),
            || vec![(13, "com.apple.TextEdit".into()), (15, "com.apple.Safari".into())],
            |pid| {
                icon_lookups.push(pid);
                None
            },
        );
        assert_eq!(icon_lookups, vec![13, 14, 15]);
        assert_eq!(controller.apps[&15].bundle_id, "com.apple.Safari");

        // Reconnecting clears the throttle so the new client adopts immediately.
        controller.reset_connection();
        controller.desktop_hooked = true;
        controller.adopt_running_apps(
            now + Duration::from_millis(1200),
            || vec![(16, "com.apple.Terminal".into())],
            |pid| {
                icon_lookups.push(pid);
                None
            },
        );
        assert_eq!(icon_lookups, vec![13, 14, 15, 16]);
        assert_eq!(controller.apps[&16].bundle_id, "com.apple.Terminal");
    }

    pub(super) fn window(id: u32, layer: i64) -> NativeWindow {
        NativeWindow {
            id,
            pid: 1,
            owner: None,
            layer,
            bounds: Bounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            minimized: false,
            title: Some(id.to_string()),
        }
    }
}
