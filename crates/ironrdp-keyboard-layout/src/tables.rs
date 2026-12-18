//! The shape of a Windows keyboard layout's `KBDTABLES`, as the generator copies them.

/// One layout DLL's tables.
pub(crate) struct LayoutTables {
    /// The keyboard layout identifier (KLID) the layout is registered under.
    pub(crate) id: u32,
    pub(crate) name: &'static str,
    pub(crate) file: &'static str,
    /// `fLocaleFlags`: `KLLF_ALTGR` (right Alt is AltGr) and `KLLF_SHIFTLOCK` (Shift ends Caps Lock).
    pub(crate) locale_flags: u32,
    /// The keyboard type and subtype the tables are for; zero when the DLL does not say.
    pub(crate) keyboard_type: u32,
    pub(crate) keyboard_subtype: u32,
    /// `pCharModifiers->pVkToBit`: the virtual keys that select a shift state, and their bits.
    pub(crate) modifiers: &'static [(u8, u8)],
    /// `pCharModifiers->ModNumber`: the character column for each combination of modifier bits.
    pub(crate) columns: &'static [u8],
    /// `pusVSCtoVK`: virtual key and `KBD*` flags for each unprefixed scancode.
    pub(crate) scancodes: &'static [u16],
    /// `pVSCtoVK_E0` and `pVSCtoVK_E1`: the same for scancodes with an E0 or E1 prefix.
    pub(crate) scancodes_e0: &'static [(u8, u16)],
    pub(crate) scancodes_e1: &'static [(u8, u16)],
    /// `pVkToWcharTable`, flattened in order. A row whose virtual key is `0xFF` continues the row before it.
    pub(crate) keys: &'static [KeyRow],
    pub(crate) dead_keys: &'static [DeadKey],
    pub(crate) ligatures: &'static [Ligature],
}

pub(crate) struct KeyRow {
    pub(crate) vk: u8,
    pub(crate) attributes: u8,
    pub(crate) chars: &'static [u16],
}

impl KeyRow {
    pub(crate) const fn new(vk: u8, attributes: u8, chars: &'static [u16]) -> Self {
        Self { vk, attributes, chars }
    }
}

pub(crate) struct DeadKey {
    pub(crate) diacritic: u16,
    pub(crate) base: u16,
    pub(crate) composed: u16,
    pub(crate) flags: u16,
}

impl DeadKey {
    pub(crate) const fn new(diacritic: u16, base: u16, composed: u16, flags: u16) -> Self {
        Self {
            diacritic,
            base,
            composed,
            flags,
        }
    }
}

pub(crate) struct Ligature {
    pub(crate) vk: u8,
    pub(crate) column: u16,
    pub(crate) chars: &'static [u16],
}

impl Ligature {
    pub(crate) const fn new(vk: u8, column: u16, chars: &'static [u16]) -> Self {
        Self { vk, column, chars }
    }
}

// `pusVSCtoVK` flags.
pub(crate) const KBDMULTIVK: u16 = 0x0200;
pub(crate) const KBDNUMPAD: u16 = 0x0800;

// Modifier bits.
pub(crate) const KBDSHIFT: u8 = 0x01;
pub(crate) const KBDCTRL: u8 = 0x02;
pub(crate) const KBDALT: u8 = 0x04;

// Key row attributes.
pub(crate) const CAPLOK: u8 = 0x01;
pub(crate) const SGCAPS: u8 = 0x02;
pub(crate) const CAPLOKALTGR: u8 = 0x04;

// Special character values.
pub(crate) const WCH_NONE: u16 = 0xF000;
pub(crate) const WCH_DEAD: u16 = 0xF001;
pub(crate) const WCH_LGTR: u16 = 0xF002;
pub(crate) const SHFT_INVALID: u8 = 0x0F;

/// A dead-key entry whose result is itself a dead key.
pub(crate) const DKF_DEAD: u16 = 0x0001;

// `fLocaleFlags`.
pub(crate) const KLLF_ALTGR: u32 = 0x0001;
pub(crate) const KLLF_SHIFTLOCK: u32 = 0x0002;
