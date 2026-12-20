use ironrdp_keyboard_layout::{KeyLocation, KeyValue, Keyboard, Layout, LockKeys, Scancode};

const US: u32 = 0x0000_0409;
const US_INTERNATIONAL: u32 = 0x0002_0409;
const FRENCH: u32 = 0x0000_040C;
const GERMAN: u32 = 0x0000_0407;
const SWISS_GERMAN: u32 = 0x0000_0807;
const JAPANESE: u32 = 0x0000_0411;
const ARABIC: u32 = 0x0000_0401;

const SHIFT: Scancode = Scancode::new(0x2A, false);
const RIGHT_SHIFT: Scancode = Scancode::new(0x36, false);
const CONTROL: Scancode = Scancode::new(0x1D, false);
const RIGHT_CONTROL: Scancode = Scancode::new(0x1D, true);
const ALT: Scancode = Scancode::new(0x38, false);
const ALT_GR: Scancode = Scancode::new(0x38, true);

fn keyboard(id: u32) -> Keyboard {
    let layout = Layout::get(id).unwrap_or_else(|| panic!("no layout {id:08X}"));
    Keyboard::new(layout)
}

/// Presses and releases a key, returning what it typed.
fn tap(keyboard: &mut Keyboard, code: u8) -> String {
    let scancode = Scancode::new(code, false);
    let down = keyboard.press(scancode).expect("a key of the layout");
    keyboard.release(scancode);
    down.text.chars().collect()
}

/// Holds a modifier while tapping a key.
fn with(keyboard: &mut Keyboard, modifier: Scancode, code: u8) -> String {
    text_and_key(keyboard, &[modifier], code).0
}

// oracle: reference Microsoft keyboard layout reference, "US" (kbdus.dll): letters, Shift, and Control characters
#[test]
fn us_letters_follow_shift_caps_lock_and_control() {
    let mut us = keyboard(US);

    assert_eq!(tap(&mut us, 0x1E), "a");
    assert_eq!(with(&mut us, SHIFT, 0x1E), "A");
    assert_eq!(with(&mut us, SHIFT, 0x03), "@");
    assert_eq!(with(&mut us, CONTROL, 0x1E), "\u{1}");
    // Alt alone leaves the characters alone; the key is a system key.
    assert_eq!(with(&mut us, ALT, 0x1E), "a");

    us.synchronize(LockKeys {
        caps_lock: true,
        ..LockKeys::default()
    });
    assert_eq!(tap(&mut us, 0x1E), "A");
    assert_eq!(with(&mut us, SHIFT, 0x1E), "a");
    // Caps Lock does not shift the digits on US.
    assert_eq!(tap(&mut us, 0x02), "1");
    // mutant: dropping the CAPLOK inversion types "a" here
}

// oracle: reference Microsoft keyboard layout reference, "French" (kbdfr.dll): AZERTY letters, digits on Shift,
// AltGr characters, and the ^ and ¨ dead keys
#[test]
fn french_types_azerty_altgr_and_dead_keys() {
    let mut french = keyboard(FRENCH);
    assert!(french.layout().has_altgr());

    let row: String = [0x10, 0x11, 0x12, 0x1E, 0x2C, 0x27, 0x32]
        .into_iter()
        .map(|code| tap(&mut french, code))
        .collect();
    assert_eq!(row, "azeqwm,");
    assert_eq!(tap(&mut french, 0x02), "&");
    assert_eq!(with(&mut french, SHIFT, 0x02), "1");
    assert_eq!(tap(&mut french, 0x03), "\u{e9}");
    assert_eq!(with(&mut french, ALT_GR, 0x0B), "@");
    assert_eq!(with(&mut french, ALT_GR, 0x12), "\u{20ac}");
    // Left Control and Alt together are AltGr as well.
    french.press(CONTROL);
    assert_eq!(with(&mut french, ALT, 0x0B), "@");
    french.release(CONTROL);
    // mutant: not counting AltGr as Control and Alt types "0" (à's shift-less column) here

    // ^ then e composes ê; ^ then space types ^; ^ then z types both.
    let dead = french.press(Scancode::new(0x1A, false)).expect("the ^ key");
    assert_eq!(dead.dead, Some(u16::from(b'^')));
    assert!(dead.text.is_empty());
    french.release(Scancode::new(0x1A, false));
    assert_eq!(tap(&mut french, 0x12), "\u{ea}");
    tap(&mut french, 0x1A);
    assert_eq!(tap(&mut french, 0x39), "^");
    tap(&mut french, 0x1A);
    assert_eq!(tap(&mut french, 0x11), "^z");
    // Shift+^ is the ¨ dead key.
    assert_eq!(with(&mut french, SHIFT, 0x1A), "");
    assert_eq!(tap(&mut french, 0x17), "\u{ef}");
    // A key without characters leaves the dead key pending.
    tap(&mut french, 0x1A);
    assert_eq!(with(&mut french, SHIFT, 0x12), "\u{ca}");
    // mutant: clearing the dead key on Shift types "E" here

    // Caps Lock on French shifts the digit row too.
    french.synchronize(LockKeys {
        caps_lock: true,
        ..LockKeys::default()
    });
    assert_eq!(tap(&mut french, 0x03), "2");
    assert_eq!(tap(&mut french, 0x10), "A");
}

// oracle: reference Microsoft keyboard layout reference, "German" (kbdgr.dll): QWERTZ, ß, umlauts, AltGr+Q, and the ´ dead key
#[test]
fn german_types_qwertz_and_altgr_at() {
    let mut german = keyboard(GERMAN);
    assert_eq!(tap(&mut german, 0x15), "z");
    assert_eq!(tap(&mut german, 0x2C), "y");
    assert_eq!(tap(&mut german, 0x0C), "\u{df}");
    assert_eq!(with(&mut german, SHIFT, 0x0C), "?");
    assert_eq!(tap(&mut german, 0x1A), "\u{fc}");
    assert_eq!(with(&mut german, ALT_GR, 0x10), "@");
    tap(&mut german, 0x0D);
    assert_eq!(tap(&mut german, 0x12), "\u{e9}");
}

// oracle: reference Microsoft keyboard layout reference, "Swiss German" (kbdsg.dll): the ü key types è with Shift
// and Ü with Caps Lock (SGCAPS)
#[test]
fn swiss_german_caps_lock_uses_its_own_row() {
    let mut swiss = keyboard(SWISS_GERMAN);
    assert_eq!(tap(&mut swiss, 0x1A), "\u{fc}");
    assert_eq!(with(&mut swiss, SHIFT, 0x1A), "\u{e8}");
    swiss.synchronize(LockKeys {
        caps_lock: true,
        ..LockKeys::default()
    });
    assert_eq!(tap(&mut swiss, 0x1A), "\u{dc}");
    // mutant: ignoring SGCAPS types "è" (the Shift column) here
}

// oracle: reference Microsoft keyboard layout reference, "United States-International" (kbdusx.dll): ' and " are dead keys
#[test]
fn us_international_quotes_are_dead_keys() {
    let mut international = keyboard(US_INTERNATIONAL);
    tap(&mut international, 0x28);
    assert_eq!(tap(&mut international, 0x12), "\u{e9}");
    tap(&mut international, 0x28);
    assert_eq!(tap(&mut international, 0x39), "'");
    tap(&mut international, 0x28);
    assert_eq!(tap(&mut international, 0x1F), "'s");
    // mutant: dropping the pending dead key when nothing composes types "s" here
}

// oracle: reference JIS X 6002 key arrangement, as in Microsoft's "Japanese" layout for the 106/109-key keyboard (kbd106.dll)
#[test]
fn japanese_keyboard_type_selects_the_jis_tables() {
    let layout = Layout::find(0xE001_0411, 7, 2);
    assert_eq!((layout.id(), layout.file()), (JAPANESE, "kbd106.dll"));
    let mut japanese = Keyboard::new(layout);
    assert_eq!(with(&mut japanese, SHIFT, 0x03), "\"");
    assert_eq!(tap(&mut japanese, 0x1A), "@");
    assert_eq!(tap(&mut japanese, 0x73), "\\");
    assert_eq!(with(&mut japanese, SHIFT, 0x73), "_");

    // The same identifier on a standard keyboard keeps the US-style arrangement.
    let mut standard = Keyboard::new(Layout::find(JAPANESE, 4, 0));
    assert_eq!(with(&mut standard, SHIFT, 0x03), "@");
    // mutant: ignoring the keyboard type picks kbd101.dll and types "@" with Shift+2 above
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (keyboardLayout carries the layout identifier, whose low 16 bits are the language)
// oracle: mutant an unknown identifier not falling back to its language's layout, then to US, an order this crate
// chooses; or a regeneration dropping layouts, which the count catches
#[test]
fn find_falls_back_to_the_language_and_then_to_us() {
    assert_eq!(Layout::find(0x1234_040C, 4, 0).id(), FRENCH);
    assert_eq!(Layout::find(0xFFFF_FFFF, 4, 0).id(), US);
    assert_eq!(Layout::get(0xFFFF_FFFF), None);
    assert!(200 < Layout::all().count());
}

// oracle: reference Windows virtual-key codes (VK_NUMPAD7 0x67, VK_HOME 0x24, VK_SHIFT 0x10, VK_MENU 0x12)
// oracle: mutant a key coming up as Num Lock now translates it rather than as it went down; no outside source decides
// this, and the crate's README documents it as a deliberate difference from Windows, which translates the key-up with
// the new Num Lock state
#[test]
fn keypad_follows_num_lock_and_shift() {
    let mut us = keyboard(US);
    let keypad_7 = Scancode::new(0x47, false);

    let home = us.press(keypad_7).expect("keypad 7");
    us.release(keypad_7);
    assert_eq!(
        (home.virtual_key, home.location, home.text.is_empty()),
        (0x24, KeyLocation::Numpad, true)
    );

    us.synchronize(LockKeys {
        num_lock: true,
        ..LockKeys::default()
    });
    let seven = us.press(keypad_7).expect("keypad 7");
    assert_eq!(
        (seven.virtual_key, seven.text.chars().collect::<String>()),
        (0x67, "7".to_owned())
    );
    // The key comes up as it went down, whatever Num Lock does meanwhile.
    tap(&mut us, 0x45);
    assert!(!us.locks().num_lock);
    assert_eq!(us.release(keypad_7).map(|up| up.virtual_key), Some(0x67));

    tap(&mut us, 0x45);
    us.press(SHIFT);
    assert_eq!(us.press(keypad_7).map(|down| down.virtual_key), Some(0x24));
    // mutant: converting while Shift is held reports 0x67 here
    us.release(keypad_7);
    us.release(SHIFT);
    // The navigation key of the same name is never a keypad digit.
    let home = us.press(Scancode::new(0x47, true)).expect("Home");
    assert_eq!((home.virtual_key, home.location), (0x24, KeyLocation::Standard));
}

// oracle: reference Windows key messages (left and right modifiers are VK_LSHIFT/VK_RSHIFT and so on, the previous key state
// of WM_KEYDOWN makes a held key's press a repeat, and right Alt is AltGr only on a layout with KLLF_ALTGR)
#[test]
fn modifiers_report_sides_repeats_and_altgr() {
    let mut us = keyboard(US);
    let right_shift = us.press(RIGHT_SHIFT).expect("right Shift");
    assert_eq!(
        (right_shift.virtual_key, right_shift.location),
        (0x10, KeyLocation::Right)
    );
    assert!(!right_shift.repeat);
    assert!(us.press(RIGHT_SHIFT).expect("right Shift").repeat);
    assert!(us.modifiers().shift);
    assert!(us.release(RIGHT_SHIFT).is_some());
    assert!(us.release(RIGHT_SHIFT).is_none());
    assert!(!us.modifiers().shift);

    us.press(RIGHT_CONTROL);
    assert!(us.modifiers().control);
    us.release(RIGHT_CONTROL);

    // US has no AltGr: right Alt is Alt.
    us.press(ALT_GR);
    assert!(us.modifiers().alt && !us.modifiers().alt_graph);
    us.release(ALT_GR);

    let mut french = keyboard(FRENCH);
    let alt_gr = french.press(ALT_GR).expect("AltGr");
    assert_eq!((alt_gr.virtual_key, alt_gr.location), (0x12, KeyLocation::Right));
    let modifiers = french.modifiers();
    assert!(modifiers.alt_graph && !modifiers.alt && !modifiers.control);
    // mutant: reporting AltGr as Alt sets `alt` here

    // Caps Lock toggles on the key going down, not on its repeats.
    french.press(Scancode::new(0x3A, false));
    french.press(Scancode::new(0x3A, false));
    assert!(french.locks().caps_lock);
}

// oracle: reference Windows key messages (WM_KEYDOWN lParam bit 30, the previous key state, is per virtual key; Control+Num Lock
// is VK_PAUSE)
// oracle: mutant an autorepeat remapping a held key, or a release clearing a virtual key another key still holds
#[test]
fn held_keys_keep_their_virtual_key_until_they_come_up() {
    let mut us = keyboard(US);
    let num_lock = Scancode::new(0x45, false);

    assert!(!us.press(num_lock).expect("Num Lock").repeat);
    assert!(us.locks().num_lock);
    us.press(CONTROL);
    let repeat = us.press(num_lock).expect("Num Lock repeat");
    assert_eq!((repeat.virtual_key, repeat.repeat), (0x90, true));
    us.release(num_lock);
    us.release(CONTROL);
    assert!(!us.press(num_lock).expect("Num Lock").repeat);
    assert!(!us.locks().num_lock);
    us.release(num_lock);

    let enter = Scancode::new(0x1C, false);
    let keypad_enter = Scancode::new(0x1C, true);
    us.press(enter);
    assert!(us.press(keypad_enter).expect("keypad Enter").repeat);
    us.release(enter);
    // Keypad Enter still holds VK_RETURN.
    assert!(us.press(enter).expect("Enter").repeat);
    us.release(enter);
    us.release(keypad_enter);
    assert!(!us.press(enter).expect("Enter").repeat);
}

// oracle: spec MS-RDPBCGR §2.2.8.1.1.3.1.1.1 (the Pause key is E1 0x1D down, 0x45 down, E1 0x1D up, 0x45 up)
// oracle: mutant the 0x45 of the Pause sequence taken as Num Lock, which toggles it
#[test]
fn pause_does_not_toggle_num_lock() {
    let mut us = keyboard(US);
    let pause = Scancode {
        code: 0x1D,
        extended: false,
        extended1: true,
    };
    let num_lock = Scancode::new(0x45, false);

    let down = us.press(pause).expect("Pause");
    assert_eq!(down.virtual_key, 0x13); // VK_PAUSE
    assert!(us.press(num_lock).is_none());
    assert!(us.release(pause).is_some());
    assert!(us.release(num_lock).is_none());
    assert!(!us.locks().num_lock);

    // Num Lock on its own still toggles.
    us.press(num_lock).expect("Num Lock");
    us.release(num_lock);
    assert!(us.locks().num_lock);
}

// oracle: reference Microsoft keyboard layout reference, "Arabic (101)" (kbda1.dll): the B key types the lam-alef
// ligature, and with Shift lam with alef madda
// oracle: mutant the ligature table not consulted, so the key types nothing or one character
#[test]
fn arabic_b_types_the_lam_alef_ligature() {
    let mut arabic = keyboard(ARABIC);
    assert_eq!(tap(&mut arabic, 0x30), "\u{644}\u{627}");
    assert_eq!(with(&mut arabic, SHIFT, 0x30), "\u{644}\u{622}");
}

// oracle: spec USB HID Usage Tables 1.12 §10 (Keyboard/Keypad page 0x07)
#[test]
fn scancodes_map_to_usb_usages() {
    assert_eq!(Scancode::new(0x1E, false).usb_usage(), Some(0x07_0004));
    assert_eq!(Scancode::new(0x48, true).usb_usage(), Some(0x07_0052));
    assert_eq!(Scancode::new(0x48, false).usb_usage(), Some(0x07_0060));
    // RDP sends Num Lock without a prefix and Pause with E1.
    assert_eq!(Scancode::new(0x45, false).usb_usage(), Some(0x07_0053));
    let pause = Scancode {
        code: 0x1D,
        extended: false,
        extended1: true,
    };
    assert_eq!(pause.usb_usage(), Some(0x07_0048));
    assert_eq!(Scancode::new(0x00, false).usb_usage(), None);
}

// oracle: spec UI Events KeyboardEvent key Values §2 and Chromium's Windows PlatformKeyMap: `key` is the character with
// Control and Alt set aside but AltGr kept, and a dead key's value is its spacing character
#[test]
fn key_values_set_control_and_alt_aside_but_keep_altgr() {
    let mut french = keyboard(FRENCH);
    // The AZERTY A key, with Control, types U+0001 yet stands for "a".
    assert_eq!(text_and_key(&mut french, &[CONTROL], 0x10).1, "a");
    assert_eq!(text_and_key(&mut french, &[ALT], 0x10).1, "a");
    assert_eq!(text_and_key(&mut french, &[SHIFT], 0x10).1, "A");
    assert_eq!(text_and_key(&mut french, &[ALT_GR], 0x0B).1, "@");
    assert_eq!(text_and_key(&mut french, &[CONTROL], 0x1A).1, "Dead ^");
    // mutant: keeping Control in the key value reports "\u{1}" for Control+A
    assert_eq!(text_and_key(&mut french, &[SHIFT], 0x48).1, "");
}

/// What a key types and its DOM `key` value while `modifiers` are held: the value's text, or "Dead" and the spacing
/// character.
fn text_and_key(keyboard: &mut Keyboard, modifiers: &[Scancode], code: u8) -> (String, String) {
    for &modifier in modifiers {
        keyboard.press(modifier);
    }
    let scancode = Scancode::new(code, false);
    let down = keyboard.press(scancode).expect("a key of the layout");
    keyboard.release(scancode);
    for &modifier in modifiers {
        keyboard.release(modifier);
    }
    let key = match down.key {
        KeyValue::None => String::new(),
        KeyValue::Text(text) => text.chars().collect(),
        KeyValue::Dead(spacing) => format!("Dead {}", char::from_u32(u32::from(spacing)).unwrap_or('?')),
    };
    (down.text.chars().collect(), key)
}

// oracle: reference Microsoft keyboard layout reference, "US" (kbdus.dll): no AltGr, so Control+Alt is no character shift;
// UI Events KeyboardEvent key Values §2 for `key`
// oracle: mutant Control+Alt taken as AltGr on US, or Alt keeping Caps Lock from shifting the letters
#[test]
fn alt_leaves_letters_to_shift_and_caps_lock_on_a_layout_without_altgr() {
    let mut us = keyboard(US);
    assert_eq!(
        text_and_key(&mut us, &[CONTROL, ALT], 0x1E),
        (String::new(), "a".to_owned())
    );

    us.synchronize(LockKeys {
        caps_lock: true,
        ..LockKeys::default()
    });
    assert_eq!(text_and_key(&mut us, &[ALT], 0x1E), ("A".to_owned(), "A".to_owned()));
    assert_eq!(
        text_and_key(&mut us, &[ALT, SHIFT], 0x1E),
        ("a".to_owned(), "a".to_owned())
    );
}
