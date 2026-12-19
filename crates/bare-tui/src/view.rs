use super::smooth_scroll::Header;
use super::*;
use ratatui::widgets::Widget as _;

// Show progress if a local send or stop takes perceptible time.
const PROMPT_DRAW_GRACE: Duration = Duration::from_millis(150);

fn skipping_interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

impl View {
    #[must_use]
    pub fn new(
        chat: agent::OpenedChat,
        root: PathBuf,
        models: Vec<Model>,
        commands: UnboundedSender<Command>,
    ) -> Self {
        let agent::OpenedChat {
            persisted,
            info,
            history,
            effort,
            usage,
            skills,
        } = chat;
        let prompt_entries = prompt_entries(&history);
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
            resume_results: Vec::new(),
            saved_chats_load: false,
            pending_efforts: VecDeque::new(),
            history,
            prompt_entries,
            usage,
            commands,
            draft: String::new(),
            draft_phase: None,
            composer: Composer::default(),
            prompt_draw_pending: false,
            pending_rewind: None,
            recalled: None,
            image_request: None,
            unsent: None,
            status: Status::Idle,
            flash: None,
            cancel: None,
            steering: Steering::default(),
            tasks: Vec::new(),
            overlay: None,
            last_escape: None,
            last_click: None,
            command_items: menu_items(skills),
            command_index: 0,
            command_menu_hidden: false,
            drag: None,
            selecting: false,
            pressed_tool: None,
            expanded_tools: HashSet::new(),
            collapsed_work: HashSet::new(),
            timeline: Timeline::default(),
            dirty_draft: false,
            draft_start: ChatPosition::default(),
            work_blocks: Vec::new(),
            work_started: None,
            work_seconds: 0,
            relayout_from: None,
            chat: Rect::default(),
            top: None,
            scroll: 0,
            visible_top: 0,
            max_scroll: 0,
            page: 1,
            scrollbar: Scrollbar::default(),
        }
    }

    fn handle_wheel(
        &mut self,
        wheel: input::Wheel,
        terminal: &mut Screen,
        smooth_scroll: &mut SmoothScroll,
        scroll_animation: &mut tokio::time::Interval,
        dirty: &mut bool,
    ) -> io::Result<()> {
        self.last_click = None;
        if !self.selecting
            && !self.scrollbar.is_dragging()
            && self.overlay.is_none()
            && !self.switching_chat
        {
            let was_animating = smooth_scroll.is_animating();
            if let Some((row, at_bottom)) = smooth_scroll.wheel(wheel, self.max_scroll) {
                self.mark_scrollbar_activity();
                let top = (!at_bottom).then_some(row);
                *dirty |= self.top.is_some() != top.is_some();
                self.top = top;
                if !smooth_scroll.is_animating() {
                    if self.scroll_frame(terminal, smooth_scroll)? {
                        *dirty = false;
                    }
                } else if !was_animating {
                    scroll_animation.reset();
                }
            }
        }
        Ok(())
    }

    fn handle_mouse_move(
        &mut self,
        mouse: MouseEvent,
        terminal: &mut Screen,
        smooth_scroll: &mut SmoothScroll,
        dirty: &mut bool,
    ) -> io::Result<()> {
        let pointer = Position::new(mouse.column, mouse.row);
        if self.scrollbar.is_dragging() {
            let was_active = self.scrollbar.is_active();
            self.scrollbar.release(pointer, self.scrollbar_geometry());
            if was_active != self.scrollbar.is_active() {
                if self.prompt_draw_pending {
                    *dirty = true;
                } else {
                    self.redraw_scrollbar_column(terminal)?;
                }
            }
            return Ok(());
        }
        if self.selecting {
            return Ok(());
        }
        let hovered = self.scrollbar_hit(pointer);
        match self.scrollbar.set_hovered(hovered, self.scrollable()) {
            HoverChange::Unchanged => {}
            HoverChange::StyleChanged | HoverChange::VisibilityChanged
                if self.prompt_draw_pending =>
            {
                *dirty = true;
            }
            HoverChange::StyleChanged => self.redraw_scrollbar_column(terminal)?,
            HoverChange::VisibilityChanged => {
                terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
                *dirty = false;
            }
        }
        Ok(())
    }

    fn handle_input(
        &mut self,
        input: InputEvent,
        terminal: &mut Screen,
        smooth_scroll: &mut SmoothScroll,
        scroll_animation: &mut tokio::time::Interval,
        dirty: &mut bool,
    ) -> Result<bool> {
        let (event, row_at_pointer) = match input {
            InputEvent::Terminal(event) => (event, None),
            InputEvent::Mouse { event, pixel_y } => {
                (Event::Mouse(event), smooth_scroll.row_at_pixel(pixel_y))
            }
            InputEvent::Wheel(wheel) => {
                self.handle_wheel(wheel, terminal, smooth_scroll, scroll_animation, dirty)?;
                return Ok(true);
            }
        };
        if let Event::Mouse(mouse) = event
            && mouse.kind == MouseEventKind::Moved
        {
            self.handle_mouse_move(mouse, terminal, smooth_scroll, dirty)?;
            return Ok(true);
        }
        let immediate = matches!(event, Event::Paste(_) | Event::Resize(_, _))
            || matches!(&event, Event::Key(key) if key.kind != KeyEventKind::Release);
        let wheel = matches!(&event, Event::Mouse(mouse) if matches!(
            mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        )) && !self.selecting
            && !self.scrollbar.is_dragging()
            && self.overlay.is_none()
            && !self.switching_chat;
        let left_button = matches!(&event, Event::Mouse(mouse) if matches!(mouse.kind,
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)));
        let changes_selection = left_button && self.overlay.is_none() && !self.switching_chat;
        let dragging = changes_selection
            && matches!(
                &event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Drag(MouseButton::Left)
            );
        let previous =
            changes_selection.then(|| (self.selection().cloned(), self.composer.selection_state()));
        match &event {
            Event::Resize(_, _) => smooth_scroll.resize(),
            Event::Mouse(_) if smooth_scroll.is_animating() && left_button => {
                // Stop eased scrolling without moving the content under the pointer.
                let top = smooth_scroll.hold_position().unwrap_or(self.scroll);
                self.set_scroll_target(top);
                *dirty = true;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                    || (key.code == KeyCode::End && key.modifiers == KeyModifiers::CONTROL)
                {
                    smooth_scroll.reset_motion();
                } else {
                    smooth_scroll.cancel_animation();
                }
            }
            _ => {}
        }
        // Keep the previous frame until the agent completes the prompt move,
        // but never hold back new typing, cancellation, or a resize.
        if immediate {
            self.prompt_draw_pending = false;
        }
        let previous_top = self.top;
        let was_scrollbar = (
            self.scrollbar_visible(),
            self.scrollbar.is_active(),
            self.scrollbar.is_dragging(),
        );
        if !self.on_input(event, row_at_pointer, smooth_scroll)? {
            return Ok(false);
        }
        if let Some((previous_selection, previous_prompt)) = previous {
            self.selection_frame(terminal, previous_selection.as_ref())?;
            if previous_prompt != self.composer.selection_state() {
                self.prompt_selection_frame(terminal)?;
            }
        }
        if wheel {
            self.last_click = None;
            let was_animating = smooth_scroll.is_animating();
            smooth_scroll.animate_to(self.scroll_target());
            if !was_animating && smooth_scroll.is_animating() {
                scroll_animation.reset();
            }
        }
        self.finish_input_draw(
            terminal,
            smooth_scroll,
            dirty,
            (immediate, dragging, wheel),
            previous_top,
            was_scrollbar,
        )?;
        Ok(true)
    }

    fn finish_input_draw(
        &mut self,
        terminal: &mut Screen,
        smooth_scroll: &mut SmoothScroll,
        dirty: &mut bool,
        flags: (bool, bool, bool),
        previous_top: Option<usize>,
        was_scrollbar: (bool, bool, bool),
    ) -> io::Result<()> {
        let (immediate, dragging, wheel) = flags;
        let (was_visible, was_active, was_dragging) = was_scrollbar;
        let visible = self.scrollbar_visible();
        let active = self.scrollbar.is_active();
        let now_dragging = self.scrollbar.is_dragging();
        let visibility_changed = was_visible != visible;
        let style_changed = !visibility_changed && visible && was_active != active;
        let scrollbar_no_scroll =
            previous_top == self.top && ((was_dragging && !now_dragging) || (!was_dragging && now_dragging));

        if immediate && !self.prompt_draw_pending {
            terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
            *dirty = false;
        } else if scrollbar_no_scroll && !*dirty {
            if style_changed && !self.prompt_draw_pending {
                self.redraw_scrollbar_column(terminal)?;
            }
        } else if !dragging && !wheel
            || (previous_top != self.top
                && (!smooth_scroll.is_animating() || previous_top.is_some() != self.top.is_some()))
            || (visibility_changed && !smooth_scroll.is_animating())
        {
            *dirty = true;
        } else if style_changed && !*dirty && !self.prompt_draw_pending {
            self.redraw_scrollbar_column(terminal)?;
        }
        Ok(())
    }

    pub(super) async fn run(
        &mut self,
        terminal: &mut Screen,
        mut events: UnboundedReceiver<agent::Event>,
        program_resume: Option<&ProgramResume>,
        smooth_scroll: &mut SmoothScroll,
        mut input: Input,
    ) -> Result<Exit> {
        let mut hangup = signal(SignalKind::hangup())?;
        let mut terminal_check = skipping_interval(Duration::from_millis(250));
        let mut redraw = skipping_interval(Duration::from_millis(33));
        let mut wheel_redraw = skipping_interval(FRAME_INTERVAL);
        let mut selection_scroll = skipping_interval(Duration::from_millis(50));
        let mut scroll_animation = skipping_interval(FRAME_INTERVAL);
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
            let prompt_pending = self.prompt_draw_pending;
            let scrollbar_hide = self.scrollbar.hide_deadline();
            // Whole-row wheel input and scrollbar dragging should not wait for
            // the slower streaming redraw. Kitty moves its own pixel region,
            // which can settle between rows.
            let redraw_timer = if !prompt_pending
                && (!smooth_scroll.has_region() || self.scrollbar.is_dragging())
                && self.scroll != self.scroll_target()
            {
                &mut wheel_redraw
            } else {
                &mut redraw
            };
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
                    let Some(input) = event? else { return Ok(Exit::Disconnected) };
                    if !self.handle_input(input, terminal, smooth_scroll, &mut scroll_animation, &mut dirty)? {
                        return Ok(Exit::Quit);
                    }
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
                        self.mark_scrollbar_activity();
                        self.extend_selection(row, column);
                        terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
                        dirty = false;
                    } else if let Some(direction) = prompt_scroll {
                        self.composer.scroll_drag(direction);
                        self.prompt_selection_frame(terminal)?;
                    }
                }
                () = async {
                    tokio::time::sleep_until(scrollbar_hide.expect("guarded scrollbar hide deadline")).await;
                }, if scrollbar_hide.is_some() => {
                    self.expire_scrollbar(terminal, smooth_scroll, &mut dirty)?;
                }
                _ = scroll_animation.tick(), if smooth_scroll.is_animating() => {
                    if self.scroll_frame(terminal, smooth_scroll)? {
                        dirty = false;
                    }
                }
                _ = redraw_timer.tick(), if dirty => {
                    if self.prompt_draw_pending {
                        // A slow operation can report progress without moving the input or cursor.
                        terminal.redraw_footer(|buffer, area| draw_footer(buffer, area, self))?;
                    } else {
                        terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
                    }
                    dirty = false;
                }
            }
            if self.prompt_draw_pending && !prompt_pending {
                redraw.reset_after(PROMPT_DRAW_GRACE);
            } else if prompt_pending && !self.prompt_draw_pending {
                redraw.reset_immediately();
            }
        }
    }

    fn tick_timers(&mut self, dirty: &mut bool) {
        *dirty |= matches!(self.overlay, Some(Overlay::Tasks(_)));
        if let Some(started) = self.work_started
            && self.draft_phase != Some(MessagePhase::FinalAnswer)
            && (self.draft.is_empty() || self.draft_phase == Some(MessagePhase::Commentary))
            && started.elapsed().as_secs() != self.work_seconds
        {
            self.work_seconds = started.elapsed().as_secs();
            self.relayout_trailing_work();
            self.dirty_draft |= self.draft_phase == Some(MessagePhase::Commentary);
            *dirty |= self.relayout_from.is_some() || self.dirty_draft;
        }
    }

    fn expire_scrollbar(
        &mut self,
        terminal: &mut Screen,
        smooth_scroll: &mut SmoothScroll,
        dirty: &mut bool,
    ) -> io::Result<()> {
        if self.scrollbar.expire() {
            if self.prompt_draw_pending {
                *dirty = true;
            } else {
                terminal
                    .draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
                *dirty = false;
            }
        }
        Ok(())
    }

    fn scroll_frame(
        &mut self,
        terminal: &mut Screen,
        smooth_scroll: &mut SmoothScroll,
    ) -> io::Result<bool> {
        let Some(step) = smooth_scroll.next_step() else {
            return Ok(false);
        };
        let scrollbar = self.scrollbar_visible();
        if step.header != self.header_at(step.top) || step.scrollbar != scrollbar {
            terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
            return Ok(true);
        }
        let inset = usize::from(step.header.fixed());
        let geometry = scrollbar
            .then(|| self.scrollbar_geometry_at(step.top))
            .flatten();
        let active = self.scrollbar.is_active();
        let column = geometry.map(|g| Rect::new(g.column, g.track_top, 1, g.track_height));
        terminal.scroll(
            step.area,
            (self.scroll + inset, step.row + inset),
            |output| step.apply(output),
            |buffer, links, area, first| self.draw_chat(buffer, links, area, first),
            column,
            |buffer| {
                if let Some(geometry) = geometry {
                    for y in geometry.track_top..geometry.track_top + geometry.track_height {
                        buffer[(geometry.column, y)].bg = self.row_background(y, step.row);
                    }
                    geometry.draw(buffer, None, buffer.area, active);
                }
            },
        )?;
        self.scroll = step.row;
        self.visible_top = step.top;
        Ok(false)
    }

    fn redraw_scrollbar_column(&self, terminal: &mut Screen) -> io::Result<()> {
        let Some(geometry) = self
            .scrollbar_geometry()
            .filter(|_| self.scrollbar.is_visible())
        else {
            return Ok(());
        };
        let area = Rect::new(geometry.column, geometry.track_top, 1, geometry.track_height);
        let active = self.scrollbar.is_active();
        terminal.redraw_column(area, |buffer| {
            geometry.draw(buffer, None, area, active);
        })
    }

    fn row_background(&self, y: u16, first: usize) -> Color {
        let offset = usize::from(y - self.chat.top());
        let row = if offset == 0
            && let Some(prompt) = self.sticky_prompt(first)
        {
            self.timeline.rows.get(prompt.start)
        } else {
            self.visible_rows().get(first + offset)
        };
        row.and_then(|row| row.background).unwrap_or(Color::Reset)
    }

    fn draw_scrollbar(&self, buffer: &mut Buffer, links: &mut Links, area: Rect) {
        if let Some(geometry) = self
            .scrollbar_geometry()
            .filter(|_| self.scrollbar.is_visible())
        {
            geometry.draw(buffer, Some(links), area, self.scrollbar.is_active());
        }
    }

    fn selection_frame(
        &self,
        terminal: &mut Screen,
        before: Option<&Range<usize>>,
    ) -> io::Result<()> {
        let after = self.selection();
        let chat = self.chat;
        if chat.is_empty() || before == after {
            return Ok(());
        }

        let first = self.scroll;
        let mut changed = self
            .timeline
            .rows
            .iter()
            .skip(first)
            .take(usize::from(chat.height))
            .enumerate()
            .filter(|(_, row)| row.selection_changed(before, after));
        let Some((start, _)) = changed.next() else {
            return Ok(());
        };
        let end = changed.next_back().map_or(start, |(row, _)| row);
        let area = Rect::new(
            chat.x,
            chat.y + super::cell(start),
            chat.width,
            super::cell(end - start + 1),
        );
        terminal.redraw_rows(area, |buffer, links| {
            self.draw_chat(buffer, links, area, first + start);
            None
        })
    }

    fn prompt_selection_frame(&mut self, terminal: &mut Screen) -> io::Result<()> {
        let area = self.composer.area();
        if area.is_empty() {
            return Ok(());
        }
        terminal.redraw_rows(area, |buffer, _| self.composer.draw(buffer, area, true))
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame,
        links: &mut Links,
        smooth_scroll: &mut SmoothScroll,
        output: &mut impl io::Write,
    ) -> io::Result<Option<Position>> {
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

        let mut changed_from = None;
        if chat.width != self.chat.width {
            self.timeline = Timeline::default();
            self.work_blocks.clear();
            self.relayout_from = None;
            self.draft_start = ChatPosition::default();
            self.update_chat(chat.width.into());
            changed_from = Some(0);
        } else if self.relayout_from.is_some() || self.draft_start.entry != self.history.len() {
            changed_from = Some(self.update_chat(chat.width.into()));
        }
        if self.dirty_draft {
            changed_from = Some(
                changed_from.map_or(self.draft_start.rows, |row| row.min(self.draft_start.rows)),
            );
            self.render_draft(chat.width.into());
            self.dirty_draft = false;
        }
        self.chat = chat;
        self.max_scroll = self
            .visible_rows()
            .len()
            .saturating_add(trailing_gap)
            .saturating_sub(usize::from(chat.height));
        self.page = usize::from(chat.height.saturating_sub(1).max(1));
        self.scrollbar.sync_scrollable(self.scrollable());
        let scrollbar = self.scrollbar_visible();
        let (row, visible_top, retained) = smooth_scroll.prepare(
            output,
            (self.max_scroll > 0 && self.overlay.is_none() && !self.switching_chat)
                .then_some((chat, scrollbar)),
            self.scroll_target(),
            self.max_scroll,
            |top| self.header_at(top),
            changed_from,
        )?;
        self.scroll = row;
        self.visible_top = visible_top;
        if let Some(retained) = retained {
            retained.refresh(output, |output, area, first| {
                paint_retained_row(output, area, |buffer, links| {
                    self.draw_chat(buffer, links, area, first);
                })
            })?;
        }

        self.draw_chat(frame.buffer_mut(), links, chat, self.scroll);
        let cursor = self
            .composer
            .draw(frame.buffer_mut(), input, self.overlay.is_none());
        draw_footer(frame.buffer_mut(), footer, self);
        if let Some(overlay) = self.overlay {
            self.draw_overlay(frame, links, chat, overlay);
        }
        Ok(cursor)
    }

    // Preview the cut without discarding history until the journal write succeeds.
    fn visible_rows(&self) -> &[Row] {
        match &self.pending_rewind {
            Some(pending) => &self.timeline.rows[..self.prompt_entries[pending.prompt].rows],
            None => &self.timeline.rows,
        }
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

    fn header_at(&self, top: usize) -> Header {
        match self.prompt_at(top + 1) {
            None => Header::None,
            Some(prompt) if prompt.start > top => Header::Leaving(prompt.start),
            Some(prompt) if prompt.start == top => Header::Original(top),
            Some(prompt) => Header::Pinned(prompt.start),
        }
    }

    fn draw_chat(&self, buffer: &mut Buffer, links: &mut Links, area: Rect, first: usize) {
        if area.is_empty() {
            return;
        }

        // Substitute one row, never insert one: the rest of the transcript
        // keeps its scroll coordinates even at the exact handoff.
        for (y, row) in (area.top()..area.bottom()).zip(self.visible_rows().iter().skip(first)) {
            let header = if y == self.chat.top() {
                self.sticky_prompt(first)
            } else {
                None
            };
            let row = header.map_or(row, |prompt| &self.timeline.rows[prompt.start]);
            let start = buffer.index_of(area.x, y);
            let row_links = &mut links[start..start + usize::from(area.width)];
            let clipped =
                header.is_some_and(|prompt| prompt.len() > 1 && prompt.start < self.visible_top);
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
        if area.right() == self.chat.right() {
            self.draw_scrollbar(buffer, links, area);
        }
    }

    fn draw_command_menu(&self, frame: &mut Frame, area: Rect, items: &menu::Matches<'_>) {
        if area.is_empty() {
            return;
        }
        let visible = usize::from(area.height);
        let selected = self.command_index.min(items.len().saturating_sub(1));
        let start = (selected + 1).saturating_sub(visible);
        let name_width = match items {
            menu::Matches::History { .. } => None,
            menu::Matches::Items(items)
                if self
                    .command_prefix()
                    .is_some_and(|prefix| prefix.contains(char::is_whitespace)) =>
            {
                items.iter().map(|item| item.label.len()).max()
            }
            menu::Matches::Items(_) => self.command_items.iter().map(CommandItem::name_width).max(),
        }
        .unwrap_or(0)
        .min(usize::from(area.width) / 2);

        for index in 0..visible {
            let item = items.row(self, start + index);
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
                let percent = bare_proto::percent(input, limit);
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
            let output = (task.preview)();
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
                    let percent = bare_proto::percent(cached, reported);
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
        {
            let n = count.saturating_add(50) / 100;
            format!("{}.{}k", n / 10, n % 10)
        }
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
// Matches arrive newest first. Insert each ancestor on first encounter so
// activity in a fork moves its entire group up, without changing search results.
