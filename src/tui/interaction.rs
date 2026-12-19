use super::{
    Composer, Context, DOUBLE_CLICK, DOUBLE_ESCAPE, Drag, Entry, Event, ImageSource, Instant,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Link, MouseButton, MouseEvent, MouseEventKind,
    Path, Position, Range, Result, View, attachments, bail, clean, copy_to_clipboard,
};
use crate::{app::Event as AgentEvent, session::Session};

impl View {
    fn local(&self, work: impl FnOnce() -> AgentEvent + Send + 'static) {
        let events = self.local_events.clone();
        tokio::task::spawn_blocking(move || {
            let result = work();
            if let Some(tx) = events.upgrade() {
                let _ = tx.send(result);
            }
        });
    }

    pub(super) fn on_input(&mut self, event: Event) -> Result<bool> {
        if matches!(&event, Event::Key(key) if key.kind != KeyEventKind::Release)
            || matches!(
                event,
                Event::FocusLost | Event::Paste(_) | Event::Resize(..)
            )
        {
            self.last_click = None;
            self.composer.resume_keyboard();
        }
        let before = self.command_prefix().map(str::to_owned);
        let keep_running = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key)?,
            Event::Paste(text)
                if self.overlay.is_none()
                    && !self.switching_chat
                    && self.image_request.is_none() =>
            {
                self.paste_text(&text);
                true
            }
            Event::FocusLost => {
                self.selecting = false;
                self.scrollbar.release(false);
                true
            }
            Event::Mouse(event) if self.overlay.is_none() && !self.switching_chat => {
                self.mouse(event);
                true
            }
            _ => true,
        };
        if self.command_prefix() != before.as_deref() {
            self.command_index = 0;
            self.command_menu_hidden = false;
            self.refresh_picker();
        }
        if self.in_picker("/resume") {
            if self.saved_chats.is_none() && !self.saved_chats_load {
                let root = self.root.clone();
                self.local(move || AgentEvent::Chats(Session::saved_chats(&root)));
                self.saved_chats_load = true;
            }
        } else {
            self.saved_chats = None;
        }
        Ok(keep_running)
    }

    fn on_key(&mut self, key: KeyEvent) -> Result<bool> {
        if key.code == KeyCode::F(10) {
            return Ok(false);
        }
        if self.switching_chat || (key.code == KeyCode::Esc && key.kind == KeyEventKind::Repeat) {
            return Ok(true);
        }

        let last_escape = self.last_escape.take();
        if self.overlay.is_some() {
            if let Some(super::Overlay::Tasks(index)) = &mut self.overlay
                && !self.tasks.is_empty()
            {
                let count = self.tasks.len();
                match key.code {
                    KeyCode::Up => *index = (*index + count - 1) % count,
                    KeyCode::Down => *index = (*index + 1) % count,
                    KeyCode::Char('x') if key.kind == KeyEventKind::Press => {
                        self.tasks[*index].cancel.cancel();
                    }
                    _ => {}
                }
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
                self.overlay = None;
            }
            return Ok(true);
        }

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if last_escape.is_some_and(|pressed| pressed.elapsed() <= DOUBLE_ESCAPE) {
                if self.image_request.is_none() {
                    self.picker.draft = Some(std::mem::take(&mut self.composer));
                    self.composer.insert_str("/history ");
                }
                return Ok(true);
            }
            self.last_escape = Some(Instant::now());
            if self.composer.cancel_selection() {
                return Ok(true);
            }
        }

        if self.image_request.is_none() && self.command_key(key)? {
            return Ok(true);
        }

        match (key.code, key.modifiers) {
            (KeyCode::BackTab, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Tab, KeyModifiers::SHIFT) => self.cycle_effort()?,
            (KeyCode::Esc, _) if self.drag.take().is_some() => self.selecting = false,
            (KeyCode::Esc, _) => self.stop(),
            (KeyCode::Char('c'), KeyModifiers::CONTROL) if key.kind == KeyEventKind::Repeat => {}
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                if let Some(text) = self.composer.copy_selection(false) {
                    self.flash = Some(copy_to_clipboard(&text));
                    return Ok(true);
                }
                if self.composer.is_empty() {
                    return Ok(false);
                }
                self.drag = None;
                self.selecting = false;
                self.flash = None;
                self.clear_composer();
            }
            (KeyCode::Char('x'), KeyModifiers::CONTROL) if self.image_request.is_none() => {
                if let Some(text) = self.composer.copy_selection(true) {
                    self.recall = None;
                    self.flash = Some(copy_to_clipboard(&text));
                }
            }
            (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                self.request_image(ImageSource::Clipboard);
            }
            (KeyCode::Enter, KeyModifiers::NONE) => self.submit()?,
            (KeyCode::Char('j'), KeyModifiers::CONTROL) | (KeyCode::Enter, _)
                if self.image_request.is_none() =>
            {
                self.composer.insert_newline();
            }
            (direction @ (KeyCode::PageUp | KeyCode::PageDown), _) => {
                let page = isize::try_from(self.chat.height.saturating_sub(1).max(1))
                    .unwrap_or(isize::MAX);
                self.move_scroll(if direction == KeyCode::PageUp {
                    -page
                } else {
                    page
                });
            }
            (KeyCode::End, KeyModifiers::CONTROL) => self.jump_latest(),
            (KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down, KeyModifiers::SHIFT) => {
            }
            (direction @ (KeyCode::Up | KeyCode::Down), KeyModifiers::NONE) => {
                let up = direction == KeyCode::Up;
                if !self.composer.vertical(up) && key.kind == KeyEventKind::Press {
                    self.recall(up);
                }
            }
            _ if self.image_request.is_some() => {}
            _ => {
                self.flash = None;
                if self.composer.input(key) {
                    self.recall = None;
                }
            }
        }
        Ok(true)
    }

    pub(super) fn jump_latest(&mut self) {
        self.set_scroll_target(self.max_scroll);
    }

    pub(super) fn scroll_target(&self) -> usize {
        self.top.unwrap_or(self.max_scroll).min(self.max_scroll)
    }

    pub(super) fn set_scroll_target(&mut self, row: usize) {
        if row.min(self.max_scroll) != self.scroll_target() && self.scrollable() {
            self.scrollbar.show();
        }
        self.top = (row < self.max_scroll).then_some(row);
    }

    fn move_scroll(&mut self, amount: isize) {
        self.set_scroll_target(self.scroll_target().saturating_add_signed(amount));
    }

    pub(super) fn selection_scroll_step(&self) -> Option<(usize, usize, usize)> {
        if !self.selecting || self.overlay.is_some() || self.switching_chat || self.chat.height == 0
        {
            return None;
        }
        let (direction, column) = self.drag.as_ref()?.edge?;
        let top = self.scroll_target().checked_add_signed(direction)?;
        let row = if direction < 0 {
            top + usize::from(self.sticky_prompt(top).is_some())
        } else {
            top + usize::from(self.chat.height - 1)
        };
        (top <= self.max_scroll).then_some((top, row, column))
    }

    pub(super) fn selection(&self) -> Option<&Range<usize>> {
        self.drag.as_ref()?.selection.as_ref()
    }

    pub(super) fn extend_selection(&mut self, row: usize, column: usize) {
        if let Some(drag) = &mut self.drag {
            drag.moved |= drag.position != (row, column);
            if drag.moved || drag.words {
                drag.selection = self
                    .timeline
                    .selection(drag.position, (row, column), drag.words);
            }
        }
    }

    fn press_chat(&mut self, row: usize, column: usize, words: bool) {
        if self.timeline.link(row, column).is_none()
            && let Some(toggle) = self.timeline.tool_toggle(row, column)
        {
            self.pressed_tool = Some((row, column, toggle));
        }
        self.drag = Some(Drag {
            position: (row, column),
            selection: None,
            moved: false,
            words,
            edge: None,
        });
        self.selecting = true;
        if words {
            self.extend_selection(row, column);
            if self.selection().is_some() {
                self.pressed_tool = None;
            }
        }
    }

    pub(super) fn clear_chat_click(&mut self) {
        self.drag = None;
        self.selecting = false;
        self.flash = None;
        self.pressed_tool = None;
        self.last_click = None;
    }

    fn wheel_scroll(&mut self, amount: isize, pointer: Position) {
        self.last_click = None;
        if self.selecting {
            return;
        }
        self.move_scroll(amount);
        self.hover_scrollbar(pointer);
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) {
        if self.mouse_scrollbar(mouse) {
            return;
        }
        let pointer = (mouse.column, mouse.row).into();
        let in_chat = self.chat.contains(pointer);
        let column = usize::from(mouse.column.saturating_sub(self.chat.x));
        let mut row = self.scroll + usize::from(mouse.row.saturating_sub(self.chat.y));
        let header = if in_chat && mouse.row == self.chat.top() {
            self.sticky_prompt(row).map(|prompt| prompt.start)
        } else {
            None
        };
        if header.is_some() {
            row = self.scroll + 1;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel_scroll(-1, pointer),
            MouseEventKind::ScrollDown => self.wheel_scroll(1, pointer),
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = None;
                self.selecting = false;
                self.flash = None;
                self.pressed_tool = None;
                if let Some(prompt) = header {
                    self.last_click = None;
                    self.set_scroll_target(prompt);
                    return;
                }
                let words = self.last_click.take().is_some_and(|(time, point)| {
                    point == pointer && time.elapsed() <= DOUBLE_CLICK
                });
                if !words {
                    self.last_click = Some((Instant::now(), pointer));
                }
                self.composer.press(pointer, words);
                if in_chat {
                    self.press_chat(row, column, words);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.last_click = None;
                self.pressed_tool = None;
                if !self.selecting {
                    self.composer.drag_to(pointer);
                    return;
                }
                if let Some(drag) = &mut self.drag {
                    drag.edge = if mouse.row <= self.chat.top() {
                        Some((-1, column))
                    } else if mouse.row >= self.chat.bottom().saturating_sub(1) {
                        row = self.scroll + usize::from(self.chat.height.saturating_sub(1));
                        Some((1, column))
                    } else {
                        None
                    };
                }
                self.extend_selection(row, column);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(text) = self.composer.release(pointer) {
                    self.flash = Some(copy_to_clipboard(&text));
                }
                let selecting = std::mem::take(&mut self.selecting);
                if let Some((pressed_row, pressed_column, toggle)) = self.pressed_tool.take()
                    && in_chat
                    && header.is_none()
                    && (pressed_row, pressed_column) == (row, column)
                    && self.timeline.tool_toggle(row, column) == Some(toggle)
                {
                    self.toggle_tool(toggle);
                    self.drag = None;
                    self.top = Some(self.scroll);
                } else if selecting {
                    // The release can arrive in a different cell than the last drag event.
                    if in_chat {
                        self.extend_selection(row, column);
                    }
                    if self
                        .drag
                        .as_ref()
                        .is_some_and(|drag| drag.moved || drag.selection.is_some())
                    {
                        self.copy_selection();
                    } else if in_chat
                        && header.is_none()
                        && let Some(Link::File(path)) = self.timeline.link(row, column)
                        && let Err(error) = open_file_link(&self.info.cwd, path)
                    {
                        self.flash = Some(error.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    fn copy_selection(&mut self) {
        let Some(range) = self.selection().cloned() else {
            return;
        };
        let Some(text) = self.timeline.copied.get(range) else {
            return;
        };
        self.flash = Some(copy_to_clipboard(text));
    }

    pub(super) fn copy_last_message(&mut self) {
        let message = self.history.iter().rev().find_map(|entry| match entry {
            Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        });
        self.flash = Some(match message {
            Some(text) => copy_to_clipboard(text),
            None => "No assistant message to copy yet".into(),
        });
    }

    pub(super) fn paste_text(&mut self, text: &str) {
        self.recall = None;
        if let Some(path) = attachments::dropped_file(text, &self.info.cwd) {
            self.request_image(ImageSource::File(path));
        } else {
            self.composer
                .paste(&clean(&text.replace("\r\n", "\n").replace('\r', "\n")));
        }
    }

    fn request_image(&mut self, source: ImageSource) {
        if self.image_request.is_some() {
            self.flash = Some("Loading attachments…".into());
            return;
        }

        let id = uuid::Uuid::new_v4();
        self.image_request = Some(id);
        self.local(move || AgentEvent::Attached(id, crate::runtime::attachments::attach(source)));
    }

    fn recall(&mut self, up: bool) {
        if self.image_request.is_some() {
            return;
        }
        let current = self.recall.as_ref().map_or(self.history.len(), |r| r.index);
        let mut prompts =
            self.history
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| match entry {
                    Entry::User { text, images, .. } => Some((index, text, images)),
                    _ => None,
                });
        let next = if up {
            prompts.rfind(|(i, ..)| *i < current)
        } else {
            prompts.find(|(i, ..)| *i > current)
        };
        let Some((index, text, images)) = next else {
            if !up && let Some(recall) = self.recall.take() {
                self.composer = recall.unsent;
            }
            return;
        };
        let composer = Composer::from_text(text.clone());
        let unsent = std::mem::replace(&mut self.composer, composer);
        self.recall
            .get_or_insert(super::Recall { index, unsent })
            .index = index;
        if !images.is_empty() {
            let request = uuid::Uuid::new_v4();
            self.image_request = Some(request);
            self.flash = Some("Loading attachments…".into());
            let images = images.clone();
            let root = self.root.clone();
            let id = self.info.id;
            self.local(move || {
                let result = Session::open(&root, id, None).and_then(|s| s.images(&images));
                AgentEvent::Attached(request, result.map(super::Paste::Recall))
            });
        }
    }
}

fn open_file_link(cwd: &Path, link: &str) -> Result<()> {
    let path = match url::Url::parse(link) {
        Ok(url) if url.scheme() == "file" => url
            .to_file_path()
            .map_err(|()| anyhow::anyhow!("Invalid file link"))?,
        Ok(_) => bail!("Unsupported link type"),
        Err(_) => url::Url::from_directory_path(cwd)
            .ok()
            .and_then(|base| base.join(link).ok())
            .and_then(|url| url.to_file_path().ok())
            .context("Invalid file link")?,
    };
    if !path.is_file() {
        bail!("File link does not exist: {}", path.display());
    }
    #[cfg(target_os = "macos")]
    tokio::process::Command::new("open")
        .env_remove(crate::process::TOKEN_ENV)
        .arg("-t")
        .arg(&path)
        .spawn()
        .context("Could not open file")?;
    #[cfg(not(target_os = "macos"))]
    open::that_detached(&path).context("Could not open file")?;
    Ok(())
}
