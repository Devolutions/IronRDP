use core::ffi::c_void;
use core::fmt::Write as _;
use std::collections::BTreeMap;

use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, s, w};

type Error = Box<dyn core::error::Error>;

/// Layout DLLs that the registry does not list because a front DLL (`KBDJPN.DLL`, `KBDKOR.DLL`) picks
/// one of them by keyboard type and subtype. They are kept under the front DLL's layout identifier.
const TYPE_SPECIFIC: &[(u32, &str)] = &[
    (0x0000_0411, "kbd101.dll"),
    (0x0000_0411, "kbd106.dll"),
    (0x0000_0411, "kbd106n.dll"),
    (0x0000_0411, "kbdax2.dll"),
    (0x0000_0412, "kbd101a.dll"),
    (0x0000_0412, "kbd101b.dll"),
    (0x0000_0412, "kbd101c.dll"),
    (0x0000_0412, "kbd103.dll"),
];

/// `KBDTABLES` from the Windows Driver Kit's `kbd.h`, as laid out in a 64-bit process.
#[repr(C)]
struct KbdTables {
    char_modifiers: *const Modifiers,
    vk_to_wchar_table: *const VkToWcharTable,
    dead_key: *const DeadKey,
    key_names: *const c_void,
    key_names_ext: *const c_void,
    key_names_dead: *const c_void,
    vsc_to_vk: *const u16,
    max_vsc_to_vk: u8,
    vsc_to_vk_e0: *const VscVk,
    vsc_to_vk_e1: *const VscVk,
    locale_flags: u32,
    lg_max: u8,
    cb_lg_entry: u8,
    ligature: *const u8,
    keyboard_type: u32,
    keyboard_subtype: u32,
}

/// `MODIFIERS`: the modifier keys, then one shift-state column per combination of modifier bits.
#[repr(C)]
struct Modifiers {
    vk_to_bit: *const VkToBit,
    max_mod_bits: u16,
    mod_number: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkToBit {
    vk: u8,
    mod_bits: u8,
}

/// `VK_TO_WCHAR_TABLE`: rows of `cb_size` bytes, a virtual key and attributes, then the characters.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkToWcharTable {
    vk_to_wchars: *const u8,
    n_modifications: u8,
    cb_size: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VscVk {
    vsc: u8,
    vk: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DeadKey {
    both: u32,
    composed: u16,
    flags: u16,
}

struct Layout {
    id: u32,
    name: String,
    file: String,
    locale_flags: u32,
    keyboard_type: u32,
    keyboard_subtype: u32,
    modifiers: Vec<(u8, u8)>,
    mod_numbers: Vec<u8>,
    scancodes: Vec<u16>,
    scancodes_e0: Vec<(u8, u16)>,
    scancodes_e1: Vec<(u8, u16)>,
    keys: Vec<(u8, u8, Vec<u16>)>,
    dead_keys: Vec<(u16, u16, u16, u16)>,
    ligatures: Vec<(u8, u16, Vec<u16>)>,
}

/// Reads a value of a loaded layout DLL's tables.
///
/// # Safety
///
/// `ptr` must point to a readable `T`, possibly unaligned.
unsafe fn read<T: Copy>(ptr: *const T) -> T {
    // SAFETY: the caller guarantees that `ptr` points to a readable `T`.
    unsafe { ptr.read_unaligned() }
}

/// Reads a little-endian `u16` at any alignment.
///
/// # Safety
///
/// `ptr` must point to two readable bytes.
unsafe fn read_u16(ptr: *const u8) -> u16 {
    // SAFETY: the caller guarantees that `ptr` points to two readable bytes.
    u16::from_le_bytes(unsafe { read(ptr.cast::<[u8; 2]>()) })
}

pub(crate) fn generate() -> Result<String, Error> {
    let mut entries = registry_layouts()?;
    for &(id, file) in TYPE_SPECIFIC {
        let name = entries
            .iter()
            .find(|(entry_id, _, _)| *entry_id == id)
            .map(|(_, _, name)| name.clone())
            .unwrap_or_default();
        entries.push((id, file.to_owned(), name));
    }

    let mut layouts = Vec::new();
    for (id, file, name) in entries {
        match load(id, &file, &name) {
            Ok(Some(layout)) => layouts.push(layout),
            Ok(None) => eprintln!("Skipped {id:08X} {file}: no KbdLayerDescriptor"),
            Err(error) => eprintln!("Skipped {id:08X} {file}: {error}"),
        }
    }
    layouts.sort_by(|a, b| {
        (a.id, a.keyboard_type, a.keyboard_subtype, &a.file).cmp(&(b.id, b.keyboard_type, b.keyboard_subtype, &b.file))
    });
    layouts.dedup_by(|a, b| a.id == b.id && a.file.eq_ignore_ascii_case(&b.file));

    Ok(emit(&layouts, &windows_build()?))
}

fn registry_layouts() -> Result<Vec<(u32, String, String)>, Error> {
    let mut key = HKEY::default();
    // SAFETY: the path is a valid wide string and `key` receives the opened handle.
    unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\Keyboard Layouts"),
            None,
            KEY_READ,
            &mut key,
        )
    }
    .ok()?;

    let mut layouts = Vec::new();
    let mut index = 0;
    let result = loop {
        let mut name = [0u16; 64];
        let mut length = u32::try_from(name.len())?;
        // SAFETY: `name` holds `length` units and `key` is open.
        let status = unsafe {
            RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break Ok(());
        }
        if status != ERROR_SUCCESS {
            break status.ok();
        }
        index += 1;
        let subkey = String::from_utf16(name.get(..usize::try_from(length)?).unwrap_or_default())?;
        let Ok(id) = u32::from_str_radix(&subkey, 16) else {
            continue;
        };
        let file = string_value(key, &subkey, "Layout File")?;
        let text = string_value(key, &subkey, "Layout Text").unwrap_or_default();
        layouts.push((id, file, text));
    };
    // SAFETY: `key` was opened above and is not used afterwards.
    let _ = unsafe { RegCloseKey(key) };
    result?;
    Ok(layouts)
}

fn string_value(key: HKEY, subkey: &str, value: &str) -> Result<String, Error> {
    let subkey = HSTRING::from(subkey);
    let value = HSTRING::from(value);
    let mut buffer = vec![0u16; 512];
    let mut size = u32::try_from(buffer.len() * 2)?;
    // SAFETY: `buffer` holds `size` bytes and the strings are valid wide strings.
    unsafe {
        RegGetValueW(
            key,
            &subkey,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()?;
    let units = usize::try_from(size)? / 2;
    buffer.truncate(units);
    while buffer.last() == Some(&0) {
        buffer.pop();
    }
    Ok(String::from_utf16(&buffer)?)
}

fn windows_build() -> Result<String, Error> {
    let build = string_value(
        HKEY_LOCAL_MACHINE,
        "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
        "CurrentBuild",
    )?;
    let mut revision = 0u32;
    let mut size = u32::try_from(size_of::<u32>())?;
    // SAFETY: `revision` holds `size` bytes and the strings are valid wide strings.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            w!("UBR"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut revision).cast()),
            Some(&mut size),
        )
    };
    Ok(if status == ERROR_SUCCESS {
        format!("{build}.{revision}")
    } else {
        build
    })
}

fn load(id: u32, file: &str, name: &str) -> Result<Option<Layout>, Error> {
    let path = HSTRING::from(file);
    // SAFETY: `path` is a valid wide string; the search is limited to System32.
    let module = unsafe { LoadLibraryExW(PCWSTR(path.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }?;
    let layout = read_layout(module, id, file, name);
    // SAFETY: `module` was loaded above and nothing borrows from it after `read_layout` returns.
    unsafe { FreeLibrary(module) }?;
    layout
}

fn read_layout(module: HMODULE, id: u32, file: &str, name: &str) -> Result<Option<Layout>, Error> {
    // SAFETY: `module` is loaded and the name is a valid C string.
    let Some(descriptor) = (unsafe { GetProcAddress(module, s!("KbdLayerDescriptor")) }) else {
        return Ok(None);
    };
    // SAFETY: `KbdLayerDescriptor` takes no arguments and returns a pointer to the layout's tables.
    let descriptor = unsafe {
        core::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn() -> *const KbdTables>(
            descriptor,
        )
    };
    // SAFETY: the export is a `KbdLayerDescriptor` function, which has no preconditions.
    let tables = unsafe { descriptor() };
    // SAFETY: the tables, when not null, are static data of the loaded DLL.
    let tables = unsafe { tables.as_ref() }.ok_or("KbdLayerDescriptor returned no tables")?;
    // The keyboard's text holds a pending dead key and one ligature in 8 UTF-16 units.
    if 7 < tables.lg_max {
        return Err(format!(
            "ligatures of {} characters do not fit the keyboard's text",
            tables.lg_max
        )
        .into());
    }

    // SAFETY: `char_modifiers` points to the layout's `MODIFIERS`.
    let modifiers_header = unsafe { tables.char_modifiers.as_ref() }.ok_or("no modifiers")?;
    let modifiers = read_until_sentinel("modifier", |index| {
        // SAFETY: the modifier list ends with a zero virtual key, which read_until_sentinel stops at.
        let entry = unsafe { read(modifiers_header.vk_to_bit.wrapping_add(index)) };
        (entry.vk != 0).then_some((entry.vk, entry.mod_bits))
    })?;
    let mod_number = modifiers_header.mod_number.as_ptr();
    let mod_numbers = (0..=usize::from(modifiers_header.max_mod_bits))
        // SAFETY: `ModNumber` has `wMaxModBits + 1` entries.
        .map(|bits| unsafe { read(mod_number.wrapping_add(bits)) })
        .collect();

    let scancodes = (0..usize::from(tables.max_vsc_to_vk))
        // SAFETY: `pusVSCtoVK` has `bMaxVSCtoVK` entries.
        .map(|index| unsafe { read(tables.vsc_to_vk.wrapping_add(index)) })
        .collect();

    let character_tables = read_until_sentinel("character table", |table_index| {
        // SAFETY: the table list ends with a null table, which read_until_sentinel stops at.
        let table = unsafe { read(tables.vk_to_wchar_table.wrapping_add(table_index)) };
        (!table.vk_to_wchars.is_null()).then_some(table)
    })?;
    let mut keys = Vec::new();
    for table in character_tables {
        // A row is a virtual key, its attributes, then whole characters.
        if table.cb_size < 2 || table.cb_size % 2 != 0 {
            return Err(format!("a character table has rows of {} bytes", table.cb_size).into());
        }
        let width = usize::from((table.cb_size - 2) / 2);
        keys.extend(read_until_sentinel("character row", |row| {
            let base = table.vk_to_wchars.wrapping_add(row * usize::from(table.cb_size));
            // SAFETY: each table ends with a row whose virtual key is zero, which read_until_sentinel stops at.
            let vk = unsafe { read(base) };
            if vk == 0 {
                return None;
            }
            // SAFETY: the row has its attributes after the virtual key.
            let attributes = unsafe { read(base.wrapping_add(1)) };
            let chars: Vec<u16> = (0..width)
                // SAFETY: the row holds `width` characters after its two header bytes.
                .map(|column| unsafe { read_u16(base.wrapping_add(2 + column * 2)) })
                .collect();
            Some((vk, attributes, chars))
        })?);
    }

    let dead_keys = if tables.dead_key.is_null() {
        Vec::new()
    } else {
        read_until_sentinel("dead key", |index| {
            // SAFETY: the dead-key list ends with a zero entry, which read_until_sentinel stops at.
            let entry = unsafe { read(tables.dead_key.wrapping_add(index)) };
            if entry.both == 0 {
                return None;
            }
            let [base_low, base_high, diacritic_low, diacritic_high] = entry.both.to_le_bytes();
            Some((
                u16::from_le_bytes([diacritic_low, diacritic_high]),
                u16::from_le_bytes([base_low, base_high]),
                entry.composed,
                entry.flags,
            ))
        })?
    };

    // A ligature entry is a virtual key, a shift state, then nLgMax characters.
    if !tables.ligature.is_null()
        && tables.cb_lg_entry != 0
        && usize::from(tables.cb_lg_entry) < 4 + 2 * usize::from(tables.lg_max)
    {
        return Err(format!(
            "ligature entries of {} bytes cannot hold {} characters",
            tables.cb_lg_entry, tables.lg_max
        )
        .into());
    }
    let ligatures = if tables.ligature.is_null() || tables.cb_lg_entry == 0 {
        Vec::new()
    } else {
        read_until_sentinel("ligature", |index| {
            let base = tables.ligature.wrapping_add(index * usize::from(tables.cb_lg_entry));
            // SAFETY: the ligature list ends with an entry whose virtual key is zero, which read_until_sentinel
            // stops at.
            let vk = unsafe { read(base) };
            if vk == 0 {
                return None;
            }
            // SAFETY: the shift state follows the virtual key at an aligned offset.
            let column = unsafe { read_u16(base.wrapping_add(2)) };
            let chars: Vec<u16> = (0..usize::from(tables.lg_max))
                // SAFETY: the entry holds `nLgMax` characters after its four header bytes.
                .map(|position| unsafe { read_u16(base.wrapping_add(4 + position * 2)) })
                .take_while(|&unit| unit != 0xF000)
                .collect();
            Some((vk, column, chars))
        })?
    };

    Ok(Some(Layout {
        id,
        name: name.to_owned(),
        file: file.to_ascii_lowercase(),
        locale_flags: tables.locale_flags,
        keyboard_type: tables.keyboard_type,
        keyboard_subtype: tables.keyboard_subtype,
        modifiers,
        mod_numbers,
        scancodes,
        scancodes_e0: scancode_pairs(tables.vsc_to_vk_e0)?,
        scancodes_e1: scancode_pairs(tables.vsc_to_vk_e1)?,
        keys,
        dead_keys,
        ligatures,
    }))
}

fn scancode_pairs(table: *const VscVk) -> Result<Vec<(u8, u16)>, Error> {
    if table.is_null() {
        return Ok(Vec::new());
    }
    read_until_sentinel("prefixed scancode", |index| {
        // SAFETY: the list ends with a zero scancode, which read_until_sentinel stops at.
        let entry = unsafe { read(table.wrapping_add(index)) };
        (entry.vsc != 0).then_some((entry.vsc, entry.vk))
    })
}

/// The most entries a layout DLL list may have before its terminator, so a list without one ends in an error rather than
/// a walk through the rest of memory. Key and scancode lists stay below 256 entries, while dead-key lists pair
/// diacritics with base characters and run to a few thousand in Windows layouts such as Cherokee and German IBM.
const MAX_LIST_ENTRIES: usize = 65_536;

/// Reads the entries of a terminated list until `entry` gives `None` for its terminator.
fn read_until_sentinel<T>(list: &str, mut entry: impl FnMut(usize) -> Option<T>) -> Result<Vec<T>, Error> {
    let mut entries = Vec::new();
    for index in 0..MAX_LIST_ENTRIES {
        match entry(index) {
            Some(value) => entries.push(value),
            None => return Ok(entries),
        }
    }
    Err(format!("the {list} list has no terminator in its first {MAX_LIST_ENTRIES} entries").into())
}

fn rust_string(text: &str) -> String {
    let mut literal = String::from("\"");
    for character in text.chars() {
        match character {
            '"' | '\\' => {
                literal.push('\\');
                literal.push(character);
            }
            ' '..='~' => literal.push(character),
            _ => {
                let _ = write!(literal, "\\u{{{:x}}}", u32::from(character));
            }
        }
    }
    literal.push('"');
    literal
}

fn units(units: &[u16]) -> String {
    units
        .iter()
        .map(|unit| format!("0x{unit:04x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Emits shared tables once, so the many layouts with the same scancode map refer to one copy.
struct Shared<T> {
    prefix: &'static str,
    /// The distinct tables in first-use order, which is also the order they are emitted in.
    tables: Vec<Vec<T>>,
    /// The position of each table in `tables`.
    positions: BTreeMap<Vec<T>, usize>,
}

impl<T: Ord + Clone> Shared<T> {
    fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            tables: Vec::new(),
            positions: BTreeMap::new(),
        }
    }

    fn name(&mut self, values: &[T]) -> String {
        let position = *self.positions.entry(values.to_vec()).or_insert_with(|| {
            self.tables.push(values.to_vec());
            self.tables.len() - 1
        });
        self.name_at(position)
    }

    fn name_at(&self, position: usize) -> String {
        format!("{}_{position}", self.prefix)
    }

    /// The distinct tables with their names, in first-use order.
    fn entries(&self) -> impl Iterator<Item = (&Vec<T>, String)> {
        self.tables
            .iter()
            .enumerate()
            .map(|(position, values)| (values, self.name_at(position)))
    }
}

fn emit(layouts: &[Layout], build: &str) -> String {
    let mut scancodes = Shared::<u16>::new("SCANCODES");
    let mut extended = Shared::<(u8, u16)>::new("EXTENDED");
    let mut modifiers = Shared::<(u8, u8)>::new("MODIFIERS");
    let mut columns = Shared::<u8>::new("COLUMNS");

    let statics = layouts
        .iter()
        .map(|layout| {
            format!(
                "LAYOUT_{:08X}_{}",
                layout.id,
                layout.file.trim_end_matches(".dll").to_ascii_uppercase()
            )
        })
        .collect::<Vec<_>>();
    let mut body = String::new();
    for (layout, name) in layouts.iter().zip(&statics) {
        let _ = writeln!(body, "static {name}: LayoutTables = LayoutTables {{");
        let _ = writeln!(body, "    id: 0x{:08x},", layout.id);
        let _ = writeln!(body, "    name: {},", rust_string(&layout.name));
        let _ = writeln!(body, "    file: {},", rust_string(&layout.file));
        let _ = writeln!(body, "    locale_flags: 0x{:08x},", layout.locale_flags);
        let _ = writeln!(body, "    keyboard_type: {},", layout.keyboard_type);
        let _ = writeln!(body, "    keyboard_subtype: {},", layout.keyboard_subtype);
        let _ = writeln!(body, "    modifiers: &{},", modifiers.name(&layout.modifiers));
        let _ = writeln!(body, "    columns: &{},", columns.name(&layout.mod_numbers));
        let _ = writeln!(body, "    scancodes: &{},", scancodes.name(&layout.scancodes));
        let _ = writeln!(body, "    scancodes_e0: &{},", extended.name(&layout.scancodes_e0));
        let _ = writeln!(body, "    scancodes_e1: &{},", extended.name(&layout.scancodes_e1));
        body.push_str("    keys: &[\n");
        for (vk, attributes, chars) in &layout.keys {
            let _ = writeln!(
                body,
                "        KeyRow::new(0x{vk:02x}, 0x{attributes:02x}, &[{}]),",
                units(chars)
            );
        }
        body.push_str("    ],\n    dead_keys: &[\n");
        for (diacritic, base, composed, flags) in &layout.dead_keys {
            let _ = writeln!(
                body,
                "        DeadKey::new(0x{diacritic:04x}, 0x{base:04x}, 0x{composed:04x}, 0x{flags:04x}),"
            );
        }
        body.push_str("    ],\n    ligatures: &[\n");
        for (vk, column, chars) in &layout.ligatures {
            let _ = writeln!(
                body,
                "        Ligature::new(0x{vk:02x}, {column}, &[{}]),",
                units(chars)
            );
        }
        body.push_str("    ],\n};\n\n");
    }

    let mut source = String::new();
    let _ = writeln!(
        source,
        "// @generated by ironrdp-keyboard-layout-generator from the keyboard layout DLLs of Windows build {build}."
    );
    source.push_str("// Do not edit; run `cargo run -p ironrdp-keyboard-layout-generator` on Windows instead.\n\n");
    source.push_str("use crate::tables::{DeadKey, KeyRow, LayoutTables, Ligature};\n\n");
    let _ = writeln!(
        source,
        "pub(crate) static LAYOUTS: [&LayoutTables; {}] = [",
        layouts.len()
    );
    for name in &statics {
        let _ = writeln!(source, "    &{name},");
    }
    source.push_str("];\n\n");
    for (values, name) in modifiers.entries() {
        let pairs = values
            .iter()
            .map(|(vk, bits)| format!("(0x{vk:02x}, 0x{bits:02x})"))
            .collect::<Vec<_>>();
        let _ = writeln!(
            source,
            "static {name}: [(u8, u8); {}] = [{}];",
            values.len(),
            pairs.join(", ")
        );
    }
    for (values, name) in columns.entries() {
        let numbers = values.iter().map(|number| format!("{number}")).collect::<Vec<_>>();
        let _ = writeln!(
            source,
            "static {name}: [u8; {}] = [{}];",
            values.len(),
            numbers.join(", ")
        );
    }
    for (values, name) in scancodes.entries() {
        let _ = writeln!(source, "static {name}: [u16; {}] = [", values.len());
        for chunk in values.chunks(8) {
            let _ = writeln!(source, "    {},", units(chunk));
        }
        source.push_str("];\n");
    }
    for (values, name) in extended.entries() {
        let pairs = values
            .iter()
            .map(|(scancode, vk)| format!("(0x{scancode:02x}, 0x{vk:04x})"))
            .collect::<Vec<_>>();
        let _ = writeln!(source, "static {name}: [(u8, u16); {}] = [", values.len());
        for chunk in pairs.chunks(6) {
            let _ = writeln!(source, "    {},", chunk.join(", "));
        }
        source.push_str("];\n");
    }
    source.push('\n');
    source.push_str(&body);
    source.truncate(source.trim_end().len());
    source.push('\n');
    source
}
