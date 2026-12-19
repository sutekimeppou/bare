use std::time::Duration;

use ratatui::buffer::{Buffer, CellWidth as _};
use ratatui::layout::{Position, Rect};
use ratatui::style::Color;
use tokio::time::Instant;

use super::screen::Links;

const HIDE_DELAY: Duration = Duration::from_millis(1000);
const TRACK: &str = "│";
const THUMB: &str = "┃";
const ACTIVE_THUMB: &str = "█";
const TRACK_COLOR: Color = Color::DarkGray;
const THUMB_COLOR: Color = Color::Gray;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HoverChange {
    Unchanged,
    StyleChanged,
    VisibilityChanged,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Missed,
    Thumb,
    Track(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub column: u16,
    pub track_top: u16,
    pub track_height: u16,
    pub thumb_top: u16,
    pub thumb_height: u16,
    pub max_scroll: usize,
}

impl Geometry {
    pub fn new(chat: Rect, scroll_top: usize, max_scroll: usize) -> Option<Self> {
        if chat.width < 2 || chat.height == 0 || max_scroll == 0 {
            return None;
        }
        let track = u64::from(chat.height);
        let max = u64::try_from(max_scroll).unwrap_or(u64::MAX);
        let content = track.saturating_add(max);
        let proportional = (track * track + content / 2) / content;
        let thumb = proportional.clamp(track.min(2), track);
        let max_thumb_offset = track - thumb;
        let clamped_top = scroll_top.min(max_scroll);
        let thumb_offset = if max_thumb_offset == 0 {
            0
        } else {
            let top = u128::try_from(clamped_top).unwrap_or(0);
            let max = u128::try_from(max_scroll).unwrap_or(1);
            u16::try_from((top * u128::from(max_thumb_offset) + max / 2) / max).unwrap_or(0)
        };
        let thumb_height = u16::try_from(thumb).unwrap_or(chat.height);
        Some(Self {
            column: chat.right() - 1,
            track_top: chat.y,
            track_height: chat.height,
            thumb_top: chat.y + thumb_offset,
            thumb_height,
            max_scroll,
        })
    }

    pub fn contains(self, pointer: Position) -> bool {
        pointer.x == self.column
            && pointer.y >= self.track_top
            && pointer.y < self.track_top + self.track_height
    }

    pub fn thumb_contains(self, y: u16) -> bool {
        y >= self.thumb_top && y < self.thumb_top + self.thumb_height
    }

    pub fn scroll_top_for_pointer(self, pointer_y: u16, grab_offset: u16) -> usize {
        let max_thumb_offset = i32::from(self.track_height - self.thumb_height);
        if max_thumb_offset <= 0 {
            return 0;
        }
        let grab_offset = grab_offset.min(self.thumb_height.saturating_sub(1));
        let offset = (i32::from(pointer_y) - i32::from(self.track_top) - i32::from(grab_offset))
            .clamp(0, max_thumb_offset);
        let offset = u128::try_from(offset).unwrap_or(0);
        let denom = u128::try_from(max_thumb_offset).unwrap_or(1);
        let max = u128::try_from(self.max_scroll).unwrap_or(0);
        usize::try_from((offset * max + denom / 2) / denom).unwrap_or(self.max_scroll)
    }

    pub fn draw(self, buffer: &mut Buffer, mut links: Option<&mut Links>, area: Rect, active: bool) {
        if self.column < area.x || self.column >= area.right() {
            return;
        }
        let top = area.top().max(self.track_top);
        let bottom = area.bottom().min(self.track_top + self.track_height);
        let thumb_glyph = if active { ACTIVE_THUMB } else { THUMB };
        for y in top..bottom {
            let mut bg = buffer[(self.column, y)].bg;
            if self.column > area.x && buffer[(self.column - 1, y)].cell_width() > 1 {
                bg = buffer[(self.column - 1, y)].bg;
                buffer[(self.column - 1, y)].set_symbol(" ");
                if let Some(links) = links.as_deref_mut() {
                    let index = buffer.index_of(self.column - 1, y);
                    links[index] = None;
                }
            }
            let (glyph, fg) = if self.thumb_contains(y) {
                (thumb_glyph, THUMB_COLOR)
            } else {
                (TRACK, TRACK_COLOR)
            };
            let cell = &mut buffer[(self.column, y)];
            cell.reset();
            cell.set_symbol(glyph).set_fg(fg).set_bg(bg);
            if let Some(links) = links.as_deref_mut() {
                let index = buffer.index_of(self.column, y);
                links[index] = None;
            }
        }
    }
}

#[derive(Default)]
pub struct Scrollbar {
    visible: bool,
    hovered: bool,
    drag: Option<u16>,
    hide_at: Option<Instant>,
}

impl Scrollbar {
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn is_active(&self) -> bool {
        self.hovered || self.drag.is_some()
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn hide_deadline(&self) -> Option<Instant> {
        self.hide_at
    }

    pub fn clear(&mut self) {
        self.visible = false;
        self.hovered = false;
        self.drag = None;
        self.hide_at = None;
    }

    pub fn sync_scrollable(&mut self, scrollable: bool) {
        if !scrollable {
            self.clear();
        }
    }

    pub fn mark_activity(&mut self, scrollable: bool) {
        if !scrollable {
            self.clear();
            return;
        }
        self.visible = true;
        self.hide_at = (!self.is_active()).then(|| Instant::now() + HIDE_DELAY);
    }

    pub fn set_hovered(&mut self, hovered: bool, scrollable: bool) -> HoverChange {
        if !scrollable {
            let was_visible = self.visible;
            self.clear();
            return if was_visible {
                HoverChange::VisibilityChanged
            } else {
                HoverChange::Unchanged
            };
        }
        if hovered == self.hovered {
            return HoverChange::Unchanged;
        }
        let was_visible = self.visible;
        let was_active = self.is_active();
        self.hovered = hovered;
        self.visible = true;
        self.hide_at = (!self.is_active()).then(|| Instant::now() + HIDE_DELAY);
        if self.visible != was_visible {
            HoverChange::VisibilityChanged
        } else if self.is_active() != was_active {
            HoverChange::StyleChanged
        } else {
            HoverChange::Unchanged
        }
    }

    pub fn press(&mut self, pointer: Position, geometry: Geometry) -> Press {
        if !self.visible || !geometry.contains(pointer) {
            return Press::Missed;
        }
        self.hovered = true;
        self.hide_at = None;
        if geometry.thumb_contains(pointer.y) {
            self.drag = Some(pointer.y - geometry.thumb_top);
            Press::Thumb
        } else {
            let grab_offset = geometry.thumb_height / 2;
            self.drag = Some(grab_offset);
            Press::Track(geometry.scroll_top_for_pointer(pointer.y, grab_offset))
        }
    }

    pub fn drag_to(&self, pointer_y: u16, geometry: Geometry) -> Option<usize> {
        let grab_offset = self.drag?;
        Some(geometry.scroll_top_for_pointer(pointer_y, grab_offset))
    }

    pub fn release(&mut self, pointer: Position, geometry: Option<Geometry>) -> bool {
        if self.drag.take().is_none() {
            return false;
        }
        self.hovered = geometry.is_some_and(|geometry| geometry.contains(pointer));
        self.hide_at = (self.visible && !self.hovered).then(|| Instant::now() + HIDE_DELAY);
        true
    }

    pub fn clear_interaction(&mut self) -> bool {
        let was_active = self.is_active();
        self.hovered = false;
        self.drag = None;
        if self.visible {
            self.hide_at = Some(Instant::now() + HIDE_DELAY);
        } else {
            self.hide_at = None;
        }
        was_active && self.visible
    }

    pub fn expire(&mut self) -> bool {
        self.hide_at = None;
        if self.visible && !self.is_active() {
            self.visible = false;
            true
        } else {
            false
        }
    }
}
