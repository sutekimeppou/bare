use super::*;
impl View {
    pub(super) fn draw_work_block(&mut self, width: usize, start: usize, end: usize, seconds: u64) {
        if !self.has_commentary(start, end) {
            self.draw_tool_stretch(width, start..end, seconds, true);
            return;
        }
        let toggle = ToolToggle::Work(start);
        let open = self.is_work_open(start, self.work_is_unsettled(end));
        work_header(
            &mut self.timeline,
            &self.history[start..end],
            width,
            toggle,
            open,
            seconds,
        );
        if !open {
            return;
        }

        let first = self.timeline.rows.len();
        let mut index = start;
        let mut endpoint = None;
        while index < end {
            let segment = self.timeline.rows.len();
            match &self.history[index] {
                Entry::Assistant { text, .. } => {
                    if !clean(text).trim().is_empty() {
                        endpoint = Some(draw_commentary(
                            &mut self.timeline,
                            width,
                            toggle,
                            text,
                            segment > first,
                            false,
                        ));
                    }
                    index += 1;
                }
                entry if is_grouped_activity(entry) => {
                    let from = index;
                    while index < end && is_grouped_activity(&self.history[index]) {
                        index += 1;
                    }
                    let group_seconds =
                        if index == self.history.len() && self.work_started.is_some() {
                            seconds.saturating_sub(work_ms(&self.history[start..from]) / 1000)
                        } else {
                            // The next message records the thinking time after the last tool.
                            let until = index
                                + usize::from(matches!(
                                    self.history.get(index),
                                    Some(Entry::Assistant { .. })
                                ));
                            work_ms(&self.history[from..until]) / 1000
                        };
                    let expanded = self.draw_tool_stretch(
                        branch_content_width(width),
                        from..index,
                        group_seconds,
                        false,
                    );
                    work_branch(&mut self.timeline.rows[segment..], width, toggle);
                    endpoint = (!expanded).then_some(segment);
                }
                Entry::Notice { text } => {
                    self.timeline
                        .ui(&clean(text).replace('\n', " "), Style::default().dim());
                    work_branch(&mut self.timeline.rows[segment..], width, toggle);
                    endpoint = Some(segment);
                    index += 1;
                }
                _ => unreachable!("work block cannot contain prompts or rewinds"),
            }
        }
        if !self.live_commentary(end)
            && let Some(endpoint) = endpoint
        {
            close_rail(&mut self.timeline.rows[endpoint..], width);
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
        let first = document.rows.len();
        let summary_width = if top_level {
            rail_content_width(width)
        } else {
            width
        };
        summary_label(document, entries, seconds, summary_width, group);
        if top_level {
            let rail = if expanded { Rail::Start } else { Rail::Padding };
            apply_rail(&mut document.rows[first..], width, rail, Some(group));
        }
        if detail_count == 0 {
            for row in &mut document.rows[first..] {
                row.tool_toggle = None;
                row.rail_toggle = None;
            }
        }
        if !expanded {
            return false;
        }

        let inner_width = branch_content_width(width);
        for (index, (offset, entry)) in details.enumerate() {
            let first = document.rows.len();
            if let Entry::Activity {
                detail,
                code,
                summary,
                ..
            } = entry
            {
                let source = code.as_deref().unwrap_or(summary);
                let input = ToolToggle::Input(start + offset);
                if expanded_tools.contains(&input) {
                    Self::draw_expanded_tool(
                        expanded_tools,
                        document,
                        inner_width,
                        start + offset,
                        (source, code.is_some()),
                        detail,
                    );
                } else {
                    let code = clean(source);
                    let preview = preview_body(&code)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let label = if preview.is_empty() {
                        "(empty Python input)"
                    } else {
                        &preview
                    };
                    tool_label(document, label, input);
                }
            } else if let Entry::TranscriptEdit { edit } = entry {
                let text = &edit_message(edit);
                document.ui(&clean(text).replace('\n', " "), Style::default().dim());
            }

            apply_rail(
                &mut document.rows[first..],
                rail_content_width(width),
                Rail::Dash,
                None,
            );
            apply_rail(&mut document.rows[first..], width, Rail::Branch, None);
            if index + 1 == detail_count {
                close_rail(&mut document.rows[first..], width);
            }
        }
        true
    }

    fn draw_expanded_tool(
        expanded_tools: &HashSet<ToolToggle>,
        document: &mut Timeline,
        width: usize,
        index: usize,
        (source, saved): (&str, bool),
        detail: &str,
    ) {
        let code = clean(source);
        let (code, language) = if code.trim().is_empty() {
            ("(empty Python input)", None)
        } else {
            (code.as_str(), saved.then_some("python"))
        };
        tool_text(
            document,
            code,
            width,
            Highlighter::new(language, Style::default()),
            ToolToggle::Input(index),
        );

        if detail.is_empty() {
            return;
        }

        let output = ToolToggle::Output(index);
        let first = document.rows.len();
        if expanded_tools.contains(&output) {
            tool_text(
                document,
                &clean(detail.strip_suffix('\n').unwrap_or(detail)),
                rail_content_width(width),
                Highlighter::new(None, Style::default().dim()),
                output,
            );
        } else {
            let lines = detail.lines().count();
            let unit = if lines == 1 { "line" } else { "lines" };
            let label = format!("Show {lines} {unit} of output");
            tool_label(document, &label, output);
        }
        apply_rail(&mut document.rows[first..], width, Rail::End, None);
    }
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

pub(super) fn draw_commentary(
    document: &mut Timeline,
    width: usize,
    toggle: ToolToggle,
    text: &str,
    gap: bool,
    clipped: bool,
) -> usize {
    let first = document.rows.len();
    if gap {
        document.gap();
    }
    let segment = document.rows.len();
    let inner_width = branch_content_width(width);
    render_reply(document, text, inner_width, clipped);
    for row in &mut document.rows[segment..] {
        row.tool_toggle = Some((0..inner_width, toggle));
    }
    apply_rail(
        &mut document.rows[first..segment],
        width,
        Rail::Straight,
        Some(toggle),
    );
    work_branch(&mut document.rows[segment..], width, toggle);
    segment
}

pub(super) fn work_header(
    document: &mut Timeline,
    entries: &[Entry],
    width: usize,
    toggle: ToolToggle,
    open: bool,
    seconds: u64,
) {
    let first = document.rows.len();
    summary_label(
        document,
        entries,
        seconds,
        rail_content_width(width),
        toggle,
    );
    let rail = if open { Rail::Start } else { Rail::Padding };
    apply_rail(
        &mut document.rows[first..],
        width,
        rail,
        open.then_some(toggle),
    );
}

fn branch_content_width(width: usize) -> usize {
    rail_content_width(rail_content_width(width))
}

fn work_branch(rows: &mut [Row], width: usize, toggle: ToolToggle) {
    apply_rail(rows, rail_content_width(width), Rail::Dash, None);
    apply_rail(rows, width, Rail::Branch, Some(toggle));
}

#[derive(Clone, Copy)]
enum Rail {
    Start,
    Dash,
    Straight,
    Branch,
    End,
    Padding,
}

impl Rail {
    pub(super) fn span(self) -> timeline::Span {
        let text = match self {
            Self::Start => "┌",
            Self::Dash => "─",
            Self::Straight => "│",
            Self::Branch => "├",
            Self::End => "└",
            Self::Padding => " ",
        };
        decoration(text, Style::default().fg(Color::DarkGray))
    }
}

const RAIL_WIDTH: usize = 1;

fn rail_content_width(width: usize) -> usize {
    if width > RAIL_WIDTH {
        width - RAIL_WIDTH
    } else {
        width.max(1)
    }
}

fn apply_rail(rows: &mut [Row], width: usize, first: Rail, toggle: Option<ToolToggle>) {
    if width <= RAIL_WIDTH {
        return;
    }

    for (index, row) in rows.iter_mut().enumerate() {
        let rail = match (index, first) {
            (0, _) => first,
            (_, Rail::Dash | Rail::End | Rail::Padding) => Rail::Padding,
            _ => Rail::Straight,
        };
        row.spans.insert(0, rail.span());
        if let Some((columns, _)) = &mut row.tool_toggle {
            *columns = columns.start + RAIL_WIDTH..columns.end + RAIL_WIDTH;
        }
        row.rail_toggle = toggle.map(|toggle| (0..RAIL_WIDTH, toggle));
    }
}

pub(super) fn close_rail(rows: &mut [Row], width: usize) {
    if width <= RAIL_WIDTH {
        return;
    }

    if let Some((first, rest)) = rows.split_first_mut() {
        first.spans[0] = Rail::End.span();
        for row in rest {
            row.spans[0] = Rail::Padding.span();
            row.rail_toggle = None;
        }
    }
}

#[derive(PartialEq)]
enum Item<'a> {
    Read,
    Edited,
    Frequency(&'static str),
    Outcome(&'static str),
    Ran(&'static str),
    Server(&'a str),
    Other(&'a str),
}

fn activity_counts(entries: &[Entry]) -> (Vec<(Item<'_>, u64)>, bool) {
    let mut reads = HashSet::new();
    let mut edits = HashSet::new();
    let mut inspected_git = false;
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
        for action in actions {
            match action {
                Action::Read(id) => add(Item::Read, u64::from(reads.insert(id))),
                Action::Edit(id) => add(Item::Edited, u64::from(edits.insert(id))),
                Action::Search => add(Item::Frequency("searched"), 1),
                Action::Classify(count) => add(Item::Frequency("classified"), *count),
                Action::GitInspect => inspected_git = true,
                Action::Git => add(Item::Ran("Git command"), 1),
                Action::Commit => add(Item::Outcome("committed"), 1),
                Action::Push => add(Item::Outcome("pushed"), 1),
                Action::Shell => add(Item::Ran("shell command"), 1),
            }
        }

        // Yields and waits describe the same work, not additional calls.
        if summary.starts_with("Execution running with ID ") {
            continue;
        }
        let outcome = summary
            .strip_prefix("Execution #")
            .and_then(|text| text.split_once(" finished: "))
            .map_or(summary.as_str(), |(_, outcome)| outcome);
        let shell_count = match outcome {
            "Python failed" => Some(0),
            _ => *shell_count,
        };
        match shell_count {
            Some(0) if actions.is_empty() && mcp_calls.is_empty() => {
                add(Item::Ran("Python call"), 1);
            }
            Some(count) if actions.is_empty() => add(Item::Ran("shell command"), count),
            // Older journals also recorded a collected result without its counts.
            None if outcome != summary && outcome.starts_with("Ran ") => {}
            None => add(Item::Other(outcome), 1),
            _ => {}
        }
        for (server, count) in mcp_calls {
            add(Item::Server(server), *count as u64);
        }
    }

    (items, inspected_git)
}

fn activity_summary(entries: &[Entry], width: usize) -> String {
    let (items, inspected_git) = activity_counts(entries);
    let mut parts = Vec::new();
    let mut previous_ran = false;
    for (item, count) in items {
        let suffix = if count == 1 { "" } else { "s" };
        let part = match item {
            Item::Read => format!("read {count} file{suffix}"),
            Item::Edited => format!("edited {count} file{suffix}"),
            Item::Frequency(verb) if count == 1 => format!("{verb} once"),
            Item::Outcome(verb) if count == 1 => verb.to_owned(),
            Item::Frequency(verb) | Item::Outcome(verb) => format!("{verb} {count} times"),
            Item::Ran(unit) => {
                let verb = if previous_ran { "" } else { "ran " };
                format!("{verb}{count} {unit}{suffix}")
            }
            Item::Server(server) => {
                let server = clean(server).replace(['\n', '\t'], " ");
                format!("{count} {server} call{suffix}")
            }
            Item::Other(summary) => {
                let summary = clean(summary).replace(['\n', '\t'], " ");
                if count == 1 {
                    summary
                } else {
                    format!("{summary} {count} times")
                }
            }
        };
        previous_ran = matches!(item, Item::Ran(_));
        let priority = match item {
            Item::Ran(_) => 0,
            Item::Read | Item::Frequency(_) | Item::Server(_) => 1,
            Item::Edited => 2,
            Item::Outcome(_) | Item::Other(_) => 3,
        };
        parts.push((priority, part));
    }
    if parts.is_empty() {
        return if inspected_git {
            "Checked Git"
        } else if entries
            .iter()
            .any(|entry| matches!(entry, Entry::Activity { .. }))
        {
            "Python"
        } else {
            "Commentary"
        }
        .into();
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
    toggle: ToolToggle,
) {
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
    if !timed {
        tool_label(document, &label, toggle);
        return;
    }
    let padding = " ".repeat(width - label.width() - duration.len());
    let dim = Style::default().dim();
    let mut row = Row::new(vec![
        decoration(&label, dim),
        decoration(&padding, Style::default()),
        decoration(&duration, dim),
    ]);
    row.tool_toggle = Some((0..row.spans[0].width, toggle));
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
