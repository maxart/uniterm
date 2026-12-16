//! The native sidebar supplies the slots. Only this attachment sees the saved
//! catalog, including when an SSH host owns the underlying Workspace.

use super::*;
use crate::overlay::{elide, ui_theme, HIDE_CURSOR};
use std::io::Write as _;
use unicode_width::UnicodeWidthStr;
use uniterm_proto::MachineRail;

const ACTION_KEYS: [&[u8]; 3] = [b"a", b"m", b"\r"];

impl MachinesView {
    pub(crate) fn open_rail(&mut self, mut rail: MachineRail, cols: u16, rows: u16) {
        let body = rail.body;
        if rail.size == (cols, rows)
            && body.x == 0
            && body.y <= 1
            && (15..=39).contains(&body.w)
            && body.w < cols
            && body.h >= 6
            && body.y.checked_add(body.h).is_some_and(|y| y < rows)
            && rail.local.x == 0
            && rail.local.y == body.bottom()
            && rail.local.w <= body.w
            && rail.local.h == 1
            && (2..=3).contains(&rail.buttons.len())
            && rail.buttons.iter().all(|r| {
                r.y == body.bottom() - 2
                    && r.h == 1
                    && r.w > 0
                    && r.x.checked_add(r.w).is_some_and(|end| end <= body.w)
            })
            && !rail.cards.is_empty()
            && rail
                .cards
                .windows(2)
                .all(|pair| pair[0].y.saturating_add(2) <= pair[1].y)
            && rail.cards.iter().all(|card| {
                card.x == 0
                    && card.w == body.w
                    && card.y >= body.y + 2
                    && card.h == 2
                    && card.y <= body.bottom() - 4
            })
        {
            // The wire rectangles describe text. As in Projects, the card
            // above a shared transition owns its hit, including the last
            // card. Compact and older hosts may have no room for that row.
            let mut end = body.bottom() - 2;
            for card in rail.cards.iter_mut().rev() {
                if card.bottom() < end {
                    card.h += 1;
                }
                end = card.y;
            }
            self.rail = Some(rail);
        }
    }

    /// The native rectangles are valid only for the frame that supplied them.
    pub(crate) fn leave_rail(&mut self) -> bool {
        self.rail.take().is_some()
    }

    fn can_connect(&self) -> bool {
        self.profiles.get(self.selected).is_some_and(|p| p.enabled)
    }

    fn first_visible(&self, rail: &MachineRail) -> usize {
        (self.selected + 1).saturating_sub(rail.cards.len())
    }

    pub(super) fn render_rail(&self, rail: &MachineRail) -> Vec<u8> {
        let mut out = HIDE_CURSOR.to_vec();
        let theme = ui_theme();
        let first = self.first_visible(rail);
        let body = rail.body;
        let width = usize::from(body.w);
        let count = self.profiles.len();
        let selected = rail.cards.get(self.selected - first).filter(|_| count > 0);
        let mut row = |y: u16, text: &str, style: &str| {
            let _ = write!(out, "\x1b[{};1H", y + 1);
            if text.is_empty() {
                // Reverse video keeps the selection in the effective background
                // channel even when the other half is terminal-transparent.
                let half = match selected {
                    Some(card) if y + 1 == card.y => Some("▀"),
                    Some(card) if card.h == 3 && y + 1 == card.bottom() => Some("▄"),
                    _ => None,
                };
                if let Some(glyph) = half {
                    let _ = write!(out, "\x1b[0;7;{};49m", theme.selection_bg.sgr_fg());
                    for _ in 0..width {
                        out.extend_from_slice(glyph.as_bytes());
                    }
                } else {
                    out.extend_from_slice(style.as_bytes());
                    out.extend(std::iter::repeat_n(b' ', width));
                }
                return;
            }
            let text = elide(text, width);
            out.extend_from_slice(style.as_bytes());
            out.extend_from_slice(text.as_bytes());
            out.extend(std::iter::repeat_n(b' ', width - text.width()));
        };
        let base = "\x1b[0;39;49m";
        let heading = format!("\x1b[0;1;{};49m", theme.muted.sgr_fg());
        let active = format!(
            "\x1b[0;1;{};{}m",
            theme.status_active_fg.sgr_fg(),
            theme.selection_bg.sgr_bg()
        );
        let active_detail = format!(
            "\x1b[0;{};{}m",
            theme.status_active_fg.sgr_fg(),
            theme.selection_bg.sgr_bg()
        );
        let mut y = body.y;
        // At minimum height give up the blank above the heading first.
        if rail.cards[0].y > y + 2 {
            row(y, "", base);
            y += 1;
        }
        let title = if count > rail.cards.len() {
            format!(" SERVERS {}/{count}", self.selected + 1)
        } else {
            format!(" SERVERS {count}")
        };
        row(y, &title, &heading);
        y += 1;
        for (slot, card) in rail.cards.iter().enumerate() {
            let index = first + slot;
            while y < card.y {
                row(y, "", base);
                y += 1;
            }
            let Some(profile) = self.profiles.get(index) else {
                break;
            };
            let selected = self.selected == index;
            let marker = if selected { "▸" } else { " " };
            let state = if profile.enabled {
                profile.workspace.as_str()
            } else {
                "Disabled"
            };
            row(
                y,
                &format!(" {marker} {}", profile.label),
                if selected { &active } else { base },
            );
            row(
                y + 1,
                &format!("   {state}"),
                if selected {
                    &active_detail
                } else {
                    "\x1b[0;2;39;49m"
                },
            );
            y += 2;
        }
        if count == 0 {
            row(y, " No servers", &heading);
            y += 1;
        }
        while y < body.bottom() - 1 {
            row(y, "", base);
            y += 1;
        }
        out.extend_from_slice(&rail.selector);
        if self.can_connect() {
            out.extend_from_slice(&rail.enable_connect);
        }
        out.extend_from_slice(b"\x1b[0m");
        out
    }

    pub(super) fn click_rail(&mut self, x: u16, y: u16) -> MachineAction {
        let rail = self.rail.as_ref().unwrap();
        let (x, y) = (x.saturating_sub(1), y.saturating_sub(1));
        if rail.local.contains(x, y) {
            return self.handle(b"l");
        }
        if !rail.body.contains(x, y) {
            return MachineAction::None;
        }
        if let Some(index) = rail.buttons.iter().position(|rect| rect.contains(x, y)) {
            let key = ACTION_KEYS[index];
            return if key == b"\r" && !self.can_connect() {
                MachineAction::None
            } else {
                self.handle(key)
            };
        }
        if let Some(slot) = rail.cards.iter().position(|r| r.contains(x, y)) {
            let index = self.first_visible(rail) + slot;
            if let Some(profile) = self.profiles.get(index) {
                self.selected = index;
                return self.handle(if profile.enabled { b"\r" } else { b"m" });
            }
        }
        MachineAction::None
    }
}
