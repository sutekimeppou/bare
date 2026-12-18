use std::ops::Range;
use std::rc::Rc;
use std::sync::LazyLock;

use linkify::{LinkFinder, LinkKind};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::screen::Links;

#[derive(Clone)]
pub struct Run {
    pub text: String,
    pub style: Style,
    pub link: Option<Link>,
}

#[derive(Clone)]
pub enum Link {
    Terminal(Rc<str>),
    File(Rc<str>),
}

impl Link {
    pub fn parse(target: &str) -> Option<Self> {
        if target.is_empty() || target.chars().any(char::is_control) {
            return None;
        }
        match url::Url::parse(target) {
            Ok(url) if matches!(url.scheme(), "http" | "https" | "mailto") => {
                Some(Self::Terminal(Rc::from(url.as_str())))
            }
            Ok(url) if url.scheme() == "file" => Some(Self::File(Rc::from(target))),
            Err(_) => Some(Self::File(Rc::from(target))),
            _ => None,
        }
    }
}

impl Run {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
            link: None,
        }
    }

    pub fn prose(text: &str, style: Style) -> impl Iterator<Item = Self> + '_ {
        static FINDER: LazyLock<LinkFinder> = LazyLock::new(|| {
            let mut finder = LinkFinder::new();
            finder.kinds(&[LinkKind::Url]);
            finder
        });

        FINDER.spans(text).map(move |span| {
            let text = span.as_str();
            let is_web_url = span.kind().is_some()
                && text.split_once("://").is_some_and(|(scheme, _)| {
                    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
                });
            if is_web_url && let Some(link @ Link::Terminal(_)) = Link::parse(text) {
                Self {
                    text: text.into(),
                    style: style.fg(Color::Blue).underlined(),
                    link: Some(link),
                }
            } else {
                Self::new(text, style)
            }
        })
    }
}

enum SpanText {
    Copied(Range<usize>),
    Decoration(String),
    TableBorder { row_end: usize },
}

pub struct Span {
    text: SpanText,
    pub width: usize,
    style: Style,
    link: Option<Link>,
}

pub fn table_border(row_end: usize, style: Style) -> Span {
    Span {
        text: SpanText::TableBorder { row_end },
        width: 1,
        style,
        link: None,
    }
}

pub fn decoration(text: &str, style: Style) -> Span {
    Span {
        text: SpanText::Decoration(text.into()),
        width: text.width(),
        style,
        link: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolToggle {
    Work(usize),
    Group(usize),
    Input(usize),
    Output(usize),
}

impl ToolToggle {
    pub(super) fn entry(self) -> usize {
        match self {
            Self::Work(i) | Self::Group(i) | Self::Input(i) | Self::Output(i) => i,
        }
    }
}

#[derive(Default)]
pub struct Row {
    pub spans: Vec<Span>,
    pub background: Option<Color>,
    pub rail_toggle: Option<(Range<usize>, ToolToggle)>,
    pub tool_toggle: Option<(Range<usize>, ToolToggle)>,
}

impl Row {
    pub fn new(spans: Vec<Span>) -> Self {
        Self {
            spans,
            ..Self::default()
        }
    }

    fn table_cell(&self, column: usize, bottom: usize) -> Option<Range<usize>> {
        let mut x = 0;
        let mut start = None;
        for span in &self.spans {
            if let SpanText::TableBorder { row_end } = span.text {
                if bottom >= row_end || x == column {
                    return None;
                }
                if x > column {
                    return start.map(|start| start..x);
                }
                start = Some(x + span.width);
            }
            x += span.width;
        }
        None
    }

    fn text_in_columns(&self, columns: Range<usize>, copied: &str) -> Option<Range<usize>> {
        let mut x = 0;
        let mut start = None;
        let mut end = 0;
        for span in &self.spans {
            if x >= columns.end {
                break;
            }
            let left = x;
            x += span.width;
            let SpanText::Copied(range) = &span.text else {
                continue;
            };
            if x <= columns.start {
                continue;
            }
            if left >= columns.start && x <= columns.end {
                start.get_or_insert(range.start);
                end = range.end;
                continue;
            }
            let mut cell = left;
            for (offset, grapheme) in copied[range.clone()].grapheme_indices(true) {
                if cell >= columns.end {
                    break;
                }
                let width = grapheme_width(grapheme);
                cell += width;
                if width > 0 && cell > columns.start {
                    start.get_or_insert(range.start + offset);
                    end = range.start + offset + grapheme.len();
                }
            }
        }
        start.map(|start| start..end)
    }

    pub fn selection_changed(
        &self,
        before: Option<&Range<usize>>,
        after: Option<&Range<usize>>,
    ) -> bool {
        self.spans.iter().any(|span| match &span.text {
            SpanText::Copied(range) => {
                selection_overlap(before, range) != selection_overlap(after, range)
            }
            SpanText::Decoration(_) | SpanText::TableBorder { .. } => false,
        })
    }

    pub fn draw(
        &self,
        buffer: &mut Buffer,
        area: Rect,
        links: &mut Links,
        copied: &str,
        selection: Option<&Range<usize>>,
    ) {
        let mut x = area.x;
        if let Some(background) = self.background {
            buffer.set_style(area, Style::default().bg(background));
        }
        for span in &self.spans {
            if x >= area.right() {
                break;
            }
            let start = x;
            let mut end = x;
            let mut draw = |text: &str, style| {
                for (index, part) in text.split('\t').enumerate() {
                    if index != 0 {
                        if area.right().saturating_sub(x) < 4 {
                            x = area.right();
                            break;
                        }
                        x = buffer.set_stringn(x, area.y, "    ", 4, style).0;
                        end = x;
                    }
                    let remaining = area.right().saturating_sub(x);
                    x = buffer
                        .set_stringn(x, area.y, part, remaining.into(), style)
                        .0;
                    end = x;
                    if part.width() > remaining.into() {
                        x = area.right();
                        break;
                    }
                }
            };
            match &span.text {
                SpanText::Decoration(text) => draw(text, span.style),
                SpanText::TableBorder { .. } => draw("│", span.style),
                SpanText::Copied(range) => {
                    if let Some(selected) = selection_overlap(selection, range).filter(|s| {
                        copied.is_char_boundary(s.start) && copied.is_char_boundary(s.end)
                    }) {
                        draw(&copied[range.start..selected.start], span.style);
                        draw(
                            &copied[selected.clone()],
                            span.style.fg(Color::Black).bg(Color::Cyan),
                        );
                        draw(&copied[selected.end..range.end], span.style);
                    } else {
                        draw(&copied[range.clone()], span.style);
                    }
                }
            }
            if let Some(Link::Terminal(uri)) = &span.link {
                links[usize::from(start - area.x)..usize::from(end - area.x)]
                    .fill(Some(uri.clone()));
            }
        }
    }
}

// Both the editor and the timeline select words in logical text, not in
// wrapped screen rows. Start at the current line, even in a long transcript.
pub(super) fn word_at(text: &str, byte: usize) -> Range<usize> {
    let line = text[..text.floor_char_boundary(byte)]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let (offset, word) = text[line..]
        .split_word_bound_indices()
        .find(|(i, word)| line + i + word.len() > byte)
        .expect("word selection starts on a text cell");
    let start = line + offset;
    start..start + word.len()
}

fn selection_overlap(
    selection: Option<&Range<usize>>,
    text: &Range<usize>,
) -> Option<Range<usize>> {
    let selection = selection?;
    let start = selection.start.max(text.start);
    let end = selection.end.min(text.end);
    (start < end).then_some(start..end)
}

#[derive(Default)]
pub struct Timeline {
    pub rows: Vec<Row>,
    pub prompt_rows: Vec<Range<usize>>,
    pub copied: String,
}

impl Timeline {
    pub fn wrapped_spans(
        &mut self,
        runs: Vec<Run>,
        width: usize,
    ) -> impl Iterator<Item = Vec<Span>> + '_ {
        let start = self.copied.len();
        let runs: Vec<_> = runs
            .into_iter()
            .filter_map(|run| {
                if run.text.is_empty() {
                    return None;
                }
                let from = self.copied.len() - start;
                self.copied.push_str(&run.text);
                Some((from..self.copied.len() - start, run.style, run.link))
            })
            .collect();
        let text = &self.copied[start..];
        let mut first = 0;
        WrappedRows::new(text, width).map(move |(range, width)| {
            while first < runs.len() && runs[first].0.end <= range.start {
                first += 1;
            }
            runs[first..]
                .iter()
                .take_while(|(run, _, _)| run.start < range.end)
                .filter_map(|(run, style, link)| {
                    let begin = run.start.max(range.start);
                    let end = run.end.min(range.end);
                    let width = if (begin..end) == range {
                        width
                    } else {
                        text[begin..end].graphemes(true).map(grapheme_width).sum()
                    };
                    (width > 0).then(|| Span {
                        text: SpanText::Copied(start + begin..start + end),
                        width,
                        style: *style,
                        link: link.clone(),
                    })
                })
                .collect()
        })
    }

    pub fn line(&mut self, runs: Vec<Run>, width: usize, quotes: usize, background: Option<Color>) {
        let quotes = quotes.min(width.saturating_sub(1) / 2);
        let mut rows = std::mem::take(&mut self.rows);
        for spans in self.wrapped_spans(runs, width.saturating_sub(quotes * 2)) {
            let mut row = Row {
                background,
                ..Row::default()
            };
            if quotes == 0 {
                row.spans = spans;
            } else {
                row.spans.push(decoration(
                    &"│ ".repeat(quotes),
                    Style::default().fg(Color::DarkGray),
                ));
                row.spans.extend(spans);
            }
            rows.push(row);
        }
        self.rows = rows;
        self.copied.push('\n');
    }

    pub fn plain(&mut self, text: &str, width: usize, style: Style, background: Option<Color>) {
        for line in text.split('\n') {
            self.line(Run::prose(line, style).collect(), width, 0, background);
        }
    }

    pub fn ui(&mut self, text: &str, style: Style) {
        self.rows.push(Row::new(vec![decoration(text, style)]));
    }

    pub fn gap(&mut self) {
        if self.rows.last().is_some_and(|row| !row.spans.is_empty()) {
            self.rows.push(Row::default());
            self.copied.push('\n');
        }
    }

    pub fn selection(
        &self,
        anchor: (usize, usize),
        pointer: (usize, usize),
        words: bool,
    ) -> Option<Range<usize>> {
        let (top, left) = anchor.min(pointer);
        let (bottom, right) = anchor.max(pointer);
        // Wrapped lines share the cell's bounds until the drag crosses a border.
        let columns = self
            .rows
            .get(top)?
            .table_cell(left, bottom)
            .filter(|cell| cell.contains(&right))
            .unwrap_or(0..usize::MAX);
        // Clip to the drag first, then find selectable text inward from both edges.
        let mut rows = self
            .rows
            .iter()
            .enumerate()
            .take(bottom + 1)
            .skip(top)
            .filter_map(|(y, row)| {
                let start = if y == top { left } else { columns.start };
                let end = if y == bottom { right + 1 } else { columns.end };
                row.text_in_columns(start..end, &self.copied)
            });
        let first = rows.next()?;
        let last = rows.next_back().unwrap_or_else(|| first.clone());
        let start = first.start.min(last.start);
        let end = first.end.max(last.end);
        if words {
            Some(word_at(&self.copied, start).start..word_at(&self.copied, end - 1).end)
        } else {
            Some(start..end)
        }
    }

    pub fn tool_toggle(&self, row: usize, col: usize) -> Option<ToolToggle> {
        let row = self.rows.get(row)?;
        if let Some((columns, toggle)) = &row.rail_toggle
            && columns.contains(&col)
        {
            return Some(*toggle);
        }
        let (columns, toggle) = row.tool_toggle.as_ref()?;
        columns.contains(&col).then_some(*toggle)
    }

    pub fn link(&self, row: usize, col: usize) -> Option<&Link> {
        let mut end = 0;
        for span in &self.rows.get(row)?.spans {
            end += span.width;
            if col < end {
                return span.link.as_ref();
            }
        }
        None
    }
}

fn grapheme_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        4
    } else {
        grapheme.width()
    }
}

pub struct WrappedRows<'a> {
    text: &'a str,
    width: usize,
    start: Option<usize>,
}

impl<'a> WrappedRows<'a> {
    pub fn new(text: &'a str, width: usize) -> Self {
        Self {
            text,
            width: width.max(1),
            start: Some(0),
        }
    }
}

impl Iterator for WrappedRows<'_> {
    type Item = (Range<usize>, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let start = self.start?;
        let mut columns = 0;
        let mut split = None;
        for (offset, grapheme) in self.text[start..].grapheme_indices(true) {
            let width = grapheme_width(grapheme);
            if columns > 0 && columns + width > self.width {
                let (end, width) = split.unwrap_or((start + offset, columns));
                self.start = Some(end);
                return Some((start..end, width));
            }
            columns += width;
            if grapheme.chars().all(char::is_whitespace) {
                split = Some((start + offset + grapheme.len(), columns));
            }
        }
        self.start = None;
        Some((start..self.text.len(), columns))
    }
}

pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect()
}
