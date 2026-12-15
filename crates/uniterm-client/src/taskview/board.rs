//! A page stays in server order. Lanes store indices into it, so a card never
//! acquires an identity of its own when sorting, filtering or resizing.

use super::*;
use crate::overlay::{elide, overlay_row_style, wrapped_footer_rows, OverlayRowStyle};
use std::ops::Range;

const STATUSES: [TaskStatus; 4] = [
    TaskStatus::Todo,
    TaskStatus::Doing,
    TaskStatus::Blocked,
    TaskStatus::Done,
];

pub(super) struct Board {
    lanes: [Vec<usize>; 4],
    active: usize,
    rank: usize,
    headers: [Range<usize>; 4],
    compact: bool,
    card_height: usize,
    capacity: usize,
    pub detail_y: usize,
    pub detail_rows: usize,
    pub bars: Vec<Range<usize>>,
}

impl Board {
    pub fn new(view: &TaskView, rect: Rect) -> Self {
        let width = usize::from(rect.w - 2);
        let mut bars = wrapped_footer_rows(view.buttons(), width);
        // Preserve a card and at least one detail row even at minimum height.
        if bars.len() + 7 > usize::from(rect.h) {
            bars.drain(..bars.len() - 1);
        }
        let body = usize::from(rect.h).saturating_sub(3 + bars.len());
        let detail_rows = (body / 3).clamp(1, 10);
        // One heading row, then full cards only, then the detail separator.
        let available = body.saturating_sub(detail_rows + 2);
        let card_height = if available >= 4 { 2 } else { 1 };
        let capacity = (available / card_height).max(1);
        let lanes = STATUSES.map(|status| {
            view.items
                .iter()
                .enumerate()
                .filter_map(|(i, t)| (t.status == status).then_some(i))
                .collect::<Vec<_>>()
        });
        let (active, rank) = lanes
            .iter()
            .enumerate()
            .find_map(|(lane, items)| {
                items
                    .iter()
                    .position(|&i| i == view.sel)
                    .map(|rank| (lane, rank))
            })
            .unwrap_or_default();
        let headers = std::array::from_fn(|i| i * (width + 1) / 4..(i + 1) * (width + 1) / 4 - 1);
        let detail_y = 2 + capacity * card_height;
        Self {
            lanes,
            active,
            rank,
            headers,
            compact: width < 67,
            capacity,
            card_height,
            detail_y,
            detail_rows: body.saturating_sub(detail_y),
            bars,
        }
    }

    fn first(&self, lane: usize) -> usize {
        if lane == self.active {
            (self.rank + 1).saturating_sub(self.capacity)
        } else {
            0
        }
    }

    pub fn across(&self, right: bool) -> Option<usize> {
        (1..4).find_map(|delta| {
            let i = (self.active + if right { delta } else { 4 - delta }) % 4;
            let lane = &self.lanes[i];
            lane.get(self.rank.min(lane.len().saturating_sub(1)))
                .copied()
        })
    }

    pub fn vertical(&self, down: bool) -> Option<usize> {
        let rank = if down {
            self.rank + 1
        } else {
            self.rank.checked_sub(1)?
        };
        self.lanes[self.active].get(rank).copied()
    }

    // Coordinates are relative to the first interior cell. A compact board
    // keeps all four headers but gives the selected lane the whole body.
    pub fn hit(&self, x: usize, y: usize) -> Option<usize> {
        let lane = if self.compact && y > 0 {
            self.active
        } else {
            self.headers.iter().position(|range| range.contains(&x))?
        };
        let slot = y.saturating_sub(1) / self.card_height;
        if slot >= self.capacity {
            return None;
        }
        self.lanes[lane].get(self.first(lane) + slot).copied()
    }

    pub fn row(&self, view: &TaskView, width: usize, y: usize) -> String {
        let theme = ui_theme();
        let divider = format!(
            "\x1b[0;{};{}m",
            theme.divider.sgr_fg(),
            theme.surface.sgr_bg()
        );
        let mut line = String::new();
        for (lane, range) in self.headers.iter().enumerate() {
            let focused = self.active == lane;
            let full = self.compact && y > 0;
            if full && !focused {
                continue;
            }
            let w = if full { width } else { range.len() };
            if !line.is_empty() {
                line.push_str(&format!("{divider}│"));
            }
            let (style, label) = if y == 0 {
                let status = STATUSES[lane];
                let color = task_status_color(status).sgr_fg();
                let count = self.lanes[lane].len();
                let number = if focused && count > self.capacity && w >= 17 {
                    format!("{}/{count}", self.rank + 1)
                } else {
                    count.to_string()
                };
                let marker = if focused { "▸" } else { " " };
                let room = w.saturating_sub(2 + number.width());
                let name = if status.display().width() <= room {
                    status.display()
                } else {
                    ["Plan", "Run", "Block", "Done"][lane]
                };
                let label = if name.width() < room {
                    format!("{marker} {name} {number}")
                } else {
                    format!("{marker}{} {number}", clip_text(name, room))
                };
                let bg = if focused {
                    theme.accent_muted
                } else {
                    theme.surface
                };
                (format!("\x1b[0;1;{color};{}m", bg.sgr_bg()), label)
            } else if let Some(idx) = self.hit(range.start, y) {
                let task = &view.items[idx];
                let selected = idx == view.sel;
                let detail = !(y - 1).is_multiple_of(self.card_height);
                let style = match (selected, detail) {
                    (true, false) => OverlayRowStyle::CardSelected,
                    (true, true) => OverlayRowStyle::CardSelectedDetail,
                    (false, false) => OverlayRowStyle::Card,
                    (false, true) => OverlayRowStyle::CardDetail,
                };
                let label = if detail {
                    let project = task.project_name.as_deref().unwrap_or_default();
                    let provider = task
                        .context
                        .provider
                        .as_deref()
                        .map(uniterm_core::agent::agent_name)
                        .unwrap_or_default();
                    format!("  #{}  {project}  {provider}", task.id)
                } else {
                    let marker = if selected { "▸" } else { " " };
                    format!("{marker} {}", task.title)
                };
                (overlay_row_style(style), label)
            } else {
                let label = if y == 1 && self.lanes[lane].is_empty() {
                    "  Empty"
                } else {
                    ""
                };
                (
                    overlay_row_style(OverlayRowStyle::CardDetail),
                    label.to_owned(),
                )
            };
            let text = elide(&label, w.saturating_sub(usize::from(y != 0)));
            line.push_str(&style);
            line.push_str(&text);
            line.push_str(&" ".repeat(w - text.width()));
        }
        line
    }
}
