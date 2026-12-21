use crossterm::event::{Event, KeyCode, KeyEventKind};
use musicdl_core::{
    error::{Error, Result},
    prompts::Choice,
};
use std::collections::HashSet;
use tui_input::{Input, backend::crossterm::EventHandler};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Select,
    Multiselect,
    Confirm,
    Text,
}
#[derive(Debug, PartialEq, Eq)]
pub enum PromptReply {
    Text(String),
    Values(Vec<String>),
    Confirm(bool),
}

pub struct Modal {
    pub kind: PromptKind,
    pub message: String,
    pub options: Vec<Choice>,
    pub cursor: usize,
    pub selected: HashSet<String>,
    pub input: Input,
}

impl Modal {
    pub fn new(
        kind: PromptKind,
        message: String,
        options: Vec<Choice>,
        initial: String,
        selected: Vec<String>,
    ) -> Self {
        let cursor = options.iter().position(|o| o.value == initial).unwrap_or(0);
        Self {
            kind,
            message,
            options,
            cursor,
            selected: selected.into_iter().collect(),
            input: Input::new(initial),
        }
    }
    pub fn handle(&mut self, event: &Event) -> Option<Result<PromptReply>> {
        if let Event::Paste(text) = event {
            if self.kind == PromptKind::Text {
                insert_paste(&mut self.input, text);
            }
            return None;
        }
        let Event::Key(key) = event else {
            return None;
        };
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.code == KeyCode::Esc {
            return Some(Err(Error::cancelled()));
        }
        if key.code == KeyCode::Enter {
            return Some(Ok(match self.kind {
                PromptKind::Text => PromptReply::Text(self.input.value().into()),
                PromptKind::Multiselect => PromptReply::Values(
                    self.options
                        .iter()
                        .filter(|o| self.selected.contains(&o.value))
                        .map(|o| o.value.clone())
                        .collect(),
                ),
                PromptKind::Confirm => PromptReply::Confirm(
                    self.options
                        .get(self.cursor)
                        .is_some_and(|o| o.value == "yes"),
                ),
                PromptKind::Select => PromptReply::Text(
                    self.options
                        .get(self.cursor)
                        .map(|o| o.value.clone())
                        .unwrap_or_default(),
                ),
            }));
        }
        if self.kind == PromptKind::Text {
            self.input.handle_event(event);
            return None;
        }
        match key.code {
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(self.options.len().saturating_sub(1))
            }
            KeyCode::Char(' ') if self.kind == PromptKind::Multiselect => {
                if let Some(option) = self.options.get(self.cursor)
                    && !self.selected.remove(&option.value)
                {
                    self.selected.insert(option.value.clone());
                }
            }
            KeyCode::Char('a') if self.kind == PromptKind::Multiselect => {
                if self.selected.len() == self.options.len() {
                    self.selected.clear();
                } else {
                    self.selected = self.options.iter().map(|o| o.value.clone()).collect();
                }
            }
            _ => {}
        }
        None
    }
}

pub fn insert_paste(input: &mut Input, text: &str) {
    let existing = input.value();
    let mut cursor = input.cursor();
    let offset = existing
        .char_indices()
        .nth(cursor)
        .map_or(existing.len(), |(offset, _)| offset);
    let mut value = String::with_capacity(existing.len() + text.len());
    value.push_str(&existing[..offset]);
    let mut newline = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            if !newline {
                value.push(' ');
                cursor += 1;
            }
            newline = true;
        } else {
            value.push(ch);
            cursor += 1;
            newline = false;
        }
    }
    value.push_str(&existing[offset..]);
    *input = std::mem::take(input).with_value(value).with_cursor(cursor);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_inserts_at_the_unicode_cursor_and_advances_it() {
        let mut input = Input::new("Été/Songs".into()).with_cursor(4);
        insert_paste(&mut input, "新曲\r\nLive/");
        assert_eq!(input.value(), "Été/新曲 Live/Songs");
        assert_eq!(input.cursor(), 12);
    }
}
