//! Public macOS APIs used to launch, observe, capture, and control published applications.
//!
//! Every function here acts on the logged-in user's desktop.
//! Capture needs Screen Recording permission, and input and window control need Accessibility permission;
//! a missing permission is reported as an error, never bypassed.

use core::ffi::c_void;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context as _, anyhow, bail, ensure};
use block2::RcBlock;
use objc2::AnyThread as _;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType, CGPoint, CGSize};
use objc2_core_graphics::{
    CGDataProvider, CGDisplayBounds, CGEvent, CGEventTapLocation, CGEventType, CGImage, CGMainDisplayID, CGMouseButton,
    CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess, CGScrollEventUnit, CGWindowListCopyWindowInfo,
    CGWindowListOption, kCGNullWindowID, kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName,
    kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
};
use tokio::sync::oneshot;

const WINDOW_ACTION_MATCH_TIMEOUT: Duration = Duration::from_secs(2);
const WINDOW_ACTION_MATCH_INTERVAL: Duration = Duration::from_millis(100);

/// Reads a CoreGraphics window-list key constant.
macro_rules! window_key {
    ($key:ident) => {
        // SAFETY: CoreGraphics window-list keys are immutable CFString statics.
        unsafe { $key }
    };
}

/// Privacy permissions the server depends on, as macOS reports them for this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Permissions {
    pub(crate) screen_capture: bool,
    pub(crate) accessibility: bool,
    pub(crate) post_events: bool,
}

impl Permissions {
    pub(crate) fn query() -> Self {
        Self {
            screen_capture: CGPreflightScreenCaptureAccess(),
            // SAFETY: takes no arguments and only reads this process's trust state.
            accessibility: unsafe { AXIsProcessTrusted() },
            post_events: CGPreflightPostEventAccess(),
        }
    }

    pub(crate) fn control_allowed(self) -> bool {
        self.accessibility && self.post_events
    }
}

/// A rectangle in global display points, origin at the top left of the main display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// A window belonging to a published application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeWindow {
    pub(crate) id: u32,
    pub(crate) pid: i32,
    /// Window server level: 0 for document windows, higher for menus, popups, and panels.
    pub(crate) layer: i64,
    pub(crate) bounds: Bounds,
    /// Off screen: minimized, hidden, or on another Space.
    pub(crate) minimized: bool,
    /// Available only with Screen Recording permission.
    pub(crate) title: Option<String>,
}

/// Main display size in points, which is also the RDP desktop size.
pub(crate) fn main_display_size() -> (u16, u16) {
    let bounds = CGDisplayBounds(CGMainDisplayID());
    (clamp_u16(bounds.size.width), clamp_u16(bounds.size.height))
}

/// Lists the windows owned by `pids`, on-screen windows topmost first.
pub(crate) fn list_windows(pids: &[i32]) -> Vec<NativeWindow> {
    if pids.is_empty() {
        return Vec::new();
    }
    // Off-screen windows are listed too, so that a minimized window is not mistaken for a closed one.
    let options = CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: CFArray and NSArray are toll-free bridged, and the window list holds dictionaries.
    let list: &NSArray<NSDictionary<NSString, objc2::runtime::AnyObject>> =
        unsafe { &*(core::ptr::from_ref::<CFArray>(&list).cast()) };

    let mut windows = Vec::new();
    for entry in list.iter() {
        let Some(pid) = number(&entry, cf_key(window_key!(kCGWindowOwnerPID))).and_then(|n| i32::try_from(n).ok())
        else {
            continue;
        };
        if !pids.contains(&pid) {
            continue;
        }
        let Some(id) = number(&entry, cf_key(window_key!(kCGWindowNumber))).and_then(|n| u32::try_from(n).ok()) else {
            continue;
        };
        let layer = number(&entry, cf_key(window_key!(kCGWindowLayer))).unwrap_or(0);
        let Some(bounds) = bounds(&entry) else {
            continue;
        };
        if bounds.width == 0 || bounds.height == 0 {
            continue;
        }
        let on_screen = number(&entry, cf_key(window_key!(kCGWindowIsOnscreen))).is_some_and(|value| value != 0);
        let title = entry
            .objectForKey(cf_key(window_key!(kCGWindowName)))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty());
        windows.push(NativeWindow {
            id,
            pid,
            layer,
            bounds,
            minimized: !on_screen,
            title,
        });
    }
    windows
}

fn cf_key(key: &CFString) -> &NSString {
    // SAFETY: CFString and NSString are toll-free bridged.
    unsafe { &*(core::ptr::from_ref(key).cast()) }
}

fn number(entry: &NSDictionary<NSString, objc2::runtime::AnyObject>, key: &NSString) -> Option<i64> {
    let value = entry.objectForKey(key)?;
    let value = value.downcast::<NSNumber>().ok()?;
    Some(value.longLongValue())
}

fn bounds(entry: &NSDictionary<NSString, objc2::runtime::AnyObject>) -> Option<Bounds> {
    let value = entry.objectForKey(cf_key(window_key!(kCGWindowBounds)))?;
    let dict = value.downcast::<NSDictionary>().ok()?;
    // SAFETY: the bounds dictionary maps NSString keys to NSNumber values.
    let dict: &NSDictionary<NSString, objc2::runtime::AnyObject> = unsafe { &*(Retained::as_ptr(&dict).cast()) };
    let field = |name: &str| -> Option<f64> {
        let value = dict.objectForKey(&NSString::from_str(name))?;
        Some(value.downcast::<NSNumber>().ok()?.doubleValue())
    };
    Some(Bounds {
        x: round_i32(field("X")?),
        y: round_i32(field("Y")?),
        width: round_u32(field("Width")?),
        height: round_u32(field("Height")?),
    })
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "display sizes are small positive point values"
)]
fn clamp_u16(value: f64) -> u16 {
    value.round().clamp(1.0, f64::from(u16::MAX)) as u16
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "float-to-int `as` saturates, and window coordinates in points are far inside i32"
)]
fn round_i32(value: f64) -> i32 {
    value.round() as i32
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "float-to-int `as` saturates, and negative sizes are clamped to zero first"
)]
fn round_u32(value: f64) -> u32 {
    value.round().max(0.0) as u32
}

/// Launches or reopens the application with `bundle_id` and returns its process ID.
///
/// macOS applications are single-instance, so reopening a running application activates it rather than starting
/// another copy, and a reconnecting client does not duplicate the application.
pub(crate) async fn launch(bundle_id: &str) -> anyhow::Result<i32> {
    let status = tokio::task::spawn_blocking({
        let bundle_id = bundle_id.to_owned();
        move || Command::new("/usr/bin/open").arg("-b").arg(bundle_id).status()
    })
    .await
    .context("launch task failed")?
    .context("failed to run /usr/bin/open")?;
    ensure!(status.success(), "open -b {bundle_id} failed with {status}");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(pid) = running_pid(bundle_id) {
            return Ok(pid);
        }
        if Instant::now() >= deadline {
            bail!("{bundle_id} did not start within 15 seconds");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Returns the process ID of the running application with `bundle_id`, if any.
pub(crate) fn running_pid(bundle_id: &str) -> Option<i32> {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id));
    apps.iter()
        .find(|app| !app.isTerminated())
        .map(|app| app.processIdentifier())
}

/// Whether `pid` is still a running application.
pub(crate) fn is_running(pid: i32) -> bool {
    running_application(pid).is_some_and(|app| !app.isTerminated())
}

fn running_application(pid: i32) -> Option<Retained<NSRunningApplication>> {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
}

/// Brings `pid` to the front so that injected input reaches it.
pub(crate) fn activate(pid: i32) -> anyhow::Result<()> {
    let app = running_application(pid).ok_or_else(|| anyhow!("process {pid} is not a running application"))?;
    let activated = app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
    ensure!(activated, "macOS refused to activate process {pid}");
    Ok(())
}

/// A window control request applied through Accessibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowAction {
    Raise,
    Move(Bounds),
    Minimize,
    Restore,
    Close,
    Zoom,
}

/// Applies `action` to the Accessibility window of `window`.
///
/// The Accessibility window is identified by its owner, bounds, and title, because public APIs expose no mapping
/// from a window server number to an Accessibility element; an ambiguous match is an error rather than a guess.
pub(crate) async fn window_action(window: &NativeWindow, action: WindowAction) -> anyhow::Result<()> {
    let deadline = Instant::now() + WINDOW_ACTION_MATCH_TIMEOUT;
    let window_id = window.id;
    loop {
        // Refresh the snapshot because bounds and title can change while Accessibility exposes the new window.
        if let Some(current) = list_windows(&[window.pid])
            .into_iter()
            .find(|current| current.id == window_id)
        {
            if window_action_once(&current, action)? {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            bail!("no Accessibility window matches window {window_id}");
        }
        tokio::time::sleep(WINDOW_ACTION_MATCH_INTERVAL.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

fn window_action_once(window: &NativeWindow, action: WindowAction) -> anyhow::Result<bool> {
    ensure!(
        Permissions::query().accessibility,
        "Accessibility permission is not granted"
    );
    // SAFETY: creating an application element has no preconditions.
    let app = unsafe { AXUIElement::new_application(window.pid) };
    let windows = ax_attribute(&app, "AXWindows").context("read AXWindows")?;
    // SAFETY: AXWindows is a CFArray of AXUIElement.
    let windows: &CFArray<AXUIElement> = unsafe { &*(core::ptr::from_ref::<CFType>(&windows).cast()) };

    let mut matches = Vec::new();
    for element in windows.iter() {
        let Ok(position) = ax_point(&element, "AXPosition") else {
            continue;
        };
        let Ok(size) = ax_size(&element, "AXSize") else {
            continue;
        };
        let same_bounds = (round_i32(position.x), round_i32(position.y)) == (window.bounds.x, window.bounds.y)
            && (round_u32(size.width), round_u32(size.height)) == (window.bounds.width, window.bounds.height);
        if !same_bounds {
            continue;
        }
        if let Some(title) = &window.title {
            if ax_string(&element, "AXTitle").is_some_and(|ax_title| &ax_title != title) {
                continue;
            }
        }
        matches.push(element);
    }
    let element = match matches.as_slice() {
        [element] => element,
        [] => return Ok(false),
        _ => bail!("{} Accessibility windows match window {}", matches.len(), window.id),
    };

    match action {
        WindowAction::Raise => {
            activate(window.pid)?;
            ax_perform(element, "AXRaise")
        }
        WindowAction::Move(bounds) => {
            ax_set_point(
                element,
                "AXPosition",
                CGPoint::new(f64::from(bounds.x), f64::from(bounds.y)),
            )?;
            ax_set_size(
                element,
                "AXSize",
                CGSize::new(f64::from(bounds.width), f64::from(bounds.height)),
            )
        }
        WindowAction::Minimize => ax_set_bool(element, "AXMinimized", true),
        WindowAction::Restore => ax_set_bool(element, "AXMinimized", false),
        WindowAction::Close => ax_press_button(element, "AXCloseButton"),
        WindowAction::Zoom => ax_press_button(element, "AXZoomButton"),
    }?;
    Ok(true)
}

fn ax_check(error: AXError, what: &str) -> anyhow::Result<()> {
    ensure!(error == AXError::Success, "{what} failed with AXError {}", error.0);
    Ok(())
}

fn ax_attribute(element: &AXUIElement, name: &'static str) -> anyhow::Result<CFRetained<CFType>> {
    let mut value: *const CFType = core::ptr::null();
    // SAFETY: `value` is a valid out pointer, and a successful call returns an owned reference.
    let error = unsafe { element.copy_attribute_value(&CFString::from_static_str(name), NonNull::from(&mut value)) };
    ax_check(error, name)?;
    let value = NonNull::new(value.cast_mut()).ok_or_else(|| anyhow!("{name} is empty"))?;
    // SAFETY: the copy rule transfers ownership of `value`.
    Ok(unsafe { CFRetained::from_raw(value) })
}

fn ax_value<T: Default>(element: &AXUIElement, name: &'static str, kind: AXValueType) -> anyhow::Result<T> {
    let value = ax_attribute(element, name)?;
    let value = value
        .downcast_ref::<AXValue>()
        .ok_or_else(|| anyhow!("{name} is not an AXValue"))?;
    let mut out = T::default();
    // SAFETY: `out` matches `kind`, so AXValueGetValue writes a value of its type.
    let ok = unsafe { value.value(kind, NonNull::from(&mut out).cast::<c_void>()) };
    ensure!(ok, "{name} has an unexpected value type");
    Ok(out)
}

fn ax_point(element: &AXUIElement, name: &'static str) -> anyhow::Result<CGPoint> {
    ax_value(element, name, AXValueType::CGPoint)
}

fn ax_size(element: &AXUIElement, name: &'static str) -> anyhow::Result<CGSize> {
    ax_value(element, name, AXValueType::CGSize)
}

fn ax_string(element: &AXUIElement, name: &'static str) -> Option<String> {
    let value = ax_attribute(element, name).ok()?;
    value.downcast_ref::<CFString>().map(ToString::to_string)
}

fn ax_set(element: &AXUIElement, name: &'static str, value: &CFType) -> anyhow::Result<()> {
    // SAFETY: `value` is a valid CF object of the attribute's type.
    let error = unsafe { element.set_attribute_value(&CFString::from_static_str(name), value) };
    ax_check(error, name)
}

fn ax_set_point(element: &AXUIElement, name: &'static str, mut point: CGPoint) -> anyhow::Result<()> {
    // SAFETY: `point` is a CGPoint, as the type tag says.
    let value = unsafe { AXValue::new(AXValueType::CGPoint, NonNull::from(&mut point).cast()) }
        .ok_or_else(|| anyhow!("create {name} value"))?;
    ax_set(element, name, &value)
}

fn ax_set_size(element: &AXUIElement, name: &'static str, mut size: CGSize) -> anyhow::Result<()> {
    // SAFETY: `size` is a CGSize, as the type tag says.
    let value = unsafe { AXValue::new(AXValueType::CGSize, NonNull::from(&mut size).cast()) }
        .ok_or_else(|| anyhow!("create {name} value"))?;
    ax_set(element, name, &value)
}

fn ax_set_bool(element: &AXUIElement, name: &'static str, value: bool) -> anyhow::Result<()> {
    ax_set(element, name, CFBoolean::new(value))
}

fn ax_perform(element: &AXUIElement, action: &'static str) -> anyhow::Result<()> {
    // SAFETY: the action name is a valid CFString.
    let error = unsafe { element.perform_action(&CFString::from_static_str(action)) };
    ax_check(error, action)
}

fn ax_press_button(element: &AXUIElement, button: &'static str) -> anyhow::Result<()> {
    let button_element = ax_attribute(element, button)?;
    let button_element = button_element
        .downcast_ref::<AXUIElement>()
        .ok_or_else(|| anyhow!("{button} is not an element"))?;
    ax_perform(button_element, "AXPress")
}

/// A mouse button the server injects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub(crate) const fn bit(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

/// Injected input, in global display points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum InputEvent {
    Move {
        x: f64,
        y: f64,
    },
    Button {
        x: f64,
        y: f64,
        button: Button,
        pressed: bool,
    },
    Scroll {
        vertical: i32,
        horizontal: i32,
    },
    Key {
        keycode: u16,
        pressed: bool,
    },
    Unicode {
        units: [u16; 2],
        len: usize,
        pressed: bool,
    },
}

/// Posts `event` to the session's event stream.
pub(crate) fn post_input(event: InputEvent, pressed_buttons: &mut u8) -> anyhow::Result<()> {
    ensure!(
        Permissions::query().post_events,
        "event posting permission is not granted"
    );
    let button_state = match event {
        InputEvent::Button { button, pressed, .. } => Some((button.bit(), pressed)),
        _ => None,
    };
    let created = match event {
        InputEvent::Move { x, y } => {
            let kind = match *pressed_buttons {
                b if b & 1 != 0 => CGEventType::LeftMouseDragged,
                b if b & 2 != 0 => CGEventType::RightMouseDragged,
                b if b & 4 != 0 => CGEventType::OtherMouseDragged,
                _ => CGEventType::MouseMoved,
            };
            CGEvent::new_mouse_event(None, kind, CGPoint::new(x, y), CGMouseButton::Left)
        }
        InputEvent::Button { x, y, button, pressed } => {
            let (kind, cg_button) = match (button, pressed) {
                (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
                (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
                (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
                (Button::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
                (Button::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
            };
            CGEvent::new_mouse_event(None, kind, CGPoint::new(x, y), cg_button)
        }
        InputEvent::Scroll { vertical, horizontal } => {
            CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, vertical, horizontal, 0)
        }
        InputEvent::Key { keycode, pressed } => CGEvent::new_keyboard_event(None, keycode, pressed),
        InputEvent::Unicode { units, len, pressed } => {
            let event = CGEvent::new_keyboard_event(None, 0, pressed);
            if let Some(event) = &event {
                // SAFETY: `units` holds at least `len` UTF-16 code units.
                unsafe {
                    CGEvent::keyboard_set_unicode_string(Some(event), u64::try_from(len).unwrap_or(0), units.as_ptr())
                };
            }
            event
        }
    };
    let event = created.ok_or_else(|| anyhow!("macOS could not create the input event"))?;
    if let Some((bit, pressed)) = button_state {
        if pressed {
            *pressed_buttons |= bit;
        } else {
            *pressed_buttons &= !bit;
        }
    }
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    Ok(())
}

/// Window pixels as B, G, R, X bytes per pixel with no row padding.
pub(crate) struct Capture {
    pub(crate) id: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bgrx: Vec<u8>,
}

/// Captures each window in `targets` at its size in points.
///
/// Fails as a whole when Screen Recording permission is missing; individual windows that disappear are omitted.
pub(crate) async fn capture_windows(targets: Vec<(u32, u32, u32)>) -> anyhow::Result<Vec<Capture>> {
    const SHAREABLE_CONTENT_PENDING: usize = usize::MAX;

    ensure!(
        CGPreflightScreenCaptureAccess(),
        "Screen Recording permission is not granted"
    );
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let (tx, rx) = oneshot::channel::<anyhow::Result<Vec<Capture>>>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let collected = Arc::new(Mutex::new(Vec::new()));
    let remaining = Arc::new(AtomicUsize::new(SHAREABLE_CONTENT_PENDING));

    let pending = Arc::clone(&remaining);
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut objc2_foundation::NSError| {
            let finish = {
                let tx = Arc::clone(&tx);
                move |result: anyhow::Result<Vec<Capture>>| {
                    if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                        let _ = tx.send(result);
                    }
                }
            };
            // SAFETY: the completion handler receives either a valid content object or an error.
            let Some(content) = (unsafe { content.as_ref() }) else {
                // SAFETY: a null content comes with either a valid error or null.
                let message = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                finish(Err(anyhow!(
                    "shareable content unavailable: {}",
                    message.unwrap_or_default()
                )));
                return;
            };
            // SAFETY: `content` is a valid shareable-content object for the duration of the handler.
            let windows = unsafe { content.windows() };
            let selected: Vec<(Retained<SCWindow>, u32, u32)> = targets
                .iter()
                .filter_map(|&(id, width, height)| {
                    windows
                        .iter()
                        // SAFETY: `window` is a valid SCWindow from the shareable content.
                        .find(|window| unsafe { window.windowID() } == id)
                        .map(|window| (window, width, height))
                })
                .collect();
            pending.store(selected.len(), Ordering::Relaxed);
            if selected.is_empty() {
                finish(Ok(Vec::new()));
                return;
            }
            // SAFETY: these are valid display objects from the shareable content.
            let Some(display) = (unsafe { content.displays() })
                .iter()
                .find(|display| unsafe { display.displayID() } == CGMainDisplayID())
            else {
                finish(Err(anyhow!("main display is not available for window capture")));
                return;
            };
            for (window, width, height) in selected {
                // SAFETY: `window` is a valid SCWindow from the shareable content.
                let id = unsafe { window.windowID() };
                // SAFETY: as above.
                let frame = unsafe { window.frame() };
                // UNTESTED: Exclude other windows and children to keep their pixels out of this window's surface.
                // Recheck sheets, menus, unrelated occluders, and clipped bounds on a logged-in desktop after changes.
                // SAFETY: the display and window come from the same shareable-content snapshot.
                let filter = unsafe {
                    SCContentFilter::initWithDisplay_includingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &NSArray::from_slice(&[window.as_ref()]),
                    )
                };
                // SAFETY: creating and configuring a stream configuration has no preconditions.
                let config = unsafe { SCStreamConfiguration::new() };
                // SAFETY: as above.
                unsafe { config.setWidth(usize::try_from(width).unwrap_or(usize::MAX)) };
                // SAFETY: as above.
                unsafe { config.setHeight(usize::try_from(height).unwrap_or(usize::MAX)) };
                // SAFETY: as above.
                unsafe { config.setShowsCursor(false) };
                // SAFETY: as above.
                unsafe { config.setIgnoreShadowsDisplay(true) };
                // SAFETY: as above.
                unsafe { config.setIncludeChildWindows(false) };
                // SAFETY: the frame is in the main display's logical coordinate system.
                unsafe { config.setSourceRect(frame) };
                let collected = Arc::clone(&collected);
                let pending = Arc::clone(&pending);
                let finish = finish.clone();
                let on_image = RcBlock::new(move |image: *mut CGImage, _error: *mut objc2_foundation::NSError| {
                    // SAFETY: a non-null image is valid for the duration of the callback.
                    if let Some(image) = unsafe { image.as_ref() } {
                        if let Some(capture) = image_to_bgrx(id, image) {
                            if let Ok(mut collected) = collected.lock() {
                                collected.push(capture);
                            }
                        }
                    }
                    let done = pending.fetch_sub(1, Ordering::Relaxed) == 1;
                    if done {
                        let captures = collected
                            .lock()
                            .map(|mut c| core::mem::take(&mut *c))
                            .unwrap_or_default();
                        finish(Ok(captures));
                    }
                });
                // SAFETY: the filter, configuration, and handler are valid for the call.
                unsafe {
                    SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                        &filter,
                        &config,
                        Some(&on_image),
                    );
                }
            }
        },
    );
    // SAFETY: the handler is valid for the call and copied by the framework.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &handler,
        )
    };

    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .with_context(|| match remaining.load(Ordering::Relaxed) {
            SHAREABLE_CONTENT_PENDING => "window capture timed out during shareable-content discovery".to_owned(),
            0 => "window capture timed out while returning the batch".to_owned(),
            count => format!("window capture timed out with {count} image callbacks pending"),
        })?
        .context("window capture was abandoned")?
}

fn image_to_bgrx(id: u32, image: &CGImage) -> Option<Capture> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    let stride = CGImage::bytes_per_row(Some(image));
    if CGImage::bits_per_pixel(Some(image)) != 32 || width == 0 || height == 0 {
        return None;
    }
    let provider = CGImage::data_provider(Some(image))?;
    let data = CGDataProvider::data(Some(&provider))?;
    let bytes = data.to_vec();
    let row = width.checked_mul(4)?;
    if stride < row || bytes.len() < stride.checked_mul(height)? {
        return None;
    }
    // ScreenCaptureKit produces 32-bit little-endian BGRA, which is the byte order of the EGFX XRGB format.
    let mut bgrx = Vec::with_capacity(row * height);
    for y in 0..height {
        bgrx.extend_from_slice(&bytes[y * stride..y * stride + row]);
    }
    Some(Capture {
        id,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        bgrx,
    })
}
