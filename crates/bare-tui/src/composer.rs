use std::ops::Range;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::widgets::{Clear, Widget};
use ratatui_textarea::{CursorMove, DataCursor, Input, Key, TextArea, WrapMode};

use bare_proto::{Image, Prompt, SavedImage, marker};
use unicode_segmentation::UnicodeSegmentation as _;

use super::timeline::word_at;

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

// A click must not move the text out from under a drag or second click.
// Keep the viewport and any blank caret row stable until keyboard input.
struct MouseSelection {
    gap: Option<usize>,
    anchor: Range<DataCursor>,
    pointer: Option<Position>,
    edge: Option<i16>,
    words: bool,
}

pub struct Composer {
    area: Rect,
    mouse: Option<MouseSelection>,
    input: TextArea<'static>,
    wrap_width: u16,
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
        input.set_selection_style(Style::default().fg(Color::Black).bg(Color::Cyan));
        input.set_cursor_line_style(Style::default());
        input.set_cursor_style(Style::default());
        input.set_placeholder_text("Type a message");
        input.set_placeholder_style(Style::default().fg(Color::DarkGray).bg(BACKGROUND));
        input.set_wrap_mode(WrapMode::WordOrGlyph);
        input.move_cursor(CursorMove::Bottom);
        input.move_cursor(CursorMove::End);
        Self {
            area: Rect::default(),
            mouse: None,
            input,
            wrap_width: 0,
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

    // Reserve markers for editing while submission is disabled and the agent
    // loads the image bytes. Empty images never leave the preview.
    pub fn rewind_preview(text: &str, images: &[SavedImage]) -> Self {
        Self::from_prompt(Prompt {
            text: text.to_owned(),
            images: images
                .iter()
                .map(|image| Image {
                    number: image.number,
                    bytes: Vec::new(),
                })
                .collect(),
        })
    }

    pub fn unchanged_preview(&self, text: &str) -> bool {
        self.images.iter().all(|image| image.bytes.is_empty())
            && self.lines().iter().map(String::as_str).eq(text.split('\n'))
    }

    // Only preview markers have empty bytes. A pasted image may have reused
    // the number of a marker removed while the rewind was pending.
    pub fn resolve_images(&mut self, mut loaded: Vec<Image>) {
        self.images.retain_mut(|image| {
            if !image.bytes.is_empty() {
                return true;
            }
            let Some(index) = loaded.iter().position(|item| item.number == image.number) else {
                return false;
            };
            *image = loaded.swap_remove(index);
            true
        });
    }

    pub fn insert_str(&mut self, text: impl AsRef<str>) {
        self.input.insert_str(text);
        self.snap_cursor(true);
    }

    pub fn paste(&mut self, text: &str) {
        let DataCursor(row, column) = self.input.cursor();
        let (row, column) = self
            .input
            .selection_range()
            .map_or((row, column), |(start, _)| start);
        if column >= 2 && self.lines()[row].starts_with("> ") && text.contains('\n') {
            let body = trim_blank_lines(text);
            if body.is_empty() {
                return;
            }
            let mut quoted = body.replace('\n', "\n> ");
            quoted.push_str("\n\n");
            self.insert_str(quoted);
        } else {
            self.insert_str(text);
        }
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

    pub fn attach(&mut self, bytes: Vec<u8>) {
        // Removing a label removes its attachment when the prompt is sent.
        let text = self.input.lines().join("\n");
        self.images
            .retain(|image| text.contains(&marker(image.number)));
        let number = (1..=text.len() + 1)
            .find(|number| !text.contains(&marker(*number)))
            .unwrap_or(1);
        self.input.insert_str(marker(number));
        self.images.push(Image { number, bytes });
    }

    pub fn cancel_selection(&mut self) -> bool {
        let selected = self.input.is_selecting();
        self.input.cancel_selection();
        selected
    }

    pub fn copy_selection(&mut self, cut: bool) -> Option<String> {
        let (start, end) = self.input.selection_range()?;
        if start == end {
            return None;
        }
        if cut {
            self.input.cut();
        } else {
            self.input.copy();
        }
        Some(self.input.yank_text())
    }

    fn jump(&mut self, at: DataCursor) {
        self.input
            .move_cursor(CursorMove::Jump(super::cell(at.0), super::cell(at.1)));
    }

    fn select(&mut self, anchor: DataCursor, cursor: DataCursor) {
        self.input.cancel_selection();
        self.jump(anchor);
        if anchor != cursor {
            self.input.start_selection();
            self.jump(cursor);
        }
    }

    fn hit(&self, point: Position, words: bool, edge: Option<i16>) -> Range<DataCursor> {
        let (top, left) = self.input.scroll_offset();
        let top = usize::from(top);
        let col = usize::from(left) + usize::from(point.x.saturating_sub(self.area.x));
        let mut row = top + usize::from(point.y.saturating_sub(self.area.top()));
        // An edge drag targets the first or last text row, never the blank
        // caret row that draw inserts after an exactly full line.
        if let Some(edge) = edge {
            row = if edge < 0 {
                top
            } else {
                top + self.visible_text_rows() - 1
            };
        } else if let Some(gap) = self.caret_gap(self.area.width) {
            if row == gap {
                let cursor = self.input.screen_to_data(gap - 1, usize::MAX);
                return cursor..cursor;
            }
            if row > gap {
                row -= 1;
            }
        }
        let start @ DataCursor(line, column) = self.input.screen_to_data(row, col);
        let end = self.input.screen_to_data(row, usize::MAX);
        if start == end {
            return start..start;
        }
        let text = &self.lines()[line];
        // Resolve the grapheme before testing marker boundaries: the wrap map
        // can point at a combining mark on the preceding cell.
        let (byte, len, column) = if text.is_ascii() {
            (column, 1, column)
        } else {
            let offset = text.char_indices().nth(column).expect("text cell").0;
            let Some((byte, grapheme)) = text.grapheme_indices(true).find(|(i, _)| *i >= offset)
            else {
                return end..end;
            };
            (byte, grapheme.len(), text[..byte].chars().count())
        };
        if let Some(label) = self.markers_on(line).find(|range| range.contains(&column)) {
            return DataCursor(line, label.start)..DataCursor(line, label.end);
        }
        if !words {
            let count = text[byte..byte + len].chars().count();
            return DataCursor(line, column)..DataCursor(line, column + count);
        }
        let range = word_at(text, byte);
        let first = text[..range.start].chars().count();
        let last = first + text[range].chars().count();
        DataCursor(line, first)..DataCursor(line, last)
    }

    pub fn press(&mut self, pointer: Position, words: bool) {
        self.cancel_selection();
        if !self.area.contains(pointer) {
            self.resume_keyboard();
            return;
        }
        let gap = self.caret_gap(self.area.width);
        let anchor = self.hit(pointer, words, None);
        if words {
            self.select(anchor.start, anchor.end);
        } else {
            self.jump(anchor.start);
        }
        self.mouse = Some(MouseSelection {
            gap,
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
        let (start, end) = self.input.selection_range()?;
        let cursor = self.input.cursor();
        let anchor = if start == (cursor.0, cursor.1) {
            end
        } else {
            start
        };
        // TextArea::copy clears the selection. Keep it highlighted for editing.
        let text = self.copy_selection(false)?;
        self.select(DataCursor(anchor.0, anchor.1), cursor);
        Some(text)
    }

    fn visible_text_rows(&self) -> usize {
        let gap = self.caret_gap(self.area.width).is_some();
        usize::from(self.area.height.saturating_sub(u16::from(gap))).max(1)
    }

    pub fn drag_scroll_step(&self) -> Option<i16> {
        let mouse = self.mouse.as_ref()?;
        let direction = mouse.edge?;
        let top = usize::from(self.input.scroll_offset().0);
        if direction < 0 {
            return (top > 0).then_some(direction);
        }
        // screen_to_data clamps rows past the end to the last wrapped row.
        let next = top + self.visible_text_rows();
        (self.input.screen_to_data(next, 0) != self.input.screen_to_data(next - 1, 0))
            .then_some(direction)
    }

    pub fn scroll_drag(&mut self, direction: i16) {
        self.input.scroll((direction, 0));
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

    pub fn input(&mut self, key: impl Into<Input>) -> bool {
        let key = key.into();
        if matches!(key.key, Key::Left | Key::Right)
            && !key.shift
            && !key.ctrl
            && !key.alt
            && let Some((start, end)) = self.input.selection_range().filter(|(a, b)| a != b)
        {
            let (row, col) = if key.key == Key::Left { start } else { end };
            self.cancel_selection();
            self.jump(DataCursor(row, col));
            return false;
        }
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
                .move_cursor(CursorMove::Jump(super::cell(row), super::cell(edge)));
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
        probe.move_cursor(CursorMove::Jump(0, super::cell(column)));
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
            .move_cursor(CursorMove::Jump(super::cell(row), super::cell(start)));
        self.input.delete_str(end - start)
    }

    pub fn vertical(&mut self, up: bool) -> bool {
        let selected = self.cancel_selection();
        let before = self.input.cursor();
        self.input
            .move_cursor(if up { CursorMove::Up } else { CursorMove::Down });
        let moved = self.input.cursor() != before;
        self.snap_cursor(!up);
        selected || moved
    }

    pub fn height(&mut self, width: u16) -> u16 {
        if width == 0 {
            return 1;
        }
        if width != self.wrap_width {
            // The textarea computes its wrap map on render. Prime it at the new
            // width without painting so layout and drawing use the same rows.
            let area = Rect::new(0, 0, width, MAX_ROWS);
            (&self.input).render(area, &mut Buffer::empty(Rect::default()));
            self.wrap_width = width;
        }

        let mut rows = 1;
        let mut start = self.input.screen_to_data(0, 0);
        for row in 1..MAX_ROWS {
            let next = self.input.screen_to_data(row.into(), 0);
            if next == start {
                // screen_to_data clamps rows beyond the end to the last row.
                break;
            }
            rows += 1;
            start = next;
        }
        (rows + u16::from(self.caret_gap(width).is_some())).min(MAX_ROWS)
    }

    fn caret_gap(&self, width: u16) -> Option<usize> {
        if let Some(mouse) = &self.mouse {
            let top = usize::from(self.input.scroll_offset().0);
            return mouse
                .gap
                .filter(|&gap| gap > top && gap < top + usize::from(self.area.height));
        }
        let cursor = self.input.screen_cursor();
        (cursor.col >= usize::from(width)).then_some(cursor.row + 1)
    }

    fn color_markers(&self, buffer: &mut Buffer, area: Rect) {
        if self.images.is_empty() {
            return;
        }
        let (top, left) = self.input.scroll_offset();
        for y in area.y..area.bottom() {
            let row = usize::from(top) + usize::from(y - area.y);
            let DataCursor(line, _) = self.input.screen_to_data(row, 0);
            let markers: Vec<_> = self.markers_on(line).collect();
            if markers.is_empty() {
                continue;
            }
            for x in area.x..area.right() {
                let col = usize::from(left) + usize::from(x - area.x);
                let DataCursor(_, column) = self.input.screen_to_data(row, col);
                if buffer[(x, y)].bg != Color::Cyan
                    && markers.iter().any(|range| range.contains(&column))
                {
                    buffer[(x, y)].set_fg(Color::Green);
                }
            }
        }
    }

    fn keep_cursor_context(&mut self, height: u16) -> bool {
        if height < 3 {
            return false;
        }
        let top = usize::from(self.input.scroll_offset().0);
        let row = self.input.screen_cursor().row;
        let delta = if row == top && top > 0 {
            -1
        } else if row == top + usize::from(height - 1)
            && self.input.screen_to_data(row, 0) != self.input.screen_to_data(row + 1, 0)
        {
            1
        } else {
            return false;
        };
        // Scrolling clamps the caret to the viewport, including at full-width line ends.
        let cursor = self.input.cursor();
        self.input.scroll((delta, 0));
        if self.input.cursor() != cursor {
            self.input.move_cursor(CursorMove::Jump(
                super::cell(cursor.0),
                super::cell(cursor.1),
            ));
        }
        true
    }

    pub fn selection_state(&self) -> impl PartialEq + use<> {
        (self.input.cursor(), self.input.selection_range())
    }

    pub fn area(&self) -> Rect {
        self.area
    }

    pub fn draw(&mut self, buffer: &mut Buffer, area: Rect, focused: bool) -> Option<Position> {
        self.area = area;
        if area.is_empty() {
            return None;
        }
        let background = Style::default().bg(BACKGROUND);
        buffer.set_style(area, background);

        let gap = self.caret_gap(area.width).filter(|_| area.height > 1);
        let text_area = Rect {
            height: area.height - u16::from(gap.is_some()),
            ..area
        };
        if !text_area.is_empty() {
            // TextArea paints its cursor over the first selected character
            // when dragging backwards. The terminal already draws our caret.
            let cursor = self.input.cursor();
            let selected = self.input.selection_range().is_some_and(|(start, end)| {
                start != end
                    && (start == (cursor.0, cursor.1)
                        || self.input.screen_cursor().col >= usize::from(area.width))
            });
            let style = if selected {
                self.input.selection_style()
            } else {
                Style::default()
            };
            self.input.set_cursor_style(style);
            (&self.input).render(text_area, buffer);
            if self.mouse.is_none() && self.keep_cursor_context(text_area.height) {
                Clear.render(text_area, buffer);
                buffer.set_style(text_area, background);
                (&self.input).render(text_area, buffer);
            }
            self.color_markers(buffer, text_area);
        }

        let cursor = self.input.screen_cursor();
        let (top, _) = self.input.scroll_offset();
        let mut row = cursor.row.saturating_sub(usize::from(top));
        let mut column = cursor.col;
        if let Some(gap) = gap
            && text_area.height > 0
        {
            let gap = gap.saturating_sub(usize::from(top));
            if row >= gap {
                row += 1;
            } else if row + 1 == gap && column >= usize::from(area.width) {
                row += 1;
                column = 0;
            }
            // Open a blank row immediately after the caret's text row, even if
            // there are more logical lines below it. Only the display changes.
            for y in (area.y.saturating_add(super::cell(gap))..area.bottom() - 1).rev() {
                let from = buffer.index_of(area.x, y);
                let to = buffer.index_of(area.x, y + 1);
                for offset in 0..usize::from(area.width) {
                    buffer.content.swap(from + offset, to + offset);
                }
            }
        }

        focused.then(|| {
            let x = area.x + super::cell(column).min(area.width - 1);
            let y = area.y + super::cell(row.min(usize::from(area.height - 1)));
            (x, y).into()
        })
    }
}
