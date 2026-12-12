mod composer;
mod highlight;
mod input;
mod markdown;
mod screen;
mod smooth_scroll;
mod status;
mod timeline;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Write as _, stdin, stdout};
use std::ops::Range;
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossterm::clipboard::CopyToClipboard;
use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Text};
use ratatui::widgets::{Block, Clear, Paragraph};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;
use uuid::Uuid;

use self::composer::Composer;
use self::highlight::Highlighter;
use self::input::{Input, InputEvent, KittyInput};
use self::screen::{Links, Screen, paint_retained_row};
use self::smooth_scroll::{FRAME_INTERVAL, SmoothScroll};
use self::status::Status;
use self::timeline::{Link, Row, Timeline, ToolToggle, clean, decoration};
use crate::activity::Action;
use crate::agent::{self, Command, Outcome, Steering};
use crate::attachments::{self, Image, Prompt};
use crate::commands::{Builtin, CommandItem, menu_items};
use crate::openai::{MessagePhase, Model, ReasoningLevel};
use crate::program_resume::ProgramResume;
use crate::session::{Entry, SavedChat, Session, SessionInfo, SessionUsage, is_commentary};

const HIGHLIGHT_BACKGROUND: Color = Color::Rgb(38, 37, 39);
const DOUBLE_ESCAPE: Duration = Duration::from_millis(500);

enum Exit {
    Quit,
    Disconnected,
}

pub async fn run(mut view: View, events: UnboundedReceiver<agent::Event>) -> Result<Option<Uuid>> {
    let program_resume = ProgramResume::detect();
    let mut terminal = Screen::init()?;
    let mut smooth_scroll = SmoothScroll::default();
    let mut previous_mouse_mode = None;
    tokio::task::spawn_blocking(highlight::warm_python);
    let result = async {
        smooth_scroll = SmoothScroll::detect(terminal.backend())?;
        previous_mouse_mode = smooth_scroll.detailed_mouse;
        let input = match previous_mouse_mode.and_then(|_| KittyInput::open().ok()) {
            Some(input) => {
                terminal.backend().write_all(b"\x1b[?5523h")?;
                Input::Detailed(input)
            }
            None => {
                if previous_mouse_mode == Some(true) {
                    terminal.backend().write_all(b"\x1b[?5523l")?;
                }
                Input::Legacy(EventStream::new())
            }
        };
        execute!(
            terminal.backend(),
            EnableBracketedPaste,
            EnableMouseCapture,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        view.run(
            &mut terminal,
            events,
            program_resume.as_ref(),
            &mut smooth_scroll,
            input,
        )
        .await
    }
    .await;

    view.stop();
    if terminal_disconnected().unwrap_or(false) {
        return Ok(None);
    }

    if matches!(result, Ok(Exit::Quit))
        && let Some(program_resume) = &program_resume
    {
        program_resume.clear(terminal.backend());
    }

    let remove_region = smooth_scroll.remove(terminal.backend());
    let restore_mouse_mode = match previous_mouse_mode {
        Some(true) => terminal.backend().write_all(b"\x1b[?5523h"),
        Some(false) => terminal.backend().write_all(b"\x1b[?5523l"),
        None => Ok(()),
    };
    let disable = execute!(
        terminal.backend(),
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableMouseCapture,
        Show
    );
    let restore = ratatui::try_restore();
    let clear = Status::Clear.write_to(&mut stdout());
    let exit = result?;
    remove_region?;
    restore_mouse_mode?;
    disable?;
    restore?;
    clear?;
    Ok(matches!(exit, Exit::Quit).then_some(view.info.id))
}

fn terminal_disconnected() -> Result<bool> {
    let stdin = stdin();
    let stdout = stdout();
    let disconnected = PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL;
    let mut terminal = [
        PollFd::new(stdin.as_fd(), disconnected),
        PollFd::new(stdout.as_fd(), disconnected),
    ];
    match poll(&mut terminal, PollTimeout::ZERO) {
        Ok(_) => Ok(terminal.iter().any(|fd| {
            fd.revents()
                .is_some_and(|events| events.intersects(disconnected))
        })),
        Err(nix::errno::Errno::EINTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

struct Drag {
    origin: Range<usize>,
    end: Range<usize>,
    position: (usize, usize),
    moved: bool,
    edge: Option<(isize, usize)>,
}

impl Drag {
    fn range(&self) -> Option<Range<usize>> {
        self.moved
            .then(|| self.origin.start.min(self.end.start)..self.origin.end.max(self.end.end))
    }
}

#[derive(Clone, Copy)]
enum Overlay {
    Help,
    Session,
    History(usize),
}

#[derive(Clone)]
struct Completion<'a> {
    label: String,
    description: &'a str,
    size: Option<u64>,
    text: String,
    accepts_arguments: bool,
}

type ChatScan = (Vec<SavedChat>, usize);

#[derive(Clone, Copy, Default)]
struct ChatPosition {
    entry: usize,
    rows: usize,
    copied: usize,
}

impl ChatPosition {
    fn at_end(entry: usize, timeline: &Timeline) -> Self {
        Self {
            entry,
            rows: timeline.rows.len(),
            copied: timeline.copied.len(),
        }
    }

    fn truncate(self, timeline: &mut Timeline) {
        timeline.rows.truncate(self.rows);
        timeline.copied.truncate(self.copied);
    }
}

pub struct View {
    info: SessionInfo,
    root: PathBuf,
    effort: Option<String>,
    models: Vec<Model>,
    model_pending: bool,
    switching_chat: bool,
    saved_chats: Option<Vec<SavedChat>>,
    resume_results: Vec<Completion<'static>>,
    saved_chats_load: Option<JoinHandle<Result<ChatScan>>>,
    pending_efforts: VecDeque<String>,
    history: Vec<Entry>,
    prompt_entries: Vec<usize>,
    draft: String,
    draft_phase: Option<MessagePhase>,
    composer: Composer,
    recalled: Option<usize>,
    recall_load: Option<JoinHandle<Vec<Image>>>,
    unsent: Option<Prompt>,
    status: Status,
    flash: Option<String>,
    cancel: Option<CancellationToken>,
    steering: Steering,
    commands: UnboundedSender<Command>,
    usage: SessionUsage,
    overlay: Option<Overlay>,
    last_escape: Option<Instant>,
    command_items: Vec<CommandItem>,
    command_index: usize,
    command_menu_hidden: bool,
    clipboard: Option<arboard::Clipboard>,
    drag: Option<Drag>,
    selecting: bool,
    pressed_tool: Option<(usize, usize, ToolToggle)>,
    expanded_tools: HashSet<ToolToggle>,
    collapsed_work: HashSet<usize>,
    timeline: Timeline,
    dirty_chat: bool,
    dirty_draft: bool,
    draft_start: ChatPosition,
    work_blocks: Vec<ChatPosition>,
    work_started: Option<Instant>,
    work_seconds: u64,
    relayout_from: Option<ChatPosition>,
    chat: Rect,
    top: Option<usize>,
    scroll: usize,
    max_scroll: usize,
    page: usize,
}

impl View {
    pub fn new(
        info: SessionInfo,
        root: PathBuf,
        history: Vec<Entry>,
        effort: Option<String>,
        usage: SessionUsage,
        models: Vec<Model>,
        commands: UnboundedSender<Command>,
    ) -> Self {
        let prompt_entries = prompt_entries(&history);
        Self {
            info,
            root,
            effort,
            models,
            model_pending: false,
            switching_chat: false,
            saved_chats: None,
            resume_results: Vec::new(),
            saved_chats_load: None,
            pending_efforts: VecDeque::new(),
            history,
            prompt_entries,
            usage,
            commands,
            draft: String::new(),
            draft_phase: None,
            composer: Composer::default(),
            recalled: None,
            recall_load: None,
            unsent: None,
            status: Status::Idle,
            flash: None,
            cancel: None,
            steering: Steering::default(),
            overlay: None,
            last_escape: None,
            command_items: menu_items(Vec::new()),
            command_index: 0,
            command_menu_hidden: false,
            clipboard: None,
            drag: None,
            selecting: false,
            pressed_tool: None,
            expanded_tools: HashSet::new(),
            collapsed_work: HashSet::new(),
            timeline: Timeline::default(),
            dirty_chat: true,
            dirty_draft: false,
            draft_start: ChatPosition::default(),
            work_blocks: Vec::new(),
            work_started: None,
            work_seconds: 0,
            relayout_from: None,
            chat: Rect::default(),
            top: None,
            scroll: 0,
            max_scroll: 0,
            page: 1,
        }
    }

    async fn run(
        &mut self,
        terminal: &mut Screen,
        mut events: UnboundedReceiver<agent::Event>,
        program_resume: Option<&ProgramResume>,
        smooth_scroll: &mut SmoothScroll,
        mut input: Input,
    ) -> Result<Exit> {
        let mut hangup = signal(SignalKind::hangup())?;
        let mut terminal_check = tokio::time::interval(Duration::from_millis(250));
        terminal_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut redraw = tokio::time::interval(Duration::from_millis(33));
        redraw.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut selection_scroll = tokio::time::interval(Duration::from_millis(50));
        selection_scroll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut scroll_animation = tokio::time::interval(FRAME_INTERVAL);
        scroll_animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        let mut reported = None;

        if let Some(program_resume) = program_resume {
            program_resume.report(terminal.backend(), &self.info, &self.root);
        }

        loop {
            if reported.as_ref() != Some(&self.status) {
                self.status.write_to(terminal.backend())?;
                reported = Some(self.status.clone());
            }
            let selection_step = self.selection_scroll_step();
            tokio::select! {
                _ = hangup.recv() => return Ok(Exit::Disconnected),
                _ = terminal_check.tick() => {
                    if let Some(started) = self.work_started
                        && self.draft_phase != Some(MessagePhase::FinalAnswer)
                        && (self.draft.is_empty() || self.draft_phase == Some(MessagePhase::Commentary))
                        && started.elapsed().as_secs() != self.work_seconds
                    {
                        self.work_seconds = started.elapsed().as_secs();
                        self.relayout_trailing_work();
                        self.dirty_draft |= self.draft_phase == Some(MessagePhase::Commentary);
                        dirty |= self.relayout_from.is_some() || self.dirty_draft;
                    }
                    // A pane can disappear without delivering SIGHUP or a Crossterm event.
                    if terminal_disconnected()? {
                        return Ok(Exit::Disconnected);
                    }
                }
                event = input.next() => {
                    let Some(input) = event? else { return Ok(Exit::Disconnected) };
                    let (event, row_at_pointer) = match input {
                        InputEvent::Terminal(event) => (event, None),
                        InputEvent::Mouse { event, pixel_y } => {
                            (Event::Mouse(event), smooth_scroll.row_at_pixel(pixel_y))
                        }
                        InputEvent::Wheel(wheel) => {
                            if !self.selecting && self.overlay.is_none() && !self.switching_chat {
                                let was_animating = smooth_scroll.is_animating();
                                if let Some((row, at_bottom)) = smooth_scroll.wheel(wheel, self.max_scroll) {
                                    let top = (!at_bottom).then_some(row);
                                    dirty |= self.top.is_some() != top.is_some();
                                    self.top = top;
                                    if !smooth_scroll.is_animating() {
                                        self.scroll_frame(terminal, smooth_scroll)?;
                                    } else if !was_animating {
                                        scroll_animation.reset();
                                    }
                                }
                            }
                            continue;
                        }
                    };
                    let immediate = match &event {
                        Event::Key(key) => key.kind != KeyEventKind::Release,
                        Event::Paste(_) | Event::Resize(_, _) => true,
                        _ => false,
                    };
                    let wheel = matches!(&event, Event::Mouse(mouse) if matches!(
                        mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    )) && !self.selecting && self.overlay.is_none() && !self.switching_chat;
                    let selection_enabled = self.overlay.is_none() && !self.switching_chat;
                    let dragging = selection_enabled && self.selecting && matches!(
                        &event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                    );
                    let changes_selection = dragging || (selection_enabled && matches!(
                        &event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    ));
                    let previous_selection = if changes_selection {
                        self.drag.as_ref().and_then(Drag::range)
                    } else {
                        None
                    };
                    match &event {
                        Event::Resize(_, _) => smooth_scroll.resize(),
                        Event::Mouse(mouse) if smooth_scroll.is_animating() && matches!(
                            mouse.kind,
                            MouseEventKind::Down(MouseButton::Left)
                                | MouseEventKind::Up(MouseButton::Left)
                                | MouseEventKind::Drag(MouseButton::Left)
                        ) => {
                            // Stop eased scrolling without moving the content under the pointer.
                            let top = smooth_scroll.hold_position().unwrap_or(self.scroll);
                            self.set_scroll_target(top);
                            dirty = true;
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
                    let previous_top = self.top;
                    if !self.on_input(event, row_at_pointer, smooth_scroll)? { return Ok(Exit::Quit); }
                    if changes_selection {
                        self.selection_frame(terminal, previous_selection)?;
                    }
                    if wheel {
                        let was_animating = smooth_scroll.is_animating();
                        smooth_scroll.animate_to(self.scroll_target());
                        if !was_animating && smooth_scroll.is_animating() {
                            scroll_animation.reset();
                        }
                    }
                    if immediate {
                        terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
                        dirty = false;
                    } else if !dragging && !wheel || (previous_top != self.top
                        && (!smooth_scroll.is_animating() || previous_top.is_some() != self.top.is_some()))
                    {
                        dirty = true;
                    }
                }
                event = events.recv() => {
                    let previous_id = self.info.id;
                    self.on_agent(event.context("The agent stopped unexpectedly")?, terminal.backend())?;
                    if self.info.id != previous_id && let Some(program_resume) = program_resume {
                        program_resume.report(terminal.backend(), &self.info, &self.root);
                    }
                    dirty = true;
                }
                result = async { self.saved_chats_load.as_mut().unwrap().await }, if self.saved_chats_load.is_some() => {
                    self.saved_chats_load = None;
                    if self.resume_argument().is_some() {
                        self.finish_saved_chats(result.context("Saved chat scan stopped").and_then(|result| result));
                        dirty = true;
                    }
                }
                result = async { self.recall_load.as_mut().unwrap().await }, if self.recall_load.is_some() => {
                    self.recall_load = None;
                    match result {
                        Ok(images) => self.composer.set_images(images),
                        Err(_) => self.flash = Some("Could not load recalled attachments".into()),
                    }
                    if self.flash.as_deref() == Some("Loading recalled attachments…") {
                        self.flash = None;
                    }
                    dirty = true;
                }
                _ = selection_scroll.tick(), if selection_step.is_some() => {
                    let (top, row, column) = selection_step.unwrap();
                    self.set_scroll_target(top);
                    self.extend_selection(row, column);
                    terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
                    dirty = false;
                }
                _ = scroll_animation.tick(), if smooth_scroll.is_animating() => {
                    self.scroll_frame(terminal, smooth_scroll)?;
                }
                _ = redraw.tick(), if dirty => {
                    terminal.draw(|frame, links, output| self.draw(frame, links, smooth_scroll, output))?;
                    dirty = false;
                }
            }
        }
    }

    fn scroll_frame(
        &mut self,
        terminal: &mut Screen,
        smooth_scroll: &mut SmoothScroll,
    ) -> io::Result<()> {
        let Some(step) = smooth_scroll.next_step() else {
            return Ok(());
        };
        let row = step.row;
        terminal.scroll(
            self.chat,
            self.scroll,
            row,
            |output| smooth_scroll.apply_step(output, step),
            |buffer, links, area, first| self.draw_chat(buffer, links, area, first),
        )?;
        self.scroll = row;
        Ok(())
    }

    fn selection_frame(
        &self,
        terminal: &mut Screen,
        before: Option<Range<usize>>,
    ) -> io::Result<()> {
        let after = self.drag.as_ref().and_then(Drag::range);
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
            .filter(|(_, row)| row.selection_changed(before.as_ref(), after.as_ref()));
        let Some((start, _)) = changed.next() else {
            return Ok(());
        };
        let end = changed.next_back().map_or(start, |(row, _)| row);
        let area = Rect::new(
            chat.x,
            chat.y + start as u16,
            chat.width,
            (end - start + 1) as u16,
        );
        terminal.redraw_rows(area, |buffer, links| {
            self.draw_chat(buffer, links, area, first + start);
        })
    }

    fn on_input(
        &mut self,
        event: Event,
        row_at_pointer: Option<usize>,
        smooth_scroll: &mut SmoothScroll,
    ) -> Result<bool> {
        let before = self.command_prefix().map(str::to_owned);
        let keep_running = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key)?,
            Event::Paste(text)
                if self.overlay.is_none() && !self.switching_chat && self.recall_load.is_none() =>
            {
                self.paste_text(&text);
                true
            }
            Event::FocusLost => {
                self.selecting = false;
                true
            }
            Event::Mouse(event) if self.overlay.is_none() && !self.switching_chat => {
                self.mouse(event, row_at_pointer, smooth_scroll);
                true
            }
            _ => true,
        };
        if self.command_prefix() != before.as_deref() {
            self.command_index = 0;
            self.command_menu_hidden = false;
            self.refresh_resume_results();
        }
        if self.resume_argument().is_some() {
            if self.saved_chats.is_none() && self.saved_chats_load.is_none() {
                let root = self.root.clone();
                self.saved_chats_load = Some(tokio::task::spawn_blocking(move || {
                    Session::saved_chats(&root)
                }));
            }
        } else {
            self.saved_chats = None;
            self.resume_results.clear();
        }
        Ok(keep_running)
    }

    fn finish_saved_chats(&mut self, result: Result<ChatScan>) {
        let (chats, skipped) = match result {
            Ok(result) => result,
            Err(error) => {
                self.flash = Some(format!("Could not list saved chats: {error:#}"));
                self.saved_chats = Some(Vec::new());
                return;
            }
        };
        if skipped != 0 {
            self.flash = Some(format!("Skipped {skipped} unreadable saved chat(s)"));
        } else if self.flash.is_none() && chats.iter().all(|chat| chat.info.id == self.info.id) {
            self.flash = Some("No other saved chats".into());
        }
        self.saved_chats = Some(chats);
        self.refresh_resume_results();
    }

    fn refresh_resume_results(&mut self) {
        self.resume_results = self
            .resume_argument()
            .map_or_else(Vec::new, |argument| self.resume_matches(argument));
    }

    fn command_prefix(&self) -> Option<&str> {
        let [line] = self.composer.lines() else {
            return None;
        };
        if !line.starts_with('/') {
            return None;
        }
        if let Some((name, argument)) = line.split_once(char::is_whitespace) {
            return Builtin::from_input(name)
                .filter(|command| {
                    command.has_options() && !argument.trim_start().contains(char::is_whitespace)
                })
                .map(|_| line.as_str());
        }
        Some(line)
    }

    fn resume_argument(&self) -> Option<&str> {
        let (name, argument) = self.command_prefix()?.split_once(char::is_whitespace)?;
        (name == Builtin::Resume.name()).then(|| argument.trim_start())
    }

    fn resume_matches(&self, argument: &str) -> Vec<Completion<'static>> {
        let exact = Uuid::parse_str(argument).ok();
        let argument = argument.to_lowercase();
        let chats = self
            .saved_chats
            .iter()
            .flatten()
            .filter(|chat| {
                chat.info.id != self.info.id
                    || (argument.is_empty()
                        && self
                            .saved_chats
                            .iter()
                            .flatten()
                            .any(|other| other.info.forked_from == Some(self.info.id)))
            })
            .filter_map(|chat| {
                let id = chat.info.id.to_string();
                let cwd = chat.info.cwd.to_string_lossy();
                let preview = chat.preview.as_deref().unwrap_or_default();
                let matches = match exact {
                    Some(exact) => exact == chat.info.id,
                    None => {
                        id.starts_with(&argument)
                            || cwd.to_lowercase().contains(&argument)
                            || preview.to_lowercase().contains(&argument)
                    }
                };
                if !matches {
                    return None;
                }

                let mut label = preview.to_owned();
                label.retain(|ch| !ch.is_control());
                if label.trim().is_empty() {
                    label = format!("Untitled ({})", &id[..8]);
                }

                if chat.info.id == self.info.id {
                    label.push_str(" (current)");
                }
                Some((
                    chat.info.id,
                    chat.info.forked_from,
                    Completion {
                        label,
                        description: "",
                        size: Some(chat.journal_bytes),
                        text: format!("/resume {id}"),
                        accepts_arguments: false,
                    },
                ))
            })
            .collect();
        group_forks(chats)
    }

    fn current_model(&self) -> Option<&Model> {
        self.models
            .iter()
            .find(|model| model.slug == self.info.model)
    }

    fn selected_effort(&self) -> &str {
        self.pending_efforts
            .back()
            .map(String::as_str)
            .or(self.effort.as_deref())
            .unwrap_or("auto")
    }

    fn effort_options(&self) -> Vec<&str> {
        let current = self.selected_effort();
        let mut options = vec!["auto"];
        let model = self.current_model();
        match model.and_then(|model| model.supported_reasoning_levels.as_deref()) {
            Some(levels) => options.extend(levels.iter().map(ReasoningLevel::effort)),
            None => options.extend(["none", "minimal", "low", "medium", "high", "xhigh"]),
        }
        if !options.contains(&current) {
            options.push(current);
        }
        options
    }

    fn command_matches(&self) -> Cow<'_, [Completion<'_>]> {
        let Some(prefix) = self
            .command_prefix()
            .filter(|_| !self.command_menu_hidden && self.overlay.is_none())
        else {
            return Cow::Borrowed(&[]);
        };

        if let Some((name, argument)) = prefix.split_once(char::is_whitespace) {
            let argument = argument.trim_start();
            let mut options = match Builtin::from_input(name) {
                Some(Builtin::Resume) => return Cow::Borrowed(&self.resume_results),
                Some(Builtin::Model) => {
                    let mut models = vec![(self.info.model.as_str(), "Current model")];
                    models.extend(
                        self.models
                            .iter()
                            .filter(|model| model.slug != self.info.model)
                            .map(|model| (model.slug.as_str(), "Set model")),
                    );
                    models
                }
                Some(Builtin::Effort) => self
                    .effort_options()
                    .into_iter()
                    .map(|effort| {
                        let description = if effort == self.selected_effort() {
                            "Current effort"
                        } else if effort == "auto" {
                            "Use model default"
                        } else {
                            "Set reasoning effort"
                        };
                        (effort, description)
                    })
                    .collect(),
                _ => return Cow::Borrowed(&[]),
            };
            options.retain(|(value, _)| value.starts_with(argument));
            options.sort_by_key(|(value, _)| *value != argument);
            return Cow::Owned(
                options
                    .into_iter()
                    .map(|(value, description)| Completion {
                        label: value.to_owned(),
                        description,
                        size: None,
                        text: format!("{name} {value}"),
                        accepts_arguments: false,
                    })
                    .collect(),
            );
        }

        Cow::Owned(
            self.command_items
                .iter()
                .filter_map(|item| {
                    let name = item.matching_name(prefix)?;
                    Some(Completion {
                        label: name.clone(),
                        description: &item.description,
                        size: None,
                        text: name,
                        accepts_arguments: item.accepts_arguments(),
                    })
                })
                .collect(),
        )
    }

    fn command_key(&mut self, key: KeyEvent) -> Result<bool> {
        if !key.modifiers.is_empty()
            || !matches!(
                key.code,
                KeyCode::Esc | KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter
            )
        {
            return Ok(false);
        }
        let matches = self.command_matches();
        let count = matches.len();
        if count == 0 {
            return Ok(false);
        }
        let selected = self.command_index.min(count - 1);

        match key.code {
            KeyCode::Esc => self.command_menu_hidden = true,
            KeyCode::Up => self.command_index = (selected + count - 1) % count,
            KeyCode::Down => self.command_index = (selected + 1) % count,
            KeyCode::Tab | KeyCode::Enter => {
                let completion = &matches[selected];
                let opens_options =
                    Builtin::from_input(&completion.text).is_some_and(Builtin::has_options);
                let mut text = completion.text.clone();
                if opens_options || (key.code == KeyCode::Tab && completion.accepts_arguments) {
                    text.push(' ');
                }
                self.composer = Composer::from_prompt(Prompt {
                    text,
                    images: Vec::new(),
                });
                if key.code == KeyCode::Enter && !opens_options {
                    self.submit()?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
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
            self.overlay_key(key)?;
            return Ok(true);
        }

        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if last_escape.is_some_and(|pressed| pressed.elapsed() <= DOUBLE_ESCAPE) {
                self.overlay = Some(Overlay::History(0));
                return Ok(true);
            }
            self.last_escape = Some(Instant::now());
        }

        if self.recall_load.is_none() && self.command_key(key)? {
            return Ok(true);
        }

        match (key.code, key.modifiers) {
            (KeyCode::BackTab, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Tab, KeyModifiers::SHIFT) => self.cycle_effort()?,
            (KeyCode::Esc, _) if self.drag.take().is_some() => self.selecting = false,
            (KeyCode::Esc, _) => self.stop(),
            (KeyCode::Char('c'), KeyModifiers::CONTROL) if key.kind == KeyEventKind::Repeat => {}
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                if self.composer.is_empty() {
                    return Ok(false);
                }
                self.drag = None;
                self.selecting = false;
                self.flash = None;
                self.clear_composer();
            }
            (KeyCode::Char('v'), KeyModifiers::CONTROL) => self.paste_clipboard(),
            (KeyCode::Char('j'), KeyModifiers::CONTROL) if self.recall_load.is_none() => {
                self.composer.insert_newline();
            }
            (KeyCode::Enter, KeyModifiers::NONE) => self.submit()?,
            (KeyCode::Enter, _) if self.recall_load.is_none() => {
                self.composer.insert_newline();
            }
            (KeyCode::PageUp, _) => self.move_scroll(-(self.page as isize)),
            (KeyCode::PageDown, _) => self.move_scroll(self.page as isize),
            (KeyCode::End, KeyModifiers::CONTROL) => self.top = None,
            (direction @ (KeyCode::Up | KeyCode::Down), KeyModifiers::NONE) => {
                let up = direction == KeyCode::Up;
                if self.recalled.is_some() || !self.composer.vertical(up) {
                    self.recall(up);
                }
            }
            _ if self.recall_load.is_some() => {}
            _ => {
                self.flash = None;
                if self.composer.input(key) {
                    self.recalled = None;
                    self.unsent = None;
                }
            }
        }
        Ok(true)
    }

    fn submit(&mut self) -> Result<()> {
        if self.recall_load.is_some() {
            self.flash = Some("Loading recalled attachments…".into());
            return Ok(());
        }
        let mut prompt = self.composer.prompt();
        self.flash = None;
        if prompt.text.trim().is_empty() {
            return Ok(());
        }

        let mut text = prompt.text.as_str();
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
        if text.len() != prompt.text.len() {
            prompt.text = text.to_owned();
        }

        let text = prompt.text.trim();
        let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        if let Some(command) = Builtin::from_input(name).filter(|command| command.has_options()) {
            let argument = argument.trim();
            if argument.is_empty() && prompt.images.is_empty() {
                self.composer = Composer::from_prompt(Prompt {
                    text: format!("{name} "),
                    images: Vec::new(),
                });
                self.command_menu_hidden = false;
                self.command_index = 0;
            } else if !prompt.images.is_empty() || argument.contains(char::is_whitespace) {
                self.flash = Some(format!("{name} takes one argument"));
            } else if command == Builtin::Resume {
                self.switch_chat(Some(argument))?;
            } else if self.model_pending || !self.pending_efforts.is_empty() {
                self.flash = Some("Wait for the pending settings change".into());
            } else {
                self.change_settings(command, argument)?;
            }
            return Ok(());
        }

        match Builtin::from_input(text) {
            Some(Builtin::Copy) => self.copy_last_message(),
            Some(Builtin::New) => return self.switch_chat(None),
            Some(Builtin::Fork) if self.status.is_working() => {
                self.flash = Some("Wait for the current turn to finish before forking".into());
                return Ok(());
            }
            Some(Builtin::Fork) => {
                self.commands
                    .send(Command::Fork)
                    .context("The agent stopped")?;
                self.status = Status::Working(Some("Forking"));
            }
            Some(Builtin::History) => self.overlay = Some(Overlay::History(0)),
            Some(Builtin::Session) => self.overlay = Some(Overlay::Session),
            Some(Builtin::Help) => self.overlay = Some(Overlay::Help),
            Some(Builtin::Latest) => self.top = None,
            _ if self.status.is_working() => {
                self.steering.lock().unwrap().push_back(prompt);
            }
            _ => self.send(prompt)?,
        }
        self.clear_composer();
        Ok(())
    }

    fn switch_chat(&mut self, argument: Option<&str>) -> Result<()> {
        if self.status.is_working() {
            self.flash = Some("Wait for the current turn to finish before switching chats".into());
            return Ok(());
        }
        if self.model_pending || !self.pending_efforts.is_empty() {
            self.flash = Some("Wait for the pending settings change".into());
            return Ok(());
        }
        let id = match argument.map(Uuid::parse_str).transpose() {
            Ok(id) => id,
            Err(_) => {
                self.flash = Some("No saved chat matches".into());
                return Ok(());
            }
        };
        self.clear_composer();
        if id == Some(self.info.id) {
            return Ok(());
        }

        self.commands
            .send(Command::SwitchChat(id))
            .context("The agent stopped")?;
        self.switching_chat = true;
        self.status = Status::Working(Some(if id.is_some() {
            "Resuming"
        } else {
            "Starting chat"
        }));
        Ok(())
    }

    fn change_settings(&mut self, builtin: Builtin, argument: &str) -> Result<()> {
        match builtin {
            Builtin::Model => {
                self.commands
                    .send(Command::SetModel(argument.to_owned()))
                    .context("The agent stopped")?;
                self.model_pending = true;
                if self.status.is_working() {
                    self.flash = Some("Model change pending until this turn finishes".into());
                }
            }
            Builtin::Effort if self.effort_options().contains(&argument) => {
                self.set_effort(argument.to_owned())?;
            }
            Builtin::Effort => {
                self.flash = Some(format!("Unknown effort: {argument}"));
                return Ok(());
            }
            _ => unreachable!(),
        }
        self.clear_composer();
        Ok(())
    }

    fn cycle_effort(&mut self) -> Result<()> {
        if self.model_pending {
            self.flash = Some("Wait for the pending model change".into());
            return Ok(());
        }

        let current = self.selected_effort();
        let options = self.effort_options();
        let next = options
            .iter()
            .position(|effort| *effort == current)
            .map_or(0, |index| (index + 1) % options.len());
        if options[next] != current {
            self.set_effort(options[next].to_owned())?;
        }
        Ok(())
    }

    fn set_effort(&mut self, effort: String) -> Result<()> {
        self.commands
            .send(Command::SetEffort(effort.clone()))
            .context("The agent stopped")?;
        self.pending_efforts.push_back(effort);
        self.flash = None;
        Ok(())
    }

    fn finish_settings_change(&mut self) {
        self.model_pending = false;
        self.pending_efforts.pop_front();
    }

    fn clear_composer(&mut self) {
        self.recall_load = None;
        self.composer = Composer::default();
        self.recalled = None;
        self.unsent = None;
    }

    fn send(&mut self, prompt: Prompt) -> Result<()> {
        let cancel = CancellationToken::new();
        self.commands
            .send(Command::Send {
                prompt,
                cancel: cancel.clone(),
                steering: self.steering.clone(),
            })
            .context("The agent stopped")?;
        self.cancel = Some(cancel);
        self.status = Status::Working(Some("Waiting"));
        self.top = None;
        self.drag = None;
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
            self.status = Status::Working(Some("Stopping"));
        }
    }

    fn on_agent(&mut self, event: agent::Event, output: &mut impl io::Write) -> Result<()> {
        match event {
            agent::Event::Skills(skills) => self.command_items = menu_items(skills),
            agent::Event::Models(models) => self.models = models,
            agent::Event::Entry(entry) => {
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
                if matches!(entry, Entry::User { .. }) {
                    self.work_started = Some(Instant::now());
                    self.work_seconds = 0;
                    self.prompt_entries.push(self.history.len());
                }
                self.history.push(entry);
            }
            agent::Event::MessageStarted(phase) => {
                if phase == Some(MessagePhase::FinalAnswer) {
                    if self.draft_phase != Some(MessagePhase::FinalAnswer) {
                        self.settle_trailing_work();
                        self.draft.clear();
                        self.draft_phase = phase;
                        self.dirty_draft = true;
                    }
                } else if phase == Some(MessagePhase::Commentary) {
                    if !self.draft.is_empty() && self.draft_phase == Some(MessagePhase::Commentary)
                    {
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
            agent::Event::SettingsChanged { model, effort } => {
                self.info.model = model;
                self.effort = effort;
                self.finish_settings_change();
                self.flash = None;
            }
            agent::Event::SettingsError(error) => {
                self.finish_settings_change();
                self.flash = Some(error);
            }
            agent::Event::MetricsError(error) => self.flash = Some(error),
            agent::Event::Forked(id) => {
                self.info.id = id;
                self.top = None;
            }
            agent::Event::ChatResult(result) => match *result {
                Ok(chat) => {
                    let mut view = Self::new(
                        chat.info,
                        self.root.clone(),
                        chat.history,
                        chat.effort,
                        chat.usage,
                        std::mem::take(&mut self.models),
                        self.commands.clone(),
                    );
                    view.command_items = menu_items(chat.skills);
                    view.clipboard = self.clipboard.take();
                    *self = view;
                }
                Err(error) => {
                    self.switching_chat = false;
                    self.status = Status::Idle;
                    self.flash = Some(format!("Could not open chat: {error:#}"));
                }
            },
            agent::Event::Rewound(rewound) => {
                self.history = rewound.history;
                self.prompt_entries = prompt_entries(&self.history);
                self.recall_load = None;
                self.composer = Composer::from_prompt(rewound.draft);
                self.recalled = None;
                self.unsent = None;
                self.command_menu_hidden = true;
                self.top = None;
                self.drag = None;
                self.selecting = false;
                self.pressed_tool = None;
                self.expanded_tools.clear();
                self.collapsed_work.clear();
                self.draft.clear();
                self.draft_phase = None;
                self.dirty_chat = true;
                self.flash = rewound.rebuilt_context.then(|| {
                    "Rebuilt context from earlier chat messages; tool results omitted".into()
                });
            }
            agent::Event::Finished(outcome) => {
                if self.work_started.take().is_some() {
                    self.relayout_trailing_work();
                }
                let was_turn = self.cancel.take().is_some();
                let next = self.steering.lock().unwrap().pop_front();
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
            }
        }
        Ok(())
    }

    fn scroll_target(&self) -> usize {
        self.top.unwrap_or(self.max_scroll).min(self.max_scroll)
    }

    fn set_scroll_target(&mut self, row: usize) {
        self.top = (row < self.max_scroll).then_some(row);
    }

    fn move_scroll(&mut self, amount: isize) {
        self.set_scroll_target(self.scroll_target().saturating_add_signed(amount));
    }

    fn selection_scroll_step(&self) -> Option<(usize, usize, usize)> {
        if !self.selecting || self.overlay.is_some() || self.switching_chat || self.chat.height == 0
        {
            return None;
        }
        let (direction, column) = self.drag.as_ref()?.edge?;
        let top = self.scroll_target().checked_add_signed(direction)?;
        let row = if direction < 0 {
            top
        } else {
            top + usize::from(self.chat.height - 1)
        };
        (top <= self.max_scroll).then_some((top, row, column))
    }

    fn extend_selection(&mut self, row: usize, column: usize) {
        if let Some(drag) = &mut self.drag {
            drag.moved |= drag.position != (row, column);
            if let Some(offset) = self.timeline.offset(row, column) {
                drag.end = offset;
            }
        }
    }

    fn mouse(
        &mut self,
        mouse: MouseEvent,
        row_at_pointer: Option<usize>,
        smooth_scroll: &mut SmoothScroll,
    ) {
        let in_chat = self.chat.contains((mouse.column, mouse.row).into());
        let column = usize::from(mouse.column.saturating_sub(self.chat.x));
        let mut row = row_at_pointer
            .unwrap_or_else(|| self.scroll + usize::from(mouse.row.saturating_sub(self.chat.y)));
        match mouse.kind {
            MouseEventKind::ScrollUp => self.move_scroll(-1),
            MouseEventKind::ScrollDown => self.move_scroll(1),
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = None;
                self.selecting = false;
                self.flash = None;
                self.pressed_tool = None;
                if in_chat
                    && self.timeline.link(row, column).is_none()
                    && let Some(toggle) = self.timeline.tool_toggle(row, column)
                {
                    self.pressed_tool = Some((row, column, toggle));
                }
                if in_chat && let Some(offset) = self.timeline.offset(row, column) {
                    self.drag = Some(Drag {
                        origin: offset.clone(),
                        end: offset,
                        position: (row, column),
                        moved: false,
                        edge: None,
                    });
                    self.selecting = true;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.pressed_tool = None;
                if !self.selecting {
                    return;
                }
                if let Some(drag) = &mut self.drag {
                    drag.edge = if mouse.row <= self.chat.top() {
                        row = self.scroll;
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
                let selecting = std::mem::take(&mut self.selecting);
                if let Some((pressed_row, pressed_column, toggle)) = self.pressed_tool.take()
                    && in_chat
                    && (pressed_row, pressed_column) == (row, column)
                    && self.timeline.tool_toggle(row, column) == Some(toggle)
                {
                    match toggle {
                        ToolToggle::Work(work_start) => {
                            if work_start == self.history.len() {
                                if !self.collapsed_work.remove(&work_start) {
                                    self.collapsed_work.insert(work_start);
                                }
                                self.dirty_draft = true;
                            } else {
                                let end = work_block_end(&self.history, work_start);
                                if self.work_is_unsettled(end) {
                                    if !self.collapsed_work.remove(&work_start) {
                                        self.collapsed_work.insert(work_start);
                                        self.expanded_tools.remove(&ToolToggle::Work(work_start));
                                    }
                                } else if !self.expanded_tools.remove(&ToolToggle::Work(work_start))
                                {
                                    self.expanded_tools.insert(ToolToggle::Work(work_start));
                                }
                            }
                        }
                        ToolToggle::Group(index)
                        | ToolToggle::Input(index)
                        | ToolToggle::Output(index) => {
                            let opened = if self.expanded_tools.remove(&toggle) {
                                false
                            } else {
                                self.expanded_tools.insert(toggle);
                                true
                            };
                            if opened
                                && let Some(block) = self.work_block_containing(index)
                                && self
                                    .work_is_unsettled(work_block_end(&self.history, block.entry))
                            {
                                self.expanded_tools.insert(ToolToggle::Work(block.entry));
                            }
                        }
                    }
                    self.drag = None;
                    self.top = Some(smooth_scroll.hold_position().unwrap_or(self.scroll));
                    let index = match toggle {
                        ToolToggle::Work(index)
                        | ToolToggle::Group(index)
                        | ToolToggle::Input(index)
                        | ToolToggle::Output(index) => index,
                    };
                    if let Some(block) = self.work_block_containing(index) {
                        self.queue_relayout(block);
                    }
                } else if selecting && self.drag.as_ref().is_some_and(|drag| drag.moved) {
                    self.copy_selection();
                } else if selecting
                    && let Some(drag) = &self.drag
                    && in_chat
                    && drag.position == (row, column)
                    && let Some(Link::File(path)) = self.timeline.link(row, column)
                    && let Err(error) = open_file_link(&self.info.cwd, path)
                {
                    self.flash = Some(error.to_string());
                }
            }
            _ => {}
        }
    }

    fn clipboard(&mut self) -> Result<&mut arboard::Clipboard> {
        if self.clipboard.is_none() {
            self.clipboard = Some(arboard::Clipboard::new()?);
        }
        self.clipboard.as_mut().context("Clipboard is unavailable")
    }

    fn copy_selection(&mut self) {
        let Some(range) = self.drag.as_ref().and_then(Drag::range) else {
            return;
        };
        let Some(text) = self.timeline.copied.get(range) else {
            return;
        };
        self.flash = Some(copy_to_clipboard(text));
    }

    fn copy_last_message(&mut self) {
        let message = self.history.iter().rev().find_map(|entry| match entry {
            Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        });
        self.flash = Some(match message {
            Some(text) => copy_to_clipboard(text),
            None => "No assistant message to copy yet".into(),
        });
    }

    fn paste_text(&mut self, text: &str) {
        self.recalled = None;
        self.unsent = None;
        if let Some(path) = attachments::dropped_file(text, &self.info.cwd) {
            let bytes = attachments::read_file(&path);
            self.attach(bytes);
        } else {
            self.composer
                .insert_str(clean(&text.replace("\r\n", "\n").replace('\r', "\n")));
        }
    }

    fn paste_clipboard(&mut self) {
        if self.recall_load.is_some() {
            self.flash = Some("Loading recalled attachments…".into());
            return;
        }

        match self.clipboard().and_then(attachments::paste_image) {
            Ok(Some(bytes)) => self.attach(Ok(bytes)),
            Ok(None) => match self
                .clipboard()
                .and_then(|clipboard| Ok(clipboard.get_text()?))
            {
                Ok(text) => self.paste_text(&text),
                Err(error) => self.flash = Some(format!("Nothing to paste: {error}")),
            },
            Err(error) => self.flash = Some(format!("Could not paste: {error}")),
        }
    }

    fn attach(&mut self, bytes: Result<Vec<u8>>) {
        if self.recall_load.is_some() {
            self.flash = Some("Loading recalled attachments…".into());
            return;
        }
        self.recalled = None;
        self.unsent = None;
        self.flash = match bytes {
            Ok(bytes) => {
                self.composer.attach(bytes);
                None
            }
            Err(error) => Some(error.to_string()),
        };
    }

    fn prompts(&self) -> impl ExactSizeIterator<Item = (usize, &Entry)> {
        self.prompt_entries
            .iter()
            .rev()
            .map(|&index| (index, &self.history[index]))
    }

    fn recall(&mut self, up: bool) {
        if self.recall_load.is_some() {
            return;
        }
        let index = match (up, self.recalled) {
            (true, None) => 0,
            (true, Some(index)) => index + 1,
            (false, Some(index)) if index > 0 => index - 1,
            (false, Some(_)) => {
                self.recall_load = None;
                if self.flash.as_deref() == Some("Loading recalled attachments…") {
                    self.flash = None;
                }
                self.composer = Composer::from_prompt(self.unsent.take().unwrap_or_default());
                self.recalled = None;
                return;
            }
            (false, None) => return,
        };
        let Some((_, Entry::User { text, images, .. })) = self.prompts().nth(index) else {
            return;
        };
        let prompt = Prompt {
            text: text.clone(),
            images: Vec::new(),
        };
        let images = images.clone();
        if self.recalled.is_none() {
            self.unsent = Some(self.composer.prompt());
        }
        self.recall_load = if images.is_empty() {
            if self.flash.as_deref() == Some("Loading recalled attachments…") {
                self.flash = None;
            }
            None
        } else {
            self.flash = Some("Loading recalled attachments…".into());
            let session = self.root.join("sessions").join(self.info.id.to_string());
            Some(tokio::task::spawn_blocking(move || {
                images
                    .into_iter()
                    .filter_map(|image| {
                        let bytes = attachments::read_file(&image.path(&session)).ok()?;
                        Some(Image {
                            number: image.number,
                            bytes,
                        })
                    })
                    .collect()
            }))
        };
        self.recalled = Some(index);
        self.composer = Composer::from_prompt(prompt);
    }

    fn overlay_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(Overlay::History(selected)) = self.overlay else {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
                self.overlay = None;
            }
            return Ok(());
        };
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Enter => {
                let target = self.prompts().nth(selected).map(|(index, _)| index);
                self.overlay = None;
                if let Some(index) = target {
                    if self.status.is_working() {
                        self.flash =
                            Some("Wait for the current turn to finish before rewinding".into());
                    } else {
                        self.commands
                            .send(Command::Rewind(index))
                            .context("The agent stopped")?;
                        self.status = Status::Working(Some("Rewinding"));
                    }
                }
            }
            KeyCode::Up => self.overlay = Some(Overlay::History(selected.saturating_sub(1))),
            KeyCode::Down => {
                let last = self.prompts().count().saturating_sub(1);
                self.overlay = Some(Overlay::History((selected + 1).min(last)));
            }
            _ => {}
        }
        Ok(())
    }

    fn draw(
        &mut self,
        frame: &mut Frame,
        links: &mut Links,
        smooth_scroll: &mut SmoothScroll,
        output: &mut impl io::Write,
    ) -> io::Result<Option<Position>> {
        let area = frame.area();
        let input_height = self.composer.height(area.width);
        let separator = u16::from(area.height >= input_height + 3);
        let pending = self.steering.lock().unwrap();
        // Without a steer, the separator is a trailing transcript row. It
        // scrolls out with the latest messages without resizing the region.
        let gap = if pending.is_empty() { 0 } else { separator };
        let trailing_gap = usize::from(separator - gap);
        let matches = self.command_matches();
        let menu_height = area
            .height
            .saturating_sub(input_height + separator + 2)
            .min(matches.len().min(6) as u16);
        let steering_height = area
            .height
            .saturating_sub(input_height + gap + menu_height + 2)
            .min(pending.len().min(3) as u16);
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
            let row = Rect::new(steering.x, steering.y + index as u16, steering.width, 1);
            let preview = clean(prompt.text.lines().next().unwrap_or_default());
            frame.render_widget(Line::from(format!("Steering: {preview}")).dim(), row);
        }
        drop(pending);
        self.draw_command_menu(frame, menu, &matches);

        let rebuild = self.dirty_chat || chat.width != self.chat.width;
        let mut changed_from = None;
        if rebuild {
            self.timeline = Timeline::default();
            self.work_blocks.clear();
            self.relayout_from = None;
            self.draft_start = ChatPosition::default();
            self.update_chat(chat.width.into());
            self.dirty_chat = false;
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
            .timeline
            .rows
            .len()
            .saturating_add(trailing_gap)
            .saturating_sub(usize::from(chat.height));
        self.page = usize::from(chat.height.saturating_sub(1).max(1));
        let (row, retained) = smooth_scroll.prepare(
            output,
            chat,
            self.scroll_target(),
            self.max_scroll,
            self.max_scroll > 0 && self.overlay.is_none() && !self.switching_chat,
            changed_from,
        )?;
        self.scroll = row;
        if let Some(retained) = retained {
            retained.refresh(output, |output, area, first| {
                paint_retained_row(output, area, |buffer, links| {
                    self.draw_chat(buffer, links, area, first);
                })
            })?;
        }

        self.draw_chat(frame.buffer_mut(), links, chat, self.scroll);
        let cursor = self.composer.draw(frame, input, self.overlay.is_none());
        draw_footer(frame, footer, self.status_line(), &self.status);
        if let Some(overlay) = self.overlay {
            self.draw_overlay(frame, links, chat, overlay);
        }
        Ok(cursor)
    }

    fn draw_chat(&self, buffer: &mut Buffer, links: &mut Links, area: Rect, first: usize) {
        if area.is_empty() {
            return;
        }

        let selection = self.drag.as_ref().and_then(Drag::range);
        for (y, row) in (area.top()..area.bottom()).zip(self.timeline.rows.iter().skip(first)) {
            let start = buffer.index_of(area.x, y);
            let row_links = &mut links[start..start + usize::from(area.width)];
            row.draw(
                buffer,
                Rect::new(area.x, y, area.width, 1),
                row_links,
                &self.timeline.copied,
                selection.as_ref(),
            );
        }
    }

    fn draw_command_menu(&self, frame: &mut Frame, area: Rect, items: &[Completion<'_>]) {
        if area.is_empty() {
            return;
        }
        let visible = usize::from(area.height);
        let selected = self.command_index.min(items.len().saturating_sub(1));
        let start = (selected + 1).saturating_sub(visible);
        let name_width = if self
            .command_prefix()
            .is_some_and(|prefix| prefix.contains(char::is_whitespace))
        {
            items.iter().map(|item| item.label.len()).max()
        } else {
            self.command_items.iter().map(CommandItem::name_width).max()
        }
        .unwrap_or(0)
        .min(usize::from(area.width) / 2);

        for (index, item) in items.iter().skip(start).take(visible).enumerate() {
            let row = Rect::new(area.x, area.y + index as u16, area.width, 1);
            if index + start == selected {
                frame.buffer_mut().set_style(
                    row,
                    Style::default().fg(Color::White).bg(HIGHLIGHT_BACKGROUND),
                );
            }

            if let Some(bytes) = item.size {
                let size = Line::from(file_size(bytes)).dim().right_aligned();
                let [name, detail] = Layout::horizontal([
                    Constraint::Fill(1),
                    Constraint::Length(size.width() as u16),
                ])
                .spacing(2)
                .areas(row);
                frame.render_widget(Line::from(item.label.as_str()), name);
                frame.render_widget(size, detail);
                continue;
            }

            let name = format!("{:<name_width$.name_width$}  ", item.label);
            let description = clean(item.description).dim();
            frame.render_widget(Line::from(vec![name.into(), description]), row);
        }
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

    fn work_is_unsettled(&self, end: usize) -> bool {
        self.draft_phase != Some(MessagePhase::FinalAnswer)
            && self.history[end..]
                .iter()
                .all(|entry| matches!(entry, Entry::Notice { .. }))
    }

    fn is_work_open(&self, start: usize, unsettled: bool) -> bool {
        if unsettled {
            !self.collapsed_work.contains(&start)
        } else {
            self.expanded_tools.contains(&ToolToggle::Work(start))
        }
    }

    fn work_message_count(&self, start: usize, end: usize) -> usize {
        let live_commentary = end == self.history.len()
            && self.draft_phase == Some(MessagePhase::Commentary)
            && !self.draft.is_empty();
        commentary_count(&self.history, start, end) + usize::from(live_commentary)
    }

    fn relayout_trailing_work(&mut self) {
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
        if self.work_message_count(block.entry, end) > 0 && self.is_work_open(block.entry, true) {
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

    fn render_draft(&mut self, width: usize) {
        self.draft_start.truncate(&mut self.timeline);
        if self.draft.is_empty() {
            return;
        }

        // shortcut: only the latest part is shown until the complete reply is committed.
        const PREVIEW_BYTES: usize = 16 * 1024;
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

            let first = self.timeline.rows.len();
            let inner_width = branch_content_width(width);
            if trailing.is_some() {
                self.timeline.gap();
            }
            let commentary_first = self.timeline.rows.len();
            if start != 0 {
                self.timeline.ui(
                    "… Showing the latest part of the streaming reply",
                    Style::default().dim(),
                );
            }
            markdown::render(
                &mut self.timeline,
                &clean(&self.draft[start..]),
                inner_width,
            );
            for row in &mut self.timeline.rows[commentary_first..] {
                row.tool_toggle = Some((0..inner_width, toggle));
            }
            apply_rail(
                &mut self.timeline.rows[first..commentary_first],
                width,
                Rail::Straight,
                Some(toggle),
            );
            work_branch(&mut self.timeline.rows[commentary_first..], width, toggle);
            close_rail(&mut self.timeline.rows[commentary_first..], width);
            return;
        }

        if start != 0 {
            self.timeline.ui(
                "… Showing the latest part of the streaming reply",
                Style::default().dim(),
            );
        }
        markdown::render(&mut self.timeline, &clean(&self.draft[start..]), width);
    }

    fn update_chat(&mut self, width: usize) -> usize {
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

        let mut index = start.entry;
        while index < self.history.len() {
            if is_work_start(&self.history, index) {
                self.work_blocks
                    .push(ChatPosition::at_end(index, &self.timeline));
                let end = work_block_end(&self.history, index);
                let messages = self.work_message_count(index, end);
                let unsettled = self.work_is_unsettled(end);
                let open = self.is_work_open(index, unsettled);
                let live_commentary = end == self.history.len()
                    && self.draft_phase == Some(MessagePhase::Commentary)
                    && !self.draft.is_empty()
                    && open;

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
                Self::draw_work_block(
                    &self.expanded_tools,
                    &mut self.timeline,
                    width,
                    index,
                    &self.history,
                    end,
                    messages,
                    open,
                    live_commentary,
                    seconds,
                );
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
                    self.timeline.plain(
                        &clean(text),
                        width,
                        Style::default().fg(Color::White),
                        Some(HIGHLIGHT_BACKGROUND),
                    );
                }
                Entry::Assistant { text, .. } => {
                    markdown::render(&mut self.timeline, &clean(text), width);
                }
                Entry::Rewind { .. } => {}
                Entry::Notice { text } => {
                    self.timeline
                        .ui(&clean(text).replace('\n', " "), Style::default().dim());
                }
                Entry::Activity { .. } => unreachable!(),
            }
            index += 1;
        }
        self.draft_start = ChatPosition::at_end(self.history.len(), &self.timeline);
        self.dirty_draft = true;
        changed_from
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_work_block(
        expanded_tools: &HashSet<ToolToggle>,
        document: &mut Timeline,
        width: usize,
        start: usize,
        history: &[Entry],
        end: usize,
        messages: usize,
        open: bool,
        continues: bool,
        seconds: u64,
    ) {
        if messages == 0 {
            Self::draw_tool_stretch(
                expanded_tools,
                document,
                width,
                start,
                &history[start..end],
                Some(seconds),
            );
            return;
        }

        let work_toggle = ToolToggle::Work(start);
        work_header(
            document,
            &history[start..end],
            width,
            work_toggle,
            open,
            seconds,
        );
        if !open {
            return;
        }

        let inner_width = branch_content_width(width);
        let first = document.rows.len();
        let mut index = start;
        let mut endpoint = None;
        while index < end {
            if is_commentary(history, index) {
                let Entry::Assistant { text, .. } = &history[index] else {
                    unreachable!()
                };
                let text = clean(text);
                if !text.trim().is_empty() {
                    let gap = document.rows.len();
                    if gap > first {
                        document.gap();
                    }
                    let segment = document.rows.len();

                    markdown::render(document, &text, inner_width);
                    for row in &mut document.rows[segment..] {
                        row.tool_toggle = Some((0..inner_width, work_toggle));
                    }
                    apply_rail(
                        &mut document.rows[gap..segment],
                        width,
                        Rail::Straight,
                        Some(work_toggle),
                    );
                    work_branch(&mut document.rows[segment..], width, work_toggle);
                    if segment < document.rows.len() {
                        endpoint = Some(segment);
                    }
                }
                index += 1;
            } else if is_grouped_activity(&history[index]) {
                let stretch_start = index;
                while index < end && is_grouped_activity(&history[index]) {
                    index += 1;
                }
                let segment = document.rows.len();
                let expanded = Self::draw_tool_stretch(
                    expanded_tools,
                    document,
                    inner_width,
                    stretch_start,
                    &history[stretch_start..index],
                    None,
                );
                work_branch(&mut document.rows[segment..], width, work_toggle);
                endpoint = (!expanded).then_some(segment);
            } else if let Entry::Notice { text } = &history[index] {
                let segment = document.rows.len();
                document.ui(&clean(text).replace('\n', " "), Style::default().dim());
                work_branch(&mut document.rows[segment..], width, work_toggle);
                endpoint = Some(segment);
                index += 1;
            } else {
                index += 1;
            }
        }

        if !continues && let Some(endpoint) = endpoint {
            close_rail(&mut document.rows[endpoint..], width);
        }
    }

    fn draw_tool_stretch(
        expanded_tools: &HashSet<ToolToggle>,
        document: &mut Timeline,
        width: usize,
        start: usize,
        entries: &[Entry],
        top_level_seconds: Option<u64>,
    ) -> bool {
        let top_level = top_level_seconds.is_some();
        let group = ToolToggle::Group(start);
        let details = entries.iter().enumerate().filter(|(_, entry)| {
            !matches!(entry, Entry::Notice { text } if matches!(transcript_edit(text), Some(TranscriptEdit::Applied)))
        });
        let detail_count = details.clone().count();
        let expanded = detail_count > 0 && expanded_tools.contains(&group);
        let first = document.rows.len();
        let summary_width = if top_level {
            rail_content_width(width)
        } else {
            width
        };
        summary_label(
            document,
            &activity_summary(entries),
            top_level_seconds.unwrap_or_else(|| work_ms(entries) / 1000),
            summary_width,
            group,
        );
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
            if let Entry::Activity { detail, code, .. } = entry {
                let input = ToolToggle::Input(start + offset);
                if expanded_tools.contains(&input) {
                    Self::draw_expanded_tool(
                        expanded_tools,
                        document,
                        inner_width,
                        start + offset,
                        code.as_deref(),
                        detail,
                    );
                } else {
                    let code = clean(code.as_deref().unwrap_or("Python input not saved"));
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
            } else if let Entry::Notice { text } = entry {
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
        code: Option<&str>,
        detail: &str,
    ) {
        let saved = code.is_some();
        let code = clean(code.unwrap_or("Python input not saved"));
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

    fn status_line(&self) -> String {
        let effort = self.selected_effort();
        let input = (self.usage.model == self.info.model && self.usage.last.input_tokens > 0)
            .then_some(self.usage.last.input_tokens);
        let context_window = self
            .current_model()
            .and_then(|model| model.context_window)
            .filter(|limit| *limit > 0);
        let context = match (input, context_window) {
            (Some(input), Some(limit)) => {
                let percent = input as f64 * 100.0 / limit as f64;
                format!("{percent:.1}%/{}", tokens(limit))
            }
            (None, Some(limit)) => format!("?/{}", tokens(limit)),
            (Some(input), None) => format!("{} context", tokens(input)),
            (None, None) => "context pending".into(),
        };
        let mut parts = vec![self.info.model.clone(), effort.into(), context];
        if let Some(flash) = &self.flash {
            parts.push(flash.clone());
        }
        if self.top.is_some() {
            parts.push("Ctrl+End latest".into());
        }
        clean(&parts.join(" "))
    }

    fn draw_overlay(&self, frame: &mut Frame, links: &mut Links, chat: Rect, overlay: Overlay) {
        if chat.height < 3 || chat.width < 4 {
            return;
        }
        let width = chat.width.min(76);
        let max_rows = usize::from(chat.height - 2).min(14);
        let (title, lines) = match overlay {
            Overlay::Help => (
                " Keys ",
                vec![
                    Line::from("Enter send · Shift+Enter / Ctrl+J newline"),
                    Line::from("Esc stop · F10 quit"),
                    Line::from("Ctrl+C clear draft or quit if empty"),
                    Line::from("Drag to copy chat text"),
                    Line::from("Use terminal shortcuts to open web links and paste text"),
                    Line::from("Ctrl+V pastes from the host; drop an image file to attach"),
                    Line::from("Page Up / Down scroll · Ctrl+End latest · Up / Down recall"),
                    Line::from("/ opens the command menu · Shift+Tab cycles reasoning effort"),
                ],
            ),
            Overlay::Session => {
                let usage = &self.usage;
                let mut lines = vec![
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
                    let percent = 100.0 * cached as f64 / reported as f64;
                    lines.push(Line::from(format!(
                        "{cached} cached ({percent:.1}%), {fresh} fresh"
                    )));
                    if reported < usage.total_input {
                        lines.push(Line::from(format!(
                            "Cache data available for {reported} input tokens"
                        )));
                    }
                } else if usage.total_input > 0 {
                    lines.push(Line::from("Cache data unavailable"));
                }
                (" Session ", lines)
            }
            Overlay::History(selected) => {
                let start = (selected + 1).saturating_sub(max_rows);
                let mut lines: Vec<_> = self
                    .prompts()
                    .enumerate()
                    .skip(start)
                    .take(max_rows)
                    .filter_map(|(index, (_, entry))| {
                        let Entry::User { text, .. } = entry else {
                            return None;
                        };
                        let label = prompt_preview(text, usize::from(width - 2));
                        Some(if index == selected {
                            Line::from(label).reversed()
                        } else {
                            Line::from(label)
                        })
                    })
                    .collect();
                if lines.is_empty() {
                    lines.push(Line::from("No earlier prompts"));
                }
                (" History · Enter to rewind ", lines)
            }
        };
        let height = (lines.len().min(max_rows) as u16 + 2).min(chat.height);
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
            Paragraph::new(Text::from(lines)).block(Block::bordered().title(title)),
            area,
        );
    }
}

fn copy_to_clipboard(text: &str) -> String {
    match execute!(stdout(), CopyToClipboard::to_clipboard_from(text)) {
        Ok(()) => "Copied to clipboard".into(),
        Err(error) => format!("Could not copy: {error}"),
    }
}

fn prompt_entries(history: &[Entry]) -> Vec<usize> {
    history
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| matches!(entry, Entry::User { .. }).then_some(index))
        .collect()
}

fn prompt_preview(text: &str, limit: usize) -> String {
    let mut label = String::new();
    let mut space = false;
    for ch in text.chars().take(limit * 4) {
        if ch.is_whitespace() {
            space = !label.is_empty();
        } else if !ch.is_control() {
            if space {
                label.push(' ');
                space = false;
            }
            label.push(ch);
            if label.len() >= limit * 2 {
                break;
            }
        }
    }
    label
}

enum TranscriptEdit {
    Applied,
    Rejected,
}

fn transcript_edit(text: &str) -> Option<TranscriptEdit> {
    // Both outcomes are saved as notices, including in older sessions.
    if text.starts_with("Ignored transcript edit: ") {
        return Some(TranscriptEdit::Rejected);
    }

    let counts = text
        .strip_prefix("Loaded transcript edit (")?
        .strip_suffix(" items).")?;
    let (before, after) = counts.split_once(" → ")?;
    before.parse::<usize>().ok()?;
    after.parse::<usize>().ok()?;
    Some(TranscriptEdit::Applied)
}

fn is_grouped_activity(entry: &Entry) -> bool {
    match entry {
        Entry::Activity { .. } => true,
        Entry::Notice { text } => transcript_edit(text).is_some(),
        _ => false,
    }
}

fn is_mid_turn_notice(text: &str) -> bool {
    text.starts_with("Restored the previous transcript.")
        || text.starts_with("Used the previous transcript for this response;")
}

fn is_work_start(history: &[Entry], index: usize) -> bool {
    match &history[index] {
        Entry::Activity { .. } => true,
        Entry::Assistant { .. } => is_commentary(history, index),
        Entry::Notice { text } => transcript_edit(text).is_some(),
        _ => false,
    }
}

fn work_block_end(history: &[Entry], start: usize) -> usize {
    let mut end = start;
    let mut cursor = start;
    while cursor < history.len() {
        if is_work_start(history, cursor) {
            cursor += 1;
            end = cursor;
        } else if matches!(&history[cursor], Entry::Notice { text } if is_mid_turn_notice(text)) {
            cursor += 1;
        } else {
            break;
        }
    }
    end
}

fn commentary_count(history: &[Entry], start: usize, end: usize) -> usize {
    (start..end)
        .filter(|&index| {
            is_commentary(history, index)
                && matches!(&history[index], Entry::Assistant { text, .. } if !clean(text).trim().is_empty())
        })
        .count()
}

fn work_header(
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
        &work_summary(entries),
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

fn work_summary(entries: &[Entry]) -> String {
    let summary = activity_summary(entries);
    if summary.is_empty() {
        "Commentary".into()
    } else {
        summary
    }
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
    fn span(self) -> timeline::Span {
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

fn close_rail(rows: &mut [Row], width: usize) {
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

fn activity_summary(entries: &[Entry]) -> String {
    #[derive(PartialEq)]
    enum Item<'a> {
        Files(&'static str),
        Frequency(&'static str),
        Outcome(&'static str),
        Ran(&'static str),
        Server(&'a str),
        Other(&'a str),
    }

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
            mcp_calls,
            ..
        } = entry
        else {
            if let Entry::Notice { text } = entry {
                match transcript_edit(text) {
                    Some(TranscriptEdit::Applied) => add(Item::Frequency("edited transcript"), 1),
                    Some(TranscriptEdit::Rejected) => {
                        add(Item::Outcome("failed to edit transcript"), 1)
                    }
                    None => {}
                }
            }
            continue;
        };
        for action in actions {
            match action {
                Action::Read(id) => add(Item::Files("read"), u64::from(reads.insert(id))),
                Action::Edit(id) => add(Item::Files("edited"), u64::from(edits.insert(id))),
                Action::Search => add(Item::Frequency("searched"), 1),
                Action::GitInspect => inspected_git = true,
                Action::Git => add(Item::Ran("Git command"), 1),
                Action::Commit => add(Item::Outcome("committed"), 1),
                Action::Push => add(Item::Outcome("pushed"), 1),
                Action::Shell => add(Item::Ran("shell command"), 1),
            }
        }

        // Older journals only have the model-facing summary.
        let commands = summary.strip_prefix("Ran ").and_then(|tail| {
            tail.strip_suffix(" shell commands")
                .or_else(|| tail.strip_suffix(" shell command"))
                .and_then(|count| count.parse::<u64>().ok())
        });
        if let Some(commands) = commands {
            if actions.is_empty() {
                add(Item::Ran("shell command"), commands);
            }
        } else if summary == "Ran Python" {
            if actions.is_empty() && mcp_calls.is_empty() {
                add(Item::Ran("Python call"), 1);
            }
        } else {
            add(Item::Other(summary), 1);
        }

        for (server, count) in mcp_calls {
            add(Item::Server(server), *count as u64);
        }
    }

    let mut parts = Vec::new();
    let mut previous_ran = false;
    for (item, count) in items {
        let suffix = if count == 1 { "" } else { "s" };
        let mut part = match item {
            Item::Files(verb) => format!("{verb} {count} file{suffix}"),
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
        if parts.is_empty() && !matches!(item, Item::Other(_)) {
            part[..1].make_ascii_uppercase();
        }
        previous_ran = matches!(item, Item::Ran(_));
        parts.push(part);
    }
    if inspected_git && parts.is_empty() {
        return "Checked Git".into();
    }
    parts.join(", ")
}

fn work_ms(entries: &[Entry]) -> u64 {
    entries.iter().fold(0u64, |total, entry| match entry {
        Entry::Assistant { work_ms, .. } | Entry::Activity { work_ms, .. } => {
            total.saturating_add(*work_ms)
        }
        _ => total,
    })
}

fn summary_label(
    document: &mut Timeline,
    label: &str,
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
    if duration.is_empty() || width < reserved + 2 {
        tool_label(document, label, toggle);
        return;
    }

    let available = width - reserved;
    let label = if label.width() > available {
        let mut columns = 0;
        let mut end = 0;
        for (offset, grapheme) in label.grapheme_indices(true) {
            columns += grapheme.width();
            if columns >= available {
                break;
            }
            end = offset + grapheme.len();
        }
        Cow::Owned(format!("{}…", label[..end].trim_end()))
    } else {
        Cow::Borrowed(label)
    };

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

fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut size = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        size /= 1024.0;
        if size < 1024.0 || unit == "EiB" {
            return format!("{size:.1} {unit}");
        }
    }
    unreachable!()
}

fn tokens(count: u64) -> String {
    if count < 1000 {
        count.to_string()
    } else if count.is_multiple_of(1000) {
        format!("{}k", count / 1000)
    } else {
        format!("{:.1}k", count as f64 / 1000.0)
    }
}

fn open_file_link(cwd: &Path, link: &str) -> Result<()> {
    let path = match reqwest::Url::parse(link) {
        Ok(url) if url.scheme() == "file" => url
            .to_file_path()
            .map_err(|()| anyhow::anyhow!("Invalid file link"))?,
        Ok(_) => bail!("Unsupported link type"),
        Err(_) => reqwest::Url::from_directory_path(cwd)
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
        .env_remove(crate::program_resume::TOKEN_ENV)
        .arg("-t")
        .arg(&path)
        .spawn()
        .context("Could not open file")?;
    #[cfg(not(target_os = "macos"))]
    open::that_detached(&path).context("Could not open file")?;
    Ok(())
}

fn draw_footer(frame: &mut Frame, footer: Rect, details_text: String, status: &Status) {
    let activity = match status {
        Status::Working(Some(label)) => *label,
        _ => "",
    };
    let activity = Line::from(activity).dim().right_aligned();
    let [details, label] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(activity.width() as u16),
    ])
    .spacing(u16::from(activity.width() > 0))
    .areas(footer);
    frame.render_widget(Line::from(details_text).dim(), details);
    frame.render_widget(activity, label);
}
// Matches arrive newest first. Insert each ancestor on first encounter so
// activity in a fork moves its entire group up, without changing search results.
fn group_forks(chats: Vec<(Uuid, Option<Uuid>, Completion<'static>)>) -> Vec<Completion<'static>> {
    let parents: BTreeMap<_, _> = chats.iter().map(|(id, parent, _)| (*id, *parent)).collect();
    let mut seen = HashSet::new();
    let mut children: BTreeMap<Option<Uuid>, Vec<Uuid>> = BTreeMap::new();
    let mut rows = BTreeMap::new();
    for (id, _, row) in chats {
        rows.insert(id, row);
        let mut node = id;
        let mut path = HashSet::new();
        while seen.insert(node) {
            path.insert(node);
            let parent = parents[&node].filter(|p| parents.contains_key(p) && !path.contains(p));
            children.entry(parent).or_default().push(node);
            let Some(p) = parent else { break };
            node = p;
        }
    }
    let mut result = Vec::with_capacity(rows.len());
    let mut stack = Vec::new();
    let mut next = (None, String::new());
    loop {
        let (parent, prefix) = next;
        if let Some(ids) = children.remove(&parent) {
            let last = ids.len() - 1;
            for (i, id) in ids.into_iter().enumerate().rev() {
                stack.push((id, prefix.clone(), parent.is_some(), i == last));
            }
        }
        let Some((id, mut prefix, is_fork, last)) = stack.pop() else {
            break;
        };
        let mut row = rows.remove(&id).unwrap();
        if is_fork {
            let branch = if last { '└' } else { '├' };
            row.label = format!("{prefix}{branch}─{}", row.label);
            prefix.push_str(if last { "  " } else { "│ " });
        }
        result.push(row);
        next = (Some(id), prefix);
    }
    result
}
