#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![no_std]

mod keyboard;
#[rustfmt::skip]
mod layouts;
mod tables;
mod usb;

pub use keyboard::{KeyDown, KeyLocation, KeyUp, KeyValue, Keyboard, LockKeys, Modifiers, Text};

use keyboard::VK_CONTINUATION;
use tables::LayoutTables;

/// A key position as an RDP client reports it: a scan code and its `E0` or `E1` prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Scancode {
    pub code: u8,
    /// The `E0` prefix (`KBDFLAGS_EXTENDED`).
    pub extended: bool,
    /// The `E1` prefix (`KBDFLAGS_EXTENDED1`), which only Pause uses.
    pub extended1: bool,
}

impl Scancode {
    pub const fn new(code: u8, extended: bool) -> Self {
        Self {
            code,
            extended,
            extended1: false,
        }
    }

    /// The scancode with its prefix in the high byte (`0xE0xx`, `0xE1xx`), as Windows writes it.
    pub fn prefixed(self) -> u16 {
        let prefix: u16 = if self.extended1 {
            0xE100
        } else if self.extended {
            0xE000
        } else {
            0
        };
        prefix | u16::from(self.code)
    }

    /// The key's USB HID usage (page in the high 16 bits), which is also the value of a DOM
    /// `KeyboardEvent.code` in Chromium's encoding.
    pub fn usb_usage(self) -> Option<u32> {
        let prefixed = self.prefixed();
        usb::USAGES
            .binary_search_by_key(&prefixed, |&(scancode, _)| scancode)
            .ok()
            .map(|index| usb::USAGES[index].1)
    }
}

/// A Windows keyboard layout, with the tables of the layout DLL Windows would load for it.
#[derive(Clone, Copy)]
pub struct Layout {
    tables: &'static LayoutTables,
}

impl core::fmt::Debug for Layout {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Layout")
            .field("id", &format_args!("{:08X}", self.tables.id))
            .field("name", &self.tables.name)
            .field("file", &self.tables.file)
            .finish()
    }
}

impl PartialEq for Layout {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self.tables, other.tables)
    }
}

impl Eq for Layout {}

/// The United States layout, the last resort of [`Layout::find`].
const US: u32 = 0x0000_0409;

impl Layout {
    /// The layout for an RDP client's `keyboardLayout`, `keyboardType` and `keyboardSubType`, the fields of
    /// [2.2.1.3.2] Client Core Data (TS_UD_CS_CORE).
    ///
    /// A layout identifier this crate does not know falls back to its language's default layout
    /// (the low 16 bits, which also resolves input method identifiers such as `E0010411`), and then to
    /// United States. Among the tables of one identifier, those made for the keyboard type and subtype
    /// win, so a Japanese 106/109-key keyboard (type 7, subtype 2) gets its own scancode map.
    ///
    /// A `keyboardLayout` of 0 asks the server for the user's default input locale, which this crate cannot know:
    /// it gets United States like any unknown identifier, so a server that knows the session's default handles 0
    /// before calling this.
    ///
    /// [2.2.1.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/00f1da4a-ee9c-421a-852f-c19f92343d73
    #[expect(
        clippy::missing_panics_doc,
        reason = "the last candidate is United States, which the generated tables always include"
    )]
    pub fn find(id: u32, keyboard_type: u32, keyboard_subtype: u32) -> Self {
        [id, id & 0xFFFF, US]
            .into_iter()
            .find_map(|candidate| Self::pick(candidate, Some((keyboard_type, keyboard_subtype))))
            .expect("the generated tables include United States")
    }

    /// The layout registered under exactly this identifier, for a standard keyboard.
    pub fn get(id: u32) -> Option<Self> {
        Self::pick(id, None)
    }

    /// Every layout, ordered by identifier. Some identifiers have tables for several keyboard types.
    pub fn all() -> impl Iterator<Item = Self> {
        layouts::LAYOUTS.iter().map(|&tables| Self { tables })
    }

    /// The keyboard layout identifier (KLID), such as `0x0000040C` for French.
    pub fn id(self) -> u32 {
        self.tables.id
    }

    /// The layout's English name in the Windows registry.
    pub fn name(self) -> &'static str {
        self.tables.name
    }

    /// The Windows DLL the tables come from, such as `kbdfr.dll`.
    pub fn file(self) -> &'static str {
        self.tables.file
    }

    /// Whether the right Alt key is AltGr, which also counts as Control and Alt for characters.
    pub fn has_altgr(self) -> bool {
        self.tables.locale_flags & tables::KLLF_ALTGR != 0
    }

    /// The virtual key and `KBD*` flags of a scancode.
    pub(crate) fn virtual_key(self, scancode: Scancode) -> Option<(u8, u16)> {
        let tables = self.tables;
        let entry = if scancode.extended1 {
            lookup(tables.scancodes_e1, scancode.code)
        } else if scancode.extended {
            lookup(tables.scancodes_e0, scancode.code)
        } else {
            tables.scancodes.get(usize::from(scancode.code)).copied()
        }?;
        let [vk, flags] = entry.to_le_bytes();
        (vk != 0 && vk != VK_CONTINUATION).then_some((vk, u16::from(flags) << 8))
    }

    fn pick(id: u32, keyboard: Option<(u32, u32)>) -> Option<Self> {
        let start = layouts::LAYOUTS.partition_point(|tables| tables.id < id);
        let end = layouts::LAYOUTS.partition_point(|tables| tables.id <= id);
        let candidates = layouts::LAYOUTS.get(start..end)?;
        let standard = |tables: &&&LayoutTables| matches!(tables.keyboard_type, 0 | 4);
        let chosen = keyboard
            .and_then(|(keyboard_type, subtype)| {
                candidates
                    .iter()
                    .find(|tables| tables.keyboard_type == keyboard_type && tables.keyboard_subtype == subtype)
                    .or_else(|| candidates.iter().find(|tables| tables.keyboard_type == keyboard_type))
            })
            .or_else(|| candidates.iter().find(standard))
            .or_else(|| candidates.first())?;
        Some(Self { tables: chosen })
    }
}

fn lookup(table: &[(u8, u16)], code: u8) -> Option<u16> {
    table.iter().find(|&&(scancode, _)| scancode == code).map(|&(_, vk)| vk)
}
