use std::io::{self, BufWriter, Stdout, Write as _, stdout};
use std::mem;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};
use crossterm::{execute, queue};
use ratatui::backend::{Backend as _, CrosstermBackend};
use ratatui::buffer::{Buffer, Cell, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Rect};
use ratatui::{Frame, Terminal};

type Backend = CrosstermBackend<BufWriter<Stdout>>;

pub struct Screen {
    terminal: Terminal<Backend>,
    // This buffer follows Kitty's cell grid, including moves that never go
    // through a full Ratatui frame.
    displayed: Buffer,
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
            cursor: None,
        })
    }

    pub fn backend(&mut self) -> &mut Backend {
        self.terminal.backend_mut()
    }

    pub fn draw(
        &mut self,
        render: impl FnOnce(&mut Frame, &mut Vec<u8>) -> io::Result<Option<Position>>,
    ) -> io::Result<()> {
        queue!(self.backend(), BeginSynchronizedUpdate)?;
        let drawn = (|| {
            self.terminal.autoresize()?;
            let mut commands = Vec::new();
            let mut frame = self.terminal.get_frame();
            frame.buffer_mut().reset();
            let cursor = render(&mut frame, &mut commands)?;
            let mut next = mem::take(self.terminal.current_buffer_mut());
            if self.displayed.area != next.area {
                self.displayed.resize(next.area);
                self.displayed.reset();
            }

            let backend = self.terminal.backend_mut();
            backend.write_all(&commands)?;
            backend.draw(self.displayed.diff_iter(&next))?;
            mem::swap(&mut self.displayed, &mut next);
            *self.terminal.current_buffer_mut() = next;
            self.cursor = cursor;
            if let Some(cursor) = cursor {
                queue!(self.backend(), Show, MoveTo(cursor.x, cursor.y))
            } else {
                queue!(self.backend(), Hide)
            }
        })();
        let finished = execute!(self.backend(), EndSynchronizedUpdate);
        drawn.and(finished)
    }

    pub fn redraw_rows(&mut self, area: Rect, render: impl FnOnce(&mut Buffer)) -> io::Result<()> {
        debug_assert_eq!(area.x, self.displayed.area.x);
        debug_assert_eq!(area.width, self.displayed.area.width);
        let start = self.displayed.index_of(area.x, area.y);
        let end = start + usize::from(area.width) * usize::from(area.height);
        let previous = Buffer {
            area,
            content: self.displayed.content[start..end].to_vec(),
        };
        let mut next = Buffer::empty(area);
        render(&mut next);

        let mut changes = previous.diff_iter(&next).peekable();
        if changes.peek().is_none() {
            return Ok(());
        }

        queue!(self.backend(), BeginSynchronizedUpdate)?;
        let cursor = self.cursor;
        let drawn = (|| {
            self.backend().draw(changes)?;
            if let Some(cursor) = cursor {
                queue!(self.backend(), MoveTo(cursor.x, cursor.y))?;
            }
            Ok(())
        })();
        let finished = execute!(self.backend(), EndSynchronizedUpdate);
        drawn.and(finished)?;
        self.displayed.content[start..end].swap_with_slice(&mut next.content);
        Ok(())
    }

    pub fn scroll(
        &mut self,
        chat: Rect,
        previous_row: usize,
        row: usize,
        command: impl FnOnce(&mut Backend) -> io::Result<()>,
        draw_rows: impl FnOnce(&mut Buffer, Rect, usize),
    ) -> io::Result<()> {
        queue!(self.backend(), BeginSynchronizedUpdate)?;
        let drawn = (|| {
            command(self.backend())?;
            if row != previous_row {
                let rows = previous_row.abs_diff(row).min(usize::from(chat.height));
                let height = rows as u16;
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
                draw_rows(&mut incoming, edge, first_row);
                self.replace_rows(chat, edge, incoming, rows, row > previous_row)?;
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
        edge: Rect,
        mut incoming: Buffer,
        rows: usize,
        forward: bool,
    ) -> io::Result<()> {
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
                erase.push((edge.x + end as u16, y));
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
        backend.draw(Buffer::empty(edge).diff_iter(&incoming))?;
        // CrosstermBackend::draw resets the style, including the background.
        for (x, y) in erase {
            queue!(backend, MoveTo(x, y), Clear(ClearType::UntilNewLine))?;
        }
        for cell in &mut incoming.content {
            cell.set_diff_option(CellDiffOption::None);
        }

        let start = self.displayed.index_of(chat.x, chat.y);
        let cells = &mut self.displayed.content[start..start + width * usize::from(chat.height)];
        if forward {
            cells.rotate_left(rows * width);
        } else {
            cells.rotate_right(rows * width);
        }

        let start = self.displayed.index_of(edge.x, edge.y);
        self.displayed.content[start..start + incoming.content.len()]
            .swap_with_slice(&mut incoming.content);
        Ok(())
    }
}

pub fn paint_retained_row(
    output: &mut impl std::io::Write,
    area: Rect,
    render: impl FnOnce(&mut Buffer),
) -> io::Result<()> {
    let mut row = Buffer::empty(area);
    render(&mut row);
    for cell in &mut row.content {
        cell.set_diff_option(CellDiffOption::AlwaysUpdate);
    }
    CrosstermBackend::new(output).draw(Buffer::empty(area).diff_iter(&row))
}
