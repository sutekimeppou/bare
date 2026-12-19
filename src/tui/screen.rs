use std::io::{self, BufWriter, Stdout, Write, stdout};
use std::mem;
use std::rc::Rc;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use crossterm::{execute, queue};
use ratatui::backend::{Backend as _, CrosstermBackend};
use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::layout::{Position, Rect};
use ratatui::{Frame, Terminal};

type Backend = CrosstermBackend<BufWriter<Stdout>>;

// OSC 8 attributes are separate from Ratatui's cells, but follow the same grid.
pub type Links = [Option<Rc<str>>];

pub struct Screen {
    terminal: Terminal<Backend>,
    displayed: Buffer,
    displayed_links: Vec<Option<Rc<str>>>,
    frame_links: Vec<Option<Rc<str>>>,
    cursor: Option<Position>,
}

impl Screen {
    pub fn init() -> io::Result<Self> {
        // Keep Ratatui's alternate-screen setup, raw mode and panic hook.
        ratatui::try_init()?;
        let backend = CrosstermBackend::new(BufWriter::with_capacity(64 * 1024, stdout()));
        let terminal = Terminal::new(backend).inspect_err(|_| {
            let _ = ratatui::try_restore();
        })?;
        Ok(Self {
            terminal,
            displayed: Buffer::default(),
            displayed_links: Vec::new(),
            frame_links: Vec::new(),
            cursor: None,
        })
    }

    pub fn backend(&mut self) -> &mut Backend {
        self.terminal.backend_mut()
    }

    pub fn draw(
        &mut self,
        render: impl FnOnce(&mut Frame, &mut Links) -> Option<Position>,
    ) -> io::Result<()> {
        queue!(self.backend(), BeginSynchronizedUpdate)?;
        let drawn = (|| {
            self.terminal.autoresize()?;
            let mut frame = self.terminal.get_frame();
            frame.buffer_mut().reset();
            self.frame_links
                .resize(frame.buffer_mut().content.len(), None);
            self.frame_links.fill(None);
            let cursor = render(&mut frame, &mut self.frame_links);
            let mut next = mem::take(self.terminal.current_buffer_mut());
            let resized = self.displayed.area != next.area;
            if resized {
                self.displayed.resize(next.area);
                self.displayed.reset();
                self.displayed_links.clear();
                self.displayed_links.resize(next.content.len(), None);
            }

            let backend = self.terminal.backend_mut();

            mark_link_changes(&mut next, &self.displayed_links, &self.frame_links);
            let mut changes = self.displayed.diff_iter(&next).peekable();
            let painted = changes.peek().is_some();
            draw_cells(backend, next.area, &self.frame_links, changes)?;
            reset_diff_options(&mut next);
            mem::swap(&mut self.displayed, &mut next);
            mem::swap(&mut self.displayed_links, &mut self.frame_links);
            *self.terminal.current_buffer_mut() = next;
            if let Some(position) = cursor {
                if painted || resized || cursor != self.cursor {
                    queue!(self.backend(), MoveTo(position.x, position.y))?;
                }
                if self.cursor.is_none() {
                    queue!(self.backend(), Show)?;
                }
            } else if self.cursor.is_some() || resized {
                queue!(self.backend(), Hide)?;
            }
            self.cursor = cursor;
            Ok(())
        })();
        let finished = execute!(self.backend(), EndSynchronizedUpdate);
        drawn.and(finished)
    }
}

fn mark_link_changes(buffer: &mut Buffer, before: &Links, after: &Links) {
    // A destination can change even if the text and its styling are identical.
    for ((cell, before), after) in buffer.content.iter_mut().zip(before).zip(after) {
        if before != after {
            cell.set_diff_option(CellDiffOption::AlwaysUpdate);
        }
    }
}

fn reset_diff_options(buffer: &mut Buffer) {
    for cell in &mut buffer.content {
        cell.set_diff_option(CellDiffOption::None);
    }
}

fn draw_cells<'a>(
    backend: &mut CrosstermBackend<impl Write>,
    area: Rect,
    links: &Links,
    changes: impl Iterator<Item = (u16, u16, &'a Cell)>,
) -> io::Result<()> {
    let link_at = |x: u16, y: u16| {
        let i = usize::from(y - area.y) * usize::from(area.width) + usize::from(x - area.x);
        links[i].as_deref()
    };
    let mut changes = changes.peekable();
    while let Some(&(x, y, _)) = changes.peek() {
        let uri = link_at(x, y);
        let run = std::iter::from_fn(|| changes.next_if(|&(x, y, _)| link_at(x, y) == uri));
        if let Some(uri) = uri {
            write!(backend, "\x1b]8;;{uri}\x1b\\")?;
            let drawn = backend.draw(run);
            drawn.and(backend.write_all(b"\x1b]8;;\x1b\\"))?;
        } else {
            backend.draw(run)?;
        }
    }
    Ok(())
}
