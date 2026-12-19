use super::*;
impl View {
    pub(super) fn draw_work_block(&mut self, width: usize, start: usize, end: usize, seconds: u64) {
        if !self.has_commentary(start, end) {
            self.draw_tool_stretch(width, start..end, seconds, true);
            return;
        }
        let toggle = ToolToggle::Work(start);
        let open = self.is_work_open(start, self.work_is_unsettled(end));
        let doc = &mut self.timeline;
        let entries = &self.history[start..end];
        summary_label(doc, entries, seconds, width, Some(toggle), Some(open));
        if !open {
            return;
        }

        let first = self.timeline.rows.len();
        let mut index = start;
        let mut endpoint = None;
        let live = self.live_commentary(end);
        while index < end || (live && index == end) {
            let mut segment = self.timeline.rows.len();
            let mut expanded = false;
            if index < end && is_grouped_activity(&self.history[index]) {
                let from = index;
                while index < end && is_grouped_activity(&self.history[index]) {
                    index += 1;
                }
                let duration = if index == self.history.len() && self.work_started.is_some() {
                    seconds.saturating_sub(work_ms(&self.history[start..from]) / 1000)
                } else {
                    // The following message includes thinking time after the last tool.
                    let next = matches!(self.history.get(index), Some(Entry::Assistant { .. }));
                    work_ms(&self.history[from..index + usize::from(next)]) / 1000
                };
                expanded = self.draw_tool_stretch(inner(width, 2), from..index, duration, false);
            } else {
                let (text, clipped) = if index == end {
                    preview_draft(&self.draft)
                } else {
                    let Entry::Assistant { text, .. } = &self.history[index] else {
                        unreachable!("not a work entry")
                    };
                    (text.as_str(), false)
                };
                index += 1;
                if !clipped && clean(text).trim().is_empty() {
                    continue;
                }
                let doc = &mut self.timeline;
                if segment > first {
                    doc.gap();
                    rail(&mut doc.rows[segment..], width, "│", Some(toggle));
                    segment = doc.rows.len();
                }
                let content = inner(width, 2);
                render_reply(doc, text, content, clipped);
                for row in &mut doc.rows[segment..] {
                    row.tool_toggle = Some((0..content, toggle));
                }
            }
            branch(&mut self.timeline.rows[segment..], width, Some(toggle));
            endpoint = (!expanded).then_some(segment);
        }
        if let Some(last) = endpoint {
            close_rail(&mut self.timeline.rows[last..], width);
        }
    }

    fn draw_tool_stretch(
        &mut self,
        width: usize,
        range: Range<usize>,
        seconds: u64,
        top_level: bool,
    ) -> bool {
        let document = &mut self.timeline;
        let expanded_tools = &self.expanded_tools;
        let start = range.start;
        let entries = &self.history[range];
        let group = ToolToggle::Group(start);
        let details = entries.iter().enumerate().filter(|(_, entry)| {
            !matches!(
                entry,
                Entry::TranscriptEdit {
                    edit: TranscriptEdit::Loaded { .. }
                }
            )
        });
        let detail_count = details.clone().count();
        let expanded = detail_count > 0 && expanded_tools.contains(&group);
        let toggle = (detail_count > 0).then_some(group);
        summary_label(
            document,
            entries,
            seconds,
            width,
            toggle,
            top_level.then_some(expanded),
        );
        if !expanded {
            return false;
        }

        let inner_width = inner(width, 2);
        for (index, (offset, entry)) in details.enumerate() {
            let first = document.rows.len();
            if let Entry::Activity {
                detail,
                code,
                summary,
                ..
            } = entry
            {
                let index = start + offset;
                let input = ToolToggle::Input(index);
                let source = clean(code.as_deref().unwrap_or(summary));
                let source = if source.trim().is_empty() {
                    "(empty Python input)"
                } else {
                    &source
                };
                if expanded_tools.contains(&input) {
                    let syntax =
                        Highlighter::new(code.is_some().then_some("python"), Style::default());
                    tool_text(document, source, inner_width, syntax, input);
                    if !detail.is_empty() {
                        let toggle = ToolToggle::Output(index);
                        let open = expanded_tools.contains(&toggle);
                        draw_output(document, inner_width, detail, toggle, open);
                    }
                } else {
                    let label = preview_body(source)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    tool_label(document, &label, input);
                }
            } else if let Entry::TranscriptEdit { edit } = entry {
                let text = &edit_message(edit);
                document.ui(&super::single_line(text), Style::default().dim());
            }

            branch(&mut document.rows[first..], width, None);
            if index + 1 == detail_count {
                close_rail(&mut document.rows[first..], width);
            }
        }
        true
    }
}

fn draw_output(
    document: &mut Timeline,
    width: usize,
    detail: &str,
    output: ToolToggle,
    open: bool,
) {
    let first = document.rows.len();
    if open {
        tool_text(
            document,
            &clean(detail.strip_suffix('\n').unwrap_or(detail)),
            inner(width, 1),
            Highlighter::new(None, Style::default().dim()),
            output,
        );
    } else {
        let lines = detail.lines().count();
        let unit = if lines == 1 { "line" } else { "lines" };
        let label = format!("Show {lines} {unit} of output");
        tool_label(document, &label, output);
    }
    rail(&mut document.rows[first..], width, "└", None);
}

fn edit_message(edit: &TranscriptEdit) -> String {
    match edit {
        TranscriptEdit::Loaded { before, after } => {
            format!("Loaded transcript edit ({before} → {after} items).")
        }
        TranscriptEdit::Ignored(error) => format!("Ignored transcript edit: {error}"),
        TranscriptEdit::Restored { saved: true, error } => {
            format!("Restored the previous transcript. {error}")
        }
        TranscriptEdit::Restored {
            saved: false,
            error,
        } => format!("Used the previous transcript for this response; kept a newer edit. {error}"),
    }
}

fn is_grouped_activity(entry: &Entry) -> bool {
    matches!(entry, Entry::Activity { .. } | Entry::TranscriptEdit { .. })
}
pub(super) fn is_work_start(history: &[Entry], index: usize) -> bool {
    is_grouped_activity(&history[index])
        || matches!(
            history[index],
            Entry::Assistant {
                commentary: true,
                ..
            }
        )
}
pub(super) fn work_block_end(history: &[Entry], start: usize) -> usize {
    (start..history.len())
        .find(|&i| !is_work_start(history, i))
        .unwrap_or(history.len())
}
pub(super) fn render_reply(document: &mut Timeline, text: &str, width: usize, clipped: bool) {
    if clipped {
        document.ui(
            "… Showing the latest part of the streaming reply",
            Style::default().dim(),
        );
    }
    markdown::render(document, &clean(text), width);
}

pub(super) fn preview_draft(text: &str) -> (&str, bool) {
    let start = text.ceil_char_boundary(text.len().saturating_sub(16 * 1024));
    (&text[start..], start != 0)
}

fn inner(width: usize, indent: usize) -> usize {
    width.saturating_sub(indent).max(1)
}

fn branch(rows: &mut [Row], width: usize, toggle: Option<ToolToggle>) {
    rail(rows, inner(width, 1), "─", None);
    rail(rows, width, "├", toggle);
}

fn glyph(text: &str) -> timeline::Span {
    decoration(text, Style::default().fg(Color::DarkGray))
}

fn rail(rows: &mut [Row], width: usize, first: &str, toggle: Option<ToolToggle>) {
    if width <= 1 {
        return;
    }
    let rest = if matches!(first, "─" | "└" | " ") {
        " "
    } else {
        "│"
    };
    for (index, row) in rows.iter_mut().enumerate() {
        row.spans
            .push_front(glyph(if index == 0 { first } else { rest }));
        if let Some((columns, _)) = &mut row.tool_toggle {
            *columns = columns.start + 1..columns.end + 1;
        }
        row.rail_toggle = toggle.map(|t| (0..1, t));
    }
}

fn close_rail(rows: &mut [Row], width: usize) {
    if width > 1
        && let Some((first, rest)) = rows.split_first_mut()
    {
        first.spans[0] = glyph("└");
        for row in rest {
            row.spans[0] = glyph(" ");
            row.rail_toggle = None;
        }
    }
}

#[derive(PartialEq)]
enum Item<'a> {
    Read,
    Edited,
    Frequency(&'static str),
    Outcome(&'a str),
    Ran(&'static str),
    Server(&'a str),
}

fn activity_counts(entries: &[Entry]) -> (Vec<(Item<'_>, u64)>, &'static str) {
    let mut reads = HashSet::new();
    let mut edits = HashSet::new();
    let mut fallback = None;
    let mut items: Vec<(Item, u64)> = Vec::new();
    let mut add = |item, count| {
        if let Some((_, total)) = items.iter_mut().find(|(key, _)| *key == item) {
            *total = total.saturating_add(count);
        } else if count > 0 {
            items.push((item, count));
        }
    };
    for entry in entries {
        let Entry::Activity {
            summary,
            actions,
            shell_count,
            mcp_calls,
            ..
        } = entry
        else {
            if let Entry::TranscriptEdit { edit } = entry {
                match edit {
                    TranscriptEdit::Loaded { .. } => add(Item::Frequency("edited transcript"), 1),
                    _ => add(Item::Outcome("failed to edit transcript"), 1),
                }
            }
            continue;
        };
        fallback.get_or_insert("Python");
        for action in actions {
            match action {
                Action::Read(id) => add(Item::Read, u64::from(reads.insert(id))),
                Action::Edit(id) => add(Item::Edited, u64::from(edits.insert(id))),
                Action::Search => add(Item::Frequency("searched"), 1),
                Action::Classify(count) => add(Item::Frequency("classified"), *count),
                Action::GitInspect => fallback = Some("Checked Git"),
                Action::Git => add(Item::Ran("Git command"), 1),
                Action::Commit => add(Item::Outcome("committed"), 1),
                Action::Push => add(Item::Outcome("pushed"), 1),
                Action::Failure => add(Item::Outcome(summary), 1),
                Action::Shell => add(Item::Ran("shell command"), 1),
            }
        }

        match shell_count {
            Some(0) if actions.is_empty() && mcp_calls.is_empty() => {
                add(Item::Ran("Python call"), 1);
            }
            Some(count) if actions.is_empty() => add(Item::Ran("shell command"), *count),
            _ => {}
        }
        for (server, count) in mcp_calls {
            add(Item::Server(server), *count as u64);
        }
    }

    (items, fallback.unwrap_or("Commentary"))
}

fn activity_summary(entries: &[Entry], width: usize) -> String {
    let (items, fallback) = activity_counts(entries);
    let mut parts = Vec::new();
    let mut previous_ran = false;
    for (item, count) in items {
        let suffix = if count == 1 { "" } else { "s" };
        let (priority, part) = match item {
            Item::Read => (1, format!("read {count} file{suffix}")),
            Item::Edited => (2, format!("edited {count} file{suffix}")),
            Item::Frequency(verb) if count == 1 => (1, format!("{verb} once")),
            Item::Frequency(verb) => (1, format!("{verb} {count} times")),
            Item::Outcome(verb) if count == 1 => (3, verb.to_owned()),
            Item::Outcome(verb) => (3, format!("{verb} {count} times")),
            Item::Ran(unit) => {
                let verb = if previous_ran { "" } else { "ran " };
                (0, format!("{verb}{count} {unit}{suffix}"))
            }
            Item::Server(server) => (1, format!("{count} {server} call{suffix}")),
        };
        previous_ran = matches!(item, Item::Ran(_));
        parts.push((priority, super::single_line(&part)));
    }
    if parts.is_empty() {
        return fallback.into();
    }

    // Drop whole counts, not the outcome at the end. Keep the remaining items in order.
    let mut size = parts
        .iter()
        .map(|(_, text)| text.width() + 2)
        .sum::<usize>()
        - 2;
    let clipped = size > width;
    while parts.len() > 1 && size > width {
        let (index, _) = parts
            .iter()
            .enumerate()
            .rev()
            .min_by_key(|(_, (priority, _))| priority)
            .expect("at least two summary items");
        size -= parts.remove(index).1.width() + 2;
    }
    let mut label = parts
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(first) = label.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    if clipped && size < width {
        label.push('…');
    }
    label
}

pub(super) fn work_ms(entries: &[Entry]) -> u64 {
    entries.iter().fold(0u64, |total, entry| match entry {
        Entry::Assistant { work_ms, .. } | Entry::Activity { work_ms, .. } => {
            total.saturating_add(*work_ms)
        }
        _ => total,
    })
}

fn summary_label(
    document: &mut Timeline,
    entries: &[Entry],
    seconds: u64,
    width: usize,
    toggle: Option<ToolToggle>,
    open: Option<bool>,
) {
    let full = width;
    let width = inner(full, usize::from(open.is_some()));
    let duration = [
        (seconds / 3600, 'h'),
        (seconds / 60 % 60, 'm'),
        (seconds % 60, 's'),
    ]
    .into_iter()
    .filter(|&(value, _)| value != 0)
    .map(|(value, unit)| format!("{value}{unit}"))
    .collect::<Vec<_>>()
    .join(" ");

    let reserved = duration.len() + 2;
    let timed = !duration.is_empty() && width >= reserved + 2;
    let available = if timed { width - reserved } else { width };
    let mut label = activity_summary(entries, available);
    if label.width() > available {
        let mut columns = 0;
        for (offset, grapheme) in label.grapheme_indices(true) {
            columns += grapheme.width();
            if columns >= available {
                label.truncate(offset);
                label.push('…');
                break;
            }
        }
    }
    let dim = Style::default().dim();
    let mut row = Row::new(vec![decoration(&label, dim)]);
    row.tool_toggle = toggle.map(|t| (0..row.spans[0].width, t));
    if timed {
        let padding = " ".repeat(width - label.width() - duration.len());
        row.spans.push_back(decoration(&padding, Style::default()));
        row.spans.push_back(decoration(&duration, dim));
    }
    if let Some(open) = open {
        let head = if open { "┌" } else { " " };
        let hit = toggle.filter(|t| open || matches!(t, ToolToggle::Group(_)));
        rail(std::slice::from_mut(&mut row), full, head, hit);
    }
    document.rows.push(row);
}

fn preview_body(code: &str) -> &str {
    let mut body = code.trim_start();
    while matches!(body.split_whitespace().next(), Some("import" | "from")) {
        let mut grouped = false;
        for line in body.split_inclusive('\n') {
            let statement = line.split('#').next().unwrap_or_default().trim_end();
            if let Some((import, _)) = statement.split_once(';') {
                body = &body[import.len() + 1..];
                break;
            }
            body = &body[line.len()..];
            grouped = (grouped || statement.contains('(')) && !statement.contains(')');
            if !grouped && !statement.ends_with('\\') {
                break;
            }
        }
        body = body.trim_start();
    }
    if body.is_empty() { code } else { body }
}

fn tool_label(document: &mut Timeline, label: &str, toggle: ToolToggle) {
    let mut row = Row::new(vec![decoration(label, Style::default().dim())]);
    row.tool_toggle = Some((0..row.spans[0].width, toggle));
    document.rows.push(row);
}

fn tool_text(
    document: &mut Timeline,
    text: &str,
    width: usize,
    mut highlighter: Highlighter,
    toggle: ToolToggle,
) {
    let first = document.rows.len();
    for line in text.split('\n') {
        document.line(highlighter.line(line), width, 0, None);
    }

    for row in &mut document.rows[first..] {
        row.tool_toggle = Some((0..width, toggle));
    }
}
