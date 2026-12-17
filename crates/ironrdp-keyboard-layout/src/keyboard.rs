//! A keyboard's state under one layout, turning key presses into virtual keys and text the way
//! Windows' `ToUnicodeEx` does.

use crate::tables::{
    CAPLOK, CAPLOKALTGR, DKF_DEAD, KBDALT, KBDCTRL, KBDMULTIVK, KBDNUMPAD, KBDSHIFT, KLLF_SHIFTLOCK, SGCAPS,
    SHFT_INVALID, WCH_DEAD, WCH_LGTR, WCH_NONE,
};
use crate::{Layout, Scancode};

const VK_CANCEL: u8 = 0x03;
const VK_CLEAR: u8 = 0x0C;
const VK_SHIFT: u8 = 0x10;
const VK_CONTROL: u8 = 0x11;
const VK_MENU: u8 = 0x12;
const VK_PAUSE: u8 = 0x13;
const VK_CAPITAL: u8 = 0x14;
const VK_KANA: u8 = 0x15;
const VK_PRIOR: u8 = 0x21;
const VK_NEXT: u8 = 0x22;
const VK_END: u8 = 0x23;
const VK_HOME: u8 = 0x24;
const VK_LEFT: u8 = 0x25;
const VK_UP: u8 = 0x26;
const VK_RIGHT: u8 = 0x27;
const VK_DOWN: u8 = 0x28;
const VK_INSERT: u8 = 0x2D;
const VK_DELETE: u8 = 0x2E;
const VK_LWIN: u8 = 0x5B;
const VK_RWIN: u8 = 0x5C;
const VK_NUMPAD0: u8 = 0x60;
const VK_DECIMAL: u8 = 0x6E;
const VK_NUMLOCK: u8 = 0x90;
const VK_SCROLL: u8 = 0x91;
const VK_LSHIFT: u8 = 0xA0;
const VK_RSHIFT: u8 = 0xA1;
const VK_LCONTROL: u8 = 0xA2;
const VK_RCONTROL: u8 = 0xA3;
const VK_LMENU: u8 = 0xA4;
const VK_RMENU: u8 = 0xA5;
pub(crate) const VK_CONTINUATION: u8 = 0xFF;

/// The text a key press types, in UTF-16: at most a pending dead key and a ligature.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Text {
    units: [u16; 8],
    len: u8,
}

impl Text {
    pub fn as_slice(&self) -> &[u16] {
        self.units.get(..usize::from(self.len)).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The text's characters, with unpaired surrogates replaced.
    pub fn chars(&self) -> impl Iterator<Item = char> + '_ {
        char::decode_utf16(self.as_slice().iter().copied()).map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
    }

    fn push(&mut self, unit: u16) {
        // A pending dead key and a ligature of at most 7 units, which the generator checks, always fit.
        debug_assert!(
            usize::from(self.len) < self.units.len(),
            "Text overflows its 8 UTF-16 units"
        );
        if let Some(slot) = self.units.get_mut(usize::from(self.len)) {
            *slot = unit;
            self.len += 1;
        }
    }

    fn from_units(units: &[u16]) -> Self {
        let mut text = Self::default();
        for &unit in units {
            text.push(unit);
        }
        text
    }
}

impl core::fmt::Debug for Text {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("\"")?;
        for character in self.chars() {
            core::fmt::Write::write_fmt(f, format_args!("{}", character.escape_debug()))?;
        }
        f.write_str("\"")
    }
}

/// Where a key sits, for keys that exist more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyLocation {
    Standard,
    Left,
    Right,
    Numpad,
}

/// A key going down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeyDown {
    /// The virtual key, as `WM_KEYDOWN` reports it: `VK_SHIFT`, `VK_CONTROL` and `VK_MENU` stand for both sides,
    /// and numeric keypad keys are `VK_NUMPAD0`–`VK_NUMPAD9` and `VK_DECIMAL` while Num Lock is on.
    pub virtual_key: u8,
    pub location: KeyLocation,
    /// The key was already down, so this is an autorepeat.
    pub repeat: bool,
    /// What the key types, including control characters such as `0x01` for Ctrl+A.
    /// A key after a dead key types the composed character, or the dead key's character and its own.
    pub text: Text,
    /// The spacing character of the dead key this press leaves pending, such as `^`; it types nothing yet.
    pub dead: Option<u16>,
    /// What the key stands for with Control and Alt set aside (AltGr stays), regardless of a pending dead key:
    /// the DOM `key` value of a printable key, `a` for Ctrl+A.
    pub key: KeyValue,
}

/// The character value of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyValue {
    /// The key has no character, such as an arrow key, or none with these modifiers.
    None,
    Text(Text),
    /// A dead key, by its spacing character.
    Dead(u16),
}

/// A key coming up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeyUp {
    /// The virtual key reported when the key went down.
    pub virtual_key: u8,
    pub location: KeyLocation,
}

/// Toggle keys, as the [2.2.8.1.1.3.1.1.5] Synchronize Event (TS_SYNC_EVENT) and the [2.2.8.1.2.2.5] Fast-Path
/// Synchronize Event (TS_FP_SYNC_EVENT) report them.
///
/// [2.2.8.1.1.3.1.1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/6c5d0ef9-4653-4d69-9ba9-09ba3acd660f
/// [2.2.8.1.2.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/26d44af0-7eb2-4e7d-8a94-c05b9fa4a98e
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LockKeys {
    pub caps_lock: bool,
    pub num_lock: bool,
    pub scroll_lock: bool,
    pub kana_lock: bool,
}

/// Modifier keys held and toggle keys on.
///
/// With a layout whose right Alt is AltGr, that key sets `alt_graph` instead of `alt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub alt_graph: bool,
    pub meta: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
    pub scroll_lock: bool,
}

/// One client keyboard: which keys are down, the toggle keys, and a pending dead key.
#[derive(Clone)]
pub struct Keyboard {
    layout: Layout,
    /// Virtual keys down, by side for the modifiers (`VK_LSHIFT`, ...).
    down: [u64; 4],
    /// The virtual key each held scancode went down as, zero when up.
    ///
    /// INVARIANT: indexed by [`held_index`], which is below 768 since the prefix is at most 2 and the code a byte.
    held: [u8; 768],
    locks: LockKeys,
    dead: Option<u16>,
}

impl core::fmt::Debug for Keyboard {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Keyboard")
            .field("layout", &self.layout)
            .field("locks", &self.locks)
            .field("dead", &self.dead)
            .finish_non_exhaustive()
    }
}

impl Keyboard {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            down: [0; 4],
            held: [0; 768],
            locks: LockKeys::default(),
            dead: None,
        }
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Sets the toggle keys, as on a [2.2.8.1.1.3.1.1.5] Synchronize Event (TS_SYNC_EVENT), which also means every key
    /// is up.
    ///
    /// [2.2.8.1.1.3.1.1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/6c5d0ef9-4653-4d69-9ba9-09ba3acd660f
    pub fn synchronize(&mut self, locks: LockKeys) {
        self.release_all();
        self.locks = locks;
    }

    /// Forgets the keys held and any pending dead key, keeping the toggle keys.
    pub fn release_all(&mut self) {
        self.down = [0; 4];
        self.held = [0; 768];
        self.dead = None;
    }

    pub fn locks(&self) -> LockKeys {
        self.locks
    }

    pub fn modifiers(&self) -> Modifiers {
        let altgr = self.altgr_down();
        Modifiers {
            shift: self.is_down(VK_LSHIFT) || self.is_down(VK_RSHIFT),
            control: self.is_down(VK_LCONTROL) || self.is_down(VK_RCONTROL),
            alt: self.is_down(VK_LMENU) || (self.is_down(VK_RMENU) && !altgr),
            alt_graph: altgr,
            meta: self.is_down(VK_LWIN) || self.is_down(VK_RWIN),
            caps_lock: self.locks.caps_lock,
            num_lock: self.locks.num_lock,
            scroll_lock: self.locks.scroll_lock,
        }
    }

    /// A key goes down. `None` for a scancode the layout has no key for.
    pub fn press(&mut self, scancode: Scancode) -> Option<KeyDown> {
        // MS-RDPBCGR 2.2.8.1.1.3.1.1.1 sends the Pause key as E1 0x1D down, 0x45 down, E1 0x1D up, 0x45 up. The 0x45
        // events belong to Pause, so they must not toggle Num Lock; their release then finds nothing held.
        if scancode == PAUSE_NUM_LOCK && self.held.get(held_index(PAUSE)).is_some_and(|&vk| vk != 0) {
            return None;
        }
        let index = held_index(scancode);
        let held = self.held.get(index).copied().unwrap_or(0);
        // An autorepeat keeps the virtual key the key went down as, whatever the modifiers do meanwhile.
        let vk = if held != 0 {
            held
        } else {
            let (mut vk, flags) = self.layout.virtual_key(scancode)?;
            if flags & KBDNUMPAD != 0 && self.locks.num_lock && !self.shift_down() {
                vk = numpad_key(vk);
            }
            if flags & KBDMULTIVK != 0 && self.control_down() {
                vk = match vk {
                    VK_NUMLOCK => VK_PAUSE,
                    VK_SCROLL => VK_CANCEL,
                    other => other,
                };
            }
            vk
        };

        // As with the previous key state of a Windows key message, a press repeats when its virtual key is already
        // down, which includes another key of the same virtual key.
        let repeat = held != 0 || self.is_down(vk);
        self.set_down(vk, true);
        if let Some(slot) = self.held.get_mut(index) {
            *slot = vk;
        }
        if !repeat {
            self.toggle(vk);
        }

        let key = match self.characters(vk, true) {
            Output::None => KeyValue::None,
            Output::Dead(dead) => KeyValue::Dead(dead),
            Output::Text(text) => KeyValue::Text(text),
        };
        let (text, dead) = self.translate(vk);
        Some(KeyDown {
            virtual_key: generic(vk),
            location: location(vk, scancode),
            repeat,
            text,
            dead,
            key,
        })
    }

    /// A key comes up. `None` for a key that is not down.
    pub fn release(&mut self, scancode: Scancode) -> Option<KeyUp> {
        let slot = self.held.get_mut(held_index(scancode))?;
        let vk = core::mem::take(slot);
        if vk == 0 {
            return None;
        }
        // Main and keypad Enter share VK_RETURN: the virtual key stays down while another key holds it.
        if !self.held.contains(&vk) {
            self.set_down(vk, false);
        }
        Some(KeyUp {
            virtual_key: generic(vk),
            location: location(vk, scancode),
        })
    }

    fn is_down(&self, vk: u8) -> bool {
        let (word, bit) = (usize::from(vk / 64), vk % 64);
        self.down.get(word).is_some_and(|word| word & (1 << bit) != 0)
    }

    fn set_down(&mut self, vk: u8, down: bool) {
        let (word, bit) = (usize::from(vk / 64), vk % 64);
        if let Some(word) = self.down.get_mut(word) {
            if down {
                *word |= 1 << bit;
            } else {
                *word &= !(1 << bit);
            }
        }
    }

    fn shift_down(&self) -> bool {
        self.is_down(VK_LSHIFT) || self.is_down(VK_RSHIFT)
    }

    fn control_down(&self) -> bool {
        self.is_down(VK_LCONTROL) || self.is_down(VK_RCONTROL)
    }

    fn toggle(&mut self, vk: u8) {
        let shift_lock = self.layout.tables.locale_flags & KLLF_SHIFTLOCK != 0;
        match vk {
            VK_CAPITAL if shift_lock => self.locks.caps_lock = true,
            VK_CAPITAL => self.locks.caps_lock = !self.locks.caps_lock,
            VK_LSHIFT | VK_RSHIFT if shift_lock => self.locks.caps_lock = false,
            VK_NUMLOCK => self.locks.num_lock = !self.locks.num_lock,
            VK_SCROLL => self.locks.scroll_lock = !self.locks.scroll_lock,
            VK_KANA => self.locks.kana_lock = !self.locks.kana_lock,
            _ => {}
        }
    }

    /// Whether right Alt acts as AltGr: it is down on a layout that has AltGr.
    fn altgr_down(&self) -> bool {
        self.layout.has_altgr() && self.is_down(VK_RMENU)
    }

    /// Whether a modifier key of the layout's list is in effect.
    fn modifier_down(&self, vk: u8) -> bool {
        let altgr = self.altgr_down();
        match vk {
            VK_SHIFT => self.shift_down(),
            VK_CONTROL => self.control_down() || altgr,
            VK_MENU => self.is_down(VK_LMENU) || self.is_down(VK_RMENU),
            VK_KANA => self.locks.kana_lock,
            other => self.is_down(other),
        }
    }

    /// The text of a key, following `ToUnicodeEx` and the pending dead key.
    fn translate(&mut self, vk: u8) -> (Text, Option<u16>) {
        let output = self.characters(vk, false);
        let Some(pending) = self.dead else {
            return match output {
                Output::None => (Text::default(), None),
                Output::Dead(dead) => {
                    self.dead = Some(dead);
                    (Text::default(), Some(dead))
                }
                Output::Text(text) => (text, None),
            };
        };
        let base = match output {
            Output::None => return (Text::default(), None),
            Output::Dead(dead) => dead,
            Output::Text(text) => match text.as_slice() {
                &[single] => single,
                units => {
                    self.dead = None;
                    let mut joined = Text::from_units(&[pending]);
                    for &unit in units {
                        joined.push(unit);
                    }
                    return (joined, None);
                }
            },
        };
        self.dead = None;
        let composition = self
            .layout
            .tables
            .dead_keys
            .iter()
            .find(|entry| entry.diacritic == pending && entry.base == base);
        match composition {
            Some(entry) if entry.flags & DKF_DEAD != 0 => {
                self.dead = Some(entry.composed);
                (Text::default(), Some(entry.composed))
            }
            Some(entry) => (Text::from_units(&[entry.composed]), None),
            None => (Text::from_units(&[pending, base]), None),
        }
    }

    /// The characters of a key alone, without the pending dead key; `plain` sets Control and Alt aside unless they
    /// make AltGr.
    fn characters(&self, vk: u8, plain: bool) -> Output {
        let tables = self.layout.tables;
        let mut bits = 0u8;
        for &(modifier, modifier_bits) in tables.modifiers {
            if self.modifier_down(modifier) {
                bits |= modifier_bits;
            }
        }
        let altgr = self.layout.has_altgr() && bits & (KBDCTRL | KBDALT) == KBDCTRL | KBDALT;
        if plain && !altgr {
            bits &= !(KBDCTRL | KBDALT);
        }
        // Alt alone does not change the characters, Caps Lock included; it makes the key a system key instead.
        if bits & (KBDCTRL | KBDALT) == KBDALT {
            bits &= !KBDALT;
        }
        let control_only = bits & (KBDCTRL | KBDALT) == KBDCTRL;

        let Some((index, row)) = tables
            .keys
            .iter()
            .enumerate()
            .find(|(_, row)| row.vk == vk && vk != VK_CONTINUATION)
        else {
            return Output::None;
        };
        let next = tables.keys.get(index + 1);

        let caps = self.locks.caps_lock;
        if caps
            && ((row.attributes & CAPLOK != 0 && bits & (KBDCTRL | KBDALT) == 0)
                || (row.attributes & CAPLOKALTGR != 0 && altgr))
        {
            bits ^= KBDSHIFT;
        }

        let Some(&column) = tables.columns.get(usize::from(bits)) else {
            return Output::None;
        };
        if column == SHFT_INVALID {
            return Output::None;
        }
        let column = usize::from(column);
        // With SGCAPS, the next row holds the key's characters under Caps Lock.
        let sgcaps = caps && row.attributes & SGCAPS != 0 && bits & (KBDCTRL | KBDALT) == 0;
        let (chars, after) = match next {
            Some(next) if sgcaps => (next.chars, tables.keys.get(index + 2)),
            _ => (row.chars, next),
        };
        let dead_row = after.filter(|after| after.vk == VK_CONTINUATION);
        let output = match chars.get(column).copied() {
            None | Some(WCH_NONE) => Output::None,
            Some(WCH_DEAD) => match dead_row.and_then(|dead_row| dead_row.chars.get(column)) {
                Some(&dead) => Output::Dead(dead),
                None => Output::None,
            },
            Some(WCH_LGTR) => tables
                .ligatures
                .iter()
                .find(|ligature| ligature.vk == vk && usize::from(ligature.column) == column)
                .map_or(Output::None, |ligature| Output::Text(Text::from_units(ligature.chars))),
            Some(unit) => Output::Text(Text::from_units(&[unit])),
        };
        // Windows types the C0 control characters for Control and a letter without a table entry.
        match output {
            Output::None if control_only && vk.is_ascii_uppercase() => {
                Output::Text(Text::from_units(&[u16::from(vk - b'@')]))
            }
            output => output,
        }
    }
}

enum Output {
    None,
    Dead(u16),
    Text(Text),
}

/// The E1 0x1D that starts the Pause key's sequence.
const PAUSE: Scancode = Scancode {
    code: 0x1D,
    extended: false,
    extended1: true,
};

/// The unprefixed 0x45 that the Pause key's sequence carries.
const PAUSE_NUM_LOCK: Scancode = Scancode {
    code: 0x45,
    extended: false,
    extended1: false,
};

fn held_index(scancode: Scancode) -> usize {
    let prefix = if scancode.extended1 {
        2
    } else if scancode.extended {
        1
    } else {
        0
    };
    prefix * 256 + usize::from(scancode.code)
}

/// The keypad's virtual key while Num Lock is on.
fn numpad_key(vk: u8) -> u8 {
    match vk {
        VK_INSERT => VK_NUMPAD0,
        VK_END => VK_NUMPAD0 + 1,
        VK_DOWN => VK_NUMPAD0 + 2,
        VK_NEXT => VK_NUMPAD0 + 3,
        VK_LEFT => VK_NUMPAD0 + 4,
        VK_CLEAR => VK_NUMPAD0 + 5,
        VK_RIGHT => VK_NUMPAD0 + 6,
        VK_HOME => VK_NUMPAD0 + 7,
        VK_UP => VK_NUMPAD0 + 8,
        VK_PRIOR => VK_NUMPAD0 + 9,
        VK_DELETE => VK_DECIMAL,
        other => other,
    }
}

/// The virtual key `WM_KEYDOWN` reports for a sided modifier.
fn generic(vk: u8) -> u8 {
    match vk {
        VK_LSHIFT | VK_RSHIFT => VK_SHIFT,
        VK_LCONTROL | VK_RCONTROL => VK_CONTROL,
        VK_LMENU | VK_RMENU => VK_MENU,
        other => other,
    }
}

fn location(vk: u8, scancode: Scancode) -> KeyLocation {
    match vk {
        VK_LSHIFT | VK_LCONTROL | VK_LMENU | VK_LWIN => KeyLocation::Left,
        VK_RSHIFT | VK_RCONTROL | VK_RMENU | VK_RWIN => KeyLocation::Right,
        _ => match scancode.usb_usage() {
            Some(0x07_0054..=0x07_0063 | 0x07_0067 | 0x07_0085) => KeyLocation::Numpad,
            _ => KeyLocation::Standard,
        },
    }
}
