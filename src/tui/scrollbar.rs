use super::{
    Buffer, Color, Duration, Links, MouseButton, MouseEvent, MouseEventKind, Position, Rect, View,
    cell,
};
use ratatui::buffer::CellWidth as _;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Scrollbar {
    hovered: bool,
    grab: Option<u16>,
    pub hide_at: Option<Instant>,
}

impl Scrollbar {
    fn active(&self) -> bool {
        self.hovered || self.grab.is_some()
    }
    fn visible(&self) -> bool {
        self.active() || self.hide_at.is_some()
    }
    pub fn show(&mut self) {
        self.hide_at = (!self.active()).then(|| Instant::now() + Duration::from_secs(1));
    }
    pub fn release(&mut self, hovered: bool) -> bool {
        if self.grab.take().is_none() && self.hovered == hovered {
            return false;
        }
        self.hovered = hovered;
        self.show();
        true
    }
}

// Map either direction between the scroll range and the thumb's travel.
fn scale(value: usize, range: usize, target: usize) -> usize {
    if range == 0 {
        return 0;
    }
    let scaled = (value.min(range) as u128 * target as u128 + (range / 2) as u128) / range as u128;
    usize::try_from(scaled).expect("bounded by target")
}

impl View {
    pub(super) fn scrollable(&self) -> bool {
        self.max_scroll > 0
            && self.chat.width >= 2
            && self.chat.height > 0
            && self.overlay.is_none()
            && !self.switching_chat
    }

    fn thumb(&self) -> Rect {
        let height = usize::from(self.chat.height);
        let size = scale(height, height + self.max_scroll, height).clamp(height.min(2), height);
        let top = scale(self.scroll, self.max_scroll, height - size);
        Rect::new(
            self.chat.right() - 1,
            self.chat.y + cell(top),
            1,
            cell(size),
        )
    }

    pub(super) fn hover_scrollbar(&mut self, pointer: Position) -> bool {
        let hovered =
            self.scrollable() && self.chat.contains(pointer) && pointer.x == self.chat.right() - 1;
        !self.selecting && self.scrollbar.release(hovered)
    }

    pub(super) fn mouse_scrollbar(&mut self, mouse: MouseEvent) -> bool {
        use MouseEventKind::{Down, Drag, ScrollDown, ScrollUp, Up};
        if !self.scrollbar.visible() || !self.scrollable() {
            return false;
        }
        let pointer = Position::new(mouse.column, mouse.row);
        let thumb = self.thumb();
        let grab = match (mouse.kind, self.scrollbar.grab) {
            (Down(MouseButton::Left), _) if pointer.x == thumb.x && self.chat.contains(pointer) => {
                self.clear_chat_click();
                self.scrollbar.hovered = true;
                self.scrollbar.hide_at = None;
                if thumb.contains(pointer) {
                    self.scrollbar.grab = Some(pointer.y - thumb.y);
                    return true;
                }
                self.scrollbar.grab = Some(thumb.height / 2);
                thumb.height / 2
            }
            (Drag(MouseButton::Left), Some(grab)) => grab.min(thumb.height - 1),
            (Up(MouseButton::Left), Some(_)) => return self.hover_scrollbar(pointer),
            (ScrollUp | ScrollDown, Some(_)) => return true,
            _ => return false,
        };
        let offset = pointer.y.saturating_sub(self.chat.y + grab);
        let travel = self.chat.height - thumb.height;
        self.set_scroll_target(scale(offset.into(), travel.into(), self.max_scroll));
        true
    }

    pub(super) fn draw_scrollbar(&self, buffer: &mut Buffer, links: &mut Links) {
        if !self.scrollbar.visible() || !self.scrollable() {
            return;
        }
        let thumb = self.thumb();
        let x = thumb.x;
        let glyph = if self.scrollbar.active() {
            "█"
        } else {
            "┃"
        };
        for y in self.chat.top()..self.chat.bottom() {
            let mut bg = buffer[(x, y)].bg;
            if buffer[(x - 1, y)].cell_width() > 1 {
                bg = buffer[(x - 1, y)].bg;
                buffer[(x - 1, y)].set_symbol(" ");
                links[buffer.index_of(x - 1, y)] = None;
            }
            let (symbol, fg) = if thumb.contains((x, y).into()) {
                (glyph, Color::Gray)
            } else {
                ("│", Color::DarkGray)
            };
            let cell = &mut buffer[(x, y)];
            cell.reset();
            cell.set_symbol(symbol).set_fg(fg).set_bg(bg);
            links[buffer.index_of(x, y)] = None;
        }
    }
}
