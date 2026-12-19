use super::{
    Builtin, CancellationToken, ChatPosition, Color, Command, Composer, Context, Entry,
    HIGHLIGHT_BACKGROUND, Instant, MessagePhase, Outcome, Paste, Prompt, Result, Row, Status,
    Style, ToolToggle, View, agent, clean, io, is_work_start, markdown, prompt_preview,
    render_reply, work_block_end, work_ms,
};
impl View {
    pub(super) fn clear_composer(&mut self) {
        self.image_request = None;
        self.composer = Composer::default();
        self.recalled = None;
        self.unsent = None;
    }

    pub(super) fn send(&mut self, prompt: Prompt) -> Result<()> {
        let cancel = CancellationToken::new();
        self.commands
            .send(Command::Send {
                prompt,
                cancel: cancel.clone(),
                steering: self.steering.clone(),
            })
            .context("The agent stopped")?;
        self.prompt_draw_pending = true;
        self.cancel = Some(cancel);
        self.status = Status::Working(Some("Waiting"));
        self.top = None;
        self.drag = None;
        Ok(())
    }

    pub(super) fn stop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
            self.prompt_draw_pending = true;
            self.status = Status::Working(Some("Stopping"));
        }
    }

    fn push_entry(&mut self, entry: Entry) {
        let settles = matches!(
            entry,
            Entry::User { .. }
                | Entry::Assistant {
                    commentary: false,
                    ..
                }
        );
        if settles {
            self.work_started = None;
            self.settle_trailing_work();
        }
        if matches!(entry, Entry::Assistant { .. }) {
            self.draft.clear();
            self.draft_phase = None;
        }
        let prompt = matches!(entry, Entry::User { .. });
        if prompt {
            self.prompt_draw_pending = false;
            self.work_started = Some(Instant::now());
            self.work_seconds = 0;
            self.persisted = true;
            self.prompt_entries.push(ChatPosition {
                entry: self.history.len(),
                ..ChatPosition::default()
            });
        }
        self.history.push(entry);
        if prompt {
            self.refresh_history();
        }
    }

    fn start_message(&mut self, phase: Option<MessagePhase>) {
        if phase == Some(MessagePhase::FinalAnswer) {
            if self.draft_phase != Some(MessagePhase::FinalAnswer) {
                self.settle_trailing_work();
                self.draft.clear();
                self.draft_phase = phase;
                self.dirty_draft = true;
            }
        } else if phase == Some(MessagePhase::Commentary) {
            if !self.draft.is_empty() && self.draft_phase == Some(MessagePhase::Commentary) {
                self.draft.push_str("\n\n");
                self.dirty_draft = true;
            } else if self.draft_phase != Some(MessagePhase::Commentary) {
                if self.draft_phase == Some(MessagePhase::FinalAnswer) {
                    self.relayout_trailing_work();
                }
                self.draft.clear();
                self.draft_phase = phase;
                self.dirty_draft = true;
            }
        } else if self.draft.is_empty() {
            if self.draft_phase == Some(MessagePhase::FinalAnswer) {
                self.relayout_trailing_work();
            }
            self.draft_phase = None;
        }
    }

    pub(super) fn begin_rewind(&mut self, prompt: usize) -> Result<()> {
        let Entry::User {
            text,
            images,
            prompt_id,
            ..
        } = &self.history[self.prompt_entries[prompt].entry]
        else {
            unreachable!("prompt positions only reference user entries");
        };
        self.commands
            .send(Command::Rewind(*prompt_id))
            .context("The agent stopped")?;
        let draft = Composer::rewind_preview(text, images);
        self.pending_rewind = Some(super::PendingRewind {
            prompt,
            previous: std::mem::replace(&mut self.composer, draft),
        });
        self.recalled = None;
        self.unsent = None;
        self.command_menu_hidden = true;
        self.top = None;
        self.drag = None;
        self.selecting = false;
        self.pressed_tool = None;
        self.scrollbar.clear();
        self.status = Status::Working(Some("Rewinding"));
        Ok(())
    }

    fn rewind(&mut self, rewound: agent::Rewound) {
        let pending = self.pending_rewind.take().expect("requested rewind");
        let prompt = pending.prompt;
        let cut = self.prompt_entries[prompt];
        self.history.truncate(cut.entry);
        self.prompt_entries.truncate(prompt);
        // Only rendered prompts have a row and copy-buffer offset. Recheck the
        // preceding work block in case removing this prompt makes it live again.
        if cut.entry < self.draft_start.entry {
            self.work_blocks.truncate(
                self.work_blocks
                    .partition_point(|block| block.entry < cut.entry),
            );
            self.draft_start = cut;
            self.queue_relayout(cut);
        }
        // Keep edits made while the agent was restoring the session.
        self.composer.resolve_images(rewound.draft.images);
        // Rewind resets expansions. Rows before the first changed block are still valid.
        let first_expanded = self.expanded_tools.drain().map(ToolToggle::entry).min();
        if let Some(index) = first_expanded
            && let Some(block) = self.work_block_containing(index)
        {
            self.queue_relayout(block);
        }
        self.collapsed_work.clear();
        self.draft.clear();
        self.draft_phase = None;
        self.flash = rewound
            .rebuilt_context
            .then(|| "Rebuilt context from earlier chat messages; tool results omitted".into());
    }

    fn finish_turn(&mut self, outcome: Outcome, output: &mut impl io::Write) -> Result<()> {
        self.prompt_draw_pending = false;
        // A failed rewind has no Rewound event. Keep any edits to the preview.
        if let Some(pending) = self.pending_rewind.take()
            && let Entry::User { text, .. } =
                &self.history[self.prompt_entries[pending.prompt].entry]
        {
            if self.composer.unchanged_preview(text) {
                self.composer = pending.previous;
            } else {
                self.composer.resolve_images(Vec::new());
            }
        }
        if self.work_started.take().is_some() {
            self.relayout_trailing_work();
        }
        let was_turn = self.cancel.take().is_some();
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

    fn switch_result(&mut self, result: Result<agent::OpenedChat, String>) {
        match result {
            Ok(chat) => {
                let mut view = Self::new(
                    chat,
                    self.root.clone(),
                    std::mem::take(&mut self.models),
                    self.commands.clone(),
                );
                view.picker.auth_url = self.picker.auth_url.take();
                view.picker.signing_in = self.picker.signing_in.take();
                view.picker.monitors = std::mem::take(&mut self.picker.monitors);
                *self = view;
            }
            Err(error) => {
                self.switching_chat = false;
                self.status = Status::Idle;
                self.flash = Some(format!("Could not open chat: {error:#}"));
            }
        }
    }

    fn paste_result(&mut self, request: uuid::Uuid, result: Result<Paste, String>) {
        if self.image_request == Some(request) {
            self.image_request = None;
            self.flash = None;
            match result {
                Ok(Paste::Text(text)) => self.paste_text(&text),
                Ok(Paste::Image(bytes)) => {
                    self.recalled = None;
                    self.unsent = None;
                    self.composer.attach(bytes);
                }
                Err(error) => self.flash = Some(error),
            }
            self.refresh_history();
        }
    }

    fn recall_result(&mut self, request: uuid::Uuid, result: Result<Vec<agent::Image>, String>) {
        if self.image_request == Some(request) {
            self.image_request = None;
            self.flash = None;
            match result {
                Ok(images) => self.composer.set_images(images),
                Err(error) => self.flash = Some(error),
            }
        }
    }

    fn finish_task(&mut self, id: u64) {
        self.tasks.retain(|task| task.id != id);
        if let Some(super::Overlay::Tasks(index)) = &mut self.overlay {
            *index = (*index).min(self.tasks.len().saturating_sub(1));
        }
    }

    pub(super) fn on_agent(
        &mut self,
        event: agent::Event,
        output: &mut impl io::Write,
    ) -> Result<()> {
        match event {
            agent::Event::Background(task) => self.tasks.push(task),
            agent::Event::TaskFinished(id) => self.finish_task(id),
            agent::Event::Chats(result) => {
                self.saved_chats_load = false;
                if self.resume_argument().is_some() {
                    self.finish_saved_chats(result.map_err(anyhow::Error::msg));
                }
            }
            agent::Event::RecallImages(id, result) => self.recall_result(id, result),
            agent::Event::Attached(id, result) => self.paste_result(id, result),
            agent::Event::McpTools(name, generation, result) => {
                if self.in_picker(Builtin::Mcp) {
                    self.picker.tools(name, generation, result);
                }
            }
            agent::Event::McpAuthUrl(url) => {
                self.picker.auth_url = Some(url);
                self.open_auth_url();
            }
            agent::Event::McpAuth(name, message) => {
                if name.is_none() {
                    self.picker.auth_url = None;
                    if self.in_picker(Builtin::Mcp) {
                        self.command_index = 0;
                    }
                }
                self.picker.signing_in = name;
                self.flash = Some(prompt_preview(&message, 256));
            }
            agent::Event::Mcp(monitors) => {
                self.picker.monitors = monitors;
                if self.in_picker(Builtin::Mcp) {
                    self.picker.load();
                }
            }
            agent::Event::Models(models) => self.models = models,
            agent::Event::Entry(entry) => self.push_entry(entry),
            agent::Event::MessageStarted(phase) => self.start_message(phase),
            agent::Event::Delta(text) => {
                let was_empty = self.draft.is_empty();
                self.draft.push_str(&text);
                if was_empty && !self.draft.is_empty() {
                    self.relayout_trailing_work();
                }
                self.dirty_draft = true;
            }
            agent::Event::ClearDraft => {
                let had_draft = !self.draft.is_empty();
                let was_final = self.draft_phase == Some(MessagePhase::FinalAnswer);
                self.draft.clear();
                self.draft_phase = None;
                if had_draft || was_final {
                    self.relayout_trailing_work();
                }
                self.dirty_draft = true;
            }
            agent::Event::Status(status) => {
                if self
                    .cancel
                    .as_ref()
                    .is_none_or(|cancel| !cancel.is_cancelled())
                {
                    self.status = Status::Working(status);
                }
            }
            agent::Event::Usage(usage) => self.usage = usage,

            agent::Event::ModelChanged { model, effort } => {
                self.info.model = model;
                self.effort = effort;
                self.model_pending = false;
                self.flash = None;
            }
            agent::Event::EffortChanged(effort) => {
                self.effort = effort;
                self.pending_efforts.pop_front();
                self.flash = None;
            }
            agent::Event::SettingsError { model, message } => {
                if model {
                    self.model_pending = false;
                } else {
                    self.pending_efforts.pop_front();
                }
                self.flash = Some(message);
            }
            agent::Event::MetricsError(error) => self.flash = Some(error),
            agent::Event::Forked(id) => {
                self.persisted = true;
                self.info.id = id;
                self.top = None;
            }
            agent::Event::ChatResult(result) => self.switch_result(*result),
            agent::Event::Rewound(rewound) => self.rewind(rewound),
            agent::Event::Finished(outcome) => self.finish_turn(outcome, output)?,
        }
        Ok(())
    }

    fn queue_relayout(&mut self, block: ChatPosition) {
        if self
            .relayout_from
            .is_none_or(|start| block.entry < start.entry)
        {
            self.relayout_from = Some(block);
        }
    }

    fn work_block_containing(&self, index: usize) -> Option<ChatPosition> {
        let position = self
            .work_blocks
            .partition_point(|block| block.entry <= index);
        let block = *position
            .checked_sub(1)
            .and_then(|pos| self.work_blocks.get(pos))?;
        (index < work_block_end(&self.history, block.entry)).then_some(block)
    }

    pub(super) fn work_is_unsettled(&self, end: usize) -> bool {
        self.draft_phase != Some(MessagePhase::FinalAnswer)
            && self.history[end..]
                .iter()
                .all(|entry| matches!(entry, Entry::Notice { .. }))
    }

    pub(super) fn is_work_open(&self, start: usize, unsettled: bool) -> bool {
        if unsettled {
            !self.collapsed_work.contains(&start)
        } else {
            self.expanded_tools.contains(&ToolToggle::Work(start))
        }
    }

    pub(super) fn toggle_tool(&mut self, toggle: ToolToggle) {
        let index = toggle.entry();
        let block = self.work_block_containing(index);
        let start = block.map_or(index, |block| block.entry);
        let live = self.work_is_unsettled(work_block_end(&self.history, start));
        // Live commentary is open by default. Inspecting a call pins it open after completion.
        if live && matches!(toggle, ToolToggle::Work(_)) {
            if !self.collapsed_work.remove(&start) {
                self.collapsed_work.insert(start);
                self.expanded_tools.remove(&toggle);
            }
        } else if !self.expanded_tools.remove(&toggle) {
            self.expanded_tools.insert(toggle);
            if live {
                self.expanded_tools.insert(ToolToggle::Work(start));
            }
        }
        if let Some(block) = block {
            self.queue_relayout(block);
        } else {
            self.dirty_draft = true;
        }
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

    pub(super) fn relayout_trailing_work(&mut self) {
        if let Some(block) = self.work_blocks.last().copied() {
            let end = work_block_end(&self.history, block.entry);
            if self.history[end..]
                .iter()
                .all(|entry| matches!(entry, Entry::Notice { .. }))
            {
                self.queue_relayout(block);
            }
        }
    }

    fn settle_trailing_work(&mut self) {
        let Some(block) = self.work_blocks.last().copied() else {
            return;
        };
        let end = work_block_end(&self.history, block.entry);
        if !self.work_is_unsettled(end) {
            return;
        }
        if self.has_commentary(block.entry, end) && self.is_work_open(block.entry, true) {
            let block_end_row = if self.draft_phase == Some(MessagePhase::Commentary) {
                self.timeline.rows.len()
            } else {
                self.draft_start.rows
            };
            let viewport_end = self.scroll.saturating_add(usize::from(self.chat.height));
            if self.top.is_some() && block.rows < viewport_end && block_end_row > self.scroll {
                self.expanded_tools.insert(ToolToggle::Work(block.entry));
            }
        }
        self.queue_relayout(block);
    }

    pub(super) fn render_draft(&mut self, width: usize) {
        const PREVIEW_BYTES: usize = 16 * 1024;
        self.draft_start.truncate(&mut self.timeline);
        if self.draft.is_empty() {
            return;
        }

        // shortcut: only the latest part is shown until the complete reply is committed.

        let start = self
            .draft
            .ceil_char_boundary(self.draft.len().saturating_sub(PREVIEW_BYTES));

        if self.draft_phase == Some(MessagePhase::Commentary) {
            let trailing =
                self.work_blocks.last().copied().filter(|block| {
                    work_block_end(&self.history, block.entry) == self.history.len()
                });
            let work_start = trailing.map_or(self.history.len(), |block| block.entry);
            let toggle = ToolToggle::Work(work_start);
            let open = self.is_work_open(work_start, true);
            if trailing.is_none() {
                work_header(
                    &mut self.timeline,
                    &[],
                    width,
                    toggle,
                    open,
                    self.work_seconds,
                );
            }
            if !open {
                return;
            }

            let segment = draw_commentary(
                &mut self.timeline,
                width,
                toggle,
                &self.draft[start..],
                trailing.is_some(),
                start != 0,
            );
            close_rail(&mut self.timeline.rows[segment..], width);
        } else {
            render_reply(&mut self.timeline, &self.draft[start..], width, start != 0);
        }
    }

    pub(super) fn update_chat(&mut self, width: usize) -> usize {
        let mut start = self.relayout_from.take().unwrap_or(self.draft_start);
        if start.entry == self.draft_start.entry
            && let Some(block) = self.work_blocks.last().copied()
        {
            let prev_end = work_block_end(&self.history[..start.entry], block.entry);
            let was_trailing = self.history[prev_end..start.entry]
                .iter()
                .all(|entry| matches!(entry, Entry::Notice { .. }));
            if was_trailing {
                start = block;
            }
        }
        let changed_from = start.rows;
        start.truncate(&mut self.timeline);
        self.work_blocks.truncate(
            self.work_blocks
                .partition_point(|block| block.entry < start.entry),
        );

        let mut prompt = self
            .prompt_entries
            .partition_point(|position| position.entry < start.entry);
        self.timeline.prompt_rows.truncate(prompt);
        let mut index = start.entry;
        while index < self.history.len() {
            if is_work_start(&self.history, index) {
                self.work_blocks
                    .push(ChatPosition::at_end(index, &self.timeline));
                let end = work_block_end(&self.history, index);
                let seconds = if self.work_started.is_some() && end == self.history.len() {
                    self.work_seconds
                } else {
                    let remaining = match self.history.get(end) {
                        Some(Entry::Assistant {
                            commentary: false,
                            work_ms,
                            ..
                        }) => *work_ms,
                        _ => 0,
                    };
                    work_ms(&self.history[index..end]).saturating_add(remaining) / 1000
                };
                self.draw_work_block(width, index, end, seconds);
                index = end;
                continue;
            }

            match &self.history[index] {
                Entry::User { text, .. } => {
                    self.prompt_entries[prompt] = ChatPosition::at_end(index, &self.timeline);
                    prompt += 1;
                    if self
                        .timeline
                        .rows
                        .last()
                        .is_some_and(|row| !row.spans.is_empty())
                    {
                        self.timeline.rows.push(Row::default());
                    }
                    // The rewind position includes the gap; the sticky row starts after it.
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
                        .ui(&clean(text).replace('\n', " "), Style::default().dim());
                }
                Entry::Activity { .. } | Entry::TranscriptEdit { .. } => unreachable!(),
            }
            index += 1;
        }
        self.draft_start = ChatPosition::at_end(self.history.len(), &self.timeline);
        self.dirty_draft = true;
        changed_from
    }
}
use super::work::{close_rail, draw_commentary, work_header};
