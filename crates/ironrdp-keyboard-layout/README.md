# ironrdp-keyboard-layout

Windows keyboard layouts for RDP servers that do not run Windows' own input stack.

An RDP client reports its keyboard layout once, at connection time, then sends the scancodes of the keys
it presses. A Windows server turns them into virtual keys and characters with the layout's DLL. This crate
carries the tables of those DLLs and does the same, so a server can type what the user sees on their keyboard:
AZERTY and QWERTZ letters, AltGr characters, Caps Lock, the numeric keypad and dead keys.

- `Layout::find` picks the tables for the client's `keyboardLayout`, `keyboardType` and `keyboardSubType`.
- `Keyboard` follows the keys held, the toggle keys and a pending dead key, and turns each key press
  into the virtual key and the text Windows would produce.
- `Scancode::usb_usage` gives the physical key's USB HID usage, which is also the DOM `KeyboardEvent.code`.

The tables in `src/layouts.rs` are generated from a Windows installation by
`ironrdp-keyboard-layout-generator`. Input method editors (composition of Chinese, Japanese and Korean text) are
not emulated; clients that compose text themselves send it as Unicode keyboard events.
