use super::*;
use ratatui::widgets::Widget as _;

fn skipping_interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

impl View {
    #[must_use]
    pub fn new(
        chat: app::OpenedChat,
        root: PathBuf,
        models: Vec<Model>,
        commands: UnboundedSender<Command>,
        local_events: tokio::sync::mpsc::WeakUnboundedSender<app::Event>,
    ) -> Self {
        let app::OpenedChat {
            persisted,
            info,
            history,
            effort,
            usage,
            command_items,
        } = chat;
        Self {
            persisted,
            info,
            root,
            effort,
            models,
            model_pending: false,
            switching_chat: false,
            picker: picker::Picker::default(),
            saved_chats: None,
            saved_chats_load: false,
            pending_efforts: VecDeque::new(),
            history,
            usage,
            commands,
            local_events,
            rebuild: true,
            draft: String::new(),
            draft_phase: None,
            composer: Composer::default(),
            recall: None,
            image_request: None,
            status: Status::Idle,
            flash: None,
            cancel: None,
            steering: Steering::default(),
            tasks: Vec::new(),
            overlay: None,
            last_escape: None,
            last_click: None,
            command_items,
            command_index: 0,
            command_menu_hidden: false,
            drag: None,
            selecting: false,
            pressed_tool: None,
            expanded_tools: HashSet::new(),
            collapsed_work: HashSet::new(),
            timeline: Timeline::default(),
            dirty_draft: false,
            draft_start: DraftStart::default(),
            work_started: None,
            work_seconds: 0,
            chat: Rect::default(),
            top: None,
            scroll: 0,
            max_scroll: 0,
            scrollbar: Scrollbar::default(),
        }
    }

    pub(super) async fn run(
        &mut self,
        terminal: &mut Screen,
        mut events: UnboundedReceiver<app::Event>,
        program_resume: Option<&ProgramResume>,
    ) -> Result<Exit> {
        let mut input = EventStream::new();
        let mut hangup = signal(SignalKind::hangup())?;
        let mut terminal_check = skipping_interval(Duration::from_millis(250));
        let mut redraw = skipping_interval(Duration::from_millis(33));
        let mut interactive = skipping_interval(Duration::from_nanos(1_000_000_000 / 120));
        let mut fast = false;
        let mut selection_scroll = skipping_interval(Duration::from_millis(50));

        let mut dirty = true;
        let mut reported = None;

        if self.persisted
            && let Some(program_resume) = program_resume
        {
            program_resume.report(terminal.backend(), &self.info, &self.root);
        }

        loop {
            if reported.as_ref() != Some(&self.status) {
                self.status.write_to(terminal.backend())?;
                reported = Some(self.status.clone());
            }
            let selection_step = self.selection_scroll_step();
            let prompt_scroll = self.composer.drag_scroll_step();
            let scrollbar_hide = self.scrollbar.hide_at;
            let redraw_timer = if fast { &mut interactive } else { &mut redraw };
            tokio::select! {
                _ = hangup.recv() => return Ok(Exit::Disconnected),
                _ = terminal_check.tick() => {
                    self.tick_timers(&mut dirty);
                    // A pane can disappear without delivering SIGHUP or a Crossterm event.
                    if terminal_disconnected()? {
                        return Ok(Exit::Disconnected);
                    }
                }
                event = input.next() => {
                    let Some(event) = event.transpose()? else { return Ok(Exit::Disconnected) };
                    if let Event::Mouse(mouse) = event && mouse.kind == MouseEventKind::Moved {
                        if !self.hover_scrollbar((mouse.column,mouse.row).into()) { continue; }
                    } else if !self.on_input(event)? { return Ok(Exit::Quit); }
                    dirty = true;
                    fast = true;
                }
                event = events.recv() => {
                    let previous_id = self.persisted.then_some(self.info.id);
                    self.on_agent(event.context("The agent stopped unexpectedly")?, terminal.backend())?;
                    if self.persisted.then_some(self.info.id) != previous_id
                        && let Some(program_resume) = program_resume
                    {
                        if self.persisted {
                            program_resume.report(terminal.backend(), &self.info, &self.root);
                        } else {
                            program_resume.clear(terminal.backend());
                        }
                    }
                    dirty = true;
                }
                _ = selection_scroll.tick(), if selection_step.is_some() || prompt_scroll.is_some() => {
                    if let Some((top, row, column)) = selection_step {
                        self.set_scroll_target(top);
                        self.extend_selection(row, column);
                    } else if let Some(direction) = prompt_scroll {
                        self.composer.scroll_drag(direction);
                    }
                    dirty = true;
                    fast = true;
                }
                () = async {
                    tokio::time::sleep_until(scrollbar_hide.expect("guarded scrollbar hide deadline")).await;
                }, if scrollbar_hide.is_some() => {
                    self.scrollbar.hide_at = None;
                    dirty=true;
                }
                _ = redraw_timer.tick(), if dirty => {
                    terminal.draw(|frame, links| self.draw(frame, links))?;
                    dirty = false;
                    fast = false;
                }
            }
        }
    }

    fn tick_timers(&mut self, dirty: &mut bool) {
        let count = self.tasks.len();
        self.tasks.retain(|job| !job.task.is_finished());
        if let Some(Overlay::Tasks(index)) = &mut self.overlay {
            *index = (*index).min(self.tasks.len().saturating_sub(1));
        }
        *dirty |= count != self.tasks.len() || matches!(self.overlay, Some(Overlay::Tasks(_)));
        if let Some(started) = self.work_started
            && self.draft_phase != Some(MessagePhase::FinalAnswer)
            && (self.draft.is_empty() || self.draft_phase == Some(MessagePhase::Commentary))
            && started.elapsed().as_secs() != self.work_seconds
        {
            self.work_seconds = started.elapsed().as_secs();
            self.dirty_draft = true;
            *dirty = true;
        }
    }

    pub(super) fn draw(&mut self, frame: &mut Frame, links: &mut Links) -> Option<Position> {
        let area = frame.area();
        let input_height = self.composer.height(area.width);
        let separator = u16::from(area.height >= input_height + 3);
        let pending = self.steering.pending();
        // Without a steer, the separator is a trailing transcript row. It
        // scrolls out with the latest messages without resizing the region.
        let gap = if pending.is_empty() { 0 } else { separator };
        let trailing_gap = usize::from(separator - gap);
        let matches = self.command_matches();
        let menu_height = area
            .height
            .saturating_sub(input_height + separator + 2)
            .min(super::cell(matches.len().min(6)));
        let steering_height = area
            .height
            .saturating_sub(input_height + gap + menu_height + 2)
            .min(super::cell(pending.len().min(3)));
        let [chat, _, steering, input, menu, footer] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(gap),
            Constraint::Length(steering_height),
            Constraint::Length(input_height),
            Constraint::Length(menu_height),
            Constraint::Length(1),
        ])
        .areas(area);
        for (index, prompt) in pending
            .iter()
            .take(usize::from(steering_height))
            .enumerate()
        {
            let row = Rect::new(
                steering.x,
                steering.y + super::cell(index),
                steering.width,
                1,
            );
            let preview = clean(prompt.text.lines().next().unwrap_or_default());
            frame.render_widget(Line::from(format!("Steering: {preview}")).dim(), row);
        }
        drop(pending);
        self.draw_command_menu(frame, menu, &matches);

        if self.rebuild || self.chat.width != chat.width {
            self.update_chat(chat.width.into());
            self.rebuild = false;
        }
        if self.dirty_draft {
            self.render_draft(chat.width.into());
            self.dirty_draft = false;
        }
        self.chat = chat;
        self.max_scroll = self
            .timeline
            .rows
            .len()
            .saturating_add(trailing_gap)
            .saturating_sub(usize::from(chat.height));
        if !self.scrollable() {
            self.scrollbar = Scrollbar::default();
        }
        self.scroll = self.scroll_target();
        self.draw_chat(frame.buffer_mut(), links, chat, self.scroll);
        let cursor = self
            .composer
            .draw(frame.buffer_mut(), input, self.overlay.is_none());
        draw_footer(frame.buffer_mut(), footer, self);
        if let Some(overlay) = self.overlay {
            self.draw_overlay(frame, links, chat, overlay);
        }
        cursor
    }

    fn prompt_at(&self, top: usize) -> Option<&Range<usize>> {
        if self.chat.height < 3 {
            return None;
        }
        let prompts = &self.timeline.prompt_rows;
        let index = prompts.partition_point(|prompt| prompt.start <= top);
        prompts.get(index.checked_sub(1)?)
    }

    pub(super) fn sticky_prompt(&self, top: usize) -> Option<&Range<usize>> {
        self.prompt_at(top).filter(|prompt| prompt.start < top)
    }

    fn draw_chat(&self, buffer: &mut Buffer, links: &mut Links, area: Rect, first: usize) {
        if area.is_empty() {
            return;
        }

        // Substitute one row, never insert one: the rest of the transcript
        // keeps its scroll coordinates even at the exact handoff.
        for (y, row) in (area.top()..area.bottom()).zip(self.timeline.rows.iter().skip(first)) {
            let header = if y == self.chat.top() {
                self.sticky_prompt(first)
            } else {
                None
            };
            let row = header.map_or(row, |prompt| &self.timeline.rows[prompt.start]);
            let start = buffer.index_of(area.x, y);
            let row_links = &mut links[start..start + usize::from(area.width)];
            let clipped =
                header.is_some_and(|prompt| prompt.len() > 1 && prompt.start < self.scroll);
            let width = area.width - u16::from(clipped);
            row.draw(
                buffer,
                Rect::new(area.x, y, width, 1),
                row_links,
                &self.timeline.copied,
                self.selection().filter(|_| header.is_none()),
            );
            if clipped {
                let end = row.spans.iter().map(|span| span.width).sum();
                let style = Style::default().fg(Color::White).bg(HIGHLIGHT_BACKGROUND);
                buffer.set_style(Rect::new(area.right() - 1, y, 1, 1), style);
                buffer.set_string(area.x + cell(end).min(width), y, "…", style);
            }
            if header.is_some() {
                row_links.fill(None);
            }
        }
        self.draw_scrollbar(buffer, links);
    }

    fn draw_command_menu(&self, frame: &mut Frame, area: Rect, items: &[Completion]) {
        if area.is_empty() {
            return;
        }
        let visible = usize::from(area.height);
        let selected = self.command_index.min(items.len().saturating_sub(1));
        let start = (selected + 1).saturating_sub(visible);
        let name_width = if self
            .command_prefix()
            .is_some_and(|p| p.contains(char::is_whitespace))
        {
            items.iter().map(|item| item.label.len()).max()
        } else {
            self.command_items.iter().map(CommandItem::name_width).max()
        }
        .unwrap_or(0)
        .min(usize::from(area.width) / 2);

        for index in 0..visible {
            let item = &items[start + index];
            let row = Rect::new(area.x, area.y + super::cell(index), area.width, 1);
            if index + start == selected {
                frame.buffer_mut().set_style(
                    row,
                    Style::default().fg(Color::White).bg(HIGHLIGHT_BACKGROUND),
                );
            }

            if let Some(detail) = &item.detail {
                let size = Line::from(detail.as_str()).dim().right_aligned();
                let [name, detail] = Layout::horizontal([
                    Constraint::Fill(1),
                    Constraint::Length(super::cell(size.width())),
                ])
                .spacing(2)
                .areas(row);
                frame.render_widget(Line::from(item.label.as_str()), name);
                frame.render_widget(size, detail);
                continue;
            }

            let name = format!("{:<name_width$.name_width$}  ", item.label);
            let description = clean(&item.description).dim();
            frame.render_widget(Line::from(vec![name.into(), description]), row);
        }
    }

    fn status_line(&self) -> String {
        let effort = self.selected_effort();
        let input = (self.usage.model == self.info.model && self.usage.last_input > 0)
            .then_some(self.usage.last_input);
        let context_window = self
            .current_model()
            .and_then(|model| model.context_window)
            .filter(|limit| *limit > 0);
        let context = match (input, context_window) {
            (Some(input), Some(limit)) => {
                let percent = crate::chat::percent(input, limit);
                format!("{percent}%/{}", tokens(limit))
            }
            (None, Some(limit)) => format!("?/{}", tokens(limit)),
            (Some(input), None) => format!("{} context", tokens(input)),
            (None, None) => "context pending".into(),
        };
        let mut parts = vec![self.info.model.clone(), effort.into(), context];
        if self.top.is_some() {
            parts.push("Ctrl+End latest".into());
        }
        if let Some(flash) = &self.flash {
            parts.push(flash.clone());
        }
        clean(&parts.join(" "))
    }

    fn task_rows(&self, selected: usize, max_rows: usize) -> Vec<Line<'static>> {
        let mut rows = Vec::new();
        if self.tasks.is_empty() {
            rows.push(Line::from("No background tasks"));
        }
        for (index, task) in self
            .tasks
            .iter()
            .enumerate()
            .skip((selected + 1).saturating_sub(max_rows))
        {
            let state = if task.cancel.is_cancelled() {
                "Stopping "
            } else {
                ""
            };
            let line = Line::from(format!(
                "#{} {state}{}",
                task.id,
                prompt_preview(&task.code, 70)
            ));
            rows.push(if index == selected {
                line.reversed()
            } else {
                line
            });
        }
        if let Some(task) = self.tasks.get(selected) {
            let output = task.capture.preview();
            let available = max_rows.saturating_sub(rows.len());
            let tail = output.lines().rev().take(available).collect::<Vec<_>>();
            rows.extend(
                tail.into_iter()
                    .rev()
                    .map(|line| Line::from(clean(line)).dim()),
            );
        }
        rows
    }

    fn draw_overlay(&self, frame: &mut Frame, links: &mut Links, chat: Rect, overlay: Overlay) {
        if chat.height < 3 || chat.width < 4 {
            return;
        }
        let width = chat.width.min(76);
        let max_rows = usize::from(chat.height - 2).min(14);
        let (title, rows) = match overlay {
            Overlay::Tasks(selected) => {
                let rows = self.task_rows(selected, max_rows);
                (" Tasks   ↑/↓ select   x stop   Esc close ", rows)
            }
            Overlay::Help => (
                " Keys ",
                vec![
                    Line::from("Enter send    Shift+Enter / Ctrl+J newline"),
                    Line::from("Esc stop    F10 quit"),
                    Line::from("Ctrl+C copy selection, clear draft or quit if empty"),
                    Line::from("Drag or double-click to select and copy on release"),
                    Line::from("Use terminal shortcuts to open web links and paste text"),
                    Line::from("Ctrl+V pastes from the host; drop an image file to attach"),
                    Line::from("Page Up / Down scroll    Ctrl+End latest    Up / Down recall"),
                    Line::from("/ opens the command menu    Shift+Tab cycles reasoning effort"),
                ],
            ),
            Overlay::Session => {
                let usage = &self.usage;
                let mut rows = vec![
                    Line::from(self.info.id.to_string()),
                    Line::from(clean(&self.info.cwd.display().to_string())),
                    Line::from(format!(
                        "{} input, {} output tokens",
                        usage.total_input, usage.total_output
                    )),
                ];
                let reported = usage.cache_reported_input;
                if reported > 0 {
                    let cached = usage.total_cached;
                    let fresh = reported.saturating_sub(cached);
                    let percent = crate::chat::percent(cached, reported);
                    rows.push(Line::from(format!(
                        "{cached} cached ({percent}%), {fresh} fresh"
                    )));
                    if reported < usage.total_input {
                        rows.push(Line::from(format!(
                            "Cache data available for {reported} input tokens"
                        )));
                    }
                } else if usage.total_input > 0 {
                    rows.push(Line::from("Cache data unavailable"));
                }
                (" Session ", rows)
            }
        };
        let height = (super::cell(rows.len().min(max_rows)) + 2).min(chat.height);
        let area = Rect::new(
            chat.x + (chat.width - width) / 2,
            chat.y + (chat.height - height) / 2,
            width,
            height,
        );
        for y in area.top()..area.bottom() {
            let start = frame.buffer_mut().index_of(area.x, y);
            links[start..start + usize::from(area.width)].fill(None);
        }

        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(Text::from(rows)).block(Block::bordered().title(title)),
            area,
        );
    }
}

fn tokens(count: u64) -> String {
    if count < 1000 {
        count.to_string()
    } else if count.is_multiple_of(1000) {
        format!("{}k", count / 1000)
    } else {
        let n = count.saturating_add(50) / 100;
        format!("{}.{}k", n / 10, n % 10)
    }
}

fn draw_footer(buffer: &mut Buffer, footer: Rect, view: &View) {
    let details_text = view.status_line();
    let tasks = view.tasks.len();
    let activity = match &view.status {
        Status::Working(Some(label)) => *label,
        _ => "",
    };
    let mut activity = Line::from(activity);
    if tasks > 0 {
        let suffix = if tasks == 1 { "" } else { "s" };
        let gap = if activity.width() == 0 { "" } else { "  " };
        let count = format!("{tasks} background task{suffix}{gap}");
        if details_text.width() + count.width() + activity.width() < usize::from(footer.width) {
            activity.spans.insert(0, count.into());
        }
    }
    let activity = activity.dim().right_aligned();
    let [details, label] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(super::cell(activity.width())),
    ])
    .spacing(u16::from(activity.width() > 0))
    .areas(footer);
    Line::from(details_text).dim().render(details, buffer);
    activity.render(label, buffer);
}
