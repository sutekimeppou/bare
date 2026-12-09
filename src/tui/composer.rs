use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

use super::timeline::WrappedRows;
use crate::attachments::{Image, MAX_IMAGES, Prompt, marker};

const BACKGROUND: Color = Color::Rgb(33, 33, 35);

pub struct Composer {
    pub input: TextArea<'static>,
    pub images: Vec<Image>,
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

    pub fn vertical(&mut self, up: bool) -> bool {
        let before = self.input.cursor();
        self.input
            .move_cursor(if up { CursorMove::Up } else { CursorMove::Down });
        self.input.cursor() != before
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
