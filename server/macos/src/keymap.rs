//! Maps RDP keyboard scancodes (PC/XT set 1, [MS-RDPBCGR] 2.2.8.1.2.2.1) to macOS virtual key codes.
//!
//! The mapping follows key position, not the character a layout produces, as RDP scancodes do.
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use std::collections::BTreeMap;

use objc2_core_graphics::CGEventFlags;

use crate::native::{Button, InputEvent};

#[path = "keyboard_layout.rs"]
mod layout;

pub(crate) use layout::KeyboardLayout;

#[derive(Default)]
pub(crate) struct PressedKeys {
    // Keep the first press's Control-to-Command decision through repeats and release.
    physical: BTreeMap<u16, bool>,
    command_click: bool,
    pub(crate) caps_lock: bool,
    // Quartz posts all Unicode input on the same virtual key.
    unicode_release: Option<InputEvent>,
}

impl PressedKeys {
    fn held(&self, left: u16, right: u16) -> bool {
        self.physical.contains_key(&left) || self.physical.contains_key(&right)
    }

    fn command(&self, event: InputEvent, target: Option<&str>) -> bool {
        match event {
            InputEvent::Key { keycode, pressed } => {
                if let Some(&command) = self.physical.get(&keycode) {
                    return command;
                }
                // C, V, X, A, Z, S, F, N, T, W, O, P, R, G and comma.
                const SHORTCUTS: &[u16] = &[
                    0x08, 0x09, 0x07, 0x00, 0x06, 0x01, 0x03, 0x2D, 0x11, 0x0D, 0x1F, 0x23, 0x0F, 0x05, 0x2B,
                ];
                if !pressed || !SHORTCUTS.contains(&keycode) {
                    return false;
                }
            }
            InputEvent::Button {
                button: Button::Left,
                pressed: true,
                ..
            } => {}
            InputEvent::Button {
                button: Button::Left, ..
            }
            | InputEvent::Move { .. } => return self.command_click,
            _ => return false,
        }
        self.held(0x3B, 0x3E)
            && !self.held(0x37, 0x36)
            && !self.held(0x3A, 0x3D)
            && target.is_some_and(|bundle| !terminal(bundle))
    }

    pub(crate) fn command_flags(&self, event: InputEvent, target: Option<&str>) -> Option<CGEventFlags> {
        if !self.command(event, target) {
            return None;
        }
        // Include NX_DEVICELCMDKEYMASK for applications that inspect the side-specific flags.
        let mut flags = CGEventFlags::MaskCommand | CGEventFlags::from_bits_retain(0x08);
        flags.set(CGEventFlags::MaskShift, self.held(0x38, 0x3C));
        Some(flags)
    }

    pub(crate) fn record(&mut self, event: InputEvent, command: bool) {
        match event {
            InputEvent::Key { keycode, pressed: true } => {
                if self.physical.insert(keycode, command).is_none() && keycode == 0x39 {
                    self.caps_lock = !self.caps_lock;
                }
            }
            InputEvent::Key {
                keycode,
                pressed: false,
            } => {
                self.physical.remove(&keycode);
            }
            InputEvent::Unicode { units, len, pressed } => {
                self.unicode_release = pressed.then_some(InputEvent::Unicode {
                    units,
                    len,
                    pressed: false,
                });
            }
            InputEvent::Button {
                button: Button::Left,
                pressed,
                ..
            } => self.command_click = pressed && command,
            _ => {}
        }
    }

    pub(crate) fn clear_held(&mut self) {
        self.physical.clear();
        self.unicode_release = None;
    }

    pub(crate) fn release_events(&self) -> impl Iterator<Item = InputEvent> + '_ {
        self.physical
            .keys()
            .copied()
            .map(|keycode| InputEvent::Key {
                keycode,
                pressed: false,
            })
            .chain(self.unicode_release)
    }
}

fn terminal(bundle: &str) -> bool {
    [
        "com.apple.Terminal",
        "com.googlecode.iterm2",
        "io.alacritty",
        "net.kovidgoyal.kitty",
        "com.github.wez.wezterm",
        "com.mitchellh.ghostty",
        "dev.warp.Warp-Stable",
    ]
    .iter()
    .any(|id| bundle.eq_ignore_ascii_case(id))
}

/// Returns the macOS virtual key code for a scancode, or `None` for a key without a macOS equivalent.
pub(crate) fn mac_keycode(code: u8, extended: bool) -> Option<u16> {
    if extended {
        return Some(match code {
            0x1C => 0x4C, // keypad Enter
            0x1D => 0x3E, // right Control
            0x35 => 0x4B, // keypad Divide
            0x38 => 0x3D, // right Alt -> right Option
            0x47 => 0x73, // Home
            0x48 => 0x7E, // Up
            0x49 => 0x74, // Page Up
            0x4B => 0x7B, // Left
            0x4D => 0x7C, // Right
            0x4F => 0x77, // End
            0x50 => 0x7D, // Down
            0x51 => 0x79, // Page Down
            0x52 => 0x72, // Insert -> Help
            0x53 => 0x75, // Delete (forward)
            0x5B => 0x37, // left Windows -> Command
            0x5C => 0x36, // right Windows -> right Command
            _ => return None,
        });
    }
    Some(match code {
        0x01 => 0x35, // Escape
        0x02 => 0x12, // 1
        0x03 => 0x13, // 2
        0x04 => 0x14, // 3
        0x05 => 0x15, // 4
        0x06 => 0x17, // 5
        0x07 => 0x16, // 6
        0x08 => 0x1A, // 7
        0x09 => 0x1C, // 8
        0x0A => 0x19, // 9
        0x0B => 0x1D, // 0
        0x0C => 0x1B, // -
        0x0D => 0x18, // =
        0x0E => 0x33, // Backspace
        0x0F => 0x30, // Tab
        0x10 => 0x0C, // Q
        0x11 => 0x0D, // W
        0x12 => 0x0E, // E
        0x13 => 0x0F, // R
        0x14 => 0x11, // T
        0x15 => 0x10, // Y
        0x16 => 0x20, // U
        0x17 => 0x22, // I
        0x18 => 0x1F, // O
        0x19 => 0x23, // P
        0x1A => 0x21, // [
        0x1B => 0x1E, // ]
        0x1C => 0x24, // Return
        0x1D => 0x3B, // left Control
        0x1E => 0x00, // A
        0x1F => 0x01, // S
        0x20 => 0x02, // D
        0x21 => 0x03, // F
        0x22 => 0x05, // G
        0x23 => 0x04, // H
        0x24 => 0x26, // J
        0x25 => 0x28, // K
        0x26 => 0x25, // L
        0x27 => 0x29, // ;
        0x28 => 0x27, // '
        0x29 => 0x32, // `
        0x2A => 0x38, // left Shift
        0x2B => 0x2A, // backslash
        0x2C => 0x06, // Z
        0x2D => 0x07, // X
        0x2E => 0x08, // C
        0x2F => 0x09, // V
        0x30 => 0x0B, // B
        0x31 => 0x2D, // N
        0x32 => 0x2E, // M
        0x33 => 0x2B, // ,
        0x34 => 0x2F, // .
        0x35 => 0x2C, // /
        0x36 => 0x3C, // right Shift
        0x37 => 0x43, // keypad Multiply
        0x38 => 0x3A, // left Alt -> left Option
        0x39 => 0x31, // Space
        0x3A => 0x39, // Caps Lock
        0x3B => 0x7A, // F1
        0x3C => 0x78, // F2
        0x3D => 0x63, // F3
        0x3E => 0x76, // F4
        0x3F => 0x60, // F5
        0x40 => 0x61, // F6
        0x41 => 0x62, // F7
        0x42 => 0x64, // F8
        0x43 => 0x65, // F9
        0x44 => 0x6D, // F10
        0x47 => 0x59, // keypad 7
        0x48 => 0x5B, // keypad 8
        0x49 => 0x5C, // keypad 9
        0x4A => 0x4E, // keypad Subtract
        0x4B => 0x56, // keypad 4
        0x4C => 0x57, // keypad 5
        0x4D => 0x58, // keypad 6
        0x4E => 0x45, // keypad Add
        0x4F => 0x53, // keypad 1
        0x50 => 0x54, // keypad 2
        0x51 => 0x55, // keypad 3
        0x52 => 0x52, // keypad 0
        0x53 => 0x41, // keypad Decimal
        0x56 => 0x0A, // ISO section
        0x57 => 0x67, // F11
        0x58 => 0x6F, // F12
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(keycode: u16, pressed: bool) -> InputEvent {
        InputEvent::Key { keycode, pressed }
    }

    // oracle: reference mamoreau-devolutions/macrdp@d9255660d822:src/input.rs
    #[test]
    fn copy_releases_as_command_even_when_control_was_released_first() {
        let mut keys = PressedKeys::default();
        keys.record(key(0x3B, true), false);
        let copy = key(0x08, true);
        assert!(keys.command(copy, Some("com.apple.TextEdit")));
        keys.record(copy, true);
        keys.record(key(0x3B, false), false);
        assert!(keys.command(key(0x08, false), None));
    }

    // oracle: reference mamoreau-devolutions/macrdp@d9255660d822:src/input.rs
    #[test]
    fn control_stays_control_in_terminals_and_outside_the_shortcut_list() {
        let mut keys = PressedKeys::default();
        keys.record(key(0x3E, true), false);
        let copy = key(0x08, true);
        let editor = Some("com.apple.TextEdit");
        assert!(!keys.command(copy, None));
        assert!(!keys.command(copy, Some("com.apple.Terminal")));
        assert!(!keys.command(copy, Some("com.googlecode.iterm2")));
        assert!(!keys.command(key(0x0C, true), editor));
        assert!(!keys.command(key(0x7B, true), editor));
        keys.record(key(0x38, true), false);
        let redo = keys.command_flags(key(0x06, true), editor).unwrap();
        assert!(redo.contains(CGEventFlags::MaskCommand | CGEventFlags::MaskShift));
        assert!(!redo.contains(CGEventFlags::MaskControl));
        keys.record(key(0x3D, true), false);
        assert!(!keys.command(copy, editor));
    }

    // oracle: reference mamoreau-devolutions/macrdp@d9255660d822:src/input.rs
    #[test]
    fn command_click_follows_the_original_target_through_drag_and_release() {
        let mut keys = PressedKeys::default();
        keys.record(key(0x3B, true), false);
        let left = |pressed| InputEvent::Button {
            x: 3.0,
            y: 4.0,
            button: Button::Left,
            pressed,
        };
        let terminal = Some("com.apple.Terminal");
        assert!(!keys.command(left(true), terminal));
        assert!(keys.command(left(true), Some("com.apple.Safari")));
        keys.record(left(true), true);
        keys.record(key(0x3B, false), false);
        let motion = InputEvent::Move { x: 5.0, y: 4.0 };
        assert!(keys.command(motion, terminal));
        assert!(keys.command(left(false), None));
        keys.record(left(false), true);
        assert!(!keys.command(motion, None));
    }

    // oracle: reference Apple U.S. input source, Option+E followed by E
    #[test]
    fn client_layout_composes_dead_keys_without_translating_shortcuts() {
        let mut layout = KeyboardLayout::resolve(0x0409).expect("built-in U.S. keyboard layout");
        let mut keys = PressedKeys::default();
        let e = key(0x0E, true);
        keys.record(key(0x3A, true), false);
        assert_eq!(layout.translate(&keys, 42, e).as_deref(), Some(""));
        keys.record(key(0x3A, false), false);
        assert_eq!(layout.translate(&keys, 42, e).as_deref(), Some("\u{e9}"));
        keys.record(key(0x3B, true), false);
        assert_eq!(layout.translate(&keys, 42, e), None);
        keys.record(key(0x3B, false), false);
        keys.record(key(0x37, true), false);
        assert_eq!(layout.translate(&keys, 42, e), None);
    }

    // oracle: reference French AZERTY keyboard, A in the US Q position and < to the left of W
    #[test]
    fn french_typing_uses_the_iso_key_order() {
        let mut layout = KeyboardLayout::resolve(0x040C).expect("built-in French keyboard layout");
        let mut keys = PressedKeys::default();
        let mut press =
            |keys: &PressedKeys, code| layout.translate(keys, 42, key(mac_keycode(code, false).unwrap(), true));
        assert_eq!(press(&keys, 0x10).as_deref(), Some("a"));
        assert_eq!(press(&keys, 0x56).as_deref(), Some("<"));
        keys.record(key(0x3C, true), false);
        assert_eq!(press(&keys, 0x10).as_deref(), Some("A"));
    }

    // oracle: reference Windows 11 ToUnicodeEx with German KLID 00000407 and AltGr
    #[test]
    fn german_altgr_uses_pc_symbol_positions() {
        let mut layout = KeyboardLayout::resolve(0x0407).expect("built-in German keyboard layout");
        let mut keys = PressedKeys::default();
        keys.record(key(mac_keycode(0x38, true).unwrap(), true), false);
        for (scan, symbol) in [(0x10, "@"), (0x08, "{"), (0x0C, "\\"), (0x56, "|")] {
            let input = key(mac_keycode(scan, false).unwrap(), true);
            assert_eq!(layout.translate(&keys, 42, input).as_deref(), Some(symbol));
        }
    }

    // oracle: mutant treating unsupported KLID variants as their base language's layout
    #[test]
    fn unsupported_variants_leave_keys_physical() {
        assert!(KeyboardLayout::resolve(0x0001_0409).is_none());
        assert!(KeyboardLayout::resolve(0).is_none());
    }
}
