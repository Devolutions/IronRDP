use std::collections::BTreeMap;

use cef::{ImplBrowser as _, ImplBrowserHost as _};
use ironrdp_keyboard_layout::{KeyDown, KeyLocation, KeyValue, Keyboard, Layout, LockKeys, Scancode};
use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_server::{
    KeyboardEvent, MouseButton, MouseEvent, PenContact, PenContactFlags, PenEventPdu, PenFlags, TouchContact,
    TouchContactFlags, TouchEventPdu,
};

use crate::model::{Action, Key, KeyResult, Model, Modifiers};
use crate::native::Engine;
use crate::platform::Platform;

const MAX_CONCURRENT_TOUCHES: usize = 16;
const MAX_CONCURRENT_PENS: usize = 5;
const PEN_ID_OFFSET: i32 = 256;

fn cef_flag(flag: cef::sys::cef_event_flags_t) -> u32 {
    // CEF binds this mask as signed on Windows and unsigned on Unix.
    u32::from_ne_bytes(flag.0.to_ne_bytes())
}

/// The client's keyboard, US English until the client names its layout.
struct ClientKeyboard(Keyboard);

impl Default for ClientKeyboard {
    fn default() -> Self {
        Self(Keyboard::new(Layout::find(US_ENGLISH, IBM_ENHANCED, 0)))
    }
}

const US_ENGLISH: u32 = 0x0409;
const IBM_ENHANCED: u32 = 4;

#[derive(Default)]
pub struct Input {
    pub modifiers: Modifiers,
    /// Right Alt is held as AltGr, which Windows reports as Control and Alt as well.
    alt_graph: bool,
    keyboard: ClientKeyboard,
    position: Option<(i32, i32)>,
    keys: BTreeMap<u16, (i32, cef::KeyboardInputEvent)>,
    buttons: BTreeMap<u8, i32>,
    touches: BTreeMap<u8, (i32, cef::TouchEvent)>,
    pens: BTreeMap<u8, (i32, cef::TouchEvent)>,
    /// The content area's top row, where desktop coordinates become view coordinates; taken from the model with each
    /// pointer event, as the chrome's height follows its scale.
    content_top: i32,
}

impl Input {
    pub fn position(&self) -> Option<(i32, i32)> {
        self.position
    }

    pub fn clear_position(&mut self) {
        self.position = None;
    }

    fn flags(&self) -> u32 {
        let mut flags = 0;
        if self.modifiers.shift {
            flags |= cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_SHIFT_DOWN);
        }
        if self.modifiers.ctrl {
            flags |= cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN);
        }
        if self.modifiers.alt {
            flags |= cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_ALT_DOWN);
        }
        if self.modifiers.meta {
            flags |= cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_COMMAND_DOWN);
        }
        if self.alt_graph {
            flags |= cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN)
                | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_ALT_DOWN)
                | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_ALTGR_DOWN);
        }
        let locks = self.keyboard.0.locks();
        if locks.caps_lock {
            flags |= cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_CAPS_LOCK_ON);
        }
        if locks.num_lock {
            flags |= cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_NUM_LOCK_ON);
        }
        for &button in self.buttons.keys() {
            flags |= cef_flag(match button {
                0 => cef::sys::cef_event_flags_t::EVENTFLAG_LEFT_MOUSE_BUTTON,
                1 => cef::sys::cef_event_flags_t::EVENTFLAG_MIDDLE_MOUSE_BUTTON,
                _ => cef::sys::cef_event_flags_t::EVENTFLAG_RIGHT_MOUSE_BUTTON,
            });
        }
        flags
    }

    /// Uses the keyboard layout the client named, as `TS_UD_CS_CORE` carries it.
    pub fn set_keyboard_layout(&mut self, id: u32, keyboard_type: u32, keyboard_subtype: u32) {
        let layout = Layout::find(id, keyboard_type, keyboard_subtype);
        tracing::info!(
            requested = format_args!("{id:08X}"),
            keyboard_type,
            keyboard_subtype,
            layout = format_args!("{:08X}", layout.id()),
            name = layout.name(),
            file = layout.file(),
            "Keyboard layout"
        );
        let locks = self.keyboard.0.locks();
        self.keyboard.0 = Keyboard::new(layout);
        self.keyboard.0.synchronize(locks);
        self.update_modifiers();
    }

    /// Forgets the keys the client holds, as when it disconnects.
    pub fn forget_keys(&mut self) {
        self.keyboard.0.release_all();
        self.update_modifiers();
    }

    fn update_modifiers(&mut self) {
        let modifiers = self.keyboard.0.modifiers();
        self.modifiers = Modifiers {
            ctrl: modifiers.control,
            shift: modifiers.shift,
            alt: modifiers.alt,
            meta: modifiers.meta,
        };
        self.alt_graph = modifiers.alt_graph;
    }

    /// The modifiers browser shortcuts see: AltGr, or Control with Alt, types characters instead.
    fn shortcut_modifiers(&self) -> Modifiers {
        Modifiers {
            ctrl: self.modifiers.ctrl && !self.modifiers.alt && !self.alt_graph,
            ..self.modifiers
        }
    }

    /// Whether the keys pressed now type their text: not with Control or Alt alone, nor Command.
    fn typing(&self) -> bool {
        !self.modifiers.meta && (self.alt_graph || self.modifiers.ctrl == self.modifiers.alt)
    }

    fn system_key(&self) -> bool {
        Platform::current().is_alt_system_key(self.modifiers.alt && !self.modifiers.ctrl && !self.alt_graph)
    }

    /// Lifts the keys web content holds.
    fn release_keys(&mut self, engine: &Engine) {
        for (_, (id, mut event)) in std::mem::take(&mut self.keys) {
            event.type_ = cef::KeyEventType::KEYUP;
            event.modifiers &= location_flags();
            event.is_system_key = 0;
            if let Some(host) = engine.browser(id).and_then(|browser| browser.host()) {
                host.send_keyboard_event(Some(&event));
            }
        }
    }

    pub fn release_content(&mut self, engine: &Engine) {
        self.release_keys(engine);
        for (button, id) in std::mem::take(&mut self.buttons) {
            if let Some(host) = engine.browser(id).and_then(|browser| browser.host()) {
                host.send_mouse_click_event(Some(&self.mouse_event()), cef_button(button), 1, 1);
            }
        }
        self.cancel_touches(engine);
    }

    pub fn cancel_touches(&mut self, engine: &Engine) {
        for (_, (id, mut event)) in std::mem::take(&mut self.touches)
            .into_iter()
            .chain(std::mem::take(&mut self.pens))
        {
            event.type_ = cef::TouchEventType::CANCELLED;
            event.modifiers = 0;
            if let Some(host) = engine.browser(id).and_then(|browser| browser.host()) {
                host.send_touch_event(Some(&event));
            }
        }
    }

    pub fn keyboard(&mut self, model: &mut Model, engine: &Engine, event: KeyboardEvent) -> Option<Action> {
        match event {
            KeyboardEvent::UnicodePressed(unit) => {
                if !model.text_utf16(unit)
                    && let Some(host) = engine.browser(model.active_id()).and_then(|browser| browser.host())
                {
                    let mut event = character_event(unit, &cef::KeyboardInputEvent::default());
                    event.windows_key_code = i32::from(unit);
                    event.modifiers = self.flags();
                    host.send_keyboard_event(Some(&event));
                }
                None
            }
            KeyboardEvent::UnicodeReleased(_) => None,
            KeyboardEvent::Synchronize(flags) => {
                self.release_keys(engine);
                self.keyboard.0.synchronize(LockKeys {
                    caps_lock: flags.contains(SynchronizeFlags::CAPS_LOCK),
                    num_lock: flags.contains(SynchronizeFlags::NUM_LOCK),
                    scroll_lock: flags.contains(SynchronizeFlags::SCROLL_LOCK),
                    kana_lock: flags.contains(SynchronizeFlags::KANA_LOCK),
                });
                self.update_modifiers();
                None
            }
            KeyboardEvent::Pressed {
                code,
                extended,
                extended1,
            } => self.key_down(
                model,
                engine,
                Scancode {
                    code,
                    extended,
                    extended1,
                },
            ),
            KeyboardEvent::Released {
                code,
                extended,
                extended1,
            } => {
                self.key_up(
                    engine,
                    Scancode {
                        code,
                        extended,
                        extended1,
                    },
                );
                None
            }
        }
    }

    fn key_up(&mut self, engine: &Engine, scancode: Scancode) {
        let up = self.keyboard.0.release(scancode);
        self.update_modifiers();
        let Some((tab, mut event)) = self.keys.remove(&scancode.prefixed()) else {
            return;
        };
        event.type_ = cef::KeyEventType::KEYUP;
        event.modifiers = self.flags() | (event.modifiers & location_flags());
        // Windows reports the release of Alt itself as a system key, too, but not that of AltGr.
        let altgr = self.keyboard.0.layout().has_altgr();
        let alt = up.is_some_and(|up| up.virtual_key == VK_MENU && !(altgr && up.location == KeyLocation::Right));
        event.is_system_key = i32::from(self.system_key() || Platform::current().is_alt_system_key(alt));
        if let Some(host) = engine.browser(tab).and_then(|browser| browser.host()) {
            host.send_keyboard_event(Some(&event));
        }
    }

    fn key_down(&mut self, model: &mut Model, engine: &Engine, scancode: Scancode) -> Option<Action> {
        let Some(down) = self.keyboard.0.press(scancode) else {
            tracing::warn!(
                code = scancode.code,
                extended = scancode.extended,
                "Unsupported keyboard scancode"
            );
            return None;
        };
        self.update_modifiers();
        if let Some(key) = model_key(&down) {
            match model.key(key, self.shortcut_modifiers()) {
                KeyResult::Action(action) => {
                    self.release_content(engine);
                    return Some(action);
                }
                KeyResult::Consumed => {
                    self.release_content(engine);
                    if let Some(host) = engine.browser(model.active_id()).and_then(|browser| browser.host()) {
                        host.set_focus(i32::from(!model.address_focused()));
                    }
                    return None;
                }
                KeyResult::Unhandled => {}
            }
        }
        if model.takes_text() {
            if self.typing() {
                for &unit in down.text.as_slice().iter().filter(|&&unit| unit >= 0x20) {
                    model.text_utf16(unit);
                }
            }
            return None;
        }
        let tab = model.active_id();
        let host = engine.browser(tab).and_then(|browser| browser.host())?;
        // UNTESTED: Consecutive RDP key-downs must retain CEF's repeat flag for web pages.
        // The agent inserts a key-up between repeated presses, so check this with a raw-repeat RDP client when changing input.
        let altgr = self.keyboard.0.layout().has_altgr();
        let events = key_events(&down, scancode, altgr, self.flags(), self.system_key(), self.typing());
        for event in &events {
            host.send_keyboard_event(Some(event));
        }
        if let Some(first) = events.into_iter().next() {
            self.keys.insert(scancode.prefixed(), (tab, first));
        }
        // macOS Chromium binds editing commands to Command, but RDP clients send Control.
        #[cfg(target_os = "macos")]
        if self.shortcut_modifiers().ctrl && !self.modifiers.meta {
            use cef::{ImplBrowser as _, ImplFrame as _};

            if let Some(frame) = engine.browser(tab).and_then(|browser| browser.focused_frame()) {
                match down.virtual_key {
                    b'A' => frame.select_all(),
                    b'X' => frame.cut(),
                    b'C' => frame.copy(),
                    b'V' => frame.paste(),
                    _ => {}
                }
            }
        }
        None
    }

    fn coords(&self) -> (i32, i32) {
        self.position.unwrap_or((0, self.content_top))
    }

    fn mouse_event(&self) -> cef::MouseEvent {
        let (x, y) = self.coords();
        cef::MouseEvent {
            x,
            y: y - self.content_top,
            modifiers: self.flags(),
        }
    }

    pub fn mouse(&mut self, model: &mut Model, engine: &Engine, event: MouseEvent) -> Option<Action> {
        self.content_top = content_top(model);
        match event {
            MouseEvent::Move { x, y } => self.position = Some((i32::from(x), i32::from(y))),
            MouseEvent::RelMove { x, y } => {
                let (cx, cy) = self.coords();
                self.position = Some((cx.saturating_add(x), cy.saturating_add(y)));
            }
            MouseEvent::Button { x, y, button, pressed } => {
                self.position = Some((i32::from(x), i32::from(y)));
                return self.button(model, engine, button, pressed);
            }
            MouseEvent::ButtonRel { x, y, button, pressed } => {
                let (cx, cy) = self.coords();
                self.position = Some((cx.saturating_add(x), cy.saturating_add(y)));
                return self.button(model, engine, button, pressed);
            }
            MouseEvent::VerticalScroll { value } => {
                self.wheel(model, engine, 0, i32::from(value));
                return None;
            }
            MouseEvent::HorizontalScroll { value } => {
                self.wheel(model, engine, i32::from(value), 0);
                return None;
            }
            MouseEvent::Scroll { x, y } => {
                self.wheel(model, engine, x, y);
                return None;
            }
            _ => {
                tracing::warn!("Unsupported mouse event");
                return None;
            }
        }
        let (px, py) = self.coords();
        model.pointer_move(px, py);
        if let Some(host) = engine.browser(model.active_id()).and_then(|browser| browser.host()) {
            let leave = model.content_point(px, py).is_none();
            host.send_mouse_move_event(Some(&self.mouse_event()), i32::from(leave));
        }
        None
    }

    fn wheel(&self, model: &mut Model, engine: &Engine, x: i32, y: i32) {
        let (px, py) = self.coords();
        if y != 0 && model.file_wheel(px, py, y) {
            return;
        }
        if model.content_point(px, py).is_some()
            && let Some(host) = engine.browser(model.active_id()).and_then(|browser| browser.host())
        {
            host.send_mouse_wheel_event(Some(&self.mouse_event()), x, y);
        }
    }

    fn button(&mut self, model: &mut Model, engine: &Engine, button: MouseButton, pressed: bool) -> Option<Action> {
        let (px, py) = self.coords();
        if matches!(button, MouseButton::Left) {
            if pressed {
                // A press on content still reaches the chrome, which blurs the address field.
                let action = model.pointer_button(px, py, true);
                if model.chrome_pressed() {
                    self.release_content(engine);
                    if let Some(host) = engine.browser(model.active_id()).and_then(|browser| browser.host()) {
                        host.set_focus(i32::from(!model.address_focused()));
                    }
                    return action;
                }
            } else if model.chrome_pressed() {
                return model.pointer_button(px, py, false);
            }
        }
        let index = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            MouseButton::X1 if pressed => return Some(Action::Back { id: model.active_id() }),
            MouseButton::X2 if pressed => return Some(Action::Forward { id: model.active_id() }),
            _ => return None,
        };
        let tab = if pressed {
            model.content_point(px, py)?;
            let tab = model.active_id();
            self.buttons.insert(index, tab);
            tab
        } else {
            self.buttons.remove(&index)?
        };
        if let Some(host) = engine.browser(tab).and_then(|browser| browser.host()) {
            host.set_focus(1);
            host.send_mouse_click_event(Some(&self.mouse_event()), cef_button(index), i32::from(!pressed), 1);
        }
        None
    }

    pub fn touch(&mut self, model: &mut Model, engine: &Engine, pdu: TouchEventPdu) -> Option<Action> {
        let mut pending_action = None;
        for frame in pdu.frames {
            for contact in frame.contacts {
                let mut emitted = Vec::new();
                if let Some(action) = self.apply_touch_contact(model, &contact, &mut emitted) {
                    self.release_content(engine);
                    if let Some(host) = engine.browser(model.active_id()).and_then(|browser| browser.host()) {
                        host.set_focus(i32::from(!model.address_focused()));
                    }
                    pending_action = Some(action);
                    break;
                }
                for (tab, focus, event) in emitted {
                    if let Some(host) = engine.browser(tab).and_then(|browser| browser.host()) {
                        if focus {
                            host.set_focus(1);
                        }
                        host.send_touch_event(Some(&event));
                    }
                }
            }
            if pending_action.is_some() {
                break;
            }
        }
        pending_action
    }

    fn apply_touch_contact(
        &mut self,
        model: &mut Model,
        contact: &TouchContact,
        emitted: &mut Vec<(i32, bool, cef::TouchEvent)>,
    ) -> Option<Action> {
        let flags = contact.contact_flags;
        let modifiers = self.flags();
        self.content_top = content_top(model);
        if flags.contains(TouchContactFlags::CANCELED) {
            if let Some((tab, mut prev)) = self.touches.remove(&contact.contact_id) {
                prev.type_ = cef::TouchEventType::CANCELLED;
                prev.modifiers = modifiers;
                emitted.push((tab, false, prev));
            }
            return None;
        }
        if flags.contains(TouchContactFlags::UP) {
            if let Some((tab, _)) = self.touches.remove(&contact.contact_id) {
                emitted.push((
                    tab,
                    false,
                    cef_touch_event(contact, cef::TouchEventType::RELEASED, modifiers, self.content_top),
                ));
            }
            return None;
        }
        if flags.contains(TouchContactFlags::DOWN) && flags.contains(TouchContactFlags::INCONTACT) {
            if self.touches.is_empty() && model.content_point(contact.x, contact.y).is_none() {
                return tap(model, contact.x, contact.y);
            }
            model.content_point(contact.x, contact.y)?;
            if let Some((old_tab, mut prev)) = self.touches.remove(&contact.contact_id) {
                prev.type_ = cef::TouchEventType::CANCELLED;
                prev.modifiers = modifiers;
                emitted.push((old_tab, false, prev));
            }
            if self.touches.len() >= MAX_CONCURRENT_TOUCHES {
                return None;
            }
            let tab = model.active_id();
            let event = cef_touch_event(contact, cef::TouchEventType::PRESSED, modifiers, self.content_top);
            self.touches.insert(contact.contact_id, (tab, event.clone()));
            emitted.push((tab, true, event));
            return None;
        }
        if flags.contains(TouchContactFlags::UPDATE)
            && flags.contains(TouchContactFlags::INCONTACT)
            && let Some((tab, prev)) = self.touches.get_mut(&contact.contact_id)
        {
            let event = cef_touch_event(contact, cef::TouchEventType::MOVED, modifiers, self.content_top);
            *prev = event.clone();
            emitted.push((*tab, false, event));
        }
        None
    }

    pub fn pen(&mut self, model: &mut Model, engine: &Engine, pdu: PenEventPdu) -> Option<Action> {
        let mut pending_action = None;
        for frame in pdu.frames {
            for contact in frame.contacts {
                let mut emitted = Vec::new();
                if let Some(action) = self.apply_pen_contact(model, &contact, &mut emitted) {
                    self.release_content(engine);
                    if let Some(host) = engine.browser(model.active_id()).and_then(|browser| browser.host()) {
                        host.set_focus(i32::from(!model.address_focused()));
                    }
                    pending_action = Some(action);
                    break;
                }
                for (tab, focus, event) in emitted {
                    if let Some(host) = engine.browser(tab).and_then(|browser| browser.host()) {
                        if focus {
                            host.set_focus(1);
                        }
                        host.send_touch_event(Some(&event));
                    }
                }
            }
            if pending_action.is_some() {
                break;
            }
        }
        pending_action
    }

    fn apply_pen_contact(
        &mut self,
        model: &mut Model,
        contact: &PenContact,
        emitted: &mut Vec<(i32, bool, cef::TouchEvent)>,
    ) -> Option<Action> {
        let flags = contact.contact_flags;
        let modifiers = self.flags();
        self.content_top = content_top(model);
        if flags.contains(PenContactFlags::CANCELED) {
            if let Some((tab, mut prev)) = self.pens.remove(&contact.device_id) {
                prev.type_ = cef::TouchEventType::CANCELLED;
                prev.modifiers = modifiers;
                emitted.push((tab, false, prev));
            }
            return None;
        }
        if flags.contains(PenContactFlags::UP) {
            if let Some((tab, prev)) = self.pens.remove(&contact.device_id) {
                emitted.push((
                    tab,
                    false,
                    cef_pen_event(
                        contact,
                        cef::TouchEventType::RELEASED,
                        modifiers,
                        Some(prev.pointer_type),
                        self.content_top,
                    ),
                ));
            }
            return None;
        }
        if flags.contains(PenContactFlags::DOWN) && flags.contains(PenContactFlags::INCONTACT) {
            if self.touches.is_empty() && self.pens.is_empty() && model.content_point(contact.x, contact.y).is_none() {
                return tap(model, contact.x, contact.y);
            }
            model.content_point(contact.x, contact.y)?;
            if let Some((old_tab, mut prev)) = self.pens.remove(&contact.device_id) {
                prev.type_ = cef::TouchEventType::CANCELLED;
                prev.modifiers = modifiers;
                emitted.push((old_tab, false, prev));
            }
            if self.pens.len() + self.touches.len() >= MAX_CONCURRENT_TOUCHES || self.pens.len() >= MAX_CONCURRENT_PENS
            {
                return None;
            }
            let tab = model.active_id();
            let event = cef_pen_event(contact, cef::TouchEventType::PRESSED, modifiers, None, self.content_top);
            self.pens.insert(contact.device_id, (tab, event.clone()));
            emitted.push((tab, true, event));
            return None;
        }
        if flags.contains(PenContactFlags::UPDATE)
            && flags.contains(PenContactFlags::INCONTACT)
            && let Some((tab, prev)) = self.pens.get_mut(&contact.device_id)
        {
            let event = cef_pen_event(
                contact,
                cef::TouchEventType::MOVED,
                modifiers,
                Some(prev.pointer_type),
                self.content_top,
            );
            *prev = event.clone();
            emitted.push((*tab, false, event));
        }
        None
    }
}

#[expect(
    clippy::as_conversions,
    reason = "CEF touch coordinates, radii, angles, and normalized pressure use f32"
)]
fn cef_touch_event(
    contact: &TouchContact,
    type_: cef::TouchEventType,
    modifiers: u32,
    chrome_y: i32,
) -> cef::TouchEvent {
    let (radius_x, radius_y) = match (
        contact.fields.contact_rect_left,
        contact.fields.contact_rect_top,
        contact.fields.contact_rect_right,
        contact.fields.contact_rect_bottom,
    ) {
        (Some(left), Some(top), Some(right), Some(bottom)) => (
            ((i32::from(right) - i32::from(left)).max(0) as f32) * 0.5,
            ((i32::from(bottom) - i32::from(top)).max(0) as f32) * 0.5,
        ),
        _ => (0.0, 0.0),
    };
    let rotation_angle = contact
        .fields
        .orientation
        .map_or(0.0, |degrees| ((degrees % 360) as f32).to_radians());
    let pressure = contact
        .fields
        .pressure
        .map_or(0.0, |value| (value.min(1024) as f32) / 1024.0);
    cef::TouchEvent {
        id: i32::from(contact.contact_id),
        x: contact.x as f32,
        y: contact.y.saturating_sub(chrome_y) as f32,
        radius_x,
        radius_y,
        rotation_angle,
        pressure,
        type_,
        modifiers,
        pointer_type: cef::PointerType::TOUCH,
    }
}

#[expect(
    clippy::as_conversions,
    reason = "CEF pen coordinates, angles, and normalized pressure use f32"
)]
fn cef_pen_event(
    contact: &PenContact,
    type_: cef::TouchEventType,
    modifiers: u32,
    fallback_pointer: Option<cef::PointerType>,
    chrome_y: i32,
) -> cef::TouchEvent {
    let pointer_type = fallback_pointer.unwrap_or_else(|| match contact.fields.pen_flags {
        Some(flags) if flags.intersects(PenFlags::INVERTED | PenFlags::ERASER_PRESSED) => cef::PointerType::ERASER,
        _ => cef::PointerType::PEN,
    });
    let rotation_angle = contact
        .fields
        .rotation
        .map_or(0.0, |degrees| (f32::from(degrees % 360)).to_radians());
    let pressure = contact
        .fields
        .pressure
        .map_or(0.0, |value| (value.min(1024) as f32) / 1024.0);
    cef::TouchEvent {
        id: PEN_ID_OFFSET + i32::from(contact.device_id),
        x: contact.x as f32,
        y: contact.y.saturating_sub(chrome_y) as f32,
        radius_x: 0.0,
        radius_y: 0.0,
        rotation_angle,
        pressure,
        type_,
        modifiers,
        pointer_type,
    }
}

fn content_top(model: &Model) -> i32 {
    i32::try_from(model.chrome_height()).unwrap_or(i32::MAX)
}

/// A tap on the chrome: a click that leaves no hover behind, as no pointer stays over it.
fn tap(model: &mut Model, x: i32, y: i32) -> Option<Action> {
    let action = model.click(x, y);
    model.pointer_leave();
    action
}

fn cef_button(index: u8) -> cef::MouseButtonType {
    match index {
        0 => cef::MouseButtonType::LEFT,
        1 => cef::MouseButtonType::MIDDLE,
        _ => cef::MouseButtonType::RIGHT,
    }
}

const VK_MENU: u8 = 0x12;
const VK_F1: u8 = 0x70;

fn dom_key(key: cef::sys::cef_dom_key_t) -> u32 {
    u32::try_from(cef::DomKey::from(key).get_raw()).unwrap_or(0)
}

fn location_flags() -> u32 {
    cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_LEFT)
        | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_RIGHT)
        | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_KEY_PAD)
}

/// The events a key going down sends: the key itself, then one character event per UTF-16 unit it types, as Windows
/// posts `WM_CHAR` messages.
///
/// `altgr` says whether the layout's right Alt is AltGr.
fn key_events(
    down: &KeyDown,
    scancode: Scancode,
    altgr: bool,
    flags: u32,
    system: bool,
    typing: bool,
) -> Vec<cef::KeyboardInputEvent> {
    let location = match down.location {
        KeyLocation::Left => cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_LEFT),
        KeyLocation::Right => cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_RIGHT),
        KeyLocation::Numpad => cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_KEY_PAD),
        KeyLocation::Standard => 0,
    };
    let repeat = if down.repeat {
        cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_REPEAT)
    } else {
        0
    };
    let mut key = cef::KeyboardInputEvent {
        type_: cef::KeyEventType::RAWKEYDOWN,
        modifiers: flags | location | repeat,
        dom_code: scancode.usb_usage().unwrap_or(0),
        dom_key: key_value(down, altgr),
        windows_key_code: i32::from(down.virtual_key),
        is_system_key: i32::from(system),
        ..Default::default()
    };
    // Text in a key-down event is metadata pages never see; give what the key stands for, as Blink's `key` does.
    if let KeyValue::Text(text) = down.key
        && let [first, rest @ ..] = text.as_slice()
        && rest.len() < 3
    {
        key.unmodified_text[0] = *first;
        for (slot, unit) in key.unmodified_text.iter_mut().skip(1).zip(rest) {
            *slot = *unit;
        }
    }
    let mut events = vec![key.clone()];
    if typing {
        events.extend(down.text.as_slice().iter().map(|&unit| character_event(unit, &key)));
    }
    events
}

/// A character event for one UTF-16 unit, carrying the key event's identity; its DOM key is the character typed, as
/// for a Windows `WM_CHAR`, or the key's for a control character or a surrogate half.
fn character_event(unit: u16, key: &cef::KeyboardInputEvent) -> cef::KeyboardInputEvent {
    let character = unicode_key(u32::from(unit));
    cef::KeyboardInputEvent {
        type_: cef::KeyEventType::CHAR,
        text: [unit, 0, 0, 0],
        unmodified_text: [unit, 0, 0, 0],
        dom_key: if character == 0 { key.dom_key } else { character },
        ..key.clone()
    }
}

fn unicode_key(scalar: u32) -> u32 {
    match char::from_u32(scalar) {
        Some(character) if !character.is_control() => {
            dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_UNICODE_FLAG) | scalar
        }
        _ => 0,
    }
}

/// The DOM `key` value: a named key for the keys Chromium names on Windows, else the character the key stands for.
fn key_value(down: &KeyDown, altgr: bool) -> u32 {
    if let Some(offset) = down.virtual_key.checked_sub(VK_F1).filter(|&offset| offset < 24) {
        return dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_F1) + u32::from(offset);
    }
    if down.virtual_key == VK_MENU && altgr && down.location == KeyLocation::Right {
        return dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_ALT_GRAPH);
    }
    if let Some(named) = named_key(down.virtual_key) {
        return dom_key(named);
    }
    match down.key {
        KeyValue::Dead(spacing) => dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_DEAD_FLAG) | u32::from(spacing),
        KeyValue::Text(text) => {
            let mut characters = text.chars();
            match (characters.next(), characters.next()) {
                (Some(character), None) => unicode_key(u32::from(character)),
                _ => dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_UNIDENTIFIED),
            }
        }
        KeyValue::None => dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_UNIDENTIFIED),
    }
}

/// The named key of a virtual key, after Chromium's `NonPrintableKeyboardCodeToDomKey`.
fn named_key(virtual_key: u8) -> Option<cef::sys::cef_dom_key_t> {
    use cef::sys::cef_dom_key_t as K;

    Some(match virtual_key {
        0x03 => K::CEF_DOM_KEY_CANCEL,
        0x08 => K::CEF_DOM_KEY_BACKSPACE,
        0x09 => K::CEF_DOM_KEY_TAB,
        0x0C => K::CEF_DOM_KEY_CLEAR,
        0x0D => K::CEF_DOM_KEY_ENTER,
        0x10 => K::CEF_DOM_KEY_SHIFT,
        0x11 => K::CEF_DOM_KEY_CONTROL,
        VK_MENU => K::CEF_DOM_KEY_ALT,
        0x13 => K::CEF_DOM_KEY_PAUSE,
        0x14 => K::CEF_DOM_KEY_CAPS_LOCK,
        0x15 => K::CEF_DOM_KEY_KANA_MODE,
        0x19 => K::CEF_DOM_KEY_KANJI_MODE,
        0x1B => K::CEF_DOM_KEY_ESCAPE,
        0x1C => K::CEF_DOM_KEY_CONVERT,
        0x1D => K::CEF_DOM_KEY_NON_CONVERT,
        0x21 => K::CEF_DOM_KEY_PAGE_UP,
        0x22 => K::CEF_DOM_KEY_PAGE_DOWN,
        0x23 => K::CEF_DOM_KEY_END,
        0x24 => K::CEF_DOM_KEY_HOME,
        0x25 => K::CEF_DOM_KEY_ARROW_LEFT,
        0x26 => K::CEF_DOM_KEY_ARROW_UP,
        0x27 => K::CEF_DOM_KEY_ARROW_RIGHT,
        0x28 => K::CEF_DOM_KEY_ARROW_DOWN,
        0x29 => K::CEF_DOM_KEY_SELECT,
        0x2A => K::CEF_DOM_KEY_PRINT,
        0x2B => K::CEF_DOM_KEY_EXECUTE,
        0x2C => K::CEF_DOM_KEY_PRINT_SCREEN,
        0x2D => K::CEF_DOM_KEY_INSERT,
        0x2E => K::CEF_DOM_KEY_DEL,
        0x2F => K::CEF_DOM_KEY_HELP,
        0x5B | 0x5C => K::CEF_DOM_KEY_META,
        0x5D => K::CEF_DOM_KEY_CONTEXT_MENU,
        0x5F => K::CEF_DOM_KEY_STANDBY,
        0x90 => K::CEF_DOM_KEY_NUM_LOCK,
        0x91 => K::CEF_DOM_KEY_SCROLL_LOCK,
        0xA6 => K::CEF_DOM_KEY_BROWSER_BACK,
        0xA7 => K::CEF_DOM_KEY_BROWSER_FORWARD,
        0xA8 => K::CEF_DOM_KEY_BROWSER_REFRESH,
        0xA9 => K::CEF_DOM_KEY_BROWSER_STOP,
        0xAA => K::CEF_DOM_KEY_BROWSER_SEARCH,
        0xAB => K::CEF_DOM_KEY_BROWSER_FAVORITES,
        0xAC => K::CEF_DOM_KEY_BROWSER_HOME,
        0xAD => K::CEF_DOM_KEY_AUDIO_VOLUME_MUTE,
        0xAE => K::CEF_DOM_KEY_AUDIO_VOLUME_DOWN,
        0xAF => K::CEF_DOM_KEY_AUDIO_VOLUME_UP,
        0xB0 => K::CEF_DOM_KEY_MEDIA_TRACK_NEXT,
        0xB1 => K::CEF_DOM_KEY_MEDIA_TRACK_PREVIOUS,
        0xB2 => K::CEF_DOM_KEY_MEDIA_STOP,
        0xB3 => K::CEF_DOM_KEY_MEDIA_PLAY_PAUSE,
        0xB4 => K::CEF_DOM_KEY_LAUNCH_MAIL,
        0xB5 => K::CEF_DOM_KEY_LAUNCH_MEDIA_PLAYER,
        0xB6 => K::CEF_DOM_KEY_LAUNCH_MY_COMPUTER,
        0xB7 => K::CEF_DOM_KEY_LAUNCH_CALCULATOR,
        0xE5 => K::CEF_DOM_KEY_PROCESS,
        0xF0 => K::CEF_DOM_KEY_ALPHANUMERIC,
        0xF1 => K::CEF_DOM_KEY_KATAKANA,
        0xF2 => K::CEF_DOM_KEY_HIRAGANA,
        0xF3 | 0xF4 => K::CEF_DOM_KEY_ZENKAKU_HANKAKU,
        0xF5 => K::CEF_DOM_KEY_ROMAJI,
        0xF6 => K::CEF_DOM_KEY_ATTN,
        0xF7 => K::CEF_DOM_KEY_CR_SEL,
        0xF8 => K::CEF_DOM_KEY_EX_SEL,
        0xF9 => K::CEF_DOM_KEY_ERASE_EOF,
        0xFA => K::CEF_DOM_KEY_PLAY,
        0xFB => K::CEF_DOM_KEY_ZOOM_TOGGLE,
        _ => return None,
    })
}

/// The key the browser's own shortcuts and address editing see, by virtual key so that shortcuts follow the letters
/// printed on the client's keys, as Windows accelerators do.
fn model_key(down: &KeyDown) -> Option<Key> {
    Some(match down.virtual_key {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0D => Key::Enter,
        0x1B => Key::Escape,
        0x20 => Key::Character(' '),
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::Left,
        0x26 => Key::Up,
        0x27 => Key::Right,
        0x28 => Key::Down,
        0x2E => Key::Delete,
        0x74 => Key::F5,
        vk @ (b'0'..=b'9' | b'A'..=b'Z') => Key::Character(char::from(vk.to_ascii_lowercase())),
        0x60 => Key::Character('0'),
        0x6B => Key::Character('+'),
        0x6D | 0xBD => Key::Character('-'),
        0xBB => Key::Character('='),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRENCH: u32 = 0x040C;

    /// Presses a key on `input`'s keyboard and returns the events web content would get.
    fn press(input: &mut Input, code: u8, extended: bool) -> Vec<cef::KeyboardInputEvent> {
        let scancode = Scancode::new(code, extended);
        let down = input.keyboard.0.press(scancode).expect("a key of the layout");
        input.update_modifiers();
        let altgr = input.keyboard.0.layout().has_altgr();
        key_events(
            &down,
            scancode,
            altgr,
            input.flags(),
            input.system_key(),
            input.typing(),
        )
    }

    fn release(input: &mut Input, code: u8, extended: bool) {
        input.keyboard.0.release(Scancode::new(code, extended));
        input.update_modifiers();
    }

    fn summary(events: &[cef::KeyboardInputEvent]) -> Vec<(cef::KeyEventType, u32, u32, i32, u16)> {
        events
            .iter()
            .map(|event| {
                (
                    event.type_,
                    event.dom_code,
                    event.dom_key,
                    event.windows_key_code,
                    event.text[0],
                )
            })
            .collect()
    }

    fn character(value: char) -> u32 {
        dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_UNICODE_FLAG) | u32::from(value)
    }

    #[test]
    fn french_keys_report_azerty_codes_keys_and_text() {
        // oracle: spec UI Events KeyboardEvent code Values §3.1.1 (code names the US position) and key Values §2,
        // with Microsoft's kbdfr.dll layout for the characters and virtual keys.
        let mut input = Input::default();
        input.set_keyboard_layout(FRENCH, 4, 0);

        // The key at US Q types "a": code KeyQ (USB 0x070014), key "a", keyCode VK_A.
        let raw = cef::KeyEventType::RAWKEYDOWN;
        let char_ = cef::KeyEventType::CHAR;
        assert_eq!(
            summary(&press(&mut input, 0x10, false)),
            [
                (raw, 0x07_0014, character('a'), 0x41, 0),
                (char_, 0x07_0014, character('a'), 0x41, 0x61)
            ]
        );
        release(&mut input, 0x10, false);

        // Control+A stands for "a" and types nothing pages see.
        press(&mut input, 0x1D, false);
        let control_a = press(&mut input, 0x10, false);
        assert_eq!(summary(&control_a), [(raw, 0x07_0014, character('a'), 0x41, 0)]);
        assert_ne!(
            control_a[0].modifiers & cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN),
            0
        );
        assert!(input.shortcut_modifiers().ctrl);
        release(&mut input, 0x10, false);
        release(&mut input, 0x1D, false);
        // mutant: typing with Control held sends a CHAR U+0001 after the key-down
    }

    #[test]
    fn french_altgr_and_dead_keys_type_composed_characters() {
        // oracle: Microsoft kbdfr.dll: AltGr+0 is "@" and ^ then e composes "ê"; Windows reports AltGr as Control
        // and Alt (Chromium's kAltGrKey distinguishes it), and a dead key's DOM key is Dead with its character.
        let mut input = Input::default();
        input.set_keyboard_layout(FRENCH, 4, 0);

        let alt_graph = press(&mut input, 0x38, true);
        assert_eq!(
            alt_graph[0].dom_key,
            dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_ALT_GRAPH)
        );
        let at = press(&mut input, 0x0B, false);
        assert_eq!(at.len(), 2);
        assert_eq!((at[1].type_, at[1].text[0]), (cef::KeyEventType::CHAR, u16::from(b'@')));
        let altgr_flags = cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN)
            | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_ALT_DOWN)
            | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_ALTGR_DOWN);
        assert_eq!(at[1].modifiers & altgr_flags, altgr_flags);
        // Browser shortcuts do not take AltGr for Control.
        assert!(!input.shortcut_modifiers().ctrl);
        assert_eq!(at[1].is_system_key, 0);
        release(&mut input, 0x0B, false);
        release(&mut input, 0x38, true);

        let circumflex = press(&mut input, 0x1A, false);
        assert_eq!(
            summary(&circumflex),
            [(
                cef::KeyEventType::RAWKEYDOWN,
                0x07_002F,
                dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_DEAD_FLAG) | u32::from('^'),
                0xDD,
                0
            )]
        );
        release(&mut input, 0x1A, false);
        let e = press(&mut input, 0x12, false);
        assert_eq!(e.last().map(|event| event.text[0]), Some(0xEA));
        // mutant: dropping the CHAR events leaves the composed character untyped
    }

    #[test]
    fn keypad_and_named_keys_follow_num_lock() {
        // oracle: Chromium's NonPrintableKeyboardCodeToDomKey and Windows' keypad: Num Lock turns keypad 7 into
        // VK_NUMPAD7 typing "7"; without it the key is Home.
        let mut input = Input::default();
        let home = press(&mut input, 0x47, false);
        assert_eq!(
            summary(&home),
            [(
                cef::KeyEventType::RAWKEYDOWN,
                0x07_005F,
                dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_HOME),
                0x24,
                0
            )]
        );
        assert_ne!(
            home[0].modifiers & cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_KEY_PAD),
            0
        );
        release(&mut input, 0x47, false);

        input.keyboard.0.synchronize(LockKeys {
            num_lock: true,
            ..LockKeys::default()
        });
        let seven = press(&mut input, 0x47, false);
        assert_eq!(summary(&seven)[0].2, character('7'));
        assert_eq!(seven[0].windows_key_code, 0x67);
        assert_ne!(
            seven[0].modifiers & cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_NUM_LOCK_ON),
            0
        );
        release(&mut input, 0x47, false);

        let f5 = press(&mut input, 0x3F, false);
        assert_eq!(f5[0].dom_key, dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_F1) + 4);
        assert_eq!(
            model_key(&input.keyboard.0.press(Scancode::new(0x3F, false)).unwrap()),
            Some(Key::F5)
        );
        // mutant: an off-by-one F-key offset reports F4 or F6 here
    }

    #[test]
    fn content_touch_lifecycle_maps_geometry_orientation_and_pressure() {
        // oracle: spec MS-RDPEI §2.2.3.3.1.1; mutant omitting CHROME_HEIGHT offset, degree-to-radian conversion, or [0,1] pressure scaling.
        let mut model = Model::new(800, 600).unwrap();
        let mut input = Input::default();
        let mut emitted = Vec::new();
        let down = TouchContact::new(
            3,
            120,
            100,
            TouchContactFlags::DOWN | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT,
        )
        .with_contact_rect(-4, -6, 4, 6)
        .with_orientation(90)
        .with_pressure(512);
        assert!(input.apply_touch_contact(&mut model, &down, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        let (tab, focus, pressed) = &emitted[0];
        assert_eq!(*tab, model.active_id());
        assert!(*focus);
        assert_eq!(pressed.id, 3);
        assert_eq!(pressed.x, 120.0);
        assert_eq!(pressed.y, (100 - i32::try_from(model.chrome_height()).unwrap()) as f32);
        assert_eq!(pressed.radius_x, 4.0);
        assert_eq!(pressed.radius_y, 6.0);
        assert!((pressed.rotation_angle - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert!((pressed.pressure - 0.5).abs() < 1e-5);
        assert_eq!(pressed.type_, cef::TouchEventType::PRESSED);
        assert_eq!(pressed.pointer_type, cef::PointerType::TOUCH);

        emitted.clear();
        let moved = TouchContact::new(
            3,
            140,
            20,
            TouchContactFlags::UPDATE | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT,
        );
        assert!(input.apply_touch_contact(&mut model, &moved, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.type_, cef::TouchEventType::MOVED);
        assert_eq!(emitted[0].2.x, 140.0);
        assert_eq!(
            emitted[0].2.y,
            (20 - i32::try_from(model.chrome_height()).unwrap()) as f32
        );

        emitted.clear();
        let up = TouchContact::new(3, 140, 20, TouchContactFlags::UP);
        assert!(input.apply_touch_contact(&mut model, &up, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.type_, cef::TouchEventType::RELEASED);
        assert!(input.touches.is_empty());
    }

    #[test]
    fn duplicate_down_cancels_previous_contact_and_enforces_sixteen_touch_limit() {
        // oracle: CEF _cef_touch_event_t contract requires PRESSED -> MOVED* -> RELEASED|CANCELLED and caps concurrent touches at 16.
        let mut model = Model::new(800, 600).unwrap();
        let mut input = Input::default();
        let flags = TouchContactFlags::DOWN | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT;
        for id in 0..18u8 {
            let mut emitted = Vec::new();
            let contact = TouchContact::new(id, 100, 100, flags);
            assert!(input.apply_touch_contact(&mut model, &contact, &mut emitted).is_none());
            assert_eq!(emitted.len(), usize::from(id < 16));
        }
        assert_eq!(input.touches.len(), 16);

        let mut emitted = Vec::new();
        let duplicate = TouchContact::new(0, 110, 110, flags);
        assert!(
            input
                .apply_touch_contact(&mut model, &duplicate, &mut emitted)
                .is_none()
        );
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].2.type_, cef::TouchEventType::CANCELLED);
        assert_eq!(emitted[1].2.type_, cef::TouchEventType::PRESSED);
    }

    #[test]
    fn toolbar_tap_invokes_chrome_action_without_tracking_content_touch() {
        // oracle: mutant dropping toolbar taps instead of triggering chrome navigation actions.
        let mut model = Model::new(800, 600).unwrap();
        let tab = model.new_tab("https://example.test").unwrap();
        let mut input = Input::default();
        let mut emitted = Vec::new();
        let reload_tap = TouchContact::new(
            1,
            95,
            64,
            TouchContactFlags::DOWN | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT,
        );
        let action = input.apply_touch_contact(&mut model, &reload_tap, &mut emitted);
        assert_eq!(action, Some(Action::Reload { id: tab }));
        assert!(emitted.is_empty());
        assert!(input.touches.is_empty());
    }

    #[test]
    fn pen_contacts_map_stylus_and_eraser_without_colliding_with_finger_ids() {
        // oracle: spec MS-RDPEI §2.2.3.7.1.1; mutant colliding pen device_id 0 with touch contact_id 0 or ignoring INVERTED/ERASER_PRESSED.
        let mut model = Model::new(800, 600).unwrap();
        model.new_tab("https://example.test").unwrap();
        let mut input = Input::default();
        let mut emitted = Vec::new();
        let down = PenContact::new(
            0,
            200,
            188,
            PenContactFlags::DOWN | PenContactFlags::INRANGE | PenContactFlags::INCONTACT,
        )
        .with_pen_flags(PenFlags::INVERTED)
        .with_pressure(256)
        .with_rotation(180);
        assert!(input.apply_pen_contact(&mut model, &down, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.id, PEN_ID_OFFSET);
        assert_eq!(emitted[0].2.pointer_type, cef::PointerType::ERASER);
        assert!((emitted[0].2.pressure - 0.25).abs() < 1e-5);
        assert!((emitted[0].2.rotation_angle - std::f32::consts::PI).abs() < 1e-5);

        emitted.clear();
        let up = PenContact::new(0, 200, 188, PenContactFlags::UP).with_pen_flags(PenFlags::empty());
        assert!(input.apply_pen_contact(&mut model, &up, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.type_, cef::TouchEventType::RELEASED);
        assert_eq!(emitted[0].2.pointer_type, cef::PointerType::ERASER);
        assert!(input.pens.is_empty());
    }
}
