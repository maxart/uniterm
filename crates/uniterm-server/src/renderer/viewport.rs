//! A scroll can replace every logical row while changing very few displayed
//! cells. Keep an exact, bounded baseline of the last scrolling Pane for
//! each client. No rows are retained for hidden Panes or for scrollback.

use super::{expanded_damage, Cell, Grid, Renderer};
use uniterm_core::PaneId;

const MAX_CELLS: usize = 64 * 1024;

/// A single byte records an ordinary, unstyled display cell. Zero means
/// unknown. Never compare grid-local cluster, link or colour handles.
#[derive(Default)]
pub(super) struct Viewport {
    key: Option<(PaneId, u16, u16, u16, u16)>,
    cells: Vec<u8>,
}

impl Viewport {
    pub(super) fn invalidate(&mut self) {
        self.key = None;
    }

    fn prepare(&mut self, id: PaneId, grid: &Grid, origin: (u16, u16)) -> bool {
        let (width, height) = (grid.width(), grid.height());
        let key = (id, origin.0, origin.1, width, height);
        if self.key == Some(key) {
            return true;
        }
        self.invalidate();
        let len = usize::from(width) * usize::from(height);
        if grid.pending_scroll_up() == 0 || len == 0 || len > MAX_CELLS {
            return false;
        }
        self.cells.clear();
        self.cells.reserve_exact(len);
        self.cells.resize(len, 0);
        self.key = Some(key);
        true
    }
}

#[inline]
fn plain(cell: Cell) -> u8 {
    if (' '..='~').contains(&cell.ch)
        && cell
            == (Cell {
                ch: cell.ch,
                ..Cell::default()
            })
    {
        cell.ch as u8
    } else {
        0
    }
}

impl Renderer {
    /// Render live PTY damage only. A short full-width scroll is cheaper to
    /// express with margins. A split or complete scroll needs a comparison
    /// against the old screen at the same coordinates, before any movement.
    pub(crate) fn render_live_pane(
        &mut self,
        id: PaneId,
        grid: &Grid,
        origin: (u16, u16),
        full_width: bool,
        out: &mut Vec<u8>,
    ) {
        if !grid.is_dirty() {
            return;
        }
        let scroll = grid.pending_scroll_up();
        let (ox, oy) = origin;
        if full_width && scroll > 0 && scroll < grid.height() {
            self.viewport.invalidate();
            self.render_pane_damage_with_scroll(grid, ox, oy, out);
            return;
        }
        if !self.viewport.prepare(id, grid, origin) {
            self.render_pane_damage(grid, ox, oy, out);
            return;
        }
        let mut cells = std::mem::take(&mut self.viewport.cells);
        for y in 0..grid.height() {
            let (lo, hi) = if scroll != 0 {
                (0, grid.width() - 1)
            } else if let Some((lo, hi)) = grid.row_damage(y) {
                expanded_damage(grid, y, lo, hi)
            } else {
                continue;
            };
            let row = usize::from(y) * usize::from(grid.width());
            let mut start = None;
            let mut last = lo;
            for x in lo..=hi {
                let slot = &mut cells[row + usize::from(x)];
                let next = plain(grid.get(x, y));
                if next != 0 && *slot == next {
                    continue;
                }
                *slot = next;
                if let Some(first) = start {
                    // A gap of plain ASCII costs one byte per cell. Only
                    // split when another absolute cursor move saves bytes.
                    let gap = x - last - 1;
                    if gap > 5
                        && gap
                            > 5 + (u32::from(oy) + u32::from(y) + 1).ilog10() as u16
                                + (u32::from(ox) + u32::from(x) + 1).ilog10() as u16
                    {
                        self.render_row(grid, y, first..=last, origin, out);
                        start = Some(x);
                    }
                } else {
                    start = Some(x);
                }
                last = x;
            }
            if let Some(first) = start {
                self.render_row(grid, y, first..=last, origin, out);
            }
        }
        self.viewport.cells = cells;
        self.close_hyperlink(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Terminal;

    fn assert_screen(host: &Grid, reference: &Grid) {
        for y in 0..host.height() {
            for x in 0..host.width() {
                let a = host.get(x, y);
                let b = reference.get(x, y);
                assert_eq!(
                    host.cell_text_owned(a),
                    reference.cell_text_owned(b),
                    "text at {x},{y}"
                );
                assert_eq!(
                    (a.fg, a.bg, a.attrs, a.width),
                    (b.fg, b.bg, b.attrs, b.width),
                    "style at {x},{y}"
                );
                assert_eq!(
                    host.hyperlink(a.hyperlink),
                    reference.hyperlink(b.hyperlink),
                    "link at {x},{y}"
                );
            }
        }
    }

    #[test]
    fn mixed_scroll_and_sparse_edits_match_full_repaints() {
        for (ox, full) in [(0, true), (4, false)] {
            let width = if full { 40 } else { 30 };
            let mut source = Terminal::new(width, 5);
            let mut host = Terminal::new(40, 7);
            let mut renderer = Renderer::new();
            let mut ops = Vec::new();
            let sentinel = b"top\x1b[7;1Hbottom";
            host.feed(sentinel);
            if !full {
                host.feed(b"\x1b[3;1Hleft\x1b[5;35Hright");
            }
            for i in 0..90 {
                match i % 6 {
                    0 | 1 => {
                        for n in 0..8 {
                            source.feed(format!("\r\n{i:02} repeated payload {n}").as_bytes());
                        }
                    }
                    2 => {
                        source.feed("\x1b[3;2H界e\u{301}\x1b[3;26H\x1b[1;34mABC\x1b[0m".as_bytes());
                    }
                    3 => {
                        source.feed(b"\x1b[3;3H-\x1b[2;4H\x1b]8;;https://example.org\x1b\\link\x1b]8;;\x1b\\");
                    }
                    4 => {
                        source.feed(b"\x1b[5;1H\r\n\x1b[2;5H\x1b[10X");
                    }
                    _ => {
                        source.feed(b"\x1b[1;1Ha\x1b[1;24Hb\x1b[5;1H");
                    }
                }
                ops.clear();
                renderer.render_live_pane(PaneId(3), source.grid(), (ox, 1), full, &mut ops);
                host.feed(&ops);
                source.grid_mut().clear_damage();
                ops.clear();
                renderer.render_live_pane(PaneId(3), source.grid(), (ox, 1), full, &mut ops);
                assert!(ops.is_empty());
                let mut baseline = Terminal::new(40, 7);
                baseline.feed(sentinel);
                if !full {
                    baseline.feed(b"\x1b[3;1Hleft\x1b[5;35Hright");
                }
                Renderer::new().render_pane_full(source.grid(), ox, 1, &mut ops);
                baseline.feed(&ops);
                assert_screen(host.grid(), baseline.grid());
            }
        }
    }

    #[test]
    fn identical_scroll_is_silent_only_for_the_same_live_viewport() {
        let mut source = Terminal::new(16, 3);
        let mut renderer = Renderer::new();
        for (id, offset, silent) in [
            (1, 0, false),
            (1, 0, true),
            (2, 0, false),
            (2, 1, false),
            (2, 1, true),
            (2, 1, false),
        ] {
            source.feed(b"same\r\nsame\r\nsame\r\nsame\r\n");
            let mut ops = Vec::new();
            renderer.render_live_pane(PaneId(id), source.grid(), (offset, 0), false, &mut ops);
            assert_eq!(ops.is_empty(), silent);
            source.grid_mut().clear_damage();
            if silent && id == 2 {
                renderer.invalidate();
            }
        }
        for width in [200, 201] {
            let mut pane = Terminal::new(width, 200);
            pane.feed(b"\x1b[200;1H\r\n");
            assert!(renderer.viewport.prepare(PaneId(2), pane.grid(), (1, 0)));
            assert!(renderer.viewport.cells.capacity() <= MAX_CELLS);
        }
        let mut large = Terminal::new(300, 240);
        large.feed(b"\x1b[240;1H\r\n");
        assert!(!renderer.viewport.prepare(PaneId(2), large.grid(), (1, 0)));
        assert!(renderer.viewport.key.is_none());
        assert!(renderer.viewport.cells.capacity() <= MAX_CELLS);
    }
}
