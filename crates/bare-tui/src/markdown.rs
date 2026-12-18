use pulldown_cmark::{
    Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd, TextMergeStream,
};
use ratatui::style::{Color, Style};
use unicode_width::UnicodeWidthStr as _;

use super::highlight::Highlighter;
use super::timeline::{Link, Row, Run, Span, Timeline, decoration, table_border};

fn parse(text: &str) -> Parser<'_> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    Parser::new_ext(text, options)
}

pub fn preview(text: &str) -> String {
    let mut prose = String::new();
    let mut fallback = String::new();
    let mut out = &mut prose;
    for event in parse(text) {
        match event {
            Event::Start(Tag::Table(_) | Tag::CodeBlock(_)) => out = &mut fallback,
            Event::End(TagEnd::Table | TagEnd::CodeBlock) => {
                out.push(' ');
                out = &mut prose;
            }
            Event::Text(text) | Event::Code(text) => out.push_str(&text),
            Event::SoftBreak
            | Event::HardBreak
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::TableCell,
            ) => out.push(' '),
            _ => {}
        }
    }
    if prose.trim().is_empty() {
        fallback
    } else {
        prose
    }
}

pub fn render(document: &mut Timeline, text: &str, columns: usize) {
    let start = document.rows.len();
    let mut renderer = Renderer {
        document,
        columns,
        quotes: 0,
        styles: vec![Style::default()],
        link: None,
        table: None,
        line: Vec::new(),
        lists: Vec::new(),
        code: None,
    };
    for event in TextMergeStream::new(parse(text)) {
        renderer.event(event);
    }
    renderer.flush();
    if renderer
        .document
        .rows
        .last()
        .is_some_and(|row| row.spans.is_empty())
        && renderer.document.rows.len() > start
    {
        renderer.document.rows.pop();
        renderer.document.copied.pop();
    }
}

struct Renderer<'a> {
    document: &'a mut Timeline,
    columns: usize,
    quotes: usize,
    styles: Vec<Style>,
    link: Option<Link>,
    table: Option<Table>,
    line: Vec<Run>,
    lists: Vec<Option<u64>>,
    code: Option<CodeBlock>,
}

struct CodeBlock {
    highlighter: Highlighter,
    text: String,
}

impl Renderer<'_> {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) if self.code.is_none() && self.link.is_none() => {
                let style = self.styles.last().copied().unwrap_or_default();
                self.line
                    .extend(Run::prose(&text.replace('\t', "    "), style));
            }
            Event::Text(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text)
            | Event::InlineHtml(text) => {
                if let Some(code) = &mut self.code {
                    code.text.push_str(&text);
                } else {
                    self.text(&text, None);
                }
            }
            Event::Code(code) => self.text(&code, Some(code_style())),
            Event::SoftBreak => self.text(" ", None),
            Event::HardBreak => self.newline(),
            Event::TaskListMarker(checked) => {
                self.text(if checked { "[x] " } else { "[ ] " }, None);
            }
            Event::Rule => {
                self.flush();
                self.document.ui(&"─".repeat(self.columns), border());
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { .. } => {
                self.flush();
                self.style(Style::default().bold().fg(Color::Cyan));
            }
            Tag::Emphasis => self.style(Style::default().italic()),
            Tag::Strong => self.style(Style::default().bold()),
            Tag::Strikethrough => self.style(Style::default().crossed_out()),
            Tag::Link { dest_url, .. } => {
                self.link = Link::parse(&dest_url);
                let style = if self.link.is_some() {
                    Style::default().fg(Color::Blue).underlined()
                } else {
                    Style::default()
                };
                self.style(style);
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quotes += 1;
                self.style(Style::default().italic());
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let language = match &kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next(),
                    CodeBlockKind::Indented => None,
                };
                let base = self
                    .styles
                    .last()
                    .copied()
                    .unwrap_or_default()
                    .patch(code_style());
                self.code = Some(CodeBlock {
                    highlighter: Highlighter::new(language, base),
                    text: String::new(),
                });
            }
            Tag::List(first) => {
                self.flush();
                self.lists.push(first);
            }
            Tag::Item => {
                self.flush();
                let prefix = match self.lists.last_mut() {
                    Some(Some(index)) => {
                        let prefix = format!("{index}. ");
                        *index += 1;
                        prefix
                    }
                    _ => "- ".to_owned(),
                };
                let prefix = "  ".repeat(self.lists.len().saturating_sub(1)) + &prefix;
                self.text(&prefix, None);
            }
            Tag::Table(alignments) => {
                self.flush();
                self.table = Some(Table {
                    alignments,
                    ..Table::default()
                });
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                if self.lists.is_empty() && self.quotes == 0 {
                    self.document.gap();
                }
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.styles.pop();
                self.document.gap();
            }
            TagEnd::CodeBlock => {
                if let Some(mut code) = self.code.take() {
                    let text = code.text.replace('\t', "    ");
                    for line in text.split_terminator('\n') {
                        self.line = code.highlighter.line(line);
                        self.newline();
                    }
                }
                self.document.gap();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                self.link = None;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quotes = self.quotes.saturating_sub(1);
                self.styles.pop();
                self.document.gap();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.document.gap();
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    table.row.push(std::mem::take(&mut self.line));
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(std::mem::take(&mut table.row));
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    table.draw(self.document, self.columns, self.quotes);
                    self.document.gap();
                }
            }
            _ => {}
        }
    }

    fn style(&mut self, style: Style) {
        self.styles
            .push(self.styles.last().copied().unwrap_or_default().patch(style));
    }

    fn text(&mut self, text: &str, style: Option<Style>) {
        let style = self
            .styles
            .last()
            .copied()
            .unwrap_or_default()
            .patch(style.unwrap_or_default());
        self.line.push(Run {
            text: text.replace('\t', "    "),
            style,
            link: self.link.clone(),
        });
    }

    fn flush(&mut self) {
        if !self.line.is_empty() && self.table.is_none() {
            self.newline();
        }
    }

    fn newline(&mut self) {
        if self.table.is_some() {
            self.text(" ", None);
        } else {
            self.document.line(
                std::mem::take(&mut self.line),
                self.columns,
                self.quotes,
                None,
            );
        }
    }
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Vec<Run>>>,
    row: Vec<Vec<Run>>,
}

impl Table {
    fn draw(self, document: &mut Timeline, width_limit: usize, quotes: usize) {
        let mut widths = vec![1; self.alignments.len()];
        if widths.is_empty() {
            return;
        }
        let quotes = quotes.min(width_limit.saturating_sub(1) / 2);
        let border_space = widths.len() * 3 + 1 + quotes * 2;
        let cell_budget = width_limit.saturating_sub(border_space);
        if cell_budget < widths.len() {
            for row in self.rows {
                for cell in row {
                    document.line(cell, width_limit, quotes, None);
                }
            }
            return;
        }
        for row in &self.rows {
            for (length, cell) in widths.iter_mut().zip(row) {
                *length = (*length).max(cell.iter().map(|run| run.text.width()).sum());
            }
        }
        let max_cell = cell_budget - (widths.len() - 1);
        for width in &mut widths {
            *width = (*width).min(max_cell);
        }
        let mut total: usize = widths.iter().sum();
        while total > cell_budget {
            let Some((_, widest)) = widths
                .iter_mut()
                .enumerate()
                .max_by_key(|(index, width)| (**width, std::cmp::Reverse(*index)))
            else {
                break;
            };
            *widest -= 1;
            total -= 1;
        }

        horizontal(document, &widths, quotes, ['┌', '┬', '┐']);
        let rows = self.rows.len();
        for (index, cell_runs) in self.rows.into_iter().enumerate() {
            let mut cells = Vec::new();
            let mut cell_runs = cell_runs.into_iter();
            for (column, &limit) in widths.iter().enumerate() {
                let mut runs = cell_runs.next().unwrap_or_default();
                if index == 0 {
                    for run in &mut runs {
                        run.style = Style::default().fg(Color::Cyan).bold().patch(run.style);
                    }
                }
                let wrapped: Vec<_> = document.wrapped_spans(runs, limit).collect();
                cells.push(wrapped.into_iter());
                if column + 1 < widths.len() {
                    document.copied.push('\t');
                }
            }
            document.copied.push('\n');

            let height = cells
                .iter()
                .map(ExactSizeIterator::len)
                .max()
                .unwrap_or_default();
            let row_end = document.rows.len() + height;
            for _ in 0..height {
                let mut row = quote_gutter(quotes);
                row.push(table_border(row_end, border()));
                for ((cell, &limit), alignment) in
                    cells.iter_mut().zip(&widths).zip(&self.alignments)
                {
                    let mut spans = cell.next().unwrap_or_default();
                    spans.retain(|span| span.width <= limit);
                    let vacant = limit.saturating_sub(spans.iter().map(|span| span.width).sum());
                    let left = match alignment {
                        Alignment::Right => vacant,
                        Alignment::Center => vacant / 2,
                        _ => 0,
                    };
                    row.push(decoration(&" ".repeat(left + 1), Style::default()));
                    row.extend(spans);
                    row.push(decoration(&" ".repeat(vacant - left + 1), Style::default()));
                    row.push(table_border(row_end, border()));
                }
                document.rows.push(Row::new(row));
            }
            if index + 1 < rows {
                horizontal(document, &widths, quotes, ['├', '┼', '┤']);
            }
        }
        horizontal(document, &widths, quotes, ['└', '┴', '┘']);
    }
}

fn horizontal(document: &mut Timeline, widths: &[usize], quotes: usize, marks: [char; 3]) {
    let mut line = String::from(marks[0]);
    for (column, width) in widths.iter().enumerate() {
        line.push_str(&"─".repeat(width + 2));
        line.push(if column + 1 == widths.len() {
            marks[2]
        } else {
            marks[1]
        });
    }
    let mut row = quote_gutter(quotes);
    row.push(decoration(&line, border()));
    document.rows.push(Row::new(row));
}

fn quote_gutter(quotes: usize) -> Vec<Span> {
    (0..quotes).map(|_| decoration("│ ", border())).collect()
}

fn code_style() -> Style {
    Style::default().fg(Color::Green)
}

fn border() -> Style {
    Style::default().fg(Color::DarkGray)
}
