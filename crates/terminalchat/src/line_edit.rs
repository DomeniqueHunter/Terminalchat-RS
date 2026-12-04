//! A one-line text field with a cursor, for the forms (login, connections).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::rows::char_width;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineEdit {
    text: String,
    /// Position in characters.
    cursor: usize,
}

impl LineEdit {
    /// A field with the cursor at the end.
    pub fn new(text: &str) -> LineEdit {
        LineEdit { text: text.to_string(), cursor: text.chars().count() }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    fn byte_index(&self, position: usize) -> usize {
        self.text.char_indices().nth(position).map_or(self.text.len(), |(index, _)| index)
    }

    pub fn insert_str(&mut self, text: &str) {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        let index = self.byte_index(self.cursor);
        self.text.insert_str(index, &text);
        self.cursor += text.chars().count();
    }

    /// Handles the editing keys; false for a key that is not meant for the field.
    pub fn on_key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let count = self.text.chars().count();
        match key.code {
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(count),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = count,
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = count,
            KeyCode::Char('u') if ctrl => self.clear(),
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    let index = self.byte_index(self.cursor);
                    self.text.remove(index);
                }
            }
            KeyCode::Delete => {
                if self.cursor < count {
                    let index = self.byte_index(self.cursor);
                    self.text.remove(index);
                }
            }
            KeyCode::Char(c) if !ctrl => {
                let index = self.byte_index(self.cursor);
                self.text.insert(index, c);
                self.cursor += 1;
            }
            _ => return false,
        }
        true
    }

    /// The part of the text that fits into `width` columns and keeps the cursor visible, with the
    /// column of the cursor in it. `mask` replaces every character (passwords).
    pub fn view(&self, width: usize, mask: Option<char>) -> (String, usize) {
        let chars: Vec<char> = self.text.chars().map(|c| mask.unwrap_or(c)).collect();
        let width = width.max(1);
        let mut start = 0;
        let used = |from: usize, to: usize| chars[from..to].iter().map(|c| char_width(*c)).sum::<usize>();
        // room for the cursor itself behind the last character
        while start < self.cursor && used(start, self.cursor) + 1 > width {
            start += 1;
        }
        let mut shown = String::new();
        let mut columns = 0;
        for c in &chars[start..] {
            let w = char_width(*c);
            if columns + w > width {
                break;
            }
            shown.push(*c);
            columns += w;
        }
        (shown, used(start, self.cursor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(field: &mut LineEdit, code: KeyCode) {
        field.on_key(&KeyEvent::from(code));
    }

    #[test]
    fn the_cursor_moves_and_edits_in_the_middle() {
        let mut field = LineEdit::new("http://localhst");
        press(&mut field, KeyCode::Left);
        press(&mut field, KeyCode::Left);
        press(&mut field, KeyCode::Char('o'));
        assert_eq!(field.text(), "http://localhost");
        press(&mut field, KeyCode::Home);
        press(&mut field, KeyCode::Delete);
        press(&mut field, KeyCode::Char('H'));
        assert_eq!((field.text(), field.cursor), ("Http://localhost", 1));
        press(&mut field, KeyCode::End);
        press(&mut field, KeyCode::Backspace);
        assert_eq!(field.text(), "Http://localhos");
        assert!(!field.on_key(&KeyEvent::from(KeyCode::Enter)));
        field.insert_str("t/\n");
        assert_eq!(field.text(), "Http://localhost/");
    }

    #[test]
    fn the_view_follows_the_cursor() {
        let mut field = LineEdit::new("abcdefghij");
        assert_eq!(field.view(5, None), ("ghij".to_string(), 4));
        press(&mut field, KeyCode::Home);
        assert_eq!(field.view(5, None), ("abcde".to_string(), 0));
        assert_eq!(field.view(5, Some('*')), ("*****".to_string(), 0));
    }
}
