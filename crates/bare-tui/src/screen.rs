use std::io::{self, BufWriter, Stdout, Write, stdout};
use std::mem;
use std::rc::Rc;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};
use crossterm::{execute, queue};
use ratatui::backend::{Backend as _, CrosstermBackend};
use ratatui::buffer::{Buffer, Cell, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Rect};
use ratatui::{Frame, Terminal};

type Backend = CrosstermBackend<BufWriter<Stdout>>;

// OSC 8 attributes are separate from Ratatui's cells, but follow the same grid.
pub type Links = [Option<Rc<str>>];

pub struct Screen {
    terminal: Terminal<Backend>,
    // This buffer follows Kitty's cell grid, including moves that never go
    // through a full Ratatui frame.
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
        render: impl FnOnce(&mut Frame, &mut Links, &mut Vec<u8>) -> io::Result<Option<Position>>,
    ) -> io::Result<()> {
        queue!(self.backend(), BeginSynchronizedUpdate)?;
        let drawn = (|| {
            self.terminal.autoresize()?;
            let mut commands = Vec::new();
            let mut frame = self.terminal.get_frame();
            frame.buffer_mut().reset();
            self.frame_links
                .resize(frame.buffer_mut().content.len(), None);
            self.frame_links.fill(None);
            let cursor = render(&mut frame, &mut self.frame_links, &mut commands)?;
            let mut next = mem::take(self.terminal.current_buffer_mut());
            let resized = self.displayed.area != next.area;
            if resized {
                self.displayed.resize(next.area);
                self.displayed.reset();
                self.displayed_links.clear();
                self.displayed_links.resize(next.content.len(), None);
            }

            let backend = self.terminal.backend_mut();
            backend.write_all(&commands)?;
            mark_link_changes(&mut next, &self.displayed_links, &self.frame_links);
            let mut changes = self.displayed.diff_iter(&next).peekable();
            let painted = changes.peek().is_some();
            draw_cells(backend, next.area, &self.frame_links, changes)?;
            reset_diff_options(&mut next);
            mem::swap(&mut self.displayed, &mut next);
            mem::swap(&mut self.displayed_links, &mut self.frame_links);
            *self.terminal.current_buffer_mut() = next;
            if let Some(position) = cursor {
                if painted || resized || !commands.is_empty() || cursor != self.cursor {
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

    pub fn redraw_footer(&mut self, render: impl FnOnce(&mut Buffer, Rect)) -> io::Result<()> {
        let area = self.displayed.area;
        if area.is_empty() {
            return Ok(());
        }
        let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);
        self.redraw_rows(footer, |buffer, _| {
            render(buffer, footer);
            None
        })
    }

    pub fn redraw_rows(
        &mut self,
        area: Rect,
        render: impl FnOnce(&mut Buffer, &mut Links) -> Option<Position>,
    ) -> io::Result<()> {
        debug_assert_eq!(area.x, self.displayed.area.x);
        debug_assert_eq!(area.width, self.displayed.area.width);
        let start = self.displayed.index_of(area.x, area.y);
        let end = start + usize::from(area.width) * usize::from(area.height);
        let previous = Buffer {
            area,
            content: self.displayed.content[start..end].to_vec(),
        };
        let mut next = Buffer::empty(area);
        let mut links = vec![None; next.content.len()];
        // Only prompt repaints move the caret. Other regions preserve it.
        let cursor = render(&mut next, &mut links).or(self.cursor);
        mark_link_changes(&mut next, &self.displayed_links[start..end], &links);

        let mut changes = previous.diff_iter(&next).peekable();
        if changes.peek().is_none() && cursor == self.cursor {
            return Ok(());
        }

        queue!(self.backend(), BeginSynchronizedUpdate)?;
        let drawn = (|| {
            draw_cells(self.backend(), area, &links, changes)?;
            if let Some(cursor) = cursor {
                queue!(self.backend(), MoveTo(cursor.x, cursor.y))?;
            }
            Ok(())
        })();
        let finished = execute!(self.backend(), EndSynchronizedUpdate);
        drawn.and(finished)?;
        self.cursor = cursor;
        reset_diff_options(&mut next);
        self.displayed.content[start..end].swap_with_slice(&mut next.content);
        self.displayed_links[start..end].swap_with_slice(&mut links);
        Ok(())
    }

    pub fn scroll(
        &mut self,
        chat: Rect,
        previous_row: usize,
        row: usize,
        command: impl FnOnce(&mut Backend) -> io::Result<()>,
        draw_rows: impl FnOnce(&mut Buffer, &mut Links, Rect, usize),
    ) -> io::Result<()> {
        queue!(self.backend(), BeginSynchronizedUpdate)?;
        let drawn = (|| {
            command(self.backend())?;
            if row != previous_row {
                let rows = previous_row.abs_diff(row).min(usize::from(chat.height));
                let height = super::cell(rows);
                let (edge_y, first_row) = if row > previous_row {
                    (
                        chat.bottom() - height,
                        row + usize::from(chat.height) - rows,
                    )
                } else {
                    (chat.top(), row)
                };
                let edge = Rect::new(chat.x, edge_y, chat.width, height);
                let mut incoming = Buffer::empty(edge);
                let mut links = vec![None; incoming.content.len()];
                draw_rows(&mut incoming, &mut links, edge, first_row);
                self.replace_rows(chat, incoming, links, row > previous_row)?;
                if let Some(cursor) = self.cursor {
                    queue!(self.backend(), MoveTo(cursor.x, cursor.y))?;
                }
            }
            Ok(())
        })();
        let finished = execute!(self.backend(), EndSynchronizedUpdate);
        drawn.and(finished)
    }

    fn replace_rows(
        &mut self,
        chat: Rect,
        mut incoming: Buffer,
        mut links: Vec<Option<Rc<str>>>,
        forward: bool,
    ) -> io::Result<()> {
        let edge = incoming.area;
        let rows = usize::from(edge.height);
        // The chat fills the screen width, so erasing to EOL is safe and
        // its cells form a contiguous slice in the cached screen.
        debug_assert_eq!(chat.x, self.displayed.area.x);
        debug_assert_eq!(chat.width, self.displayed.area.width);
        let width = usize::from(chat.width);
        let mut erase = Vec::new();
        for (y, line) in (edge.top()..edge.bottom()).zip(incoming.content.chunks_exact_mut(width)) {
            let mut end = line
                .iter()
                .rposition(|cell| *cell != Cell::EMPTY)
                .map_or(0, |last| {
                    // Erasing the continuation cell would erase the whole glyph.
                    (last + usize::from(line[last].cell_width().max(1))).min(width)
                });
            // On short tails, writing spaces costs less than a cursor move and EL.
            if width - end >= 16 {
                erase.push((edge.x + super::cell(end), y));
            } else {
                end = width;
            }

            // Kitty can reuse retained cells at the edge, so repaint even blank
            // cells in the prefix. Let Ratatui handle wide cell continuations.
            for cell in &mut line[..end] {
                cell.set_diff_option(CellDiffOption::AlwaysUpdate);
            }
        }
        let backend = self.backend();
        draw_cells(
            backend,
            edge,
            &links,
            Buffer::empty(edge).diff_iter(&incoming),
        )?;
        // CrosstermBackend::draw resets the style, including the background.
        for (x, y) in erase {
            queue!(backend, MoveTo(x, y), Clear(ClearType::UntilNewLine))?;
        }
        reset_diff_options(&mut incoming);

        let start = self.displayed.index_of(chat.x, chat.y);
        let end = start + width * usize::from(chat.height);
        let cells = &mut self.displayed.content[start..end];
        let cached_links = &mut self.displayed_links[start..end];
        if forward {
            cells.rotate_left(rows * width);
            cached_links.rotate_left(rows * width);
        } else {
            cells.rotate_right(rows * width);
            cached_links.rotate_right(rows * width);
        }

        let start = self.displayed.index_of(edge.x, edge.y);
        let end = start + incoming.content.len();
        self.displayed.content[start..end].swap_with_slice(&mut incoming.content);
        self.displayed_links[start..end].swap_with_slice(&mut links);
        Ok(())
    }
}

pub fn paint_retained_row(
    output: &mut impl std::io::Write,
    area: Rect,
    render: impl FnOnce(&mut Buffer, &mut Links),
) -> io::Result<()> {
    let mut row = Buffer::empty(area);
    let mut links = vec![None; row.content.len()];
    render(&mut row, &mut links);
    for cell in &mut row.content {
        cell.set_diff_option(CellDiffOption::AlwaysUpdate);
    }
    draw_cells(
        &mut CrosstermBackend::new(output),
        area,
        &links,
        Buffer::empty(area).diff_iter(&row),
    )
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
