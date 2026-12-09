use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui_textarea::{CursorMove, DataCursor, Input, Key, TextArea, WrapMode};

use super::timeline::WrappedRows;
use crate::attachments::{Image, MAX_IMAGES, Prompt, marker};

const BACKGROUND: Color = Color::Rgb(33, 33, 35);

pub struct Composer {
    input: TextArea<'static>,
    images: Vec<Image>,
}

impl Default for Composer {
    fn default() -> Self {
        Self::from_prompt(Prompt::default())
    }
}

impl Composer {
    pub fn from_prompt(prompt: Prompt) -> Self {
        let mut input = TextArea::new(prompt.text.split('\n').map(str::to_owned).collect());
        input.set_style(Style::default().fg(Color::White).bg(BACKGROUND));
        input.set_cursor_line_style(Style::default());
        input.set_cursor_style(Style::default());
        input.set_placeholder_text("Type a message");
        input.set_placeholder_style(Style::default().fg(Color::DarkGray).bg(BACKGROUND));
        input.set_wrap_mode(WrapMode::WordOrGlyph);
        input.move_cursor(CursorMove::Bottom);
        input.move_cursor(CursorMove::End);
        Self {
            input,
            images: prompt.images,
        }
    }

    pub fn lines(&self) -> &[String] {
        self.input.lines()
    }

    pub fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    pub fn set_images(&mut self, images: Vec<Image>) {
        self.images = images;
        self.snap_cursor(true);
    }

    pub fn insert_str(&mut self, text: impl AsRef<str>) {
        self.input.insert_str(text);
        self.snap_cursor(true);
    }

    pub fn insert_newline(&mut self) {
        self.input.insert_newline();
    }

    pub fn prompt(&self) -> Prompt {
        let text = self.input.lines().join("\n");
        let mut images: Vec<_> = self
            .images
            .iter()
            .filter_map(|image| {
                text.find(&marker(image.number))
                    .map(|position| (position, image.clone()))
            })
            .collect();
        images.sort_by_key(|(position, _)| *position);
        Prompt {
            text,
            images: images.into_iter().map(|(_, image)| image).collect(),
        }
    }

    pub fn attach(&mut self, bytes: Vec<u8>) -> bool {
        // Removing a label removes its attachment when the prompt is sent.
        let text = self.input.lines().join("\n");
        self.images
            .retain(|image| text.contains(&marker(image.number)));
        if self.images.len() >= MAX_IMAGES {
            return false;
        }
        let number = (1..)
            .find(|number| !text.contains(&marker(*number)))
            .unwrap_or(1);
        self.input.insert_str(marker(number));
        self.images.push(Image { number, bytes });
        true
    }

    pub fn input(&mut self, key: impl Into<Input>) -> bool {
        let key = key.into();
        if self.delete_across_marker(&key) {
            return true;
        }

        let before = self.input.cursor();
        let modified = self.input.input(key);
        self.snap_cursor(self.input.cursor() >= before);
        modified
    }

    fn markers_on(&self, row: usize) -> impl Iterator<Item = Range<usize>> {
        let line = &self.input.lines()[row];
        self.images.iter().flat_map(move |image| {
            let label = marker(image.number);
            let spans: Vec<_> = line
                .match_indices(&label)
                .map(|(offset, _)| {
                    let start = line[..offset].chars().count();
                    start..start + label.len()
                })
                .collect();
            spans
        })
    }

    fn snap_cursor(&mut self, forward: bool) {
        let DataCursor(row, column) = self.input.cursor();
        let marker = self
            .markers_on(row)
            .find(|marker| marker.start < column && column < marker.end);
        if let Some(marker) = marker {
            let edge = if forward { marker.end } else { marker.start };
            self.input
                .move_cursor(CursorMove::Jump(row as u16, edge as u16));
        }
    }

    fn delete_across_marker(&mut self, key: &Input) -> bool {
        let backwards = match (key.key, key.ctrl, key.alt) {
            (Key::Backspace, false, _)
            | (Key::Char('h' | 'w'), true, false)
            | (Key::Char('h'), false, true) => true,
            (Key::Delete, false, _)
            | (Key::Char('d'), true, false)
            | (Key::Char('d'), false, true) => false,
            _ => return false,
        };
        if self.input.is_selecting() {
            return false;
        }

        let DataCursor(row, column) = self.input.cursor();
        let markers: Vec<_> = self.markers_on(row).collect();
        if markers.is_empty() {
            return false;
        }

        // Let the textarea determine the deletion boundary (including word shortcuts).
        // A deletion that joins two lines can't split a marker.
        let line = &self.input.lines()[row];
        let mut probe = TextArea::from([line.as_str()]);
        probe.move_cursor(CursorMove::Jump(0, column as u16));
        if !probe.input(key.clone()) {
            return false;
        }

        let removed = line.chars().count() - probe.lines()[0].chars().count();
        let (mut start, mut end) = if backwards {
            (column - removed, column)
        } else {
            (column, column + removed)
        };
        let original = (start, end);
        for marker in markers {
            if start < marker.end && marker.start < end {
                start = start.min(marker.start);
                end = end.max(marker.end);
            }
        }
        if (start, end) == original {
            return false;
        }

        // Commit the expanded range as one edit so undo restores the whole label.
        self.input
            .move_cursor(CursorMove::Jump(row as u16, start as u16));
        self.input.delete_str(end - start)
    }

    pub fn vertical(&mut self, up: bool) -> bool {
        let before = self.input.cursor();
        self.input
            .move_cursor(if up { CursorMove::Up } else { CursorMove::Down });
        let moved = self.input.cursor() != before;
        self.snap_cursor(!up);
        moved
    }

    pub fn height(&self, width: u16) -> u16 {
        self.input
            .lines()
            .iter()
            .flat_map(|line| WrappedRows::new(line, width.into()))
            .take(6)
            .count()
            .max(1) as u16
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, focused: bool) {
        if area.is_empty() {
            return;
        }
        frame
            .buffer_mut()
            .set_style(area, Style::default().bg(BACKGROUND));
        frame.render_widget(&self.input, area);

        if focused {
            let cursor = self.input.screen_cursor();
            let (top, left) = self.input.scroll_offset();
            let row = cursor.row.saturating_sub(usize::from(top));
            let column = cursor.col.saturating_sub(usize::from(left));
            let x = area.x + column.min(usize::from(area.width - 1)) as u16;
            let y = area.y + row.min(usize::from(area.height - 1)) as u16;
            frame.set_cursor_position((x, y));
        }
    }
}
