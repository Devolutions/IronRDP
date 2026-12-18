use core::ptr::NonNull;

use objc2_core_foundation::{CFArray, CFData, CFDictionary, CFRetained, CFString, CFType};

use super::{InputEvent, PressedKeys};

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyInputSourceID: &'static CFString;
    static kTISPropertyUnicodeKeyLayoutData: &'static CFString;
    fn TISCreateInputSourceList(filter: &CFDictionary<CFString, CFString>, include_all: u8) -> *mut CFArray<CFType>;
    fn TISGetInputSourceProperty(source: &CFType, key: &CFString) -> *mut CFData;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        keycode: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_key: *mut u32,
        capacity: usize,
        length: *mut usize,
        text: *mut u16,
    ) -> i32;
}

pub(crate) struct KeyboardLayout {
    data: CFRetained<CFData>,
    keyboard_type: u32,
    iso: bool,
    dead_key: u32,
    target: Option<i32>,
}

impl KeyboardLayout {
    pub(crate) fn resolve(klid: u32) -> Option<Self> {
        // Match the full KLID: variants such as US Dvorak share the language ID with another layout.
        let name = match klid {
            0x0409 => "US",
            0x0809 => "British-PC",
            0x040C => "French-PC",
            0x080C | 0x0813 => "Belgian",
            0x0C0C => "Canadian-CSA",
            0x0407 => "German-DIN-2137",
            0x0807 => "SwissGerman",
            0x040A => "Spanish-ISO",
            0x0410 => "Italian",
            0x0413 => "Dutch",
            0x0416 => "Brazilian",
            0x0816 => "Portuguese",
            0x041D => "Swedish",
            0x0414 => "Norwegian",
            0x0406 => "Danish",
            0x040B => "Finnish",
            0x0419 => "Russian",
            0x0415 => "Polish",
            0x0405 => "Czech",
            0x040E => "Hungarian",
            _ => return None,
        };
        // HIToolbox forbids concurrent TIS calls, including in parallel tests.
        static TIS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = TIS.lock().expect("input source lock poisoned");
        let data = source_data(name).or_else(|| {
            let fallback = name.strip_suffix("-PC").or_else(|| name.strip_suffix("-DIN-2137"))?;
            source_data(fallback)
        })?;
        Some(Self {
            data,
            // SAFETY: LMGetKbdType reads the local keyboard type and takes no arguments.
            keyboard_type: u32::from(unsafe { LMGetKbdType() }),
            iso: !matches!(klid, 0x0409 | 0x0413 | 0x0416),
            dead_key: 0,
            target: None,
        })
    }

    // An empty string consumes a pending dead key; None leaves the key on the physical path.
    pub(crate) fn translate(&mut self, keys: &PressedKeys, pid: i32, input: InputEvent) -> Option<String> {
        if self.target.replace(pid) != Some(pid) {
            self.dead_key = 0;
        }
        let InputEvent::Key { keycode, pressed: true } = input else {
            return None;
        };
        if keys.held(0x37, 0x36) || keys.held(0x3B, 0x3E) || keys.physical.contains_key(&keycode) {
            return None;
        }
        // Space terminates a dead key but otherwise behaves as a physical key.
        if keycode == 0x31 && self.dead_key == 0 {
            return None;
        }
        if !matches!(keycode, 0x00..=0x23 | 0x25..=0x2F | 0x31..=0x32) {
            if !matches!(keycode, 0x38..=0x3A | 0x3C..=0x3D) {
                self.dead_key = 0;
            }
            return None;
        }
        // Apple ISO layouts exchange the key below Escape with the extra key beside left Shift.
        let keycode = match (self.iso, keycode) {
            (true, 0x0A) => 0x32,
            (true, 0x32) => 0x0A,
            _ => keycode,
        };
        // Carbon takes the high byte of EventRecord.modifiers (Shift, Caps Lock, Option).
        let modifiers = (u32::from(keys.held(0x38, 0x3C)) << 1)
            | (u32::from(keys.caps_lock) << 2)
            | (u32::from(keys.held(0x3A, 0x3D)) << 3);
        let mut units = [0u16; 255];
        let mut length = 0;
        // SAFETY: The retained 'uchr' resource backs the layout pointer, and the output buffer
        // holds the advertised number of UTF-16 units.
        let status = unsafe {
            UCKeyTranslate(
                self.data.byte_ptr(),
                keycode,
                0, // kUCKeyActionDown
                modifiers,
                self.keyboard_type,
                0, // Enable dead-key composition.
                &mut self.dead_key,
                units.len(),
                &mut length,
                units.as_mut_ptr(),
            )
        };
        if status != 0 {
            self.dead_key = 0;
            return None;
        }
        String::from_utf16(units.get(..length)?).ok()
    }
}

fn source_data(name: &str) -> Option<CFRetained<CFData>> {
    let id = CFString::from_str(&format!("com.apple.keylayout.{name}"));
    // SAFETY: Both TIS property keys are immutable CFString constants.
    let id_key = unsafe { kTISPropertyInputSourceID };
    // SAFETY: This key identifies the Unicode keyboard layout data property.
    let data_key = unsafe { kTISPropertyUnicodeKeyLayoutData };
    let filter = CFDictionary::<CFString, CFString>::from_slices(&[id_key], &[&id]);
    // SAFETY: The dictionary filters installed sources by ID, without selecting or enabling them.
    let list = unsafe { TISCreateInputSourceList(&filter, 1) };
    // SAFETY: The Create rule transfers ownership of the array of TIS input sources.
    let sources = unsafe { CFRetained::from_raw(NonNull::new(list)?) };
    let source = sources.get(0)?;
    // SAFETY: This property is a borrowed CFData or null for a source without a Unicode layout.
    let data = unsafe { TISGetInputSourceProperty(&source, data_key) };
    // SAFETY: Retain the data while the input source is still alive.
    Some(unsafe { CFRetained::retain(NonNull::new(data)?) })
}
