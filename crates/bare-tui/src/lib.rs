#![expect(
    clippy::missing_errors_doc,
    reason = "Internal workspace APIs; repository policy excludes documentation"
)]
mod composer;
mod highlight;
mod input;
mod markdown;
mod picker;
mod screen;
mod scrollbar;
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
use tokio_util::sync::CancellationToken;
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;
use uuid::Uuid;

use self::composer::Composer;
use self::highlight::Highlighter;
use self::input::{Input, InputEvent, KittyInput};
use self::screen::{Links, Screen, paint_retained_row};
use self::scrollbar::{Geometry as ScrollbarGeometry, HoverChange, Press as ScrollbarPress, Scrollbar};
use self::smooth_scroll::{FRAME_INTERVAL, SmoothScroll};
use self::status::Status;
use self::timeline::{Link, Row, Timeline, ToolToggle, clean, decoration};

mod attachments;
mod chat;
mod commands;
mod interaction;
mod menu;
mod program_resume;
mod view;
mod work;
use bare_proto::{
    self as agent, Action, Entry, ImageSource, MessagePhase, Model, Outcome, Paste, Prompt,
    ReasoningLevel, SavedChat, SessionInfo, SessionUsage, Steering, TranscriptEdit,
};
type Command = agent::Command<CancellationToken>;
use crate::commands::{Builtin, CommandItem, menu_items};
use crate::program_resume::ProgramResume;
use work::{is_work_start, render_reply, work_block_end, work_ms};

const HIGHLIGHT_BACKGROUND: Color = Color::Rgb(38, 37, 39);
const DOUBLE_ESCAPE: Duration = Duration::from_millis(500);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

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
        let input = if let Some(input) = previous_mouse_mode.and_then(|_| KittyInput::open().ok()) {
            terminal.backend().write_all(b"\x1b[?5523h")?;
            Input::Detailed(input)
        } else {
            if previous_mouse_mode == Some(true) {
                terminal.backend().write_all(b"\x1b[?5523l")?;
            }
            Input::Legacy(EventStream::new())
        };
        execute!(
            terminal.backend(),
            EnableBracketedPaste,
            EnableMouseCapture,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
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
    Ok((matches!(exit, Exit::Quit) && view.persisted).then_some(view.info.id))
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
    position: (usize, usize),
    selection: Option<Range<usize>>,
    moved: bool,
    words: bool,
    edge: Option<(isize, usize)>,
}

#[derive(Clone, Copy)]
enum Overlay {
    Tasks(usize),
    Help,
    Session,
}

#[derive(Clone)]
struct Completion {
    label: String,
    description: String,
    detail: Option<String>,
    action: picker::Action,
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

struct PendingRewind {
    prompt: usize,
    previous: Composer,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent display and input flags are not exclusive states"
)]
pub struct View {
    info: SessionInfo,
    root: PathBuf,
    effort: Option<String>,
    models: Vec<Model>,
    model_pending: bool,
    switching_chat: bool,
    picker: picker::Picker,
    saved_chats: Option<Vec<SavedChat>>,
    resume_results: Vec<Completion>,
    saved_chats_load: bool,
    pending_efforts: VecDeque<String>,
    history: Vec<Entry>,
    prompt_entries: Vec<ChatPosition>,
    draft: String,
    draft_phase: Option<MessagePhase>,
    composer: Composer,
    prompt_draw_pending: bool,
    pending_rewind: Option<PendingRewind>,
    recalled: Option<usize>,
    image_request: Option<Uuid>,
    persisted: bool,
    unsent: Option<Prompt>,
    status: Status,
    flash: Option<String>,
    cancel: Option<CancellationToken>,
    steering: Steering,
    tasks: Vec<agent::BackgroundTask>,
    commands: UnboundedSender<Command>,
    usage: SessionUsage,
    overlay: Option<Overlay>,
    last_escape: Option<Instant>,
    last_click: Option<(Instant, Position)>,
    command_items: Vec<CommandItem>,
    command_index: usize,
    command_menu_hidden: bool,
    drag: Option<Drag>,
    selecting: bool,
    pressed_tool: Option<(usize, usize, ToolToggle)>,
    expanded_tools: HashSet<ToolToggle>,
    collapsed_work: HashSet<usize>,
    timeline: Timeline,
    dirty_draft: bool,
    draft_start: ChatPosition,
    work_blocks: Vec<ChatPosition>,
    work_started: Option<Instant>,
    work_seconds: u64,
    relayout_from: Option<ChatPosition>,
    chat: Rect,
    top: Option<usize>,
    // Kitty's grid can start one row below the first partially visible row.
    scroll: usize,
    visible_top: usize,
    max_scroll: usize,
    page: usize,
    scrollbar: Scrollbar,
}

fn copy_to_clipboard(text: &str) -> String {
    match execute!(stdout(), CopyToClipboard::to_clipboard_from(text)) {
        Ok(()) => "Copied to clipboard".into(),
        Err(error) => format!("Could not copy: {error}"),
    }
}

fn prompt_entries(history: &[Entry]) -> Vec<ChatPosition> {
    history
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            matches!(entry, Entry::User { .. }).then_some(ChatPosition {
                entry: index,
                ..ChatPosition::default()
            })
        })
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

fn cell(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}
