//! The address field's text and selection, and how keys edit them.

/// A key the chrome or the page acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Character(char),
    Enter,
    Escape,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Tab,
    F5,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

/// What a key did to the address field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressKey {
    /// The key is not the address field's, such as a character, which arrives as text instead.
    Unhandled,
    Consumed,
    /// Enter: go to this address, trimmed and possibly empty. The field lost focus but keeps the text until the
    /// address it leads to shows.
    Submit(String),
    /// Put this text, which the field copied or cut, on the clipboard.
    Copy(String),
    /// Paste the clipboard's text into the field.
    Paste,
    /// Escape or Tab: stop editing; the caller blurs the field back to the current address.
    Cancel,
}

/// The address field: its text, whether it has focus, and its selection as byte offsets of the text.
#[derive(Debug, Clone, Default)]
pub struct AddressField {
    text: String,
    focused: bool,
    cursor: usize,
    anchor: usize,
}

impl AddressField {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn focused(&self) -> bool {
        self.focused
    }

    /// The selection as (anchor, caret), in characters.
    pub fn selection(&self) -> (usize, usize) {
        (
            self.text[..self.anchor].chars().count(),
            self.text[..self.cursor].chars().count(),
        )
    }

    /// Selects from `anchor` to `caret`, in characters, as pointer input placed them.
    pub fn set_selection(&mut self, anchor: usize, caret: usize) {
        let byte = |chars: usize| {
            self.text
                .char_indices()
                .nth(chars)
                .map_or(self.text.len(), |(index, _)| index)
        };
        (self.anchor, self.cursor) = (byte(anchor), byte(caret));
    }

    /// Shows `address`, with the caret at its end.
    pub fn show(&mut self, address: &str) {
        address.clone_into(&mut self.text);
        self.cursor = self.text.len();
        self.anchor = self.cursor;
    }

    /// Gives up focus and shows `address`.
    pub fn blur(&mut self, address: &str) {
        self.focused = false;
        self.show(address);
    }

    /// Takes focus with everything selected.
    pub fn focus(&mut self) {
        self.focused = true;
        self.cursor = self.text.len();
        self.anchor = 0;
    }

    /// Takes focus for an address the user is about to type: the field starts empty while it shows `blank`, the
    /// address of a blank page.
    pub fn await_address(&mut self, blank: &str) {
        self.focus();
        if self.text == blank {
            self.text.clear();
            self.cursor = 0;
            self.anchor = 0;
        }
    }

    /// Replaces the selection with `text`, leaving the caret after it.
    pub fn insert(&mut self, text: &str) {
        let start = self.cursor.min(self.anchor);
        let end = self.cursor.max(self.anchor);
        self.text.replace_range(start..end, text);
        self.cursor = start + text.len();
        self.anchor = self.cursor;
    }

    /// Types `text`, without its control characters.
    pub fn type_text(&mut self, text: &str) {
        let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
        self.insert(&clean);
    }

    /// Edits the field with `key` while it has focus.
    pub fn key(&mut self, key: Key, modifiers: Modifiers) -> AddressKey {
        if !self.focused {
            return AddressKey::Unhandled;
        }
        if modifiers.ctrl || modifiers.meta {
            match key {
                Key::Character('a' | 'A') => {
                    self.anchor = 0;
                    self.cursor = self.text.len();
                    return AddressKey::Consumed;
                }
                Key::Character(key @ ('c' | 'C' | 'x' | 'X')) => {
                    let (start, end) = (self.cursor.min(self.anchor), self.cursor.max(self.anchor));
                    if start == end {
                        return AddressKey::Consumed;
                    }
                    let text = self.text[start..end].to_owned();
                    if key.eq_ignore_ascii_case(&'x') {
                        self.insert("");
                    }
                    return AddressKey::Copy(text);
                }
                Key::Character('v' | 'V') => return AddressKey::Paste,
                _ => {}
            }
        }
        match key {
            Key::Enter => {
                self.focused = false;
                return AddressKey::Submit(self.text.trim().to_owned());
            }
            Key::Escape | Key::Tab => return AddressKey::Cancel,
            Key::Backspace => {
                if self.cursor == self.anchor {
                    self.anchor = self.previous_boundary();
                }
                self.insert("");
            }
            Key::Delete => {
                if self.cursor == self.anchor {
                    self.anchor = self.next_boundary();
                }
                self.insert("");
            }
            Key::Left => {
                self.cursor = if !modifiers.shift && self.cursor != self.anchor {
                    self.cursor.min(self.anchor)
                } else {
                    self.previous_boundary()
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Right => {
                self.cursor = if !modifiers.shift && self.cursor != self.anchor {
                    self.cursor.max(self.anchor)
                } else {
                    self.next_boundary()
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Home => {
                self.cursor = 0;
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::End => {
                self.cursor = self.text.len();
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Character(_) => return AddressKey::Unhandled,
            Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::F5 => {}
        }
        AddressKey::Consumed
    }

    fn previous_boundary(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |ch| self.cursor + ch.len_utf8())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focused(text: &str) -> AddressField {
        let mut field = AddressField::default();
        field.show(text);
        field.focus();
        field
    }

    #[test]
    fn enter_submits_the_trimmed_text_and_gives_up_focus() {
        let mut field = focused(" example.com ");
        assert_eq!(
            field.key(Key::Enter, Modifiers::default()),
            AddressKey::Submit("example.com".to_owned())
        );
        assert!(!field.focused());
        // oracle: Chrome keeps the typed address until the navigation it starts commits.
        assert_eq!(field.text(), " example.com ");
    }

    #[test]
    fn cut_copies_the_selection_and_removes_it() {
        let mut field = focused("héllo");
        field.set_selection(1, 3);
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert_eq!(field.key(Key::Character('x'), ctrl), AddressKey::Copy("él".to_owned()));
        // mutant: byte offsets taken as characters would split "é" here.
        assert_eq!(field.text(), "hlo");
        assert_eq!(field.selection(), (1, 1));
    }

    #[test]
    fn backspace_removes_one_character_before_the_caret() {
        let mut field = focused("aé");
        field.key(Key::End, Modifiers::default());
        field.key(Key::Backspace, Modifiers::default());
        assert_eq!(field.text(), "a");
    }

    #[test]
    fn keys_do_nothing_without_focus() {
        let mut field = AddressField::default();
        field.show("a");
        assert_eq!(field.key(Key::Backspace, Modifiers::default()), AddressKey::Unhandled);
        assert_eq!(field.text(), "a");
    }

    #[test]
    fn awaiting_an_address_clears_a_blank_page() {
        let mut field = AddressField::default();
        field.show("about:blank");
        field.await_address("about:blank");
        assert_eq!(field.text(), "");
        let mut field = AddressField::default();
        field.show("https://a.b/");
        field.await_address("about:blank");
        assert_eq!(field.text(), "https://a.b/");
        assert_eq!(field.selection(), (0, 12));
    }
}
