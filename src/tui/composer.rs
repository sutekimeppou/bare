use super::timeline::{WrappedRows, grapheme_width, word_at};
use super::{Buffer, Color, KeyCode, KeyEvent, KeyModifiers, Position, Rect, Style, cell};
use crate::chat::{Image, Prompt, marker};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation as _;
const MAX_ROWS: u16 = 6;
const BACKGROUND: Color = Color::Rgb(33, 33, 35);

pub(super) fn trim_blank_lines(mut text: &str) -> &str {
    while let Some((line, rest)) = text.split_once('\n')
        && line.trim().is_empty()
    {
        text = rest;
    }
    while let Some((rest, line)) = text.rsplit_once('\n')
        && line.trim().is_empty()
    {
        text = rest;
    }
    if text.trim().is_empty() { "" } else { text }
}

struct MouseSelection {
    anchor: Range<usize>,
    pointer: Option<Position>,
    edge: Option<i16>,
    words: bool,
}

// All positions, including the layout and the selection, are UTF-8 byte offsets.
#[derive(Default)]
pub struct Composer {
    text: String,
    cursor: usize,
    anchor: Option<usize>,
    images: Vec<Image>,
    area: Rect,
    rows: Vec<Range<usize>>,
    top: usize,
    layout_cursor: usize,
    mouse: Option<MouseSelection>,
}

impl Composer {
    pub fn from_text(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
            ..Self::default()
        }
    }

    pub fn from_prompt(prompt: Prompt) -> Self {
        Self {
            images: prompt.images,
            ..Self::from_text(prompt.text)
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set_images(&mut self, images: Vec<Image>) {
        self.images = images;
        self.cursor = self.snap(self.cursor, true);
    }

    fn markers(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.images.iter().flat_map(|image| {
            let label = marker(image.number);
            self.text
                .match_indices(&label)
                .map(|(i, s)| i..i + s.len())
                .collect::<Vec<_>>()
        })
    }

    fn snap(&self, at: usize, forward: bool) -> usize {
        self.markers()
            .find(|m| m.start < at && at < m.end)
            .map_or(at, |m| if forward { m.end } else { m.start })
    }

    fn selection(&self) -> Range<usize> {
        let a = self.anchor.unwrap_or(self.cursor);
        a.min(self.cursor)..a.max(self.cursor)
    }

    pub fn cancel_selection(&mut self) -> bool {
        self.anchor.take().is_some()
    }

    pub fn copy_selection(&mut self, cut: bool) -> Option<String> {
        let range = self.selection();
        if range.is_empty() {
            return None;
        }
        let text = self.text[range.clone()].to_owned();
        if cut {
            self.replace(range, "");
        } else {
            self.cancel_selection();
        }
        Some(text)
    }

    fn replace(&mut self, range: Range<usize>, text: &str) {
        let cursor = range.start + text.len();
        self.text.replace_range(range, text);
        self.cursor = self.snap(cursor, true);
        self.anchor = None;
        self.rows.clear();
    }

    pub fn insert_str(&mut self, text: impl AsRef<str>) {
        self.replace(self.selection(), text.as_ref());
    }

    pub fn insert_newline(&mut self) {
        self.insert_str("\n");
    }

    pub fn paste(&mut self, text: &str) {
        let prefix = &self.text[..self.selection().start];
        if prefix
            .rsplit('\n')
            .next()
            .is_some_and(|line| line.starts_with("> "))
            && text.contains('\n')
        {
            let body = trim_blank_lines(text);
            if !body.is_empty() {
                self.insert_str(format!("{}\n\n", body.replace('\n', "\n> ")));
            }
        } else {
            self.insert_str(text);
        }
    }

    pub fn prompt(&self) -> Prompt {
        let text = trim_blank_lines(&self.text).to_owned();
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

    pub fn attach(&mut self, bytes: Vec<u8>) {
        // Removing a label removes its attachment when the prompt is sent.
        let text = &self.text;
        self.images
            .retain(|image| text.contains(&marker(image.number)));
        let number = (1..=text.len() + 1)
            .find(|number| !text.contains(&marker(*number)))
            .unwrap_or(1);
        self.insert_str(marker(number));
        self.images.push(Image { number, bytes });
    }

    fn select(&mut self, anchor: usize, cursor: usize) {
        self.anchor = (anchor != cursor).then_some(anchor);
        self.cursor = cursor;
    }

    fn hit(&self, point: Position, words: bool, edge: Option<i16>) -> Range<usize> {
        let y = match edge {
            Some(-1) => 0,
            Some(_) => self.area.height.saturating_sub(1),
            None => point.y.saturating_sub(self.area.y),
        };
        let row = (self.top + usize::from(y)).min(self.rows.len() - 1);
        let col = usize::from(point.x.saturating_sub(self.area.x));
        let at = self.byte_at(row, col);
        if at == self.rows[row].end {
            return at..at;
        }
        if let Some(marker) = self.markers().find(|m| m.contains(&at)) {
            return marker;
        }
        if words {
            return word_at(&self.text, at);
        }
        at..self.next(at)
    }

    pub fn press(&mut self, pointer: Position, words: bool) {
        self.cancel_selection();
        if !self.area.contains(pointer) || self.rows.is_empty() {
            self.resume_keyboard();
            return;
        }
        let anchor = self.hit(pointer, words, None);
        self.select(anchor.start, if words { anchor.end } else { anchor.start });
        self.mouse = Some(MouseSelection {
            anchor,
            pointer: Some(pointer),
            edge: None,
            words,
        });
    }

    pub fn drag_to(&mut self, pointer: Position) {
        if let Some(mouse) = &mut self.mouse
            && let Some(point) = &mut mouse.pointer
            && *point != pointer
        {
            mouse.edge = if pointer.y < self.area.top()
                || (pointer.y == self.area.top() && pointer.y < point.y)
            {
                Some(-1)
            } else if pointer.y >= self.area.bottom()
                || (pointer.y == self.area.bottom().saturating_sub(1) && pointer.y > point.y)
            {
                Some(1)
            } else {
                None
            };
            *point = pointer;
            self.extend_drag();
        }
    }

    pub fn resume_keyboard(&mut self) {
        self.mouse = None;
    }

    pub fn release(&mut self, pointer: Position) -> Option<String> {
        self.drag_to(pointer);
        let mouse = self.mouse.as_mut()?;
        mouse.pointer.take()?;
        mouse.edge = None;
        let range = self.selection();
        if range.is_empty() {
            return None;
        }
        Some(self.text[range].to_owned())
    }

    pub fn drag_scroll_step(&self) -> Option<i16> {
        let edge = self.mouse.as_ref()?.edge?;
        ((edge < 0 && self.top > 0)
            || (edge > 0 && self.top + usize::from(self.area.height) < self.rows.len()))
        .then_some(edge)
    }

    pub fn scroll_drag(&mut self, direction: i16) {
        self.top = self.top.saturating_add_signed(direction.into());
        self.extend_drag();
    }

    fn extend_drag(&mut self) {
        let Some(MouseSelection {
            pointer: Some(point),
            anchor,
            words,
            edge,
            ..
        }) = &self.mouse
        else {
            return;
        };
        let target = self.hit(*point, *words, *edge);
        if target.start < anchor.start {
            self.select(anchor.end, target.start);
        } else {
            self.select(anchor.start, target.end);
        }
    }

    fn next(&self, at: usize) -> usize {
        at + self.text[at..].graphemes(true).next().map_or(0, str::len)
    }

    fn previous(&self, at: usize) -> usize {
        self.text[..at]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn word_back(&self) -> usize {
        self.text[..self.cursor]
            .split_word_bound_indices()
            .rev()
            .find(|(_, w)| !w.trim().is_empty())
            .map_or(0, |(i, _)| i)
    }

    fn word_forward(&self) -> usize {
        self.text[self.cursor..]
            .split_word_bound_indices()
            .skip(1)
            .find(|(_, w)| !w.trim().is_empty())
            .map_or(self.text.len(), |(i, _)| self.cursor + i)
    }

    fn head(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    pub fn input(&mut self, key: KeyEvent) -> bool {
        use KeyCode::{Backspace, Char, Delete, End, Home, Left, Right, Tab};
        let modified = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let selection = self.selection();
        let code = if key.code == Char('w') && key.modifiers == KeyModifiers::CONTROL {
            Backspace
        } else {
            key.code
        };
        let dest = match code {
            Char(c) if !modified => {
                self.insert_str(c.to_string());
                return true;
            }
            Tab if !modified => {
                let x = self.text[self.head()..self.cursor]
                    .graphemes(true)
                    .map(grapheme_width)
                    .sum::<usize>();
                self.insert_str(" ".repeat(4 - x % 4));
                return true;
            }
            Left if modified => self.word_back(),
            Right if modified => self.word_forward(),
            Delete if modified && self.cursor != self.end() => {
                let end = self.end();
                self.text[self.cursor..end]
                    .split_word_bound_indices()
                    .find(|(_, word)| !word.trim().is_empty())
                    .map_or(end, |(i, word)| self.cursor + i + word.len())
            }
            Left if !selection.is_empty() && !shift => selection.start,
            Right if !selection.is_empty() && !shift => selection.end,
            Home => self.head(),
            End => self.end(),
            Backspace if modified && self.cursor != self.head() => {
                self.word_back().max(self.head())
            }
            Left | Backspace => self.previous(self.cursor),
            Right | Delete => self.next(self.cursor),
            _ => return false,
        };
        let dest = self.snap(dest, dest >= self.cursor);
        if matches!(code, Backspace | Delete) {
            let range = if selection.is_empty() {
                dest.min(self.cursor)..dest.max(self.cursor)
            } else {
                selection
            };
            if range.is_empty() {
                return false;
            }
            self.replace(range, "");
            return true;
        }
        if shift {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = dest;
        false
    }

    // An exactly full logical line needs a place for its end caret. Keep the
    // same row map throughout a drag, even if the cursor changes lines.
    fn layout(&mut self, width: u16) {
        if !self.rows.is_empty() && width == self.area.width && self.cursor == self.layout_cursor {
            return;
        }
        self.layout_cursor = self.cursor;
        self.rows.clear();
        let mut base = 0;
        for line in self.text.split('\n') {
            for (row, columns) in WrappedRows::new(line, usize::from(width)) {
                let end = base + row.end;
                self.rows.push(base + row.start..end);
                if row.end == line.len() && columns >= usize::from(width) && self.cursor == end {
                    self.rows.push(end..end);
                }
            }
            base += line.len() + 1;
        }
    }

    fn caret(&self) -> (usize, usize) {
        let row = self
            .rows
            .partition_point(|r| r.start <= self.cursor)
            .saturating_sub(1);
        let col = self.text[self.rows[row].start..self.cursor]
            .graphemes(true)
            .map(grapheme_width)
            .sum();
        (row, col)
    }

    fn byte_at(&self, row: usize, col: usize) -> usize {
        let range = &self.rows[row];
        let mut x = 0;
        for (i, g) in self.text[range.clone()].grapheme_indices(true) {
            x += grapheme_width(g);
            if x > col {
                return range.start + i;
            }
        }
        range.end
    }

    pub fn vertical(&mut self, up: bool) -> bool {
        let selected = self.cancel_selection();
        self.layout(self.area.width.max(1));
        let (row, col) = self.caret();
        let Some(target) = row
            .checked_add_signed(if up { -1 } else { 1 })
            .filter(|&i| i < self.rows.len())
        else {
            return selected;
        };
        let mut at = self.byte_at(target, col);
        if self.rows.get(target + 1).is_some_and(|r| r.start == at) {
            at = self.previous(at);
        }
        self.cursor = self.snap(at, !up);
        true
    }

    pub fn height(&mut self, width: u16) -> u16 {
        if self.mouse.is_none() || width != self.area.width || self.rows.is_empty() {
            self.layout(width.max(1));
        }
        cell(self.rows.len()).min(MAX_ROWS)
    }

    pub fn draw(&mut self, buffer: &mut Buffer, area: Rect, focused: bool) -> Option<Position> {
        self.area = area;
        if area.is_empty() {
            return None;
        }
        let (row, col) = self.caret();
        let height = usize::from(area.height);
        if self.mouse.is_none() {
            let margin = usize::from(height >= 3);
            self.top = self.top.clamp(
                (row + margin + 1).saturating_sub(height),
                row.saturating_sub(margin),
            );
        }
        self.top = self.top.min(self.rows.len().saturating_sub(height));
        let style = Style::default().bg(BACKGROUND).fg(Color::White);
        buffer.set_style(area, style);
        if self.text.is_empty() {
            buffer.set_stringn(
                area.x,
                area.y,
                "Type a message",
                usize::from(area.width),
                style.fg(Color::DarkGray),
            );
        }
        let selection = self.selection();
        let markers: Vec<_> = self.markers().collect();
        for (y, range) in (area.y..area.bottom()).zip(&self.rows[self.top..]) {
            let mut x = area.x;
            for (i, g) in self.text[range.clone()].grapheme_indices(true) {
                let byte = range.start + i;
                let color = if selection.contains(&byte) {
                    style.fg(Color::Black).bg(Color::Cyan)
                } else if markers.iter().any(|m| m.contains(&byte)) {
                    style.fg(Color::Green)
                } else {
                    style
                };
                let glyph = if g == "\t" { "    " } else { g };
                x = buffer
                    .set_stringn(x, y, glyph, usize::from(area.right() - x), color)
                    .0;
            }
        }
        focused.then(|| {
            Position::new(
                area.x + cell(col).min(area.width - 1),
                area.y + cell(row.saturating_sub(self.top)).min(area.height - 1),
            )
        })
    }
}
