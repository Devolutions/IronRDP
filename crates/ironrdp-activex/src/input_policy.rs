//! Keyboard hotkeys, focus release and local input policy of the ActiveX renderer.
//!
//! Defaults, bindings and gates follow mstscax: its property table supplies the default virtual-key
//! codes, `CTSInput::IHCheckForHotkey` translates the Alt replacement hotkeys, and
//! `CTSInput::IHPostMessageToMainWindow` handles full screen, focus release and the relative mouse toggle.

use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::input::mouse_rel::{MouseRelPdu, PointerRelFlags};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, VK_ADD, VK_DELETE, VK_DOWN, VK_END, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN, VK_NEXT, VK_OEM_5, VK_PRIOR,
    VK_RIGHT, VK_RWIN, VK_SNAPSHOT, VK_SPACE, VK_SUBTRACT, VK_UP,
};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRegisteredRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RID_INPUT, RIDEV_CAPTUREMOUSE, RIDEV_NOLEGACY, RIDEV_REMOVE, RIM_TYPEMOUSE,
    RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ClipCursor, HHOOK, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP,
    RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP,
    RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP,
    RI_MOUSE_WHEEL, SetWindowsHookExW, ShowCursor, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_SYSCHAR,
};

use super::*;

/// `IMsTscAxEvents::OnFocusReleased`; its argument is the release direction.
pub(super) const DISPID_ON_FOCUS_RELEASED: i32 = 23;
/// `IMsTscAxEvents::OnMouseInputModeChanged(VARIANT_BOOL fMouseModeRelative)`.
const DISPID_ON_MOUSE_INPUT_MODE_CHANGED: i32 = 26;

/// `RNS_US_SAS_DEL_ALT_CTRL`, the only secure attention sequence the hotkey translation sends.
pub(super) const SAS_SEQUENCE_CTRL_ALT_DEL: i32 = 0xAA03;

const DEFAULT_SUPER_PAN_ACCELERATION_FACTOR: u32 = 1;
pub(super) const WM_UPDATE_INPUT_POLICY: u32 = WM_APP + 0x55;

const LEFT_CONTROL: Scancode = Scancode::from_u8(false, 0x1d);
const RIGHT_CONTROL: Scancode = Scancode::from_u8(true, 0x1d);
const LEFT_ALT: Scancode = Scancode::from_u8(false, 0x38);
const RIGHT_ALT: Scancode = Scancode::from_u8(true, 0x38);
const LEFT_SHIFT: Scancode = Scancode::from_u8(false, 0x2a);
const ESCAPE: Scancode = Scancode::from_u8(false, 0x01);
const TAB: Scancode = Scancode::from_u8(false, 0x0f);
const SPACE: Scancode = Scancode::from_u8(false, 0x39);
const DELETE: Scancode = Scancode::from_u8(true, 0x53);
/// mstscax injects Print Screen as the Alt+SysRq scancode, with and without Alt.
const SYSTEM_REQUEST: Scancode = Scancode::from_u8(false, 0x54);

thread_local! {
    static WINDOWS_KEY_HOOK: Cell<Option<(HHOOK, HWND, HMODULE)>> = const { Cell::new(None) };
}

pub(super) fn capture_windows_keys(window: HWND) -> Result<()> {
    WINDOWS_KEY_HOOK.with(|slot| {
        if let Some((hook, _, module)) = slot.get() {
            slot.set(Some((hook, window, module)));
            return Ok(());
        }
        let module = com::retain_module_reference()?;
        match unsafe {
            SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(windows_key_hook),
                Some(windows::Win32::Foundation::HINSTANCE(module.0)),
                0,
            )
        } {
            Ok(hook) => {
                slot.set(Some((hook, window, module)));
                Ok(())
            }
            Err(error) => {
                com::release_module_reference(module);
                Err(error)
            }
        }
    })
}

pub(super) fn release_windows_key_hook(window: HWND) {
    WINDOWS_KEY_HOOK.with(|slot| {
        let Some((hook, target, module)) = slot.get().filter(|(_, target, _)| *target == window) else {
            return;
        };
        match unsafe { UnhookWindowsHookEx(hook) } {
            Ok(()) => {
                slot.set(None);
                com::release_module_reference(module);
            }
            Err(error) => {
                // UNTESTED: a failed unhook keeps the hook tracked for the next focus loss or window destruction.
                // Keep the module reference even after the final retry fails so callbacks cannot enter unloaded code.
                // Check callback and module lifetimes before changing this failure path.
                tracing::error!(?error, ?target, "Unable to remove the ActiveX Windows-key hook");
            }
        }
    });
}

// UNTESTED: the hook acts only for its focused renderer in the foreground window, and WM_SETFOCUS, WM_KILLFOCUS and
// WM_NCDESTROY install and remove it. Tests cannot install a system-wide low-level hook without a message pump, so
// check focus changes, foreground switches and renderer destruction on Windows when changing this gate.
unsafe extern "system" fn windows_key_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if 0 <= code && lparam.0 != 0 {
        let target = WINDOWS_KEY_HOOK.with(|slot| slot.get().map(|(_, window, _)| window));
        if let Some(window) = target
            && unsafe { GetFocus() } == window
            && unsafe { GetAncestor(window, GA_ROOT) } == unsafe { GetForegroundWindow() }
            && let Some(owner) = unsafe { control_from_window(window).as_ref() }
        {
            let _keep_alive: IUnknown = owner.to_interface();
            let key = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let alt_down = (key.flags.0 & LLKHF_ALTDOWN.0) != 0;
            let control_down = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } < 0;
            if forward_hooked_system_key(owner, wparam.0 as u32, key.vkCode, alt_down, control_down) {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

const LEFT_WIN: Scancode = Scancode::from_u8(true, 0x5b);
const RIGHT_WIN: Scancode = Scancode::from_u8(true, 0x5c);
const PRINT_SCREEN: Scancode = Scancode::from_u8(true, 0x37);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookedKeyKind {
    WindowsKey(Scancode),
    SystemShortcut(Scancode),
}

struct HookedKeyRule {
    virtual_key: u16,
    release_scancodes: &'static [Scancode],
    classify: fn(bool, bool) -> Option<HookedKeyKind>,
}

const HOOKED_KEY_RULES: &[HookedKeyRule] = &[
    HookedKeyRule {
        virtual_key: VK_LWIN.0,
        release_scancodes: &[LEFT_WIN],
        classify: |_, _| Some(HookedKeyKind::WindowsKey(LEFT_WIN)),
    },
    HookedKeyRule {
        virtual_key: VK_RWIN.0,
        release_scancodes: &[RIGHT_WIN],
        classify: |_, _| Some(HookedKeyKind::WindowsKey(RIGHT_WIN)),
    },
    HookedKeyRule {
        virtual_key: VK_TAB.0,
        release_scancodes: &[TAB],
        classify: |alt, _| alt.then_some(HookedKeyKind::SystemShortcut(TAB)),
    },
    HookedKeyRule {
        virtual_key: VK_ESCAPE.0,
        release_scancodes: &[ESCAPE],
        classify: |alt, ctrl| (alt || ctrl).then_some(HookedKeyKind::SystemShortcut(ESCAPE)),
    },
    HookedKeyRule {
        virtual_key: VK_SPACE.0,
        release_scancodes: &[SPACE],
        classify: |alt, _| alt.then_some(HookedKeyKind::SystemShortcut(SPACE)),
    },
    HookedKeyRule {
        virtual_key: VK_SNAPSHOT.0,
        release_scancodes: &[SYSTEM_REQUEST, PRINT_SCREEN],
        classify: |alt, _| {
            Some(HookedKeyKind::SystemShortcut(if alt {
                SYSTEM_REQUEST
            } else {
                PRINT_SCREEN
            }))
        },
    },
];

fn classify_hooked_system_key(virtual_key: u32, alt_down: bool, control_down: bool) -> Option<HookedKeyKind> {
    let vk = u16::try_from(virtual_key).ok()?;
    HOOKED_KEY_RULES
        .iter()
        .find(|rule| rule.virtual_key == vk)
        .and_then(|rule| (rule.classify)(alt_down, control_down))
}

fn possible_hooked_release_scancodes(virtual_key: u32) -> &'static [Scancode] {
    u16::try_from(virtual_key)
        .ok()
        .and_then(|vk| HOOKED_KEY_RULES.iter().find(|rule| rule.virtual_key == vk))
        .map_or(&[], |rule| rule.release_scancodes)
}

fn forward_hooked_system_key(
    control: &Control,
    message: u32,
    virtual_key: u32,
    alt_down: bool,
    control_down: bool,
) -> bool {
    if control.state.get() != ConnectionState::Connected
        || !matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP)
    {
        return false;
    }

    // A nested message loop can dispatch the hook while the control is already borrowed.
    // Pass the event through rather than unwinding across the Windows callback.
    let key_down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
    if !key_down {
        let candidates = possible_hooked_release_scancodes(virtual_key);
        if candidates.is_empty() {
            return false;
        }
        let Ok(mut hooked_keys) = control.hooked_system_keys.try_borrow_mut() else {
            return false;
        };
        let Some(position) = hooked_keys.iter().position(|scancode| candidates.contains(scancode)) else {
            return false;
        };
        let scancode = hooked_keys.remove(position);
        drop(hooked_keys);

        let Ok(Some(sender)) = control.input_sender.try_borrow().map(|sender| sender.clone()) else {
            return true;
        };
        let Ok(mut database) = control.input_database.try_borrow_mut() else {
            return true;
        };
        if database.is_key_pressed(scancode) {
            let events = database.apply([Operation::KeyReleased(scancode)]);
            drop(database);
            send_input_event(&sender, RdpInputEvent::FastPath(events));
        }
        return true;
    }

    if !control.input_allowed.get() {
        return false;
    }

    let Some(kind) = classify_hooked_system_key(virtual_key, alt_down, control_down) else {
        return false;
    };
    let (Ok(compatibility), Ok(settings)) = (control.compatibility.try_borrow(), control.settings.try_borrow()) else {
        return false;
    };
    let route_remotely = match kind {
        HookedKeyKind::WindowsKey(_) => windows_keys_route_remotely(&compatibility, settings.fullscreen),
        HookedKeyKind::SystemShortcut(_) => {
            keyboard_hooks_apply_remotely(compatibility.keyboard_hook_mode, settings.fullscreen)
        }
    };
    if !route_remotely {
        return false;
    }
    let scancode = match kind {
        HookedKeyKind::WindowsKey(scancode) | HookedKeyKind::SystemShortcut(scancode) => scancode,
    };

    let Ok(Some(sender)) = control.input_sender.try_borrow().map(|sender| sender.clone()) else {
        return false;
    };
    let Ok(mut database) = control.input_database.try_borrow_mut() else {
        return false;
    };
    let Ok(mut hooked_keys) = control.hooked_system_keys.try_borrow_mut() else {
        return false;
    };
    let held = database.is_key_pressed(scancode);
    if !hooked_keys.contains(&scancode) {
        hooked_keys.push(scancode);
    }
    drop(hooked_keys);

    if held {
        drop(database);
        send_key_repeats(&sender, scancode, 1);
        return true;
    }

    let events = database.apply([Operation::KeyPressed(scancode)]);
    drop(database);
    send_input_event(&sender, RdpInputEvent::FastPath(events));
    true
}

/// The virtual-key codes of the `IMsRdpClientAdvancedSettings` hotkeys.
///
/// Full screen, Ctrl+Alt+Del and focus release combine the key with Ctrl+Alt; the others replace an
/// Alt combination that Windows keeps for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hotkeys {
    pub(super) full_screen: u32,
    pub(super) ctrl_esc: u32,
    pub(super) alt_esc: u32,
    pub(super) alt_tab: u32,
    pub(super) alt_shift_tab: u32,
    pub(super) alt_space: u32,
    pub(super) ctrl_alt_del: u32,
    pub(super) focus_release_left: u32,
    pub(super) focus_release_right: u32,
    pub(super) focus_release_up: u32,
    pub(super) focus_release_down: u32,
}

impl Default for Hotkeys {
    fn default() -> Self {
        Self {
            full_screen: u32::from(VK_CANCEL.0),
            ctrl_esc: u32::from(VK_HOME.0),
            alt_esc: u32::from(VK_INSERT.0),
            alt_tab: u32::from(VK_PRIOR.0),
            alt_shift_tab: u32::from(VK_NEXT.0),
            alt_space: u32::from(VK_DELETE.0),
            ctrl_alt_del: u32::from(VK_END.0),
            focus_release_left: u32::from(VK_LEFT.0),
            focus_release_right: u32::from(VK_RIGHT.0),
            focus_release_up: u32::from(VK_UP.0),
            focus_release_down: u32::from(VK_DOWN.0),
        }
    }
}

/// Host-configured local keyboard and mouse policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InputPolicy {
    pub(super) hotkeys: Hotkeys,
    /// `AcceleratorPassthrough`: Alt key messages go to the session instead of the container.
    pub(super) accelerator_passthrough: bool,
    /// `AllowAxToContainerEvents`: the focus-release hotkeys raise `OnFocusReleased`.
    pub(super) focus_release_events: bool,
    /// `DisableFullScreenHotkey`.
    pub(super) full_screen_hotkey_disabled: bool,
    /// `AllowSasSequenceTransmission`: the Ctrl+Alt+Del hotkey sends Ctrl+Alt+Del.
    pub(super) sas_transmission: bool,
    /// `AllowRelativeMouseMode`: Ctrl+Alt+\ switches the mouse to relative pointer events.
    pub(super) relative_mouse_allowed: bool,
    /// `IgnoreClientSideMouseInput`.
    pub(super) ignore_client_mouse_input: bool,
    pub(super) ignore_server_mouse_moves: bool,
    pub(super) keyboard_hook_toggle_enabled: bool,
    pub(super) keyboard_hook_toggle_key: u16,
    pub(super) super_pan_enabled: bool,
    pub(super) super_pan_acceleration_factor: u32,
}

impl Default for InputPolicy {
    fn default() -> Self {
        Self {
            hotkeys: Hotkeys::default(),
            accelerator_passthrough: true,
            focus_release_events: false,
            full_screen_hotkey_disabled: false,
            sas_transmission: true,
            relative_mouse_allowed: false,
            ignore_client_mouse_input: false,
            ignore_server_mouse_moves: false,
            keyboard_hook_toggle_enabled: false,
            keyboard_hook_toggle_key: 0x20,
            super_pan_enabled: false,
            super_pan_acceleration_factor: DEFAULT_SUPER_PAN_ACCELERATION_FACTOR,
        }
    }
}

/// A key press as the hotkey translation sees it.
#[derive(Clone, Copy, Debug)]
pub(super) struct HotkeyInput {
    pub(super) virtual_key: u16,
    /// The key comes from the navigation cluster rather than the numeric keypad.
    pub(super) extended: bool,
    pub(super) control: bool,
    pub(super) alt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusReleaseDirection {
    Left,
    Right,
    Up,
    Down,
}

impl FocusReleaseDirection {
    /// The `OnFocusReleased` argument mstscax passes for this direction.
    pub(super) fn event_argument(self) -> i32 {
        match self {
            Self::Left => -1,
            Self::Right => 1,
            Self::Up => 2,
            Self::Down => -2,
        }
    }
}

/// A key combination the control sends in place of a hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyInjection {
    /// Alt+Home: releases Alt and sends Ctrl+Esc.
    CtrlEsc,
    /// Alt+Insert: sends Esc while Alt stays down.
    AltEsc,
    /// Alt+Page Up: sends Tab while Alt stays down.
    AltTab,
    /// Alt+Page Down: sends Shift+Tab while Alt stays down.
    AltShiftTab,
    /// Alt+Delete: sends Space while Alt stays down.
    AltSpace,
    /// Ctrl+Alt+End: sends Delete while Ctrl+Alt stay down.
    CtrlAltDel,
    /// Ctrl+Alt+Minus on the keypad: releases Ctrl and sends Alt+Print Screen.
    AltPrintScreen,
    /// Ctrl+Alt+Plus on the keypad: releases Ctrl and Alt and sends Print Screen.
    PrintScreen,
}

impl KeyInjection {
    /// The key operations to apply, given which keys the server currently sees as pressed.
    ///
    /// Modifiers released for the injection come back down afterwards, as in mstscax, except Alt
    /// for Ctrl+Esc, which stays up until the user presses it again.
    pub(super) fn operations(self, is_pressed: impl Fn(Scancode) -> bool) -> Vec<Operation> {
        let tap = |key| [Operation::KeyPressed(key), Operation::KeyReleased(key)];
        let held = |keys: &[Scancode]| keys.iter().copied().filter(|key| is_pressed(*key)).collect::<Vec<_>>();
        let around = |modifiers: Vec<Scancode>, inner: &[Operation]| {
            modifiers
                .iter()
                .map(|key| Operation::KeyReleased(*key))
                .chain(inner.iter().cloned())
                .chain(modifiers.iter().rev().map(|key| Operation::KeyPressed(*key)))
                .collect()
        };

        match self {
            Self::CtrlEsc => [LEFT_ALT, RIGHT_ALT]
                .into_iter()
                .filter(|key| is_pressed(*key))
                .map(Operation::KeyReleased)
                .chain([Operation::KeyPressed(LEFT_CONTROL)])
                .chain(tap(ESCAPE))
                .chain([Operation::KeyReleased(LEFT_CONTROL)])
                .collect(),
            Self::AltEsc => tap(ESCAPE).to_vec(),
            Self::AltTab => tap(TAB).to_vec(),
            Self::AltShiftTab => [Operation::KeyPressed(LEFT_SHIFT)]
                .into_iter()
                .chain(tap(TAB))
                .chain([Operation::KeyReleased(LEFT_SHIFT)])
                .collect(),
            Self::AltSpace => tap(SPACE).to_vec(),
            Self::CtrlAltDel => tap(DELETE).to_vec(),
            Self::AltPrintScreen => around(held(&[LEFT_CONTROL, RIGHT_CONTROL]), &tap(SYSTEM_REQUEST)),
            Self::PrintScreen => around(
                held(&[LEFT_CONTROL, RIGHT_CONTROL, LEFT_ALT, RIGHT_ALT]),
                &tap(SYSTEM_REQUEST),
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HotkeyAction {
    FocusConnectionBar,
    ToggleFullScreen,
    ReleaseFocus(FocusReleaseDirection),
    ToggleRelativeMouse,
    Inject(KeyInjection),
}

/// Maps a key press to the hotkey it triggers, if any.
///
/// IronRDP does not intercept local Alt shortcuts, so their replacements apply in every `KeyboardHookMode`.
pub(super) fn translate_hotkey(policy: &InputPolicy, key: HotkeyInput) -> Option<HotkeyAction> {
    let hotkeys = &policy.hotkeys;
    let virtual_key = u32::from(key.virtual_key);
    let control_alt = key.control && key.alt;

    if control_alt && key.virtual_key == VK_HOME.0 {
        return Some(HotkeyAction::FocusConnectionBar);
    }

    if control_alt && !policy.full_screen_hotkey_disabled {
        // Ctrl+Break reports VK_CANCEL, but keyboards without a Break key send Pause instead.
        let pause_alias = hotkeys.full_screen == u32::from(VK_CANCEL.0) && virtual_key == u32::from(VK_PAUSE.0);
        if virtual_key == hotkeys.full_screen || pause_alias {
            return Some(HotkeyAction::ToggleFullScreen);
        }
    }

    if control_alt && policy.focus_release_events {
        let direction = [
            (hotkeys.focus_release_left, FocusReleaseDirection::Left),
            (hotkeys.focus_release_right, FocusReleaseDirection::Right),
            (hotkeys.focus_release_up, FocusReleaseDirection::Up),
            (hotkeys.focus_release_down, FocusReleaseDirection::Down),
        ]
        .into_iter()
        .find_map(|(hotkey, direction)| (hotkey == virtual_key).then_some(direction));
        if let Some(direction) = direction {
            return Some(HotkeyAction::ReleaseFocus(direction));
        }
    }

    if control_alt && policy.relative_mouse_allowed && virtual_key == u32::from(VK_OEM_5.0) {
        return Some(HotkeyAction::ToggleRelativeMouse);
    }

    if !key.alt {
        return None;
    }

    if key.extended {
        if key.control && policy.sas_transmission && virtual_key == hotkeys.ctrl_alt_del {
            return Some(HotkeyAction::Inject(KeyInjection::CtrlAltDel));
        }
        let injection = if virtual_key == hotkeys.ctrl_esc {
            Some(KeyInjection::CtrlEsc)
        } else if virtual_key == hotkeys.alt_esc && !key.control {
            Some(KeyInjection::AltEsc)
        } else if virtual_key == hotkeys.alt_tab {
            Some(KeyInjection::AltTab)
        } else if virtual_key == hotkeys.alt_shift_tab {
            Some(KeyInjection::AltShiftTab)
        } else if virtual_key == hotkeys.alt_space {
            Some(KeyInjection::AltSpace)
        } else {
            None
        };
        if let Some(injection) = injection {
            return Some(HotkeyAction::Inject(injection));
        }
    }

    if key.control && key.virtual_key == VK_SUBTRACT.0 {
        return Some(HotkeyAction::Inject(KeyInjection::AltPrintScreen));
    }
    if key.control && key.virtual_key == VK_ADD.0 {
        return Some(HotkeyAction::Inject(KeyInjection::PrintScreen));
    }
    None
}

/// Relative mouse state for the current connection.
#[derive(Default)]
pub(super) struct RelativeMouse {
    /// The server advertised `INPUT_FLAG_MOUSE_RELATIVE` for the current activation.
    server_supported: bool,
    capture: Option<RelativeMouseCapture>,
}

struct RelativeMouseCapture {
    raw_input: RawMouseRegistration,
    restore_position: Option<POINT>,
    /// Buttons the server saw go down through relative events and has not seen released.
    pressed: PointerRelFlags,
}

/// Raw mouse button transitions, in the order relative events report them.
const RAW_BUTTONS: [(u32, u32, PointerRelFlags); 5] = [
    (
        RI_MOUSE_LEFT_BUTTON_DOWN,
        RI_MOUSE_LEFT_BUTTON_UP,
        PointerRelFlags::BUTTON1,
    ),
    (
        RI_MOUSE_RIGHT_BUTTON_DOWN,
        RI_MOUSE_RIGHT_BUTTON_UP,
        PointerRelFlags::BUTTON2,
    ),
    (
        RI_MOUSE_MIDDLE_BUTTON_DOWN,
        RI_MOUSE_MIDDLE_BUTTON_UP,
        PointerRelFlags::BUTTON3,
    ),
    (RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, PointerRelFlags::XBUTTON1),
    (RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, PointerRelFlags::XBUTTON2),
];

fn relative_event(flags: PointerRelFlags, x_delta: i16, y_delta: i16) -> FastPathInputEvent {
    FastPathInputEvent::MouseEventRel(MouseRelPdu {
        flags,
        x_delta,
        y_delta,
    })
}

/// Splits a raw mouse movement into deltas that each fit the 16-bit wire fields.
fn relative_moves(mut x: i32, mut y: i32) -> Vec<FastPathInputEvent> {
    let mut events = Vec::new();
    while x != 0 || y != 0 {
        let x_delta = x.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let y_delta = y.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        events.push(relative_event(PointerRelFlags::MOVE, x_delta as i16, y_delta as i16));
        x -= x_delta;
        y -= y_delta;
    }
    events
}

/// Translates one raw mouse report into relative pointer events, tracking which buttons are down.
fn relative_button_events(button_flags: u32, pressed: &mut PointerRelFlags) -> Vec<FastPathInputEvent> {
    let mut events = Vec::new();
    for (down, up, button) in RAW_BUTTONS {
        if button_flags & down != 0 && !pressed.contains(button) {
            pressed.insert(button);
            events.push(relative_event(PointerRelFlags::DOWN | button, 0, 0));
        }
        if button_flags & up != 0 && pressed.contains(button) {
            pressed.remove(button);
            events.push(relative_event(button, 0, 0));
        }
    }
    events
}

fn relative_releases(pressed: PointerRelFlags) -> Vec<FastPathInputEvent> {
    RAW_BUTTONS
        .into_iter()
        .filter(|(_, _, button)| pressed.contains(*button))
        .map(|(_, _, button)| relative_event(button, 0, 0))
        .collect()
}

fn register_raw_mouse(window: HWND, flags: windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS) -> Result<()> {
    let device = RAWINPUTDEVICE {
        // Generic Desktop page, Mouse usage.
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: flags,
        hwndTarget: window,
    };
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RawMouseDevice {
    window: usize,
    flags: windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS,
}

impl RawMouseDevice {
    fn from_device(device: RAWINPUTDEVICE) -> Self {
        Self {
            window: device.hwndTarget.0 as usize,
            flags: device.dwFlags,
        }
    }

    fn to_device(self) -> RAWINPUTDEVICE {
        RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: self.flags,
            hwndTarget: HWND(self.window as *mut _),
        }
    }
}

#[derive(Clone, Copy)]
struct RawMouseOwner {
    token: u64,
    device: RawMouseDevice,
}

struct RawMouseRegistrationState {
    next_token: u64,
    original: Option<RawMouseDevice>,
    owners: Vec<RawMouseOwner>,
}

static RAW_MOUSE_REGISTRATION_STATE: Mutex<RawMouseRegistrationState> = Mutex::new(RawMouseRegistrationState {
    next_token: 1,
    original: None,
    owners: Vec::new(),
});

#[derive(Clone, Copy)]
pub(super) struct RawMouseRegistration {
    token: u64,
}

impl RawMouseRegistration {
    fn acquire(window: HWND, flags: windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS) -> Result<Self> {
        let mut state = RAW_MOUSE_REGISTRATION_STATE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = registered_raw_mouse()?.map(RawMouseDevice::from_device);
        if state.owners.last().is_some_and(|owner| Some(owner.device) != previous) {
            state.owners.clear();
            state.original = previous;
        } else if state.owners.is_empty() {
            state.original = previous;
        }
        let token = state.next_token;
        state.next_token = state
            .next_token
            .checked_add(1)
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        register_raw_mouse(window, flags)?;
        state.owners.push(RawMouseOwner {
            token,
            device: RawMouseDevice {
                window: window.0 as usize,
                flags,
            },
        });
        Ok(Self { token })
    }

    fn release(&self) -> Result<()> {
        let mut state = RAW_MOUSE_REGISTRATION_STATE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(index) = state.owners.iter().position(|owner| owner.token == self.token) else {
            return Ok(());
        };
        let Some(current_owner) = state.owners.last().copied() else {
            return Ok(());
        };
        let current = registered_raw_mouse()?.map(RawMouseDevice::from_device);
        if current != Some(current_owner.device) {
            state.owners.clear();
            state.original = None;
            return Ok(());
        }
        if index + 1 < state.owners.len() {
            state.owners.remove(index);
            return Ok(());
        }
        let previous = index
            .checked_sub(1)
            .and_then(|previous_index| state.owners.get(previous_index))
            .map(|owner| owner.device)
            .or(state.original);
        if let Some(previous) = previous {
            unsafe { RegisterRawInputDevices(&[previous.to_device()], size_of::<RAWINPUTDEVICE>() as u32) }?;
        } else {
            register_raw_mouse(HWND::default(), RIDEV_REMOVE)?;
        }
        state.owners.pop();
        if state.owners.is_empty() {
            state.original = None;
        }
        Ok(())
    }
}

fn registered_raw_mouse() -> Result<Option<RAWINPUTDEVICE>> {
    let mut count = 0;
    let size = size_of::<RAWINPUTDEVICE>() as u32;
    if unsafe { GetRegisteredRawInputDevices(None, &mut count, size) } == u32::MAX {
        let error = Error::from_thread();
        if error.code() != HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) {
            return Err(error);
        }
    }
    if count == 0 {
        return Ok(None);
    }
    let mut devices = vec![RAWINPUTDEVICE::default(); count as usize];
    let written = unsafe { GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, size) };
    if written == u32::MAX {
        return Err(Error::from_thread());
    }
    Ok(devices
        .into_iter()
        .take(written as usize)
        .find(|device| device.usUsagePage == 0x01 && device.usUsage == 0x02))
}

pub(super) fn super_pan_enabled(control: &Control) -> bool {
    let compatibility = control.compatibility.borrow();
    compatibility.input_policy.super_pan_enabled
        && !compatibility.smart_sizing
        && !compatibility.use_multimon
        && !compatibility.remote_program_mode
        && control.settings.borrow().fullscreen
}

pub(super) fn local_input_enabled(control: &Control, window: HWND) -> bool {
    control.compatibility.borrow().allow_background_input != 0 || !window.0.is_null() && unsafe { GetFocus() } == window
}

pub(super) fn post_input_policy_update(window: HWND) -> Result<()> {
    invalidate_renderer(window);
    if !window.0.is_null() {
        unsafe { PostMessageW(Some(window), WM_UPDATE_INPUT_POLICY, WPARAM(0), LPARAM(0)) }?;
    }
    Ok(())
}

pub(super) fn update_super_pan(control: &Control, window: HWND) {
    let enabled = super_pan_enabled(control);
    if enabled {
        control.discard_pending_display_resize(window);
    }
    if control.relative_mouse.borrow().capture.is_some() {
        return;
    }
    if !enabled && control.super_pan_offset.replace((0, 0)) != (0, 0) {
        invalidate_renderer(window);
    }
    let register = enabled
        && control.state.get() == ConnectionState::Connected
        && !window.0.is_null()
        && unsafe { IsWindowEnabled(window) }.as_bool()
        && unsafe { IsWindowVisible(window) }.as_bool()
        && unsafe { GetFocus() } == window;
    if control.super_pan_raw_input.get().is_some() == register {
        return;
    }
    if register {
        // UNTESTED: check focus transfers between controls and relative-mode transitions in a live host.
        // Raw mouse registration is process-wide, so its restoration must preserve the host's input routing.
        match RawMouseRegistration::acquire(window, windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0)) {
            Ok(registration) => control.super_pan_raw_input.set(Some(registration)),
            Err(error) => tracing::warn!(%error, "Unable to update ActiveX SuperPan raw mouse input"),
        }
    } else {
        release_super_pan(control);
    }
}

pub(super) fn release_super_pan(control: &Control) {
    if let Some(registration) = control.super_pan_raw_input.get() {
        match registration.release() {
            Ok(()) => control.super_pan_raw_input.set(None),
            Err(error) => tracing::warn!(%error, "Unable to release ActiveX SuperPan raw mouse input"),
        }
    }
}

/// Runs the hotkey bound to a key press. Returns `true` when the key press was consumed.
pub(super) fn handle_hotkey(control: &Control, window: HWND, key: HotkeyInput) -> bool {
    let policy = control.compatibility.borrow().input_policy;
    let Some(action) = translate_hotkey(&policy, key) else {
        return false;
    };

    match action {
        HotkeyAction::FocusConnectionBar => {
            control.connection_bar_hotkey_down.set(true);
            control.focus_connection_bar();
            true
        }
        HotkeyAction::ToggleFullScreen => {
            trace_host_call("IMsTscAx::FullScreenHotKey");
            control.request_fullscreen_toggle();
            true
        }
        HotkeyAction::ReleaseFocus(direction) => {
            // As in mstscax, the container decides where focus goes; the event only reports the request.
            trace_host_call("IMsTscAx::FocusReleaseHotKey");
            control.fire_event(DISPID_ON_FOCUS_RELEASED, &[direction.event_argument()]);
            true
        }
        HotkeyAction::ToggleRelativeMouse => toggle_relative_mouse(control, window),
        HotkeyAction::Inject(injection) => {
            trace_host_call("IMsTscAx::InputHotKey");
            let operations = {
                let input_database = control.input_database.borrow();
                injection.operations(|key| input_database.is_key_pressed(key))
            };
            control.apply_input(operations);
            true
        }
    }
}

/// Whether `IOleInPlaceActiveObject::TranslateAccelerator` offers a key message to the container.
///
/// With `AcceleratorPassthrough`, Alt key combinations belong to the session, as in mstscax.
pub(super) fn offers_accelerator_to_container(policy: &InputPolicy, message: u32) -> bool {
    !(policy.accelerator_passthrough && matches!(message, WM_SYSKEYDOWN | WM_SYSKEYUP | WM_SYSCHAR))
}

/// Runs a key message's hotkey, suppressing repeats of a reserved Home press.
pub(super) fn handle_hotkey_message(
    control: &Control,
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> bool {
    let key_down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
    if wparam.0 == usize::from(VK_HOME.0) && control.connection_bar_hotkey_down.get() {
        if key_down && lparam.0 as u32 & 0x4000_0000 != 0 {
            return true;
        }
        // The input database discards unmatched releases but releases any previously forwarded Home.
        // Focus may have moved to the bar before Home was released, so a fresh press ends suppression.
        control.connection_bar_hotkey_down.set(false);
    }
    if !key_down {
        return false;
    }

    let key = HotkeyInput {
        virtual_key: wparam.0 as u16,
        extended: lparam.0 as u32 & 0x0100_0000 != 0,
        control: unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0,
        alt: unsafe { GetKeyState(i32::from(VK_MENU.0)) } < 0,
    };
    handle_hotkey(control, window, key)
}

pub(super) fn handle_keyboard_hook_toggle(control: &Control, wparam: WPARAM) {
    let mut compatibility = control.compatibility.borrow_mut();
    let policy = &compatibility.input_policy;
    if policy.keyboard_hook_toggle_enabled
        && wparam.0 == usize::from(policy.keyboard_hook_toggle_key)
        && unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0
        && unsafe { GetKeyState(i32::from(VK_MENU.0)) } < 0
    {
        compatibility.keyboard_hook_mode = if compatibility.keyboard_hook_mode == 0 { 1 } else { 0 };
    }
}

fn keyboard_hook_toggle_key(name: &str) -> Option<u16> {
    let name = name.to_ascii_lowercase();
    if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(u16::from(name.as_bytes()[0].to_ascii_uppercase()));
    }
    if let Some(number) = name.strip_prefix('f').and_then(|value| value.parse::<u16>().ok())
        && (1..=12).contains(&number)
        && name == format!("f{number}")
    {
        return Some(0x70 + number - 1);
    }
    if let Some(number) = name.strip_prefix("numpad")
        && number.len() == 1
        && number.as_bytes()[0].is_ascii_digit()
    {
        return Some(0x60 + u16::from(number.as_bytes()[0] - b'0'));
    }
    Some(match name.as_str() {
        "alt" => 0x12,
        "backspace" => 0x08,
        "capslock" => 0x14,
        "ctrl" => 0x11,
        "delete" => 0x2e,
        "downarrow" => 0x28,
        "end" => 0x23,
        "enter" => 0x0d,
        "escape" => 0x1b,
        "home" => 0x24,
        "insert" => 0x2d,
        "leftarrow" => 0x25,
        "numlock" => 0x90,
        "numpad_add" => 0x6b,
        "numpad_clear" => 0x0c,
        "numpad_decimal" => 0x6e,
        "numpad_divide" => 0x6f,
        "numpad_separator" => 0x6c,
        "numpad_subtract" => 0x6d,
        "pagedown" => 0x22,
        "pageup" => 0x21,
        "pausebreak" => 0x13,
        "rightarrow" => 0x27,
        "scrolllock" => 0x91,
        "shift" => 0x10,
        "sleep" => 0x5f,
        "space" => 0x20,
        "tab" => 0x09,
        "uparrow" => 0x26,
        ";" => 0xba,
        "=" => 0xbb,
        "," => 0xbc,
        "-" => 0xbd,
        "." => 0xbe,
        "/" => 0xbf,
        "`" => 0xc0,
        "[" => 0xdb,
        "\\" => 0xdc,
        "]" => 0xdd,
        "'" => 0xde,
        _ => return None,
    })
}

/// Whether local mouse messages reach the session.
pub(super) fn local_mouse_input_enabled(control: &Control) -> bool {
    let compatibility = control.compatibility.borrow();
    compatibility.enable_mouse && !compatibility.input_policy.ignore_client_mouse_input
}

pub(super) fn server_mouse_moves_enabled(control: &Control) -> bool {
    !control.compatibility.borrow().input_policy.ignore_server_mouse_moves
        && control.relative_mouse.borrow().capture.is_none()
}

/// Records the server's Input Capability Set flags for the current activation.
pub(super) fn set_server_input_flags(control: &Control, flags: InputFlags) {
    let supported = flags.contains(InputFlags::MOUSE_RELATIVE);
    control.relative_mouse.borrow_mut().server_supported = supported;
    if !supported {
        release_relative_mouse(control);
    }
}

fn toggle_relative_mouse(control: &Control, window: HWND) -> bool {
    if control.relative_mouse.borrow().capture.is_some() {
        release_relative_mouse(control);
        return true;
    }

    let available = control.relative_mouse.borrow().server_supported
        && control.state.get() == ConnectionState::Connected
        && !control.compatibility.borrow().remote_program_mode
        && control.input_sender.borrow().is_some();
    if !available || window.0.is_null() {
        // mstscax sends the key to the server when relative mode is unavailable.
        return false;
    }

    // The pointer's absolute position stops tracking the local cursor, so drop pressed buttons first.
    control.release_input();
    let raw_input = match RawMouseRegistration::acquire(window, RIDEV_NOLEGACY | RIDEV_CAPTUREMOUSE) {
        Ok(registration) => registration,
        Err(error) => {
            tracing::debug!(?error, "Unable to capture the mouse for relative pointer input");
            update_super_pan(control, window);
            return false;
        }
    };

    let mut restore_position = POINT::default();
    let restore_position = unsafe { GetCursorPos(&mut restore_position) }
        .is_ok()
        .then_some(restore_position);
    let mut window_rect = RECT::default();
    if unsafe { GetWindowRect(window, &mut window_rect) }.is_ok()
        && let Err(error) = unsafe { ClipCursor(Some(&window_rect)) }
    {
        tracing::debug!(?error, "Unable to confine the cursor during relative pointer input");
    }
    // UNTESTED: this hide is undone by exactly one `ShowCursor(true)` in `release_relative_mouse`, and every
    // path that ends the capture goes through that function. The display counter belongs to the host's
    // UI thread, so an unbalanced call leaves the host's cursor hidden. Check both functions together.
    unsafe { ShowCursor(false) };
    trace_host_call("IMsTscAx::RelativeMouseCaptured");
    control.relative_mouse.borrow_mut().capture = Some(RelativeMouseCapture {
        raw_input,
        restore_position,
        pressed: PointerRelFlags::empty(),
    });
    control.fire_event_values(DISPID_ON_MOUSE_INPUT_MODE_CHANGED, vec![VariantValue::Bool(true)]);
    true
}

/// Ends relative pointer input and gives the local cursor back.
pub(super) fn release_relative_mouse(control: &Control) {
    let Some(capture) = control.relative_mouse.borrow_mut().capture.take() else {
        return;
    };

    send_relative_events(control, relative_releases(capture.pressed));
    // UNTESTED: releasing the clip and restoring the position give the user their cursor back where it was.
    // Verify manually with a server that advertises relative mouse support.
    if let Err(error) = capture.raw_input.release() {
        tracing::debug!(?error, "Unable to release the relative pointer capture");
    }
    unsafe {
        let _ = ClipCursor(None);
        ShowCursor(true);
        if let Some(position) = capture.restore_position {
            let _ = SetCursorPos(position.x, position.y);
        }
    }
    trace_host_call("IMsTscAx::RelativeMouseReleased");
    update_super_pan(control, control.compatibility.borrow().renderer_window);
    // mstscax reports mode changes of a live session, not the teardown of one.
    if control.state.get() == ConnectionState::Connected {
        control.fire_event_values(DISPID_ON_MOUSE_INPUT_MODE_CHANGED, vec![VariantValue::Bool(false)]);
    }
}

/// Handles `WM_INPUT` while relative pointer input is active.
pub(super) fn handle_raw_input(control: &Control, window: HWND, lparam: LPARAM) {
    update_super_pan(control, window);
    if (control.relative_mouse.borrow().capture.is_none() && control.super_pan_raw_input.get().is_none())
        || !local_mouse_input_enabled(control)
    {
        return;
    }

    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let copied = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut c_void),
            RID_INPUT,
            Some(ptr::from_mut(&mut input).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if copied == u32::MAX || copied == 0 || input.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }

    let mut client = RECT::default();
    let mut position = POINT::default();
    let viewport = (unsafe { GetClientRect(window, &mut client) }.is_ok()
        && unsafe { GetCursorPos(&mut position) }.is_ok()
        && unsafe { ScreenToClient(window, &mut position) }.as_bool())
    .then_some((client, position));
    handle_raw_mouse_report(control, viewport, unsafe { input.data.mouse });
}

fn handle_raw_mouse_report(
    control: &Control,
    viewport: Option<(RECT, POINT)>,
    mouse: windows::Win32::UI::Input::RAWMOUSE,
) {
    if control.relative_mouse.borrow().capture.is_none() {
        if super_pan_enabled(control)
            && mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0
            && let Some((client, position)) = viewport
            && let Some(frame) = control.frame.borrow().as_ref()
        {
            let (x, y, width, height) = control.frame_viewport(&client, frame.width, frame.height);
            let factor = i64::from(
                control
                    .compatibility
                    .borrow()
                    .input_policy
                    .super_pan_acceleration_factor,
            );
            let next_x = i64::from(-x) + i64::from(mouse.lLastX) * factor;
            let next_y = i64::from(-y) + i64::from(mouse.lLastY) * factor;
            let pan_x = (position.x == 0 && mouse.lLastX < 0 || position.x == client.right - 1 && 0 < mouse.lLastX)
                && 0 <= next_x
                && next_x <= i64::from(width - client.right);
            let pan_y = (position.y == 0 && mouse.lLastY < 0 || position.y == client.bottom - 1 && 0 < mouse.lLastY)
                && 0 <= next_y
                && next_y <= i64::from(height - client.bottom);
            if pan_x || pan_y {
                control.super_pan_offset.set((
                    if pan_x { next_x as i32 } else { (-x).max(0) },
                    if pan_y { next_y as i32 } else { (-y).max(0) },
                ));
                let window = control.compatibility.borrow().renderer_window;
                invalidate_renderer(window);
                if let Some(position) = control.mouse_position(window, position.x, position.y) {
                    control.apply_input([Operation::MouseMove(position)]);
                }
            }
        }
        return;
    }
    let (button_flags, button_data) = unsafe {
        (
            u32::from(mouse.Anonymous.Anonymous.usButtonFlags),
            mouse.Anonymous.Anonymous.usButtonData as i16,
        )
    };

    let mut events = Vec::new();
    // Absolute devices (pens, remote sessions) have no relative motion to report.
    if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0 {
        events.extend(relative_moves(mouse.lLastX, mouse.lLastY));
    }
    if let Some(capture) = control.relative_mouse.borrow_mut().capture.as_mut() {
        events.extend(relative_button_events(button_flags, &mut capture.pressed));
    }
    send_relative_events(control, events);

    // A raw mouse report carries one wheel delta, vertical or horizontal, in `usButtonData`.
    if button_flags & (RI_MOUSE_WHEEL | RI_MOUSE_HWHEEL) != 0 {
        control.apply_input(wheel_operations(button_flags & RI_MOUSE_WHEEL != 0, button_data));
    }
}

fn send_relative_events(control: &Control, events: Vec<FastPathInputEvent>) {
    if events.is_empty() {
        return;
    }
    if let Some(sender) = control.input_sender.borrow().as_ref()
        && let Err(error) = sender.try_send(RdpInputEvent::FastPath(events.into_iter().collect()))
    {
        tracing::warn!(%error, "Unable to enqueue ActiveX relative pointer input for the RDP session");
    }
}

fn input_policy_mut<R>(this: *mut c_void, update: impl FnOnce(&mut InputPolicy) -> R) -> R {
    let object = unsafe { &*(this.cast::<AdvancedSettingsObject>()) };
    let mut settings = object.settings.borrow_mut();
    update(&mut settings.input_policy)
}

fn input_policy(this: *mut c_void) -> InputPolicy {
    let object = unsafe { &*(this.cast::<AdvancedSettingsObject>()) };
    object.settings.borrow().input_policy
}

/// mstscax rejects these properties with `E_FAIL` once a connection starts; it reads them when the
/// connection's input handler starts.
fn input_property_mutable(this: *mut c_void) -> bool {
    let object = unsafe { &*(this.cast::<AdvancedSettingsObject>()) };
    !object.settings.borrow().connection_settings_sealed
}

macro_rules! hotkey_accessors {
    ($(($put:ident, $get:ident, $field:ident)),+ $(,)?) => {
        $(
            pub(super) unsafe extern "system" fn $put(this: *mut c_void, value: i32) -> HRESULT {
                if !input_property_mutable(this) {
                    return E_FAIL;
                }
                // mstscax stores any ULONG; keys outside the virtual-key range never match.
                input_policy_mut(this, |policy| policy.hotkeys.$field = value as u32);
                S_OK
            }

            pub(super) unsafe extern "system" fn $get(this: *mut c_void, value: *mut i32) -> HRESULT {
                write_out(value, input_policy(this).hotkeys.$field as i32).map_or_else(|error| error.code(), |_| S_OK)
            }
        )+
    };
}

hotkey_accessors!(
    (
        advanced_put_hotkey_full_screen,
        advanced_get_hotkey_full_screen,
        full_screen
    ),
    (advanced_put_hotkey_ctrl_esc, advanced_get_hotkey_ctrl_esc, ctrl_esc),
    (advanced_put_hotkey_alt_esc, advanced_get_hotkey_alt_esc, alt_esc),
    (advanced_put_hotkey_alt_tab, advanced_get_hotkey_alt_tab, alt_tab),
    (
        advanced_put_hotkey_alt_shift_tab,
        advanced_get_hotkey_alt_shift_tab,
        alt_shift_tab
    ),
    (advanced_put_hotkey_alt_space, advanced_get_hotkey_alt_space, alt_space),
    (
        advanced_put_hotkey_ctrl_alt_del,
        advanced_get_hotkey_ctrl_alt_del,
        ctrl_alt_del
    ),
    (
        advanced_put_hotkey_focus_release_left,
        advanced_get_hotkey_focus_release_left,
        focus_release_left
    ),
    (
        advanced_put_hotkey_focus_release_right,
        advanced_get_hotkey_focus_release_right,
        focus_release_right
    ),
    (
        advanced_put_hotkey_focus_release_up,
        advanced_get_hotkey_focus_release_up,
        focus_release_up
    ),
    (
        advanced_put_hotkey_focus_release_down,
        advanced_get_hotkey_focus_release_down,
        focus_release_down
    ),
);

pub(super) unsafe extern "system" fn advanced_put_accelerator_passthrough(this: *mut c_void, value: i32) -> HRESULT {
    if !input_property_mutable(this) {
        return E_FAIL;
    }
    input_policy_mut(this, |policy| policy.accelerator_passthrough = value != 0);
    S_OK
}

pub(super) unsafe extern "system" fn advanced_get_accelerator_passthrough(
    this: *mut c_void,
    value: *mut i32,
) -> HRESULT {
    write_out(value, i32::from(input_policy(this).accelerator_passthrough)).map_or_else(|error| error.code(), |_| S_OK)
}

pub(super) unsafe extern "system" fn advanced_put_sas_sequence(_this: *mut c_void, value: i32) -> HRESULT {
    // The Ctrl+Alt+Del hotkey always sends Ctrl+Alt+Del; no other legacy sequence exists in IronRDP.
    if value == SAS_SEQUENCE_CTRL_ALT_DEL {
        S_OK
    } else {
        trace_host_call("E_NOTIMPL:AdvancedSettings::SasSequence");
        E_NOTIMPL
    }
}

pub(super) unsafe extern "system" fn advanced_get_sas_sequence(_this: *mut c_void, value: *mut i32) -> HRESULT {
    write_out(value, SAS_SEQUENCE_CTRL_ALT_DEL).map_or_else(|error| error.code(), |_| S_OK)
}

pub(super) unsafe extern "system" fn advanced_put_disable_ctrl_alt_del(_this: *mut c_void, value: i32) -> HRESULT {
    // IronRDP's Client Info PDU always sets INFO_DISABLECTRLALTDEL, the mstscax default.
    if value != 0 {
        S_OK
    } else {
        trace_host_call("E_NOTIMPL:AdvancedSettings::DisableCtrlAltDel");
        E_NOTIMPL
    }
}

pub(super) unsafe extern "system" fn advanced_get_disable_ctrl_alt_del(_this: *mut c_void, value: *mut i32) -> HRESULT {
    write_out(value, 1).map_or_else(|error| error.code(), |_| S_OK)
}

pub(super) unsafe extern "system" fn advanced_put_double_click_detect(_this: *mut c_void, value: i32) -> HRESULT {
    // IronRDP's Client Info PDU never sets INFO_DOUBLECLICKDETECT, the mstscax default.
    if value == 0 {
        S_OK
    } else {
        trace_host_call("E_NOTIMPL:AdvancedSettings::DoubleClickDetect");
        E_NOTIMPL
    }
}

pub(super) unsafe extern "system" fn advanced_get_double_click_detect(_this: *mut c_void, value: *mut i32) -> HRESULT {
    write_out(value, 0).map_or_else(|error| error.code(), |_| S_OK)
}

pub(super) unsafe extern "system" fn advanced_put_relative_mouse_mode(_this: *mut c_void, value: i16) -> HRESULT {
    // mstscax uses this to accept the server's undocumented input mode change PDU, which IronRDP does
    // not decode. Host-toggled relative input is `AllowRelativeMouseMode`.
    if value == VARIANT_FALSE.0 {
        S_OK
    } else {
        trace_host_call("E_NOTIMPL:AdvancedSettings::RelativeMouseMode");
        E_NOTIMPL
    }
}

pub(super) unsafe extern "system" fn advanced_get_relative_mouse_mode(_this: *mut c_void, value: *mut i16) -> HRESULT {
    write_out(value, VARIANT_FALSE.0).map_or_else(|error| error.code(), |_| S_OK)
}

pub(super) unsafe extern "system" fn advanced_put_enable_super_pan(this: *mut c_void, value: i16) -> HRESULT {
    let enabled = match normalize_variant_bool(value) {
        Ok(value) => value == VARIANT_TRUE.0,
        Err(error) => return error.code(),
    };
    let object = unsafe { &*(this.cast::<AdvancedSettingsObject>()) };
    let window = {
        let mut settings = object.settings.borrow_mut();
        if enabled && (settings.use_multimon || settings.remote_program_mode) {
            return E_NOTIMPL;
        }
        settings.input_policy.super_pan_enabled = enabled;
        settings.renderer_window
    };
    post_input_policy_update(window).map_or_else(|error| error.code(), |_| S_OK)
}

pub(super) unsafe extern "system" fn advanced_get_enable_super_pan(this: *mut c_void, value: *mut i16) -> HRESULT {
    write_out(value, variant_bool_i16(input_policy(this).super_pan_enabled)).map_or_else(|error| error.code(), |_| S_OK)
}

pub(super) unsafe extern "system" fn advanced_put_super_pan_acceleration_factor(
    this: *mut c_void,
    value: u32,
) -> HRESULT {
    if value == 0 {
        return E_INVALIDARG;
    }
    input_policy_mut(this, |policy| policy.super_pan_acceleration_factor = value.min(50));
    S_OK
}

pub(super) unsafe extern "system" fn advanced_get_super_pan_acceleration_factor(
    this: *mut c_void,
    value: *mut u32,
) -> HRESULT {
    write_out(value, input_policy(this).super_pan_acceleration_factor).map_or_else(|error| error.code(), |_| S_OK)
}

/// The `IMsRdpExtendedSettings` properties that configure local input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputExtendedProperty {
    AllowAxToContainerEvents,
    AllowRelativeMouseMode,
    AllowSasSequenceTransmission,
    DisableFullScreenHotkey,
    IgnoreClientSideMouseInput,
    IgnoreServerGeneratedMouseMoves,
    KeyboardHookToggleShortcutEnabled,
}

impl InputExtendedProperty {
    fn from_name(name: &str) -> Option<Self> {
        [
            ("AllowAxToContainerEvents", Self::AllowAxToContainerEvents),
            ("AllowRelativeMouseMode", Self::AllowRelativeMouseMode),
            ("EnableRelativeMouse", Self::AllowRelativeMouseMode),
            ("AllowSasSequenceTransmission", Self::AllowSasSequenceTransmission),
            ("DisableFullScreenHotkey", Self::DisableFullScreenHotkey),
            ("IgnoreClientSideMouseInput", Self::IgnoreClientSideMouseInput),
            ("IgnoreServerGeneratedMouseMoves", Self::IgnoreServerGeneratedMouseMoves),
            (
                "KeyboardHookToggleShortcutEnabled",
                Self::KeyboardHookToggleShortcutEnabled,
            ),
        ]
        .into_iter()
        .find_map(|(candidate, property)| name.eq_ignore_ascii_case(candidate).then_some(property))
    }

    fn get(self, policy: &InputPolicy) -> bool {
        match self {
            Self::AllowAxToContainerEvents => policy.focus_release_events,
            Self::AllowRelativeMouseMode => policy.relative_mouse_allowed,
            Self::AllowSasSequenceTransmission => policy.sas_transmission,
            Self::DisableFullScreenHotkey => policy.full_screen_hotkey_disabled,
            Self::IgnoreClientSideMouseInput => policy.ignore_client_mouse_input,
            Self::IgnoreServerGeneratedMouseMoves => policy.ignore_server_mouse_moves,
            Self::KeyboardHookToggleShortcutEnabled => policy.keyboard_hook_toggle_enabled,
        }
    }

    fn put(self, policy: &mut InputPolicy, value: bool) {
        match self {
            Self::AllowAxToContainerEvents => policy.focus_release_events = value,
            Self::AllowRelativeMouseMode => policy.relative_mouse_allowed = value,
            Self::AllowSasSequenceTransmission => policy.sas_transmission = value,
            Self::DisableFullScreenHotkey => policy.full_screen_hotkey_disabled = value,
            Self::IgnoreClientSideMouseInput => policy.ignore_client_mouse_input = value,
            Self::IgnoreServerGeneratedMouseMoves => policy.ignore_server_mouse_moves = value,
            Self::KeyboardHookToggleShortcutEnabled => policy.keyboard_hook_toggle_enabled = value,
        }
    }
}

/// Handles `IMsRdpExtendedSettings::put_Property` for the input properties; `None` for other names.
pub(super) fn put_input_extended_property(control: &Control, name: &str, value: *mut VARIANT) -> Option<Result<()>> {
    if name.eq_ignore_ascii_case("KeyboardHookToggleShortcutKey") {
        return Some((|| {
            if value.is_null() {
                return Err(Error::from_hresult(E_POINTER));
            }
            let name = variant_string(unsafe { &*value }, ptr::null_mut())?;
            let key = keyboard_hook_toggle_key(&name).ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
            let mut compatibility = control.compatibility.borrow_mut();
            compatibility.input_policy.keyboard_hook_toggle_key = key;
            compatibility.keyboard_hook_toggle_key_name = name;
            Ok(())
        })());
    }
    let property = InputExtendedProperty::from_name(name)?;
    if value.is_null() {
        return Some(Err(Error::from_hresult(E_POINTER)));
    }
    let result = variant_bool(unsafe { &*value }, ptr::null_mut()).map(|value| {
        property.put(&mut control.compatibility.borrow_mut().input_policy, value);
        if property == InputExtendedProperty::AllowRelativeMouseMode && !value {
            release_relative_mouse(control);
        }
    });
    trace_host_call(if result.is_ok() {
        "IMsRdpExtendedSettings::put_InputPolicy"
    } else {
        "E_FAIL:IMsRdpExtendedSettings::put_InputPolicy"
    });
    Some(result)
}

/// Handles `IMsRdpExtendedSettings::get_Property` for the input properties; `None` for other names.
pub(super) fn get_input_extended_property(control: &Control, name: &str, value: *mut VARIANT) -> Option<Result<()>> {
    if name.eq_ignore_ascii_case("KeyboardHookToggleShortcutKey") {
        return Some(write_out(
            value,
            variant_bstr(control.compatibility.borrow().keyboard_hook_toggle_key_name.clone()),
        ));
    }
    let property = InputExtendedProperty::from_name(name)?;
    let current = property.get(&control.compatibility.borrow().input_policy);
    trace_host_call("IMsRdpExtendedSettings::get_InputPolicy");
    Some(write_out(value, variant_bool_value(current)))
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::input::fast_path::KeyboardFlags;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState, VIRTUAL_KEY};
    use windows::Win32::UI::WindowsAndMessaging::WM_CHAR;

    use super::*;

    fn forward_hooked_windows_key(control: &Control, message: u32, virtual_key: u32) -> bool {
        forward_hooked_system_key(control, message, virtual_key, false, false)
    }

    struct ThreadKeyboardState([u8; 256]);

    impl ThreadKeyboardState {
        fn new() -> Self {
            let mut saved = [0; 256];
            unsafe { GetKeyboardState(&mut saved) }.expect("save test thread keyboard state");
            Self(saved)
        }

        fn modifiers(control: bool, alt: bool) {
            let mut state = [0; 256];
            state[usize::from(VK_CONTROL.0)] = if control { 0x80 } else { 0 };
            state[usize::from(VK_MENU.0)] = if alt { 0x80 } else { 0 };
            // SetKeyboardState changes only this thread's state; it injects no system input.
            unsafe { SetKeyboardState(&state) }.expect("set test thread modifiers");
        }
    }

    impl Drop for ThreadKeyboardState {
        fn drop(&mut self) {
            let _ = unsafe { SetKeyboardState(&self.0) };
        }
    }

    fn key(virtual_key: VIRTUAL_KEY, extended: bool, control: bool, alt: bool) -> HotkeyInput {
        HotkeyInput {
            virtual_key: virtual_key.0,
            extended,
            control,
            alt,
        }
    }

    fn translate(policy: &InputPolicy, input: HotkeyInput) -> Option<HotkeyAction> {
        translate_hotkey(policy, input)
    }

    fn key_message(control: &Control, message: u32, virtual_key: VIRTUAL_KEY, key_data: u32) {
        control.compatibility.borrow_mut().allow_background_input = 1;
        assert!(control.handle_activex_window_message(
            HWND::default(),
            message,
            WPARAM(usize::from(virtual_key.0)),
            LPARAM(key_data as isize),
        ));
    }

    fn windows_key_control(
        state: ConnectionState,
        enabled: bool,
        mode: i32,
        fullscreen: bool,
    ) -> (Control, mpsc::Receiver<RdpInputEvent>) {
        let control = Control::new();
        control.state.set(state);
        control.settings.borrow_mut().fullscreen = fullscreen;
        {
            let mut compatibility = control.compatibility.borrow_mut();
            compatibility.enable_windows_key = enabled;
            compatibility.keyboard_hook_mode = mode;
        }
        let (sender, receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);
        (control, receiver)
    }

    #[rstest::rstest]
    #[case::left_windowed(1, false, VK_LWIN, 0x5b, WM_KEYDOWN, WM_KEYUP)]
    #[case::right_windowed(1, false, VK_RWIN, 0x5c, WM_KEYDOWN, WM_KEYUP)]
    #[case::left_system_fullscreen(2, true, VK_LWIN, 0x5b, WM_SYSKEYDOWN, WM_SYSKEYUP)]
    #[case::right_system_fullscreen(1, true, VK_RWIN, 0x5c, WM_SYSKEYDOWN, WM_SYSKEYUP)]
    fn hooked_windows_keys_forward_extended_press_and_release(
        #[case] mode: i32,
        #[case] fullscreen: bool,
        #[case] virtual_key: VIRTUAL_KEY,
        #[case] code: u8,
        #[case] down: u32,
        #[case] up: u32,
    ) {
        // oracle: spec Microsoft Learn "Keyboard Input Overview" §scan-codes (Left GUI E05B and Right GUI E05C).
        // oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 (fast-path extended and release flags).
        // oracle: reference mstscax KeyboardHookMode 1 routes Windows keys remotely, and 2 does so in full screen.
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, true, mode, fullscreen);

        for (message, flags) in [
            (down, KeyboardFlags::EXTENDED),
            (up, KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE),
        ] {
            assert!(forward_hooked_windows_key(&control, message, u32::from(virtual_key.0)));
            assert!(matches!(
                receiver.try_recv(),
                Ok(RdpInputEvent::FastPath(events))
                    if events.as_slice() == [FastPathInputEvent::KeyboardEvent(flags, code)]
            ));
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn hooked_windows_key_repeat_sends_a_make_without_a_break() {
        // oracle: regression Devolutions/IronRDP#2739 (no break between Windows-key repeats).
        // oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 (fast-path extended and release flags).
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, true, 1, false);

        for (message, flags) in [
            (WM_KEYDOWN, KeyboardFlags::EXTENDED),
            (WM_KEYDOWN, KeyboardFlags::EXTENDED),
            (WM_KEYUP, KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE),
        ] {
            assert!(forward_hooked_windows_key(&control, message, u32::from(VK_LWIN.0)));
            let RdpInputEvent::FastPath(events) = receiver.try_recv().expect("Windows-key input") else {
                panic!("expected fast-path input");
            };
            assert_eq!(events.as_slice(), [FastPathInputEvent::KeyboardEvent(flags, 0x5b)]);
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn hooked_windows_key_passes_through_while_the_control_is_borrowed() {
        // oracle: regression Devolutions/IronRDP#2739 (hook reentry while input state is borrowed).
        // oracle: spec Microsoft Learn "LowLevelKeyboardProc" §returns.
        // A callback that cannot process the event must pass it along the hook chain.
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, true, 1, false);
        let key = u32::from(VK_LWIN.0);
        {
            let _guard = control.compatibility.borrow_mut();
            assert!(!forward_hooked_windows_key(&control, WM_KEYDOWN, key));
        }
        {
            let _guard = control.settings.borrow_mut();
            assert!(!forward_hooked_windows_key(&control, WM_KEYDOWN, key));
        }
        {
            let _guard = control.input_database.borrow();
            assert!(!forward_hooked_windows_key(&control, WM_KEYDOWN, key));
        }
        {
            let _guard = control.input_sender.borrow_mut();
            assert!(!forward_hooked_windows_key(&control, WM_KEYDOWN, key));
        }
        assert!(!forward_hooked_windows_key(&control, WM_KEYUP, key));
        assert!(receiver.try_recv().is_err());
    }

    #[rstest::rstest]
    #[case::local_windowed(true, 0, false)]
    #[case::local_fullscreen(true, 0, true)]
    #[case::fullscreen_only_while_windowed(true, 2, false)]
    #[case::disabled_remote_windowed(false, 1, false)]
    #[case::disabled_remote_fullscreen(false, 1, true)]
    #[case::disabled_fullscreen_only(false, 2, true)]
    fn hooked_windows_keys_decline_disabled_or_local_policy(
        #[case] enabled: bool,
        #[case] mode: i32,
        #[case] fullscreen: bool,
    ) {
        // oracle: reference mstscax EnableWindowsKey and KeyboardHookMode keep Windows keys local unless both route them remotely.
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, enabled, mode, fullscreen);

        for virtual_key in [VK_LWIN, VK_RWIN] {
            for message in [WM_KEYDOWN, WM_SYSKEYDOWN, WM_KEYUP, WM_SYSKEYUP] {
                assert!(!forward_hooked_windows_key(&control, message, u32::from(virtual_key.0)));
            }
        }
        assert!(receiver.try_recv().is_err());
    }

    #[rstest::rstest]
    #[case::control_key(WM_KEYDOWN, VK_CONTROL)]
    #[case::alt_home(WM_SYSKEYDOWN, VK_HOME)]
    #[case::character(WM_CHAR, VK_LWIN)]
    #[case::system_character(WM_SYSCHAR, VK_RWIN)]
    fn hooked_windows_keys_ignore_other_keys_and_messages(#[case] message: u32, #[case] virtual_key: VIRTUAL_KEY) {
        // oracle: regression Devolutions/IronRDP#2739 (Windows-key-only hook scope).
        // oracle: spec Microsoft Learn "LowLevelKeyboardProc" §wparam-in (key-down and key-up messages only).
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, true, 1, false);

        assert!(!forward_hooked_windows_key(&control, message, u32::from(virtual_key.0)));
        assert!(receiver.try_recv().is_err());
    }

    #[rstest::rstest]
    #[case::disconnected(ConnectionState::Disconnected)]
    #[case::connecting(ConnectionState::Connecting)]
    #[case::stopping(ConnectionState::Stopping)]
    fn hooked_windows_keys_require_connected_session(#[case] state: ConnectionState) {
        // oracle: regression Devolutions/IronRDP#2739 (hook input only while the ActiveX session is connected).
        let (control, mut receiver) = windows_key_control(state, true, 1, false);

        for virtual_key in [VK_LWIN, VK_RWIN] {
            for message in [WM_KEYDOWN, WM_SYSKEYDOWN, WM_KEYUP, WM_SYSKEYUP] {
                assert!(!forward_hooked_windows_key(&control, message, u32::from(virtual_key.0)));
            }
        }
        assert!(receiver.try_recv().is_err());
    }

    #[rstest::rstest]
    #[case::left(VK_LWIN, WM_KEYUP)]
    #[case::right(VK_RWIN, WM_SYSKEYUP)]
    fn hooked_windows_keys_pass_through_releases_without_a_forwarded_press(
        #[case] virtual_key: VIRTUAL_KEY,
        #[case] up: u32,
    ) {
        // oracle: spec Microsoft Learn "LowLevelKeyboardProc" §returns.
        // A nonzero return would withhold the release from the system and the rest of the hook chain.
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, true, 1, false);

        assert!(!forward_hooked_windows_key(&control, up, u32::from(virtual_key.0)));
        assert!(receiver.try_recv().is_err());
    }

    #[rstest::rstest]
    #[case::disable_left(VK_LWIN, 0x5b, false, 2, true, WM_KEYUP)]
    #[case::disable_right(VK_RWIN, 0x5c, false, 2, true, WM_SYSKEYUP)]
    #[case::local_mode_left(VK_LWIN, 0x5b, true, 0, true, WM_SYSKEYUP)]
    #[case::local_mode_right(VK_RWIN, 0x5c, true, 0, true, WM_KEYUP)]
    #[case::leave_fullscreen_left(VK_LWIN, 0x5b, true, 2, false, WM_KEYUP)]
    #[case::leave_fullscreen_right(VK_RWIN, 0x5c, true, 2, false, WM_SYSKEYUP)]
    fn hooked_windows_keys_release_after_policy_changes(
        #[case] virtual_key: VIRTUAL_KEY,
        #[case] code: u8,
        #[case] enabled: bool,
        #[case] mode: i32,
        #[case] fullscreen: bool,
        #[case] up: u32,
    ) {
        // oracle: regression Devolutions/IronRDP#2739 (preserve the release of a key held across a policy change).
        // oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 (fast-path extended and release flags).
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, true, 2, true);

        assert!(forward_hooked_windows_key(
            &control,
            WM_KEYDOWN,
            u32::from(virtual_key.0)
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, code)]
        ));
        control.settings.borrow_mut().fullscreen = fullscreen;
        {
            let mut compatibility = control.compatibility.borrow_mut();
            compatibility.enable_windows_key = enabled;
            compatibility.keyboard_hook_mode = mode;
        }

        assert!(forward_hooked_windows_key(&control, up, u32::from(virtual_key.0)));
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, code),
                ]
        ));
        assert!(!forward_hooked_windows_key(&control, up, u32::from(virtual_key.0)));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn hooked_windows_keys_release_on_focus_loss_without_a_hook() {
        // oracle: mutant omit the held Windows-key releases when the renderer loses keyboard focus.
        // oracle: spec Microsoft Learn "Keyboard Input Overview" §keyboard-focus-and-activation (WM_KILLFOCUS).
        // oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 (fast-path extended and release flags).
        assert!(WINDOWS_KEY_HOOK.with(|slot| slot.get().is_none()));
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, true, 1, false);

        for (virtual_key, code) in [(VK_LWIN, 0x5b), (VK_RWIN, 0x5c)] {
            assert!(forward_hooked_windows_key(
                &control,
                WM_KEYDOWN,
                u32::from(virtual_key.0)
            ));
            assert!(matches!(
                receiver.try_recv(),
                Ok(RdpInputEvent::FastPath(events))
                    if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, code)]
            ));
        }
        assert!(control.handle_activex_window_message(HWND::default(), WM_KILLFOCUS, WPARAM(0), LPARAM(0)));
        let Ok(RdpInputEvent::FastPath(events)) = receiver.try_recv() else {
            panic!("focus loss did not release the held Windows keys");
        };
        assert_eq!(events.len(), 2);
        for code in [0x5b, 0x5c] {
            assert!(events.contains(&FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE,
                code,
            )));
        }
        assert!(control.handle_activex_window_message(HWND::default(), WM_KILLFOCUS, WPARAM(0), LPARAM(0)));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn hotkey_defaults_match_the_mstscax_property_table() {
        // oracle: reference mstscax.dll 10.0.26100.9711 AdvancedSettings property table defaults
        let hotkeys = Hotkeys::default();
        assert_eq!(
            [
                hotkeys.full_screen,
                hotkeys.ctrl_esc,
                hotkeys.alt_esc,
                hotkeys.alt_tab,
                hotkeys.alt_shift_tab,
                hotkeys.alt_space,
                hotkeys.ctrl_alt_del,
                hotkeys.focus_release_left,
                hotkeys.focus_release_right,
                hotkeys.focus_release_up,
                hotkeys.focus_release_down,
            ],
            [0x03, 0x24, 0x2d, 0x21, 0x22, 0x2e, 0x23, 0x25, 0x27, 0x26, 0x28]
        );
        let policy = InputPolicy::default();
        assert!(policy.accelerator_passthrough);
        assert!(!policy.focus_release_events);
        assert!(policy.sas_transmission);
        assert!(!policy.relative_mouse_allowed);
    }

    #[test]
    fn full_screen_hotkey_requires_control_alt_and_can_be_disabled() {
        let mut policy = InputPolicy::default();
        let toggle = Some(HotkeyAction::ToggleFullScreen);
        assert_eq!(translate(&policy, key(VK_CANCEL, false, true, true)), toggle);
        assert_eq!(translate(&policy, key(VK_PAUSE, false, true, true)), toggle);
        assert_eq!(translate(&policy, key(VK_CANCEL, false, false, true)), None);
        assert_eq!(translate(&policy, key(VK_CANCEL, false, true, false)), None);

        policy.hotkeys.full_screen = u32::from(VIRTUAL_KEY(0x46).0);
        assert_eq!(translate(&policy, key(VIRTUAL_KEY(0x46), false, true, true)), toggle);
        assert_eq!(translate(&policy, key(VK_PAUSE, false, true, true)), None);

        policy.full_screen_hotkey_disabled = true;
        assert_eq!(translate(&policy, key(VIRTUAL_KEY(0x46), false, true, true)), None);
    }

    #[test]
    fn focus_release_hotkeys_require_the_container_events_opt_in() {
        let mut policy = InputPolicy::default();
        assert_eq!(translate(&policy, key(VK_LEFT, true, true, true)), None);

        policy.focus_release_events = true;
        for (virtual_key, direction, argument) in [
            (VK_LEFT, FocusReleaseDirection::Left, -1),
            (VK_RIGHT, FocusReleaseDirection::Right, 1),
            (VK_UP, FocusReleaseDirection::Up, 2),
            (VK_DOWN, FocusReleaseDirection::Down, -2),
        ] {
            assert_eq!(
                translate(&policy, key(virtual_key, true, true, true)),
                Some(HotkeyAction::ReleaseFocus(direction))
            );
            assert_eq!(direction.event_argument(), argument);
            assert_eq!(translate(&policy, key(virtual_key, true, false, true)), None);
        }
    }

    #[test]
    fn alt_replacement_hotkeys_need_the_navigation_cluster_key() {
        let policy = InputPolicy::default();
        for (virtual_key, injection) in [
            (VK_HOME, KeyInjection::CtrlEsc),
            (VK_INSERT, KeyInjection::AltEsc),
            (VK_PRIOR, KeyInjection::AltTab),
            (VK_NEXT, KeyInjection::AltShiftTab),
            (VK_DELETE, KeyInjection::AltSpace),
        ] {
            assert_eq!(
                translate(&policy, key(virtual_key, true, false, true)),
                Some(HotkeyAction::Inject(injection))
            );
            assert_eq!(translate(&policy, key(virtual_key, false, false, true)), None);
            assert_eq!(translate(&policy, key(virtual_key, true, false, false)), None);
        }
        // Ctrl+Alt+Insert is not Alt+Esc.
        assert_eq!(translate(&policy, key(VK_INSERT, true, true, true)), None);
    }

    #[test]
    fn ctrl_alt_end_sends_ctrl_alt_del_only_when_allowed() {
        let mut policy = InputPolicy::default();
        let ctrl_alt_del = Some(HotkeyAction::Inject(KeyInjection::CtrlAltDel));
        assert_eq!(translate(&policy, key(VK_END, true, true, true)), ctrl_alt_del);
        assert_eq!(translate(&policy, key(VK_END, false, true, true)), None);
        assert_eq!(translate(&policy, key(VK_END, true, false, true)), None);

        policy.sas_transmission = false;
        assert_eq!(translate(&policy, key(VK_END, true, true, true)), None);
    }

    #[test]
    fn keypad_minus_and_plus_send_print_screen() {
        let policy = InputPolicy::default();
        assert_eq!(
            translate(&policy, key(VK_SUBTRACT, false, true, true)),
            Some(HotkeyAction::Inject(KeyInjection::AltPrintScreen))
        );
        assert_eq!(
            translate(&policy, key(VK_ADD, false, true, true)),
            Some(HotkeyAction::Inject(KeyInjection::PrintScreen))
        );
        assert_eq!(translate(&policy, key(VK_ADD, false, false, true)), None);
    }

    #[test]
    fn relative_mouse_toggle_requires_the_host_opt_in() {
        let mut policy = InputPolicy::default();
        assert_eq!(translate(&policy, key(VK_OEM_5, false, true, true)), None);
        policy.relative_mouse_allowed = true;
        assert_eq!(
            translate(&policy, key(VK_OEM_5, false, true, true)),
            Some(HotkeyAction::ToggleRelativeMouse)
        );
    }

    #[test]
    fn injections_release_and_restore_only_pressed_modifiers() {
        let pressed = |keys: &'static [Scancode]| move |key: Scancode| keys.contains(&key);

        assert_eq!(
            format!("{:?}", KeyInjection::CtrlEsc.operations(pressed(&[LEFT_ALT]))),
            format!(
                "{:?}",
                [
                    Operation::KeyReleased(LEFT_ALT),
                    Operation::KeyPressed(LEFT_CONTROL),
                    Operation::KeyPressed(ESCAPE),
                    Operation::KeyReleased(ESCAPE),
                    Operation::KeyReleased(LEFT_CONTROL),
                ]
            )
        );
        assert_eq!(
            format!(
                "{:?}",
                KeyInjection::PrintScreen.operations(pressed(&[RIGHT_CONTROL, LEFT_ALT]))
            ),
            format!(
                "{:?}",
                [
                    Operation::KeyReleased(RIGHT_CONTROL),
                    Operation::KeyReleased(LEFT_ALT),
                    Operation::KeyPressed(SYSTEM_REQUEST),
                    Operation::KeyReleased(SYSTEM_REQUEST),
                    Operation::KeyPressed(LEFT_ALT),
                    Operation::KeyPressed(RIGHT_CONTROL),
                ]
            )
        );
        assert_eq!(
            format!("{:?}", KeyInjection::AltShiftTab.operations(pressed(&[]))),
            format!(
                "{:?}",
                [
                    Operation::KeyPressed(LEFT_SHIFT),
                    Operation::KeyPressed(TAB),
                    Operation::KeyReleased(TAB),
                    Operation::KeyReleased(LEFT_SHIFT),
                ]
            )
        );
    }

    #[test]
    fn hotkeys_send_their_replacement_and_swallow_the_key() {
        let control = Control::new();
        control.apply_input([Operation::KeyPressed(LEFT_ALT)]);

        assert!(handle_hotkey(
            &control,
            HWND::default(),
            key(VK_PRIOR, true, false, true)
        ));
        let database = control.input_database.borrow();
        assert!(database.is_key_pressed(LEFT_ALT));
        assert!(!database.is_key_pressed(TAB));
        assert!(!database.is_key_pressed(Scancode::from_u8(true, 0x49)));
        drop(database);

        assert!(handle_hotkey(
            &control,
            HWND::default(),
            key(VK_HOME, true, false, true)
        ));
        assert!(!control.input_database.borrow().is_key_pressed(LEFT_ALT));

        assert!(!handle_hotkey(
            &control,
            HWND::default(),
            key(VIRTUAL_KEY(0x41), false, false, true)
        ));
    }

    #[test]
    fn relative_mouse_toggle_is_declined_without_server_support() {
        let control = Control::new();
        control.compatibility.borrow_mut().input_policy.relative_mouse_allowed = true;
        assert!(!handle_hotkey(
            &control,
            HWND::default(),
            key(VK_OEM_5, false, true, true)
        ));

        set_server_input_flags(&control, InputFlags::MOUSE_RELATIVE);
        // Still declined: no session is connected.
        assert!(!handle_hotkey(
            &control,
            HWND::default(),
            key(VK_OEM_5, false, true, true)
        ));
    }

    #[test]
    fn relative_buttons_report_each_transition_once() {
        let mut pressed = PointerRelFlags::empty();
        let events = relative_button_events(RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_BUTTON_4_DOWN, &mut pressed);
        assert_eq!(
            events,
            [
                relative_event(PointerRelFlags::DOWN | PointerRelFlags::BUTTON1, 0, 0),
                relative_event(PointerRelFlags::DOWN | PointerRelFlags::XBUTTON1, 0, 0),
            ]
        );
        assert!(relative_button_events(RI_MOUSE_LEFT_BUTTON_DOWN, &mut pressed).is_empty());
        assert_eq!(
            relative_button_events(RI_MOUSE_LEFT_BUTTON_UP | RI_MOUSE_RIGHT_BUTTON_UP, &mut pressed),
            [relative_event(PointerRelFlags::BUTTON1, 0, 0)]
        );
        assert_eq!(
            relative_releases(pressed),
            [relative_event(PointerRelFlags::XBUTTON1, 0, 0)]
        );
    }

    #[test]
    fn large_relative_moves_split_into_wire_sized_deltas() {
        assert!(relative_moves(0, 0).is_empty());
        assert_eq!(relative_moves(5, -7), [relative_event(PointerRelFlags::MOVE, 5, -7)]);
        assert_eq!(
            relative_moves(40_000, -1),
            [
                relative_event(PointerRelFlags::MOVE, i16::MAX, -1),
                relative_event(PointerRelFlags::MOVE, (40_000 - i32::from(i16::MAX)) as i16, 0),
            ]
        );
    }

    #[test]
    fn server_mouse_moves_obey_the_extended_property_and_relative_capture() {
        // oracle: user requirement to preserve server pointer positioning; MS-RDPBCGR relative pointer input.
        let control = Control::new();
        assert!(server_mouse_moves_enabled(&control));
        let mut value = variant_bool_value(true);
        put_input_extended_property(&control, "IgnoreServerGeneratedMouseMoves", &mut value)
            .unwrap()
            .unwrap();
        assert!(!server_mouse_moves_enabled(&control));
        let mut value = variant_bool_value(false);
        put_input_extended_property(&control, "IgnoreServerGeneratedMouseMoves", &mut value)
            .unwrap()
            .unwrap();
        assert!(server_mouse_moves_enabled(&control));
        control.relative_mouse.borrow_mut().capture = Some(RelativeMouseCapture {
            raw_input: RawMouseRegistration { token: 0 },
            restore_position: None,
            pressed: PointerRelFlags::empty(),
        });
        assert!(!server_mouse_moves_enabled(&control));
        control.relative_mouse.borrow_mut().capture.take();
    }

    #[test]
    fn extended_input_properties_round_trip() {
        let control = Control::new();
        for name in [
            "AllowAxToContainerEvents",
            "AllowRelativeMouseMode",
            "AllowSasSequenceTransmission",
            "DisableFullScreenHotkey",
            "IgnoreClientSideMouseInput",
            "IgnoreServerGeneratedMouseMoves",
        ] {
            for expected in [true, false] {
                let mut value = variant_bool_value(expected);
                put_input_extended_property(&control, name, &mut value)
                    .expect("input property")
                    .expect("valid boolean");
                let mut read = VARIANT::default();
                get_input_extended_property(&control, name, &mut read)
                    .expect("input property")
                    .expect("readable");
                assert_eq!(
                    variant_bool(&read, ptr::null_mut()).expect("boolean"),
                    expected,
                    "{name}"
                );
            }
        }

        let mut value = variant_i32(1);
        let error = put_input_extended_property(&control, "allowrelativemousemode", &mut value)
            .expect("names are case-insensitive")
            .expect_err("the property is a VARIANT_BOOL");
        assert_eq!(error.code(), DISP_E_TYPEMISMATCH);
        assert!(put_input_extended_property(&control, "ZoomLevel", &mut value).is_none());
    }

    fn advanced_settings_object(settings: &Rc<RefCell<CompatibilitySettings>>) -> AdvancedSettingsObject {
        CompatibilitySettingsObject {
            vtable: advanced_vtable(),
            references: AtomicU32::new(1),
            settings: Rc::clone(settings),
            native_mstsc_credential_bridge: None,
            remote_program_bridge: None,
            server_object: false,
        }
    }

    #[test]
    fn hotkey_settings_round_trip_until_a_connection_starts() {
        let settings = Rc::new(RefCell::new(CompatibilitySettings::default()));
        let mut object = advanced_settings_object(&settings);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        type Put = unsafe extern "system" fn(*mut c_void, i32) -> HRESULT;
        type Get = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        // oracle: reference mstscax.dll 10.0.26100.9711 AdvancedSettings property table defaults
        let accessors: [(&str, Put, Get, i32, i32); 10] = [
            (
                "HotKeyFullScreen",
                advanced_put_hotkey_full_screen,
                advanced_get_hotkey_full_screen,
                0x03,
                0x70,
            ),
            (
                "HotKeyCtrlEsc",
                advanced_put_hotkey_ctrl_esc,
                advanced_get_hotkey_ctrl_esc,
                0x24,
                0x71,
            ),
            (
                "HotKeyAltEsc",
                advanced_put_hotkey_alt_esc,
                advanced_get_hotkey_alt_esc,
                0x2d,
                0x72,
            ),
            (
                "HotKeyAltTab",
                advanced_put_hotkey_alt_tab,
                advanced_get_hotkey_alt_tab,
                0x21,
                0x73,
            ),
            (
                "HotKeyAltShiftTab",
                advanced_put_hotkey_alt_shift_tab,
                advanced_get_hotkey_alt_shift_tab,
                0x22,
                0x74,
            ),
            (
                "HotKeyAltSpace",
                advanced_put_hotkey_alt_space,
                advanced_get_hotkey_alt_space,
                0x2e,
                0x75,
            ),
            (
                "HotKeyCtrlAltDel",
                advanced_put_hotkey_ctrl_alt_del,
                advanced_get_hotkey_ctrl_alt_del,
                0x23,
                0x76,
            ),
            (
                "HotKeyFocusReleaseLeft",
                advanced_put_hotkey_focus_release_left,
                advanced_get_hotkey_focus_release_left,
                0x25,
                0x77,
            ),
            (
                "HotKeyFocusReleaseRight",
                advanced_put_hotkey_focus_release_right,
                advanced_get_hotkey_focus_release_right,
                0x27,
                0x78,
            ),
            (
                "AcceleratorPassthrough",
                advanced_put_accelerator_passthrough,
                advanced_get_accelerator_passthrough,
                1,
                0,
            ),
        ];

        for (name, put, get, default, updated) in accessors {
            let mut value = -1;
            assert_eq!(unsafe { get(this, &mut value) }, S_OK, "get_{name}");
            assert_eq!(value, default, "{name} default");
            assert_eq!(unsafe { put(this, updated) }, S_OK, "put_{name}");
            assert_eq!(unsafe { get(this, &mut value) }, S_OK, "get_{name}");
            assert_eq!(value, updated, "{name} after put");

            settings.borrow_mut().connection_settings_sealed = true;
            assert_eq!(unsafe { put(this, default) }, E_FAIL, "put_{name} after sealing");
            settings.borrow_mut().connection_settings_sealed = false;
        }
        assert_eq!(settings.borrow().input_policy.hotkeys.full_screen, 0x70);
        assert!(!settings.borrow().input_policy.accelerator_passthrough);
    }

    #[test]
    fn extended_keyboard_toggle_matches_msrdpex_and_forwards_the_shortcut() {
        // oracle: reference Devolutions/MsRdpEx@5b601f2f6d75:dll/ApiHooks.cpp and dll/RdpSettings.cpp.
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState};

        struct KeyboardState([u8; 256]);
        impl Drop for KeyboardState {
            fn drop(&mut self) {
                unsafe { SetKeyboardState(&self.0) }.expect("restore keyboard state");
            }
        }

        let control: IMsRdpClient10 = Control::new().into();
        let extended = control.cast::<IMsRdpExtendedSettings>().expect("extended settings");
        let enabled = BSTR::from("KeyboardHookToggleShortcutEnabled");
        let shortcut = BSTR::from("KeyboardHookToggleShortcutKey");
        let mut value = VARIANT::default();
        unsafe { extended.get_Property(enabled.as_ptr(), &mut value) }.expect("read toggle default");
        assert!(!variant_bool(&value, ptr::null_mut()).expect("boolean default"));
        value = VARIANT::default();
        unsafe { extended.get_Property(shortcut.as_ptr(), &mut value) }.expect("read default shortcut");
        assert_eq!(variant_string(&value, ptr::null_mut()).expect("key name"), "Space");

        let control = unsafe { AsImpl::<Control>::as_impl(&control) };
        control.compatibility.borrow_mut().allow_background_input = 1;
        let mut original = KeyboardState([0; 256]);
        unsafe { GetKeyboardState(&mut original.0) }.expect("save keyboard state");
        let mut keys = [0; 256];
        keys[usize::from(VK_CONTROL.0)] = 0x80;
        keys[usize::from(VK_MENU.0)] = 0x80;
        unsafe { SetKeyboardState(&keys) }.expect("hold Ctrl+Alt");
        let window = HWND::default();
        let press = |key| control.handle_activex_window_message(window, WM_KEYDOWN, WPARAM(key), LPARAM(0x0039_0001));

        press(0x20);
        assert_eq!(
            control.compatibility.borrow().keyboard_hook_mode,
            2,
            "disabled by default"
        );
        let mut value = variant_bool_value(true);
        unsafe { extended.put_Property(enabled.as_ptr(), &mut value) }.expect("enable toggle");
        press(0x20);
        assert_eq!(
            control.compatibility.borrow().keyboard_hook_mode,
            0,
            "fullscreen-only mode becomes local"
        );
        assert!(
            control.input_database.borrow().is_key_pressed(SPACE),
            "the shortcut still reaches the session"
        );
        press(0x20);
        assert_eq!(
            control.compatibility.borrow().keyboard_hook_mode,
            1,
            "local mode becomes remote"
        );
        press(0x20);
        assert_eq!(
            control.compatibility.borrow().keyboard_hook_mode,
            0,
            "remote mode becomes local"
        );

        let mut value = variant_bstr("f12".to_owned());
        unsafe { extended.put_Property(shortcut.as_ptr(), &mut value) }.expect("set case-insensitive key name");
        press(0x20);
        assert_eq!(
            control.compatibility.borrow().keyboard_hook_mode,
            0,
            "old key no longer toggles"
        );
        keys[usize::from(VK_CONTROL.0)] = 0;
        unsafe { SetKeyboardState(&keys) }.expect("release Ctrl");
        press(0x7b);
        assert_eq!(
            control.compatibility.borrow().keyboard_hook_mode,
            0,
            "both modifiers are required"
        );
        keys[usize::from(VK_CONTROL.0)] = 0x80;
        unsafe { SetKeyboardState(&keys) }.expect("hold Ctrl again");
        press(0x7b);
        assert_eq!(control.compatibility.borrow().keyboard_hook_mode, 1);
    }

    #[test]
    fn background_input_controls_host_delivered_keys_without_focus() {
        // oracle: spec Microsoft IMsTscAdvancedSettings::allowBackgroundInput, Property value.
        let control = Control::new();
        let mut object = advanced_settings_object(&control.compatibility);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);
        control.state.set(ConnectionState::Connected);
        let key = Scancode::from_u8(false, 0x1e);
        let window = HWND::default();
        let key_data = LPARAM(0x001e_0001);

        control.handle_activex_window_message(window, WM_KEYDOWN, WPARAM(0x41), key_data);
        assert!(receiver.try_recv().is_err(), "unfocused input is disabled by default");
        assert!(!control.input_database.borrow().is_key_pressed(key));

        assert_eq!(unsafe { advanced_put_allow_background_input(this, 1) }, S_OK);
        control.handle_activex_window_message(window, WM_KEYDOWN, WPARAM(0x41), key_data);
        assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::FastPath(_))));
        assert!(control.input_database.borrow().is_key_pressed(key));

        control.handle_activex_window_message(window, WM_KILLFOCUS, WPARAM(0), LPARAM(0));
        assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::FastPath(_))));
        assert!(!control.input_database.borrow().is_key_pressed(key));

        assert_eq!(unsafe { advanced_put_allow_background_input(this, 0) }, S_OK);
        control.handle_activex_window_message(window, WM_KEYDOWN, WPARAM(0x41), key_data);
        assert!(
            receiver.try_recv().is_err(),
            "disabling the property takes effect immediately"
        );

        assert_eq!(unsafe { advanced_put_allow_background_input(this, -1) }, S_OK);
        control.handle_activex_window_message(window, WM_KEYDOWN, WPARAM(0x41), key_data);
        assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::FastPath(_))));
        assert_eq!(unsafe { advanced_put_allow_background_input(this, 0) }, S_OK);
        control.handle_activex_window_message(window, WM_UPDATE_INPUT_POLICY, WPARAM(0), LPARAM(0));
        assert!(
            !control.input_database.borrow().is_key_pressed(key),
            "disabling background input releases held keys"
        );
        assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::FastPath(_))));
    }

    #[test]
    fn unfocused_top_edge_hover_reveals_the_connection_bar_without_forwarding_the_mouse() {
        // oracle: spec Microsoft IMsTscAdvancedSettings::allowBackgroundInput governs remote input, not local connection bar UI.
        let control = Control::new();
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);
        control.state.set(ConnectionState::Connected);
        let bar = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create hidden connection bar");
        control.connection_bar.set(bar);

        control.handle_activex_window_message(HWND::default(), WM_MOUSEMOVE, WPARAM(0), LPARAM(0x0000_0010));
        let revealed = control.connection_bar_visible.get();
        control.connection_bar.set(HWND::default());
        unsafe { DestroyWindow(bar) }.expect("destroy hidden connection bar");

        assert!(revealed, "top-edge hover must reveal the auto-hidden connection bar");
        assert!(receiver.try_recv().is_err(), "unfocused mouse input stays local");
    }

    #[test]
    fn super_pan_com_setting_exposes_the_oversized_fullscreen_desktop() {
        // oracle: spec Microsoft IMsRdpClientAdvancedSettings7::EnableSuperPan, oversized fullscreen desktop navigation.
        let control = Control::new();
        let mut object = advanced_settings_object(&control.compatibility);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        let client = RECT {
            left: 0,
            top: 0,
            right: 200,
            bottom: 100,
        };
        assert_eq!(unsafe { advanced_put_enable_super_pan(this, VARIANT_TRUE.0) }, S_OK);
        let mut enabled = VARIANT_FALSE.0;
        assert_eq!(unsafe { advanced_get_enable_super_pan(this, &mut enabled) }, S_OK);
        assert_eq!(enabled, VARIANT_TRUE.0);
        assert_eq!(control.frame_viewport(&client, 400, 200), (-100, -50, 400, 200));
        control.settings.borrow_mut().fullscreen = true;
        assert_eq!(control.frame_viewport(&client, 400, 200), (0, 0, 400, 200));
        assert_eq!(unsafe { advanced_put_enable_super_pan(this, VARIANT_FALSE.0) }, S_OK);
        assert_eq!(control.frame_viewport(&client, 400, 200), (-100, -50, 400, 200));
    }

    #[test]
    fn super_pan_scrolls_at_edges_without_reaching_past_the_desktop() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CUI::UISuperPan applies outward raw deltas times the factor.
        let control = Control::new();
        let mut object = advanced_settings_object(&control.compatibility);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        assert_eq!(unsafe { advanced_put_enable_super_pan(this, VARIANT_TRUE.0) }, S_OK);
        assert_eq!(unsafe { advanced_put_super_pan_acceleration_factor(this, 2) }, S_OK);
        control.settings.borrow_mut().fullscreen = true;
        *control.frame.borrow_mut() = Frame::new(400, 200, 1);
        let client = RECT {
            left: 0,
            top: 0,
            right: 200,
            bottom: 100,
        };
        let report = |point, dx, dy| {
            handle_raw_mouse_report(
                &control,
                Some((client, point)),
                windows::Win32::UI::Input::RAWMOUSE {
                    lLastX: dx,
                    lLastY: dy,
                    ..Default::default()
                },
            );
        };
        report(POINT { x: 199, y: 99 }, 10, 5);
        assert_eq!(control.frame_viewport(&client, 400, 200), (-20, -10, 400, 200));
        report(POINT { x: 100, y: 50 }, 10, 5);
        assert_eq!(
            control.frame_viewport(&client, 400, 200),
            (-20, -10, 400, 200),
            "interior motion does not pan"
        );
        report(POINT { x: 199, y: 99 }, -5, -5);
        assert_eq!(
            control.frame_viewport(&client, 400, 200),
            (-20, -10, 400, 200),
            "inward motion does not pan"
        );
        report(POINT { x: 199, y: 99 }, 10_000, 10_000);
        let (_, _, width, height) = control.frame_viewport(&client, 400, 200);
        let (x, y, _, _) = control.frame_viewport(&client, 400, 200);
        assert!(0 <= x + width - client.right && 0 <= y + height - client.bottom);
        report(POINT { x: 0, y: 0 }, -10, -5);
        assert_eq!(control.frame_viewport(&client, 400, 200), (0, 0, 400, 200));
    }

    #[test]
    fn super_pan_keeps_remote_pointer_coordinates_in_the_visible_viewport() {
        // oracle: spec Microsoft IMsRdpClientAdvancedSettings7::EnableSuperPan; pixel coordinates are hand-derived.
        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe { DestroyWindow(self.0) }.expect("destroy test renderer");
            }
        }
        let window = TestWindow(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    200,
                    100,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("create hidden renderer"),
        );
        let control = Control::new();
        let (sender, mut receiver) = RdpInputSender::channel(4);
        *control.input_sender.borrow_mut() = Some(sender);
        *control.frame.borrow_mut() = Frame::new(400, 200, 1);
        control.compatibility.borrow_mut().renderer_window = window.0;
        control.compatibility.borrow_mut().input_policy.super_pan_enabled = true;
        control.settings.borrow_mut().fullscreen = true;
        let client = RECT {
            left: 0,
            top: 0,
            right: 200,
            bottom: 100,
        };
        handle_raw_mouse_report(
            &control,
            Some((client, POINT { x: 199, y: 99 })),
            windows::Win32::UI::Input::RAWMOUSE {
                lLastX: 10,
                lLastY: 5,
                ..Default::default()
            },
        );
        assert_eq!(
            control.mouse_position(window.0, 199, 99),
            Some(MousePosition { x: 209, y: 104 })
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if matches!(events.as_slice(), [FastPathInputEvent::MouseEvent(event)] if event.x_position == 209 && event.y_position == 104)
        ));
    }

    #[test]
    fn relative_capture_keeps_the_panned_viewport() {
        let control = Control::new();
        control.compatibility.borrow_mut().input_policy.super_pan_enabled = true;
        control.settings.borrow_mut().fullscreen = true;
        control.super_pan_offset.set((25, 10));
        let client = RECT {
            right: 200,
            bottom: 100,
            ..Default::default()
        };
        control.relative_mouse.borrow_mut().capture = Some(RelativeMouseCapture {
            raw_input: RawMouseRegistration { token: 0 },
            restore_position: None,
            pressed: PointerRelFlags::empty(),
        });
        let viewport = control.frame_viewport(&client, 400, 200);
        control.relative_mouse.borrow_mut().capture = None;
        assert_eq!(viewport, (-25, -10, 400, 200));
    }

    #[test]
    fn raw_mouse_registration_restores_live_owner_after_cross_thread_release() {
        // oracle: RegisterRawInputDevices assigns one process-wide target for each raw input device.
        use std::sync::mpsc;
        use windows::Win32::UI::Input::{GetRegisteredRawInputDevices, RIDEV_INPUTSINK};
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;

        if std::env::var_os("IRONRDP_TEST_RAW_MOUSE_REGISTRATION_HANDOFF").is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "control::input_policy::tests::raw_mouse_registration_restores_live_owner_after_cross_thread_release",
                ])
                .env("IRONRDP_TEST_RAW_MOUSE_REGISTRATION_HANDOFF", "1")
                .status()
                .expect("run process-wide registration handoff test in isolation");
            assert!(status.success());
            return;
        }

        let host = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -30_000,
                -30_000,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create host target");
        register_raw_mouse(host, RIDEV_INPUTSINK).expect("register host input");

        let (a_ready_sender, a_ready_receiver) = mpsc::channel();
        let (a_release_command, a_release_receiver) = mpsc::channel();
        let (a_release_acknowledged, a_acknowledged_receiver) = mpsc::channel();
        let a = std::thread::spawn(move || {
            let window = create_raw_input_test_window();
            let registration =
                RawMouseRegistration::acquire(window, Default::default()).expect("register first renderer");
            a_ready_sender.send(window.0 as usize).expect("report first renderer");
            a_release_receiver.recv().expect("wait for release");
            registration.release().expect("release first renderer");
            a_release_acknowledged.send(()).expect("report first release");
            unsafe { DestroyWindow(window) }.expect("destroy first renderer");
        });
        let a_window = a_ready_receiver.recv().expect("first renderer is ready");

        let (b_ready_sender, b_ready_receiver) = mpsc::channel();
        let (b_release_command, b_release_receiver) = mpsc::channel();
        let (b_release_acknowledged, b_acknowledged_receiver) = mpsc::channel();
        let b = std::thread::spawn(move || {
            let window = create_raw_input_test_window();
            let registration =
                RawMouseRegistration::acquire(window, Default::default()).expect("register second renderer");
            b_ready_sender.send(window.0 as usize).expect("report second renderer");
            b_release_receiver.recv().expect("wait for release");
            registration.release().expect("release second renderer");
            b_release_acknowledged.send(()).expect("report second release");
            unsafe { DestroyWindow(window) }.expect("destroy second renderer");
        });
        let b_window = b_ready_receiver.recv().expect("second renderer is ready");
        assert_ne!(a_window, b_window);
        assert_raw_mouse_registration(HWND(b_window as *mut _), Default::default());

        a_release_command.send(()).expect("release first renderer");
        a_acknowledged_receiver.recv().expect("first renderer released");
        assert_raw_mouse_registration(HWND(b_window as *mut _), Default::default());

        b_release_command.send(()).expect("release second renderer");
        b_acknowledged_receiver.recv().expect("second renderer released");
        assert_raw_mouse_registration(host, RIDEV_INPUTSINK);

        a.join().expect("first renderer thread");
        b.join().expect("second renderer thread");
        register_raw_mouse(HWND::default(), RIDEV_REMOVE).expect("remove isolated registration");
        unsafe { DestroyWindow(host) }.expect("destroy host target");

        fn create_raw_input_test_window() -> HWND {
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP,
                    -30_000,
                    -30_000,
                    1,
                    1,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("create renderer target")
        }

        fn assert_raw_mouse_registration(target: HWND, flags: windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS) {
            let mut device = RAWINPUTDEVICE::default();
            let mut count = 1;
            assert_eq!(
                unsafe {
                    GetRegisteredRawInputDevices(Some(&mut device), &mut count, size_of::<RAWINPUTDEVICE>() as u32)
                },
                1,
            );
            assert_eq!(device.hwndTarget, target);
            assert_eq!(device.dwFlags, flags);
        }
    }

    #[test]
    fn super_pan_registration_survives_input_cancel_and_resumes_after_reenable() {
        // oracle: Microsoft EnableSuperPan documents edge panning; RegisterRawInputDevices documents process-wide registration ownership.
        use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
        use windows::Win32::UI::Input::{GetRegisteredRawInputDevices, RIDEV_INPUTSINK};
        use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW};

        if std::env::var_os("IRONRDP_TEST_SUPER_PAN_REGISTRATION").is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "control::input_policy::tests::super_pan_registration_survives_input_cancel_and_resumes_after_reenable",
                ])
                .env("IRONRDP_TEST_SUPER_PAN_REGISTRATION", "1")
                .status()
                .expect("run process-wide registration test in isolation");
            assert!(status.success());
            return;
        }
        let host = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -30_000,
                -30_000,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create host target");
        let renderer = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                -30_000,
                -30_000,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create renderer target");
        unsafe { SetFocus(Some(renderer)) }.expect("focus isolated renderer");
        register_raw_mouse(host, RIDEV_INPUTSINK).expect("register host input");
        let control = Control::new();
        control.compatibility.borrow_mut().renderer_window = renderer;
        control.compatibility.borrow_mut().input_policy.super_pan_enabled = true;
        control.settings.borrow_mut().fullscreen = true;
        control.state.set(ConnectionState::Connected);

        update_super_pan(&control, renderer);
        assert_registration(renderer, windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0));
        control.handle_activex_window_message(renderer, WM_CANCELMODE, WPARAM(0), LPARAM(0));
        assert_registration(renderer, windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0));
        control.handle_activex_window_message(renderer, WM_ENABLE, WPARAM(0), LPARAM(0));
        assert_registration(host, RIDEV_INPUTSINK);
        control.handle_activex_window_message(renderer, WM_ENABLE, WPARAM(1), LPARAM(0));
        assert_registration(renderer, windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0));
        // WM_SHOWWINDOW announces the hide before the visible style changes.
        control.handle_activex_window_message(renderer, WM_SHOWWINDOW, WPARAM(0), LPARAM(0));
        assert_registration(host, RIDEV_INPUTSINK);
        control.handle_activex_window_message(renderer, WM_SHOWWINDOW, WPARAM(1), LPARAM(0));
        assert_registration(host, RIDEV_INPUTSINK);
        let mut refresh = MSG::default();
        assert!(
            unsafe {
                PeekMessageW(
                    &mut refresh,
                    Some(renderer),
                    WM_UPDATE_INPUT_POLICY,
                    WM_UPDATE_INPUT_POLICY,
                    PM_REMOVE,
                )
            }
            .as_bool()
        );
        control.handle_activex_window_message(renderer, refresh.message, refresh.wParam, refresh.lParam);
        assert_registration(renderer, windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0));

        unsafe {
            SetCapture(renderer);
            SetFocus(None).expect("move focus away from the renderer");
        }
        control.handle_activex_window_message(renderer, WM_KILLFOCUS, WPARAM(0), LPARAM(0));
        assert_ne!(unsafe { GetCapture() }, renderer);
        assert_registration(host, RIDEV_INPUTSINK);
        let _ = unsafe { SetFocus(Some(renderer)) };
        assert_eq!(unsafe { GetFocus() }, renderer);
        update_super_pan(&control, renderer);

        release_super_pan(&control);
        assert_registration(host, RIDEV_INPUTSINK);

        update_super_pan(&control, renderer);
        register_raw_mouse(host, windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0))
            .expect("host takes registration back");
        release_super_pan(&control);
        assert_registration(host, windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0));
        register_raw_mouse(HWND::default(), RIDEV_REMOVE).expect("remove isolated registration");
        unsafe { DestroyWindow(renderer) }.expect("destroy renderer");
        unsafe { DestroyWindow(host) }.expect("destroy host");
        return;

        fn assert_registration(target: HWND, flags: windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS) {
            let mut device = RAWINPUTDEVICE::default();
            let mut count = 1;
            assert_eq!(
                unsafe {
                    GetRegisteredRawInputDevices(Some(&mut device), &mut count, size_of::<RAWINPUTDEVICE>() as u32)
                },
                1,
            );
            assert_eq!(device.hwndTarget, target);
            assert_eq!(device.dwFlags, flags);
        }
    }

    #[test]
    fn changing_smart_sizing_posts_a_super_pan_policy_update() {
        // oracle: spec Microsoft IMsRdpClientAdvancedSettings7::EnableSuperPan, oversized fullscreen navigation.
        use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW};

        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create hidden renderer");
        let settings = Rc::new(RefCell::new(CompatibilitySettings::default()));
        settings.borrow_mut().renderer_window = window;
        settings.borrow_mut().smart_sizing = true;
        settings.borrow_mut().input_policy.super_pan_enabled = true;
        let mut object = advanced_settings_object(&settings);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        assert_eq!(unsafe { advanced_put_smart_sizing(this, VARIANT_FALSE.0) }, S_OK);
        let mut message = MSG::default();
        assert!(
            unsafe {
                PeekMessageW(
                    &mut message,
                    Some(window),
                    WM_UPDATE_INPUT_POLICY,
                    WM_UPDATE_INPUT_POLICY,
                    PM_REMOVE,
                )
            }
            .as_bool(),
            "input registration must update without another focus or geometry event"
        );
        unsafe { DestroyWindow(window) }.expect("destroy hidden renderer");
    }

    #[test]
    fn super_pan_acceleration_factor_round_trips_and_caps_at_fifty() {
        // oracle: reference mstscax.dll 10.0.26100.8875 rejects zero through COM and caps values above 50.
        let settings = Rc::new(RefCell::new(CompatibilitySettings::default()));
        let mut object = advanced_settings_object(&settings);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        let mut factor = 0;
        assert_eq!(
            unsafe { advanced_get_super_pan_acceleration_factor(this, &mut factor) },
            S_OK
        );
        assert_eq!(factor, 1);
        assert_eq!(
            unsafe { advanced_put_super_pan_acceleration_factor(this, 0) },
            E_INVALIDARG
        );
        assert_eq!(
            unsafe { advanced_get_super_pan_acceleration_factor(this, &mut factor) },
            S_OK
        );
        assert_eq!(factor, 1);
        for value in [1, 2, 50, 51, u32::MAX] {
            assert_eq!(unsafe { advanced_put_super_pan_acceleration_factor(this, value) }, S_OK);
            assert_eq!(
                unsafe { advanced_get_super_pan_acceleration_factor(this, &mut factor) },
                S_OK
            );
            assert_eq!(factor, value.min(50));
        }
        assert_eq!(
            unsafe { advanced_get_super_pan_acceleration_factor(this, ptr::null_mut()) },
            E_POINTER
        );
    }

    #[test]
    fn keyboard_toggle_rejects_unmapped_names_and_wrong_variant_types() {
        // oracle: reference Devolutions/MsRdpEx@5b601f2f6d75:dll/KeyMaps.cpp defines the mapped key names.
        let control: IMsRdpExtendedSettings = Control::new().into();
        let key = BSTR::from("KeyboardHookToggleShortcutKey");
        let enabled = BSTR::from("KeyboardHookToggleShortcutEnabled");
        for name in [
            "",
            "None",
            "PrintScreen",
            "F0",
            "F13",
            "F01",
            "space\0ignored",
            "NumPad_Enter",
            "unknown",
        ] {
            let mut value = variant_bstr(name.to_owned());
            assert_eq!(
                unsafe { control.put_Property(key.as_ptr(), &mut value) }
                    .expect_err("unmapped shortcut")
                    .code(),
                E_INVALIDARG,
                "{name:?}",
            );
        }
        let mut value = variant_bool_value(true);
        assert_eq!(
            unsafe { control.put_Property(key.as_ptr(), &mut value) }
                .expect_err("key must be a BSTR")
                .code(),
            DISP_E_TYPEMISMATCH,
        );
        let mut value = variant_bstr("space".to_owned());
        assert_eq!(
            unsafe { control.put_Property(enabled.as_ptr(), &mut value) }
                .expect_err("enabled must be a BOOL")
                .code(),
            DISP_E_TYPEMISMATCH,
        );
        assert_eq!(
            unsafe { control.put_Property(key.as_ptr(), ptr::null_mut()) }
                .expect_err("null input")
                .code(),
            E_POINTER,
        );
        assert_eq!(
            unsafe { control.get_Property(key.as_ptr(), ptr::null_mut()) }
                .expect_err("null output")
                .code(),
            E_POINTER,
        );
        let mut value = VARIANT::default();
        unsafe { control.get_Property(key.as_ptr(), &mut value) }.expect("failed writes preserve the key");
        assert_eq!(variant_string(&value, ptr::null_mut()).expect("BSTR"), "Space");
    }

    #[test]
    fn super_pan_rejects_invalid_flags_and_unsupported_session_modes() {
        // oracle: spec Microsoft IMsRdpClientAdvancedSettings7::EnableSuperPan, VARIANT_BOOL and single-desktop limits.
        let settings = Rc::new(RefCell::new(CompatibilitySettings::default()));
        let mut object = advanced_settings_object(&settings);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        assert_eq!(unsafe { advanced_put_enable_super_pan(this, 1) }, E_INVALIDARG);
        assert_eq!(
            unsafe { advanced_get_enable_super_pan(this, ptr::null_mut()) },
            E_POINTER
        );
        settings.borrow_mut().use_multimon = true;
        assert_eq!(
            unsafe { advanced_put_enable_super_pan(this, VARIANT_TRUE.0) },
            E_NOTIMPL
        );
        assert_eq!(unsafe { advanced_put_enable_super_pan(this, VARIANT_FALSE.0) }, S_OK);
        settings.borrow_mut().use_multimon = false;
        settings.borrow_mut().remote_program_mode = true;
        assert_eq!(
            unsafe { advanced_put_enable_super_pan(this, VARIANT_TRUE.0) },
            E_NOTIMPL
        );
        let mut enabled = VARIANT_TRUE.0;
        assert_eq!(unsafe { advanced_get_enable_super_pan(this, &mut enabled) }, S_OK);
        assert_eq!(enabled, VARIANT_FALSE.0);
    }

    #[test]
    fn unsupported_input_settings_accept_only_the_value_ironrdp_implements() {
        let settings = Rc::new(RefCell::new(CompatibilitySettings::default()));
        let mut object = advanced_settings_object(&settings);
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();

        assert_eq!(
            unsafe { advanced_put_sas_sequence(this, SAS_SEQUENCE_CTRL_ALT_DEL) },
            S_OK
        );
        assert_eq!(unsafe { advanced_put_sas_sequence(this, 0) }, E_NOTIMPL);
        assert_eq!(unsafe { advanced_put_disable_ctrl_alt_del(this, 1) }, S_OK);
        assert_eq!(unsafe { advanced_put_disable_ctrl_alt_del(this, 0) }, E_NOTIMPL);
        assert_eq!(unsafe { advanced_put_double_click_detect(this, 0) }, S_OK);
        assert_eq!(unsafe { advanced_put_double_click_detect(this, 1) }, E_NOTIMPL);
        assert_eq!(unsafe { advanced_put_relative_mouse_mode(this, VARIANT_FALSE.0) }, S_OK);
        assert_eq!(
            unsafe { advanced_put_relative_mouse_mode(this, VARIANT_TRUE.0) },
            E_NOTIMPL
        );

        let mut value = 0;
        assert_eq!(unsafe { advanced_get_sas_sequence(this, &mut value) }, S_OK);
        assert_eq!(value, SAS_SEQUENCE_CTRL_ALT_DEL);
        assert_eq!(unsafe { advanced_get_disable_ctrl_alt_del(this, &mut value) }, S_OK);
        assert_eq!(value, 1);
        assert_eq!(unsafe { advanced_get_double_click_detect(this, &mut value) }, S_OK);
        assert_eq!(value, 0);
        let mut flag = VARIANT_TRUE.0;
        assert_eq!(unsafe { advanced_get_relative_mouse_mode(this, &mut flag) }, S_OK);
        assert_eq!(flag, VARIANT_FALSE.0);
    }

    type HotkeyEvents = Arc<Mutex<Vec<(i32, Vec<i32>)>>>;

    #[implement(IDispatch)]
    struct HotkeySink {
        seen: HotkeyEvents,
    }

    impl IDispatch_Impl for HotkeySink_Impl {
        fn GetTypeInfoCount(&self) -> Result<u32> {
            Ok(0)
        }

        fn GetTypeInfo(&self, _itinfo: u32, _lcid: u32) -> Result<ITypeInfo> {
            Err(Error::from_hresult(E_NOTIMPL))
        }

        fn GetIDsOfNames(
            &self,
            _riid: *const GUID,
            _names: *const PCWSTR,
            _count: u32,
            _lcid: u32,
            _dispids: *mut i32,
        ) -> Result<()> {
            Err(Error::from_hresult(DISP_E_UNKNOWNNAME))
        }

        fn Invoke(
            &self,
            dispid: i32,
            _riid: *const GUID,
            _lcid: u32,
            _flags: DISPATCH_FLAGS,
            params: *const DISPPARAMS,
            _result: *mut VARIANT,
            _exception: *mut EXCEPINFO,
            _argument_error: *mut u32,
        ) -> Result<()> {
            let params = unsafe { params.as_ref() }.ok_or_else(|| Error::from_hresult(E_POINTER))?;
            let arguments = (0..params.cArgs)
                .map(|index| variant_i32_value(unsafe { &*params.rgvarg.add(index as usize) }, ptr::null_mut()))
                .collect::<Result<Vec<_>>>()?;
            self.seen
                .lock()
                .expect("events are available")
                .push((dispid, arguments));
            Ok(())
        }
    }

    fn record_hotkey_events(control: &Control) -> HotkeyEvents {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let dispatch: IDispatch = HotkeySink {
            seen: Arc::clone(&seen),
        }
        .into();
        control.sinks.borrow_mut().insert(1, EventSink { cookie: 1, dispatch });
        seen
    }

    #[test]
    fn connection_bar_hotkey_notifies_host_before_remote_alt_home_translation() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CTSInput::IHPostMessageToMainWindow reserves Ctrl+Alt+Home.
        let _keyboard = ThreadKeyboardState::new();
        ThreadKeyboardState::modifiers(true, true);
        let control = Control::new();
        control.set_fullscreen(true).expect("enter fullscreen");
        control.state.set(ConnectionState::Connected);
        control.compatibility.borrow_mut().display_connection_bar = VARIANT_FALSE.0;
        control.compatibility.borrow_mut().allow_background_input = 1;
        let seen = record_hotkey_events(&control);
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);

        assert!(control.handle_activex_window_message(
            HWND::default(),
            WM_KEYDOWN,
            WPARAM(usize::from(VK_HOME.0)),
            LPARAM(0x0147_0001),
        ));

        // oracle: reference mstscax.dll 10.0.26100.8875 CUI::UI_OnAxToBBar forwards host-owned-bar focus as DISPID 30.
        assert_eq!(*seen.lock().expect("hotkey events"), [(30, Vec::new())]);
        assert!(
            receiver.try_recv().is_err(),
            "the reserved chord sends no remote Home or Start"
        );
    }

    #[test]
    fn connection_bar_hotkey_suppresses_repeats_and_keyup_after_modifiers_are_released() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CTSInput reserves Home before remote hotkey translation.
        let _keyboard = ThreadKeyboardState::new();
        let control = Control::new();
        control.set_fullscreen(true).expect("enter fullscreen");
        control.state.set(ConnectionState::Connected);
        control.compatibility.borrow_mut().display_connection_bar = VARIANT_FALSE.0;
        let seen = record_hotkey_events(&control);
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);

        ThreadKeyboardState::modifiers(true, false);
        key_message(&control, WM_KEYDOWN, VK_CONTROL, 0x001d_0001);
        ThreadKeyboardState::modifiers(true, true);
        key_message(&control, WM_SYSKEYDOWN, VK_MENU, 0x2038_0001);
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1d)]
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x38)]
        ));

        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0147_0001);
        assert_eq!(*seen.lock().expect("hotkey events"), [(30, Vec::new())]);
        key_message(&control, WM_KEYDOWN, VK_HOME, 0x4147_0001);
        assert!(
            receiver.try_recv().is_err(),
            "repeating the reserved chord sends no remote input"
        );

        ThreadKeyboardState::modifiers(false, true);
        key_message(&control, WM_KEYUP, VK_CONTROL, 0xc01d_0001);
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1d)]
        ));
        key_message(&control, WM_SYSKEYDOWN, VK_HOME, 0x6147_0001);
        assert!(
            receiver.try_recv().is_err(),
            "releasing Ctrl must not turn a held Home into remote Alt+Home"
        );
        ThreadKeyboardState::modifiers(false, false);
        key_message(&control, WM_SYSKEYUP, VK_MENU, 0xe038_0001);
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x38)]
        ));

        key_message(&control, WM_KEYDOWN, VK_HOME, 0x4147_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc147_0001);
        assert!(
            receiver.try_recv().is_err(),
            "Home stays reserved after the modifiers are released"
        );

        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0147_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc147_0001);
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, 0x47)]
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice()
                    == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x47)]
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn connection_bar_hotkey_is_consumed_without_notifying_the_host_in_windowed_mode() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CTSInput consumes Ctrl+Alt+Home outside fullscreen.
        let _keyboard = ThreadKeyboardState::new();
        ThreadKeyboardState::modifiers(true, true);
        let control = Control::new();
        control.compatibility.borrow_mut().display_connection_bar = VARIANT_FALSE.0;
        let seen = record_hotkey_events(&control);
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);

        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0147_0001);
        key_message(&control, WM_KEYDOWN, VK_HOME, 0x4147_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc147_0001);

        assert!(seen.lock().expect("hotkey events").is_empty());
        assert!(
            receiver.try_recv().is_err(),
            "windowed Ctrl+Alt+Home never becomes remote Start"
        );
    }

    #[test]
    fn connection_bar_hotkey_raises_no_host_event_without_a_connection() {
        // oracle: reference mstscax.dll 10.0.26100.8875 shows the connection bar only for a connected full-screen session.
        let _keyboard = ThreadKeyboardState::new();
        ThreadKeyboardState::modifiers(true, true);
        let control = Control::new();
        control.set_fullscreen(true).expect("enter fullscreen");
        control.compatibility.borrow_mut().display_connection_bar = VARIANT_FALSE.0;
        let seen = record_hotkey_events(&control);
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);

        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0147_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc147_0001);

        assert!(seen.lock().expect("hotkey events").is_empty());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn connection_bar_hotkey_precedes_configured_shortcuts_without_the_extended_key_flag() {
        // oracle: regression Devolutions/IronRDP#2739 (reserve Ctrl+Alt+VK_HOME before configurable shortcuts).
        let _keyboard = ThreadKeyboardState::new();
        ThreadKeyboardState::modifiers(true, true);
        let control = Control::new();
        control.set_fullscreen(true).expect("enter fullscreen");
        control.state.set(ConnectionState::Connected);
        {
            let mut compatibility = control.compatibility.borrow_mut();
            compatibility.display_connection_bar = VARIANT_FALSE.0;
            compatibility.container_handled_fullscreen = 1;
            compatibility.input_policy.hotkeys.full_screen = u32::from(VK_HOME.0);
            compatibility.input_policy.focus_release_events = true;
            compatibility.input_policy.hotkeys.focus_release_left = u32::from(VK_HOME.0);
        }
        let seen = record_hotkey_events(&control);
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);

        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0047_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc047_0001);
        control
            .compatibility
            .borrow_mut()
            .input_policy
            .full_screen_hotkey_disabled = true;
        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0047_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc047_0001);

        assert_eq!(
            *seen.lock().expect("hotkey events"),
            [(30, Vec::new()), (30, Vec::new())]
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn connection_bar_hotkey_preserves_alt_home_after_focus_moves_before_keyup() {
        // oracle: spec Microsoft Learn "Remote Desktop Services Shortcut Keys" §remote-desktop-services-shortcut-keys
        // (Alt+Home invokes remote Start as Ctrl+Esc).
        // oracle: spec Microsoft Learn "Keyboard Input Overview" §scan-codes (Left Ctrl 001D and Escape 0001).
        let _keyboard = ThreadKeyboardState::new();
        ThreadKeyboardState::modifiers(true, true);
        let control = Control::new();
        control.set_fullscreen(true).expect("enter fullscreen");
        control.state.set(ConnectionState::Connected);
        control.compatibility.borrow_mut().display_connection_bar = VARIANT_FALSE.0;
        let seen = record_hotkey_events(&control);
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);

        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0147_0001);
        assert!(control.handle_activex_window_message(HWND::default(), WM_KILLFOCUS, WPARAM(0), LPARAM(0)));
        assert!(receiver.try_recv().is_err());

        // The bar received Home's release; the next renderer key press must not remain suppressed.
        ThreadKeyboardState::modifiers(false, true);
        key_message(&control, WM_SYSKEYDOWN, VK_MENU, 0x2038_0001);
        assert!(matches!(
            receiver.try_recv(),
            Ok(RdpInputEvent::FastPath(events))
                if events.as_slice() == [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x38)]
        ));
        key_message(&control, WM_SYSKEYDOWN, VK_HOME, 0x2147_0001);
        let RdpInputEvent::FastPath(events) = receiver.try_recv().expect("Alt+Home sends remote Ctrl+Esc") else {
            panic!("expected fast-path input");
        };
        assert!(events.contains(&FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1d)));
        assert!(events.contains(&FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x01)));
        assert_eq!(
            *seen.lock().expect("hotkey events"),
            [(DISPID_ON_CONNECTION_BAR_PULL_DOWN, Vec::new())]
        );
    }

    #[test]
    fn connection_bar_hotkey_keeps_control_alt_break_as_the_fullscreen_shortcut() {
        // oracle: reference mstscax.dll 10.0.26100.8875 Ctrl+Alt+Break requests fullscreen, not bar focus.
        // oracle: spec Microsoft Learn "IMsTscAxEvents::OnRequestGoFullScreen method" §imstscaxeventsonrequestgofullscreen-method.
        // oracle: spec Microsoft Learn "IMsTscAxEvents::OnRequestLeaveFullScreen method" §imstscaxeventsonrequestleavefullscreen-method.
        // oracle: reference mstscax.dll 10.0.26100.8875 CUI::UI_OnAxToBBar forwards host-owned-bar focus.
        let _keyboard = ThreadKeyboardState::new();
        ThreadKeyboardState::modifiers(true, true);
        let control = Control::new();
        {
            let mut compatibility = control.compatibility.borrow_mut();
            compatibility.display_connection_bar = VARIANT_FALSE.0;
            compatibility.container_handled_fullscreen = 1;
        }
        let seen = record_hotkey_events(&control);
        let (sender, mut receiver) = RdpInputSender::channel(8);
        *control.input_sender.borrow_mut() = Some(sender);

        key_message(&control, WM_KEYDOWN, VK_CANCEL, 0x0146_0001);
        key_message(&control, WM_KEYUP, VK_CANCEL, 0xc146_0001);
        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0147_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc147_0001);
        assert_eq!(
            *seen.lock().expect("hotkey events"),
            [(DISPID_ON_REQUEST_GO_FULL_SCREEN, Vec::new())]
        );

        control.set_fullscreen(true).expect("host confirms fullscreen");
        control.state.set(ConnectionState::Connected);
        seen.lock().expect("hotkey events").clear();
        key_message(&control, WM_KEYDOWN, VK_HOME, 0x0147_0001);
        key_message(&control, WM_KEYDOWN, VK_CANCEL, 0x0146_0001);
        key_message(&control, WM_KEYUP, VK_CANCEL, 0xc146_0001);
        key_message(&control, WM_KEYUP, VK_HOME, 0xc147_0001);
        assert_eq!(
            *seen.lock().expect("hotkey events"),
            [
                (DISPID_ON_CONNECTION_BAR_PULL_DOWN, Vec::new()),
                (DISPID_ON_REQUEST_LEAVE_FULL_SCREEN, Vec::new()),
            ]
        );
        assert!(
            receiver.try_recv().is_err(),
            "both local shortcuts consume their key releases"
        );
    }

    #[test]
    fn focus_release_hotkey_raises_on_focus_released_with_its_direction() {
        let control = Control::new();
        let seen = record_hotkey_events(&control);

        assert!(!handle_hotkey(
            &control,
            HWND::default(),
            key(VK_RIGHT, true, true, true)
        ));
        control.compatibility.borrow_mut().input_policy.focus_release_events = true;
        assert!(handle_hotkey(
            &control,
            HWND::default(),
            key(VK_RIGHT, true, true, true)
        ));
        assert!(handle_hotkey(&control, HWND::default(), key(VK_DOWN, true, true, true)));

        assert_eq!(
            *seen.lock().expect("events are available"),
            [
                (DISPID_ON_FOCUS_RELEASED, vec![1]),
                (DISPID_ON_FOCUS_RELEASED, vec![-2])
            ]
        );
    }

    #[test]
    fn accelerator_passthrough_keeps_alt_messages_for_the_session() {
        let mut policy = InputPolicy::default();
        for message in [WM_SYSKEYDOWN, WM_SYSKEYUP, WM_SYSCHAR] {
            assert!(!offers_accelerator_to_container(&policy, message));
        }
        assert!(offers_accelerator_to_container(&policy, WM_KEYDOWN));

        policy.accelerator_passthrough = false;
        assert!(offers_accelerator_to_container(&policy, WM_SYSKEYDOWN));
    }

    #[test]
    fn ignored_client_mouse_input_stops_local_mouse_messages() {
        let control = Control::new();
        assert!(local_mouse_input_enabled(&control));
        control
            .compatibility
            .borrow_mut()
            .input_policy
            .ignore_client_mouse_input = true;
        assert!(!local_mouse_input_enabled(&control));
    }

    #[test]
    fn wheel_deltas_split_into_fast_path_sized_rotations() {
        let rotations = |delta| {
            wheel_operations(true, delta)
                .into_iter()
                .map(|operation| match operation {
                    Operation::WheelRotations(rotation) => rotation.rotation_units,
                    other => panic!("unexpected operation {other:?}"),
                })
                .collect::<Vec<_>>()
        };
        assert!(rotations(0).is_empty());
        assert_eq!(rotations(120), [120]);
        assert_eq!(rotations(600), [255, 255, 90]);
        assert_eq!(rotations(-600), [-256, -256, -88]);
    }

    #[test]
    fn hooked_system_shortcuts_forward_remotely_when_keyboard_hook_mode_applies() {
        // oracle: reference mstscax.dll CTSInput::IHLowLevelKeyboardProc intercepts Alt+Tab, Alt+Esc,
        // Ctrl+Esc, Alt+Space, and PrintScreen when KeyboardHookMode routes system keys remotely.
        let (control, mut receiver) = windows_key_control(ConnectionState::Connected, false, 1, false);
        let cases = [
            ("Alt+Tab", u32::from(VK_TAB.0), true, false, false, 0x0f),
            ("Alt+Esc", u32::from(VK_ESCAPE.0), true, false, false, 0x01),
            ("Ctrl+Esc", u32::from(VK_ESCAPE.0), false, true, false, 0x01),
            ("Alt+Space", u32::from(VK_SPACE.0), true, false, false, 0x39),
            ("PrintScreen", u32::from(VK_SNAPSHOT.0), false, false, true, 0x37),
            ("Alt+PrintScreen", u32::from(VK_SNAPSHOT.0), true, false, false, 0x54),
        ];

        for (label, vk, alt, ctrl, extended, code) in cases {
            assert!(
                forward_hooked_system_key(&control, WM_SYSKEYDOWN, vk, alt, ctrl),
                "{label}: expected key-down to be intercepted"
            );
            let expected_flags = if extended {
                KeyboardFlags::EXTENDED
            } else {
                KeyboardFlags::empty()
            };
            assert!(
                matches!(
                    receiver.try_recv(),
                    Ok(RdpInputEvent::FastPath(events))
                        if events.as_slice() == [FastPathInputEvent::KeyboardEvent(expected_flags, code)]
                ),
                "{label}: expected remote press event"
            );
            // Releasing the key even after the modifier is released still closes the remote press.
            assert!(
                forward_hooked_system_key(&control, WM_KEYUP, vk, false, false),
                "{label}: expected key-up to be intercepted"
            );
            assert!(
                matches!(
                    receiver.try_recv(),
                    Ok(RdpInputEvent::FastPath(events))
                        if events.as_slice() == [FastPathInputEvent::KeyboardEvent(expected_flags | KeyboardFlags::RELEASE, code)]
                ),
                "{label}: expected remote release event"
            );
            // A subsequent bare release is not swallowed.
            assert!(
                !forward_hooked_system_key(&control, WM_KEYUP, vk, false, false),
                "{label}: duplicate bare key-up must pass through"
            );
        }

        // Disabling InputAllowed blocks new low-level hook presses while still allowing releases.
        assert!(forward_hooked_system_key(
            &control,
            WM_SYSKEYDOWN,
            u32::from(VK_TAB.0),
            true,
            false
        ));
        let _ = receiver.try_recv();
        control.input_allowed.set(false);
        assert!(!forward_hooked_system_key(
            &control,
            WM_SYSKEYDOWN,
            u32::from(VK_ESCAPE.0),
            true,
            false
        ));
        assert!(forward_hooked_system_key(
            &control,
            WM_KEYUP,
            u32::from(VK_TAB.0),
            false,
            false
        ));
        assert!(receiver.try_recv().is_ok());
        control.input_allowed.set(true);

        // Plain Tab/Esc/Space without Alt/Ctrl are not intercepted by the low-level hook.
        assert!(!forward_hooked_system_key(
            &control,
            WM_KEYDOWN,
            u32::from(VK_TAB.0),
            false,
            false
        ));
        assert!(!forward_hooked_system_key(
            &control,
            WM_KEYDOWN,
            u32::from(VK_ESCAPE.0),
            false,
            false
        ));
        assert!(!forward_hooked_system_key(
            &control,
            WM_KEYDOWN,
            u32::from(VK_SPACE.0),
            false,
            false
        ));

        // KeyboardHookMode == 2 (fullscreen only) does not intercept while windowed, and does in fullscreen.
        control.compatibility.borrow_mut().keyboard_hook_mode = 2;
        assert!(!forward_hooked_system_key(
            &control,
            WM_SYSKEYDOWN,
            u32::from(VK_TAB.0),
            true,
            false
        ));
        control.settings.borrow_mut().fullscreen = true;
        assert!(forward_hooked_system_key(
            &control,
            WM_SYSKEYDOWN,
            u32::from(VK_TAB.0),
            true,
            false
        ));
        assert!(forward_hooked_system_key(
            &control,
            WM_SYSKEYUP,
            u32::from(VK_TAB.0),
            true,
            false
        ));
        // KeyboardHookMode == 0 (local) never intercepts system shortcuts.
        control.compatibility.borrow_mut().keyboard_hook_mode = 0;
        assert!(!forward_hooked_system_key(
            &control,
            WM_SYSKEYDOWN,
            u32::from(VK_TAB.0),
            true,
            false
        ));
    }

    proptest::proptest! {
        /// The emitted deltas each fit the 16-bit wire fields and add up to the raw movement.
        #[test]
        fn relative_moves_split_without_losing_movement(x in -5_000_000i32..=5_000_000, y in -5_000_000i32..=5_000_000) {
            let (mut total_x, mut total_y) = (0i64, 0i64);
            for event in relative_moves(x, y) {
                let FastPathInputEvent::MouseEventRel(pdu) = event else {
                    proptest::prop_assert!(false, "unexpected event {event:?}");
                    unreachable!();
                };
                proptest::prop_assert_eq!(pdu.flags, PointerRelFlags::MOVE);
                proptest::prop_assert!(pdu.x_delta != 0 || pdu.y_delta != 0, "empty delta");
                total_x += i64::from(pdu.x_delta);
                total_y += i64::from(pdu.y_delta);
            }
            proptest::prop_assert_eq!((total_x, total_y), (i64::from(x), i64::from(y)));
        }
    }
}
