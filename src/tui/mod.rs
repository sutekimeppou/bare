mod attachments;
mod chat;
mod composer;
mod highlight;
mod interaction;
mod markdown;
mod menu;
mod picker;
mod program_resume;
mod screen;
mod scrollbar;
mod status;
mod timeline;
mod view;
mod work;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, stdin, stdout};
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
use futures_util::StreamExt as _;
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
use self::screen::{Links, Screen};
use self::scrollbar::Scrollbar;
use self::status::Status;
use self::timeline::{Link, Row, Timeline, ToolToggle, clean, decoration};

use crate::app::{self, Command, ImageSource, Outcome, Paste, Steering};
use crate::chat::{
    Action, Entry, MessagePhase, Model, Prompt, ReasoningLevel, SavedChat, SessionInfo,
    SessionUsage, TranscriptEdit,
};
use crate::commands::CommandItem;
use program_resume::ProgramResume;
use work::{is_work_start, render_reply, work_block_end, work_ms};

const HIGHLIGHT_BACKGROUND: Color = Color::Rgb(38, 37, 39);
const DOUBLE_ESCAPE: Duration = Duration::from_millis(500);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

enum Exit {
    Quit,
    Disconnected,
}

pub async fn run(mut view: View, events: UnboundedReceiver<app::Event>) -> Result<Option<Uuid>> {
    let program_resume = ProgramResume::detect();
    let mut terminal = Screen::init()?;
    tokio::task::spawn_blocking(highlight::warm_python);
    let result = async {
        execute!(
            terminal.backend(),
            EnableBracketedPaste,
            EnableMouseCapture,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        )?;
        view.run(&mut terminal, events, program_resume.as_ref())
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

struct Completion {
    label: String,
    description: String,
    detail: Option<String>,
    action: picker::Action,
}

type ChatScan = (Vec<SavedChat>, usize);

#[derive(Clone, Copy, Default)]
struct DraftStart {
    entry: usize,
    rows: usize,
    copied: usize,
}

struct Recall {
    index: usize,
    unsent: Composer,
}

pub struct View {
    info: SessionInfo,
    root: PathBuf,
    effort: Option<String>,
    models: Vec<Model>,
    model_pending: bool,
    switching_chat: bool,
    picker: picker::Picker,
    saved_chats: Option<Vec<SavedChat>>,
    saved_chats_load: bool,
    pending_efforts: VecDeque<String>,
    history: Vec<Entry>,
    draft: String,
    draft_phase: Option<MessagePhase>,
    composer: Composer,
    recall: Option<Recall>,
    image_request: Option<Uuid>,
    persisted: bool,
    status: Status,
    flash: Option<String>,
    cancel: Option<CancellationToken>,
    steering: Steering,
    tasks: Vec<app::BackgroundTask>,
    commands: UnboundedSender<Command>,
    local_events: tokio::sync::mpsc::WeakUnboundedSender<app::Event>,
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
    rebuild: bool,
    dirty_draft: bool,
    draft_start: DraftStart,
    work_started: Option<Instant>,
    work_seconds: u64,
    chat: Rect,
    top: Option<usize>,
    scroll: usize,
    max_scroll: usize,
    scrollbar: Scrollbar,
}

fn copy_to_clipboard(text: &str) -> String {
    match execute!(stdout(), CopyToClipboard::to_clipboard_from(text)) {
        Ok(()) => "Copied to clipboard".into(),
        Err(error) => format!("Could not copy: {error}"),
    }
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

fn single_line(text: &str) -> String {
    clean(text).replace(['\n', '\t'], " ")
}
