use super::{
    CancellationToken, Color, Command, Composer, Context, DraftStart, Entry, HIGHLIGHT_BACKGROUND,
    Instant, MessagePhase, Outcome, Paste, Prompt, Result, Row, Status, Style, ToolToggle, View,
    app, clean, io, is_work_start, markdown, prompt_preview, render_reply, work_block_end, work_ms,
};
impl View {
    pub(super) fn command(&self, command: Command) -> Result<()> {
        self.commands.send(command).context("The agent stopped")
    }

    pub(super) fn clear_composer(&mut self) {
        self.image_request = None;
        self.composer = Composer::default();
        self.recall = None;
    }

    pub(super) fn send(&mut self, prompt: Prompt) -> Result<()> {
        self.start_turn(Some(prompt))?;
        self.top = None;
        self.drag = None;
        Ok(())
    }

    fn start_turn(&mut self, prompt: Option<Prompt>) -> Result<()> {
        let cancel = CancellationToken::new();
        let steering = self.steering.clone();
        let command = match prompt {
            Some(prompt) => Command::Send {
                prompt,
                cancel: cancel.clone(),
                steering,
            },
            None => Command::Wake {
                cancel: cancel.clone(),
                steering,
            },
        };
        self.command(command)?;
        self.cancel = Some(cancel);
        self.status = Status::Working(Some("Waiting"));
        Ok(())
    }

    pub(super) fn stop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
            self.status = Status::Working(Some("Stopping"));
        }
    }

    fn push_entry(&mut self, entry: Entry) {
        match &entry {
            Entry::User { .. } => {
                self.work_started = Some(Instant::now());
                self.work_seconds = 0;
                self.persisted = true;
            }
            Entry::Assistant { commentary, .. } => {
                if !commentary {
                    self.work_started = None;
                }
                self.draft.clear();
                self.draft_phase = None;
            }
            _ => {}
        }
        self.history.push(entry);
        self.rebuild = true;
    }

    fn start_message(&mut self, phase: Option<MessagePhase>) {
        use MessagePhase::{Commentary, FinalAnswer};
        if phase == self.draft_phase {
            if phase == Some(Commentary) && !self.draft.is_empty() {
                self.draft.push_str("\n\n");
                self.dirty_draft = true;
            }
            return;
        }
        if phase.is_none() && !self.draft.is_empty() {
            return;
        }
        self.rebuild |= phase == Some(FinalAnswer) || self.draft_phase == Some(FinalAnswer);
        self.draft.clear();
        self.draft_phase = phase;
        self.dirty_draft = true;
    }

    pub(super) fn begin_rewind(&mut self, prompt_id: uuid::Uuid) -> Result<()> {
        self.command(Command::Rewind(prompt_id))?;
        self.recall = None;
        self.command_menu_hidden = true;
        self.top = None;
        self.drag = None;
        self.selecting = false;
        self.pressed_tool = None;
        self.scrollbar = super::Scrollbar::default();
        self.switching_chat = true;
        self.status = Status::Working(Some("Rewinding"));
        Ok(())
    }

    fn rewind(&mut self, rewound: crate::chat::Rewound) {
        let cut = self
            .history
            .iter()
            .rposition(
                |e| matches!(e, Entry::User {prompt_id, ..} if *prompt_id == rewound.prompt_id),
            )
            .expect("rewound prompt");
        self.history.truncate(cut);
        self.composer = Composer::from_prompt(rewound.draft);
        self.rebuild = true;
        self.expanded_tools.clear();
        self.collapsed_work.clear();
        self.draft.clear();
        self.draft_phase = None;
        self.flash = rewound
            .rebuilt_context
            .then(|| "Rebuilt context from earlier chat messages; tool results omitted".into());
    }

    fn finish_turn(&mut self, outcome: Outcome, output: &mut impl io::Write) -> Result<()> {
        self.switching_chat = false;
        if self.work_started.take().is_some() {
            self.rebuild = true;
        }
        let was_turn = self.cancel.take().is_some();
        if was_turn {
            self.collapse_last_work();
        }
        let next = self.steering.pending().pop_front();
        if let Some(prompt) = next {
            self.send(prompt)?;
        } else {
            self.status = match outcome {
                Outcome::Done => match self.history.last() {
                    Some(Entry::Assistant {
                        text,
                        commentary: false,
                        ..
                    }) if was_turn => Status::done(text),
                    _ => Status::Done(None),
                },
                Outcome::Cancelled => Status::Idle,
                Outcome::Failed => Status::Error,
            };
            if was_turn && std::env::var("TERM_PROGRAM").as_deref() == Ok("rex") {
                self.status.notify(output)?;
            }
        }
        Ok(())
    }

    fn switch_result(&mut self, result: Result<app::OpenedChat>) {
        match result {
            Ok(chat) => {
                let mut view = Self::new(
                    chat,
                    self.root.clone(),
                    std::mem::take(&mut self.models),
                    self.commands.clone(),
                    self.local_events.clone(),
                );
                view.picker.auth_url = self.picker.auth_url.take();
                view.picker.signing_in = self.picker.signing_in.take();
                *self = view;
            }
            Err(error) => {
                self.switching_chat = false;
                self.status = Status::Idle;
                self.flash = Some(format!("Could not open chat: {error:#}"));
            }
        }
    }

    fn paste_result(&mut self, request: uuid::Uuid, result: Result<Paste>) {
        if self.image_request == Some(request) {
            self.image_request = None;
            self.flash = None;
            match result {
                Ok(Paste::Recall(images)) => self.composer.set_images(images),
                Ok(Paste::Text(text)) => self.paste_text(&text),
                Ok(Paste::Image(bytes)) => {
                    self.recall = None;
                    self.composer.attach(bytes);
                }
                Err(error) => self.flash = Some(error.to_string()),
            }
        }
    }

    pub(super) fn on_agent(
        &mut self,
        event: app::Event,
        output: &mut impl io::Write,
    ) -> Result<()> {
        match event {
            app::Event::Background(task) => self.tasks.push(task),
            app::Event::Wake => {
                if !self.status.is_working() && !self.switching_chat {
                    self.start_turn(None)?;
                    self.work_started = Some(Instant::now());
                    self.work_seconds = 0;
                    self.rebuild = true;
                }
            }

            app::Event::Chats(result) => {
                self.saved_chats_load = false;
                if self.in_picker("/resume") {
                    self.finish_saved_chats(result);
                }
            }
            app::Event::Attached(id, result) => self.paste_result(id, result),
            app::Event::McpTools(name, generation, result) => {
                if self.in_picker("/mcp") {
                    self.picker.tools(&name, generation, result);
                }
            }
            app::Event::McpAuthUrl(url) => {
                self.picker.auth_url = Some(url);
                self.open_auth_url();
            }
            app::Event::McpAuth(name, message) => {
                if name.is_none() {
                    self.picker.auth_url = None;
                    if self.in_picker("/mcp") {
                        self.command_index = 0;
                    }
                }
                self.picker.signing_in = name;
                self.flash = Some(prompt_preview(&message, 256));
            }
            app::Event::Mcp(servers) => {
                if self.in_picker("/mcp") {
                    self.picker.servers = servers;
                }
            }
            app::Event::Models(models) => self.models = models,
            app::Event::Entry(entry) => self.push_entry(entry),
            app::Event::MessageStarted(phase) => self.start_message(phase),
            app::Event::Delta(text) => {
                self.draft.push_str(&text);
                self.dirty_draft = true;
            }
            app::Event::ClearDraft => {
                let had_draft = !self.draft.is_empty();
                let was_final = self.draft_phase == Some(MessagePhase::FinalAnswer);
                self.draft.clear();
                self.draft_phase = None;
                if had_draft || was_final {
                    self.rebuild = true;
                }
                self.dirty_draft = true;
            }
            app::Event::Status(status) => {
                if self
                    .cancel
                    .as_ref()
                    .is_none_or(|cancel| !cancel.is_cancelled())
                {
                    self.status = Status::Working(status);
                }
            }
            app::Event::Usage(usage) => self.usage = usage,

            app::Event::Settings { model, effort } => {
                if model.is_some() {
                    self.model_pending = false;
                } else {
                    self.pending_efforts.pop_front();
                }
                match effort {
                    Ok(effort) => {
                        if let Some(model) = model {
                            self.info.model = model;
                        }
                        self.effort = effort;
                        self.flash = None;
                    }
                    Err(error) => self.flash = Some(format!("{error:#}")),
                }
            }
            app::Event::MetricsError(error) => self.flash = Some(error),
            app::Event::Forked(id) => {
                self.persisted = true;
                self.info.id = id;
                self.top = None;
            }
            app::Event::ChatResult(result) => self.switch_result(*result),
            app::Event::Rewound(rewound) => self.rewind(rewound),
            app::Event::Finished(outcome) => self.finish_turn(outcome, output)?,
        }
        Ok(())
    }

    fn collapse_last_work(&mut self) {
        let Some(last) = (0..self.history.len())
            .rev()
            .take_while(|&i| !matches!(self.history[i], Entry::User { .. }))
            .find(|&i| is_work_start(&self.history, i))
        else {
            return;
        };
        let mut start = last;
        while start > 0 && is_work_start(&self.history, start - 1) {
            start -= 1;
        }
        let toggle = if self.has_commentary(start, last + 1) {
            ToolToggle::Work(start)
        } else {
            ToolToggle::Group(start)
        };
        self.rebuild |= self.expanded_tools.remove(&toggle);
    }

    fn work_is_unsettled(&self, end: usize) -> bool {
        self.work_started.is_some()
            && self.draft_phase != Some(MessagePhase::FinalAnswer)
            && self.history[end..]
                .iter()
                .all(|entry| matches!(entry, Entry::Notice { .. }))
    }

    pub(super) fn is_work_open(&self, start: usize, end: usize) -> bool {
        if self.work_is_unsettled(end) {
            !self.collapsed_work.contains(&start)
        } else {
            self.expanded_tools.contains(&ToolToggle::Work(start))
        }
    }

    pub(super) fn toggle_tool(&mut self, toggle: ToolToggle) {
        if let ToolToggle::Work(start) = toggle
            && self.work_is_unsettled(work_block_end(&self.history, start))
        {
            if !self.collapsed_work.remove(&start) {
                self.collapsed_work.insert(start);
            }
        } else if !self.expanded_tools.remove(&toggle) {
            self.expanded_tools.insert(toggle);
        }
        self.rebuild = true;
    }

    pub(super) fn live_commentary(&self, end: usize) -> bool {
        end == self.history.len()
            && self.draft_phase == Some(MessagePhase::Commentary)
            && !self.draft.is_empty()
    }

    pub(super) fn has_commentary(&self, start: usize, end: usize) -> bool {
        self.live_commentary(end) || self.history[start..end].iter().any(|entry| {
            matches!(entry, Entry::Assistant { text, .. } if !clean(text).trim().is_empty())
        })
    }

    pub(super) fn render_draft(&mut self, width: usize) {
        self.timeline.rows.truncate(self.draft_start.rows);
        self.timeline.copied.truncate(self.draft_start.copied);
        let start = self.draft_start.entry;
        let end = self.history.len();
        if start < end || self.live_commentary(end) {
            self.draw_work_block(width, start, end, self.work_seconds);
        }
        if !self.draft.is_empty() && !self.live_commentary(end) {
            let (text, clipped) = super::work::preview_draft(&self.draft);
            render_reply(&mut self.timeline, text, width, clipped);
        }
    }

    pub(super) fn update_chat(&mut self, width: usize) {
        self.timeline = super::Timeline::default();
        let mut index = 0;
        while index < self.history.len() {
            if is_work_start(&self.history, index) {
                let end = work_block_end(&self.history, index);
                let seconds = if end == self.history.len() && self.work_started.is_some() {
                    if self.draft_phase != Some(MessagePhase::FinalAnswer) {
                        break;
                    }
                    self.work_seconds
                } else {
                    let next = matches!(self.history.get(end), Some(Entry::Assistant { .. }));
                    work_ms(&self.history[index..end + usize::from(next)]) / 1000
                };
                self.draw_work_block(width, index, end, seconds);
                index = end;
                continue;
            }

            match &self.history[index] {
                Entry::User { text, .. } => {
                    if self
                        .timeline
                        .rows
                        .last()
                        .is_some_and(|row| !row.spans.is_empty())
                    {
                        self.timeline.rows.push(Row::default());
                    }

                    let first = self.timeline.rows.len();
                    self.timeline.plain(
                        &clean(text),
                        width,
                        Style::default().fg(Color::White),
                        Some(HIGHLIGHT_BACKGROUND),
                    );
                    self.timeline
                        .prompt_rows
                        .push(first..self.timeline.rows.len());
                }
                Entry::Assistant { text, .. } => {
                    markdown::render(&mut self.timeline, &clean(text), width);
                }
                Entry::Rewind { .. } => {}
                Entry::Notice { text } => {
                    self.timeline
                        .ui(&super::single_line(text), Style::default().dim());
                }
                Entry::Activity { .. } | Entry::TranscriptEdit { .. } => unreachable!(),
            }
            index += 1;
        }
        self.draft_start = DraftStart {
            entry: index,
            rows: self.timeline.rows.len(),
            copied: self.timeline.copied.len(),
        };
        self.dirty_draft = true;
    }
}
