//! Terminal grid, scrollback, grapheme storage, and damage tracking.
//!
//! Cells stay small and `Copy`: ordinary single-codepoint glyphs live directly
//! in the cell, while multi-codepoint graphemes use a handle into a per-grid
//! arena. Wide glyphs own a lead cell plus an explicit continuation cell. This
//! keeps renderer cursor accounting exact and makes erase/edit operations able
//! to invalidate both halves of a wide glyph.

use std::collections::{HashMap, HashSet, VecDeque};

use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

mod capture;
pub use capture::GridCapture;

/// A cell colour: the terminal default, an xterm-256 palette index, or 24-bit
/// true colour.
#[derive(
    Clone, Copy, PartialEq, Eq, Debug, Default, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Color {
    /// The terminal's own default foreground/background.
    #[default]
    Default,
    /// An xterm-256 palette index.
    Idx(u8),
    /// 24-bit RGB.
    Rgb(u8, u8, u8),
}

impl Color {
    pub const DEFAULT: Color = Color::Default;

    /// SGR parameters selecting this colour as foreground.
    pub fn sgr_fg(&self) -> String {
        match self {
            Color::Default => "39".into(),
            Color::Idx(n) => format!("38;5;{n}"),
            Color::Rgb(r, g, b) => format!("38;2;{r};{g};{b}"),
        }
    }

    /// SGR parameters selecting this colour as background.
    pub fn sgr_bg(&self) -> String {
        match self {
            Color::Default => "49".into(),
            Color::Idx(n) => format!("48;5;{n}"),
            Color::Rgb(r, g, b) => format!("48;2;{r};{g};{b}"),
        }
    }
}

/// Cell attributes packed into two bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Attrs(pub u16);

/// The underline shape selected by `SGR 4` or `SGR 4:<style>`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum UnderlineStyle {
    /// No underline.
    #[default]
    None,
    /// A single straight underline (`SGR 4` or `SGR 4:1`).
    Single,
    /// A double underline (`SGR 4:2`).
    Double,
    /// A curly underline (`SGR 4:3`).
    Curly,
    /// A dotted underline (`SGR 4:4`).
    Dotted,
    /// A dashed underline (`SGR 4:5`).
    Dashed,
}

impl Attrs {
    pub const NONE: Attrs = Attrs(0);
    pub const BOLD: Attrs = Attrs(1 << 0);
    pub const UNDERLINE: Attrs = Attrs(1 << 1);
    pub const REVERSE: Attrs = Attrs(1 << 2);
    pub const DIM: Attrs = Attrs(1 << 3);
    pub const ITALIC: Attrs = Attrs(1 << 4);
    pub const BLINK: Attrs = Attrs(1 << 5);
    pub const INVISIBLE: Attrs = Attrs(1 << 6);
    pub const STRIKE: Attrs = Attrs(1 << 7);

    const UNDERLINE_STYLE_MASK: u16 = (1 << 1) | (1 << 8) | (1 << 9);

    /// Decode the extended underline style packed into the attribute bits.
    pub fn underline_style(self) -> UnderlineStyle {
        let encoded = ((self.0 >> 1) & 1) | ((self.0 >> 7) & 2) | ((self.0 >> 7) & 4);
        match encoded {
            1 => UnderlineStyle::Single,
            2 => UnderlineStyle::Double,
            3 => UnderlineStyle::Curly,
            4 => UnderlineStyle::Dotted,
            5 => UnderlineStyle::Dashed,
            _ => UnderlineStyle::None,
        }
    }

    /// Replace only the underline style, preserving every other attribute.
    pub fn set_underline_style(&mut self, style: UnderlineStyle) {
        let encoded = style as u16;
        self.0 &= !Self::UNDERLINE_STYLE_MASK;
        self.0 |= (encoded & 1) << 1;
        self.0 |= (encoded & 2) << 7;
        self.0 |= (encoded & 4) << 7;
    }
}

/// One compact terminal cell.
///
/// `width` is 1 or 2 on a glyph lead and 0 on a continuation. `cluster == 0`
/// means `ch` is the complete glyph; other values index the owning grid's
/// grapheme arena. Underline colours also use a compact grid-local handle.
/// Handles never cross grids without being resolved first.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    pub width: u8,
    /// Grid-local underline-colour handle, or zero for the terminal default.
    pub underline_color: u8,
    pub cluster: u32,
    /// Grid-local OSC 8 hyperlink handle, or zero for ordinary text.
    pub hyperlink: u32,
}

impl Cell {
    /// Whether this is the trailing cell of a wide grapheme.
    #[inline]
    pub fn is_continuation(self) -> bool {
        self.width == 0
    }

    /// Display width of a glyph lead, or zero for a continuation.
    #[inline]
    pub fn display_width(self) -> u8 {
        if self.is_continuation() {
            0
        } else {
            self.width.max(1)
        }
    }
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            ch: ' ',
            fg: Color::DEFAULT,
            bg: Color::DEFAULT,
            attrs: Attrs::NONE,
            width: 1,
            underline_color: 0,
            cluster: 0,
            hyperlink: 0,
        }
    }
}

/// A self-contained persisted cell. Grapheme text is resolved rather than
/// serializing a grid-local arena handle.
#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct StoredCell {
    pub text: String,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// Resolved underline colour, independent of the source grid's arena.
    pub underline_color: Color,
    pub width: u8,
    pub continuation: bool,
}

/// One persisted physical line, including whether it soft-wraps into the next.
#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct StoredLine {
    pub cells: Vec<StoredCell>,
    pub wrapped: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Line {
    cells: Box<[Cell]>,
    /// This physical line continues into the next without a hard newline.
    wrapped: bool,
    /// Stable while the line remains retained, allowing copy-mode to compensate
    /// when old scrollback lines are evicted under live output.
    id: u64,
}

impl Line {
    fn blank(width: u16, cell: Cell, id: u64) -> Self {
        Line {
            cells: vec![cell; width as usize].into_boxed_slice(),
            wrapped: false,
            id,
        }
    }

    // scroll_up also relies on every cell after this prefix being exactly
    // Cell::default(), including style and arena handles, not merely a space.
    fn retained_len(&self) -> usize {
        if self.wrapped {
            return self.cells.len();
        }
        self.cells
            .iter()
            .rposition(|cell| *cell != Cell::default())
            .map_or(0, |index| index + 1)
    }

    fn trim_to(&mut self, keep: usize) {
        if keep < self.cells.len() {
            let mut cells = std::mem::take(&mut self.cells).into_vec();
            cells.truncate(keep);
            self.cells = cells.into_boxed_slice();
        }
    }

    fn trim_default_tail(&mut self) {
        self.trim_to(self.retained_len());
    }
}

/// Per-row damage: the inclusive column range changed since the last render.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
struct RowDamage {
    dirty: bool,
    lo: u16,
    hi: u16,
}

impl RowDamage {
    const fn clean() -> Self {
        RowDamage {
            dirty: false,
            lo: 0,
            hi: 0,
        }
    }
}

/// A terminal grid with a bounded scrollback ring and exact damage tracking.
#[cfg_attr(test, derive(Clone))]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Grid {
    width: u16,
    height: u16,
    lines: Vec<Line>,
    damage: Vec<RowDamage>,
    any_damage: bool,
    /// Whole-grid upward scrolls not yet reflected in attached clients.
    pending_scroll_up: u16,
    scrollback: VecDeque<Line>,
    scrollback_limit: usize,
    clusters: Vec<String>,
    cluster_gc_at: usize,
    hyperlinks: HashMap<u32, String>,
    hyperlink_gc_at: usize,
    next_hyperlink: u32,
    underline_colors: Vec<Color>,
    next_line_id: u64,
}

/// Where the cursor's and the former viewport top's logical lines land during
/// a reflow: which logical line each is, and that line's first physical row
/// and row count once it has been emitted.
struct ReflowAnchors {
    logical_index: usize,
    cursor_logical: usize,
    screen_logical: usize,
    cursor_span: (usize, usize),
    screen_span: (usize, usize),
}

impl Default for ReflowAnchors {
    fn default() -> Self {
        // Every reflow emits at least one logical line, so a span of one row
        // at the top is the fallback that can never index past the output.
        ReflowAnchors {
            logical_index: 0,
            cursor_logical: 0,
            screen_logical: 0,
            cursor_span: (0, 1),
            screen_span: (0, 1),
        }
    }
}

impl ReflowAnchors {
    fn record(&mut self, span: (usize, usize)) {
        if self.logical_index == self.cursor_logical {
            self.cursor_span = span;
        }
        if self.logical_index == self.screen_logical {
            self.screen_span = span;
        }
        self.logical_index += 1;
    }
}

impl Grid {
    pub fn new(width: u16, height: u16) -> Self {
        let mut next_line_id = 1;
        let lines = (0..height)
            .map(|_| {
                let line = Line::blank(width, Cell::default(), next_line_id);
                next_line_id += 1;
                line
            })
            .collect();
        Grid {
            width,
            height,
            lines,
            damage: vec![RowDamage::clean(); height as usize],
            any_damage: false,
            pending_scroll_up: 0,
            scrollback: VecDeque::new(),
            scrollback_limit: 10_000,
            clusters: vec![String::new()],
            cluster_gc_at: 4096,
            hyperlinks: HashMap::new(),
            hyperlink_gc_at: 4096,
            next_hyperlink: 1,
            underline_colors: vec![Color::Default],
            next_line_id,
        }
    }

    /// Check the dimensions and indexes used by a live terminal checkpoint
    /// before accepting rows from another engine generation.
    pub fn valid_live_geometry(&self) -> bool {
        let width = usize::from(self.width);
        let height = usize::from(self.height);
        width > 0
            && height > 0
            && self.lines.len() == height
            && self.damage.len() == height
            && self.lines.iter().all(|line| line.cells.len() == width)
            && self.scrollback.len() <= self.scrollback_limit
            && self.scrollback.iter().all(|line| line.cells.len() <= width)
            && self
                .damage
                .iter()
                .all(|span| !span.dirty || (span.lo <= span.hi && span.hi < self.width))
            && self.pending_scroll_up <= self.height
            && self.clusters.first().is_some_and(String::is_empty)
            && self.underline_colors.first() == Some(&Color::Default)
            && self.underline_colors.len() <= 256
            && self.next_line_id < u64::MAX
            && self.lines.iter().chain(&self.scrollback).all(|line| {
                line.id < self.next_line_id
                    && line.cells.iter().all(|cell| {
                        cell.width <= 2
                            && (cell.cluster as usize) < self.clusters.len()
                            && usize::from(cell.underline_color) < self.underline_colors.len()
                    })
            })
    }

    pub fn set_scrollback_limit(&mut self, limit: usize) {
        self.scrollback_limit = limit;
        while self.scrollback.len() > limit {
            self.scrollback.pop_front();
        }
    }

    /// Remove all saved lines, implementing ED 3 without touching the viewport.
    pub fn clear_scrollback(&mut self) {
        self.scrollback.clear();
    }

    #[inline]
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    #[inline]
    pub fn total_lines(&self) -> usize {
        self.scrollback.len() + self.height as usize
    }

    /// Actual cells retained across history and the live screen.
    ///
    /// Hard-newline history may omit terminal-default trailing cells, so this
    /// diagnostic is more meaningful than `total_lines * width` for resource
    /// budget checks.
    pub fn retained_cell_count(&self) -> usize {
        self.scrollback
            .iter()
            .chain(&self.lines)
            .map(|line| line.cells.len())
            .sum()
    }

    #[inline]
    pub fn width(&self) -> u16 {
        self.width
    }

    #[inline]
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Stable id of the oldest retained line, used by copy-mode during eviction.
    pub fn first_line_id(&self) -> Option<u64> {
        self.scrollback
            .front()
            .or_else(|| self.lines.first())
            .map(|line| line.id)
    }

    /// Stable id of a combined history+screen line.
    pub fn line_id(&self, line: usize) -> Option<u64> {
        self.line(line).map(|line| line.id)
    }

    /// Whether a physical line soft-wraps into the following line.
    pub fn line_wrapped(&self, line: usize) -> bool {
        self.line(line).is_some_and(|line| line.wrapped)
    }

    /// Set the visible row's soft-wrap flag.
    pub fn set_row_wrapped(&mut self, y: u16, wrapped: bool) {
        if let Some(line) = self.lines.get_mut(y as usize) {
            line.wrapped = wrapped;
        }
    }

    fn line(&self, line: usize) -> Option<&Line> {
        if line < self.scrollback.len() {
            self.scrollback.get(line)
        } else {
            self.lines.get(line - self.scrollback.len())
        }
    }

    pub fn line_cell(&self, line: usize, x: u16) -> Cell {
        self.line(line)
            .and_then(|line| line.cells.get(x as usize))
            .copied()
            .unwrap_or_default()
    }

    #[inline]
    pub fn get(&self, x: u16, y: u16) -> Cell {
        self.lines[y as usize].cells[x as usize]
    }

    /// Borrow the full text of an interned grapheme for bounded, allocation-free inspection.
    /// Single scalars live directly in `Cell::ch`.
    pub fn cell_cluster(&self, cell: Cell) -> Option<&str> {
        if cell.cluster == 0 {
            return None;
        }
        self.clusters.get(cell.cluster as usize).map(String::as_str)
    }

    /// Append the resolved grapheme bytes to a buffer without allocating for
    /// the overwhelmingly common single-codepoint case.
    pub fn write_cell_text(&self, cell: Cell, out: &mut Vec<u8>) {
        if cell.is_continuation() {
            return;
        }
        if cell.cluster != 0 {
            if let Some(text) = self.cell_cluster(cell) {
                out.extend_from_slice(text.as_bytes());
            }
        } else {
            let mut bytes = [0; 4];
            out.extend_from_slice(cell.ch.encode_utf8(&mut bytes).as_bytes());
        }
    }

    /// Append text safe for the cell's modeled display width. A wide grapheme
    /// retained through a one-column resize is rendered as a placeholder until
    /// the pane widens again, while its original text remains available for
    /// reflow, persistence, and copy-mode extraction.
    pub fn write_cell_display_text(&self, cell: Cell, out: &mut Vec<u8>) {
        if cell.is_continuation() {
            return;
        }
        if cell.cluster != 0 {
            let text = self
                .clusters
                .get(cell.cluster as usize)
                .map(String::as_str)
                .unwrap_or("�");
            if cell.width == 1 && text.width() > 1 {
                out.extend_from_slice("�".as_bytes());
            } else {
                out.extend_from_slice(text.as_bytes());
            }
        } else if cell.width == 1 && cell.ch.width().unwrap_or(0) > 1 {
            out.extend_from_slice("�".as_bytes());
        } else {
            let mut bytes = [0; 4];
            out.extend_from_slice(cell.ch.encode_utf8(&mut bytes).as_bytes());
        }
    }

    /// Resolve a cell to owned text for persistence, copy-mode, or tests.
    pub fn cell_text_owned(&self, cell: Cell) -> String {
        if cell.is_continuation() {
            String::new()
        } else if cell.cluster != 0 {
            self.clusters
                .get(cell.cluster as usize)
                .cloned()
                .unwrap_or_else(|| "�".into())
        } else {
            cell.ch.to_string()
        }
    }

    /// Intern an OSC 8 target without allocating per linked cell.
    pub fn intern_hyperlink(&mut self, uri: &str) -> u32 {
        if uri.is_empty() || uri.len() > 8192 || uri.chars().any(char::is_control) {
            return 0;
        }
        if let Some((handle, _)) = self
            .hyperlinks
            .iter()
            .find(|(_, value)| value.as_str() == uri)
        {
            return *handle;
        }
        if self.hyperlinks.len() >= self.hyperlink_gc_at {
            self.compact_hyperlinks();
        }
        let handle = loop {
            let candidate = self.next_hyperlink.max(1);
            self.next_hyperlink = candidate.wrapping_add(1).max(1);
            if !self.hyperlinks.contains_key(&candidate) {
                break candidate;
            }
        };
        self.hyperlinks.insert(handle, uri.into());
        handle
    }

    /// Resolve a grid-local OSC 8 handle for rendering or click activation.
    pub fn hyperlink(&self, handle: u32) -> Option<&str> {
        (handle != 0)
            .then(|| self.hyperlinks.get(&handle).map(String::as_str))
            .flatten()
    }

    /// Intern an underline colour without increasing every cell beyond the
    /// 24-byte hot-path budget. Pathological screens with more than 255 live
    /// underline colours degrade new colours to the terminal default.
    pub fn intern_underline_color(&mut self, color: Color) -> u8 {
        if color == Color::Default {
            return 0;
        }
        if let Some(handle) = self
            .underline_colors
            .iter()
            .position(|entry| *entry == color)
        {
            return handle as u8;
        }
        if self.underline_colors.len() == u8::MAX as usize + 1 {
            self.compact_underline_colors();
            if let Some(handle) = self
                .underline_colors
                .iter()
                .position(|entry| *entry == color)
            {
                return handle as u8;
            }
        }
        if self.underline_colors.len() == u8::MAX as usize + 1 {
            return 0;
        }
        self.underline_colors.push(color);
        (self.underline_colors.len() - 1) as u8
    }

    /// Resolve one cell's grid-local underline colour handle.
    pub fn underline_color(&self, handle: u8) -> Color {
        self.underline_colors
            .get(handle as usize)
            .copied()
            .unwrap_or_default()
    }

    fn compact_underline_colors(&mut self) {
        let old = std::mem::replace(&mut self.underline_colors, vec![Color::Default]);
        let mut handles = HashMap::new();
        for line in self.scrollback.iter_mut().chain(self.lines.iter_mut()) {
            for cell in &mut line.cells {
                if cell.underline_color == 0 {
                    continue;
                }
                let Some(color) = old.get(cell.underline_color as usize).copied() else {
                    cell.underline_color = 0;
                    continue;
                };
                let handle = *handles.entry(color).or_insert_with(|| {
                    self.underline_colors.push(color);
                    (self.underline_colors.len() - 1) as u8
                });
                cell.underline_color = handle;
            }
        }
    }

    fn compact_hyperlinks(&mut self) {
        let used: HashSet<u32> = self
            .scrollback
            .iter()
            .chain(&self.lines)
            .flat_map(|line| line.cells.iter().map(|cell| cell.hyperlink))
            .filter(|handle| *handle != 0)
            .collect();
        self.hyperlinks.retain(|handle, _| used.contains(handle));
        self.hyperlink_gc_at = self.hyperlinks.len().saturating_mul(2).max(4096);
    }

    fn intern(&mut self, text: &str) -> u32 {
        if let Some((idx, _)) = self
            .clusters
            .iter()
            .enumerate()
            .rev()
            .take(64)
            .find(|(_, existing)| existing.as_str() == text)
        {
            return idx as u32;
        }
        if self.clusters.len() >= self.cluster_gc_at {
            self.compact_clusters();
        }
        self.clusters.push(text.to_string());
        (self.clusters.len() - 1) as u32
    }

    fn compact_clusters(&mut self) {
        let old = std::mem::replace(&mut self.clusters, vec![String::new()]);
        let mut handles: HashMap<String, u32> = HashMap::new();
        for line in self.scrollback.iter_mut().chain(self.lines.iter_mut()) {
            for cell in &mut line.cells {
                if cell.cluster == 0 {
                    continue;
                }
                let Some(text) = old.get(cell.cluster as usize) else {
                    cell.cluster = 0;
                    cell.ch = '�';
                    continue;
                };
                let handle = if let Some(handle) = handles.get(text) {
                    *handle
                } else {
                    self.clusters.push(text.clone());
                    let handle = (self.clusters.len() - 1) as u32;
                    handles.insert(text.clone(), handle);
                    handle
                };
                cell.cluster = handle;
            }
        }
        self.cluster_gc_at = self.clusters.len().saturating_mul(2).max(4096);
    }

    fn mark_damage(&mut self, x: u16, y: u16) {
        let row = &mut self.damage[y as usize];
        if row.dirty {
            row.lo = row.lo.min(x);
            row.hi = row.hi.max(x);
        } else {
            row.dirty = true;
            row.lo = x;
            row.hi = x;
        }
        self.any_damage = true;
    }

    /// Low-level cell assignment for moves within this same grid.
    #[inline]
    pub fn set(&mut self, x: u16, y: u16, cell: Cell) {
        if x >= self.width || y >= self.height {
            return;
        }
        if self.lines[y as usize].cells[x as usize] == cell {
            return;
        }
        self.lines[y as usize].cells[x as usize] = cell;
        self.mark_damage(x, y);
    }

    /// Clear a cell and the other half of any wide glyph occupying it.
    pub fn clear_glyph_at(&mut self, x: u16, y: u16, blank: Cell) {
        if x >= self.width || y >= self.height {
            return;
        }
        let cell = self.get(x, y);
        if cell.is_continuation() && x > 0 {
            self.set(x - 1, y, blank);
            self.set(x, y, blank);
        } else {
            self.set(x, y, blank);
            if cell.width == 2 && x + 1 < self.width {
                self.set(x + 1, y, blank);
            }
        }
    }

    /// Erase a half-open range, expanding across either half of a wide glyph.
    pub fn erase_cells(&mut self, y: u16, from: u16, to: u16, blank: Cell) {
        if y >= self.height {
            return;
        }
        let mut x = from.min(self.width);
        let to = to.min(self.width);
        while x < to {
            let width = self.get(x, y).display_width().max(1) as u16;
            self.clear_glyph_at(x, y, blank);
            x += width;
        }
    }

    /// Delete display columns and repair any wide glyph cut by the boundary.
    pub fn delete_cells(&mut self, y: u16, from: u16, count: u16, blank: Cell) {
        if y >= self.height || from >= self.width || count == 0 {
            return;
        }
        let count = count.min(self.width - from);
        // If both cut edges bisect wide glyphs, the shift would otherwise
        // join a lead from one glyph to the continuation from the other.
        if self.get(from, y).is_continuation() && from > 0 {
            self.set(from - 1, y, blank);
        }
        let tail = self.width - count;
        for x in from..tail {
            self.set(x, y, self.get(x + count, y));
        }
        for x in tail..self.width {
            self.set(x, y, blank);
        }
        self.repair_wide_row(y, blank);
    }

    /// Insert display columns and repair any wide glyph cut by the boundary.
    pub fn insert_cells(&mut self, y: u16, from: u16, count: u16, blank: Cell) {
        if y >= self.height || from >= self.width || count == 0 {
            return;
        }
        let count = count.min(self.width - from);
        let mut x = self.width;
        while x > from {
            x -= 1;
            let cell = if x >= from + count {
                self.get(x - count, y)
            } else {
                blank
            };
            self.set(x, y, cell);
        }
        self.repair_wide_row(y, blank);
    }

    fn repair_wide_row(&mut self, y: u16, blank: Cell) {
        for x in 0..self.width {
            let cell = self.get(x, y);
            if cell.is_continuation() {
                let valid = x > 0 && self.get(x - 1, y).width == 2;
                if !valid {
                    self.set(x, y, blank);
                }
            } else if cell.width == 2 {
                let valid = x + 1 < self.width && self.get(x + 1, y).is_continuation();
                if !valid {
                    self.set(x, y, blank);
                }
            }
        }
    }

    /// Write an already segmented scalar without encoding and decoding UTF-8
    /// again. Wide writes and overlapping wide glyphs retain the general repair
    /// path; ordinary narrow replacements preserve exact no-op damage.
    #[inline]
    pub fn set_scalar(&mut self, x: u16, y: u16, ch: char, mut cell: Cell, width: u8) {
        if width.clamp(1, 2) == 1
            && x < self.width
            && y < self.height
            && self.lines[y as usize].cells[x as usize].width == 1
        {
            cell.ch = ch;
            cell.width = 1;
            cell.cluster = 0;
            self.set(x, y, cell);
        } else {
            self.set_grapheme(x, y, ch.encode_utf8(&mut [0; 4]), cell, width);
        }
    }

    /// Replace an ordinary row prefix while merging only actual cell damage.
    ///
    /// The caller owns grapheme boundaries and cursor semantics. Stop before a
    /// non-printable ASCII byte, a wide glyph or the row edge, returning the
    /// consumed byte count so the caller can use its normal glyph repair path.
    /// No-op replacements consume bytes without creating damage.
    pub fn set_ascii_prefix(&mut self, x: u16, y: u16, bytes: &[u8], mut cell: Cell) -> usize {
        if x >= self.width || y >= self.height {
            return 0;
        }
        cell.width = 1;
        cell.cluster = 0;
        let row = &mut self.lines[y as usize].cells;
        let available = usize::from(self.width - x).min(bytes.len());
        let mut consumed = 0;
        let mut changed = None;
        for (&byte, target) in bytes[..available]
            .iter()
            .zip(row[usize::from(x)..].iter_mut())
        {
            if !(b' '..=b'~').contains(&byte) || target.width != 1 {
                break;
            }
            cell.ch = char::from(byte);
            if *target != cell {
                *target = cell;
                let column = x + consumed as u16;
                changed.get_or_insert((column, column)).1 = column;
            }
            consumed += 1;
        }
        if let Some((first, last)) = changed {
            let damage = &mut self.damage[y as usize];
            if damage.dirty {
                damage.lo = damage.lo.min(first);
                damage.hi = damage.hi.max(last);
            } else {
                damage.dirty = true;
                damage.lo = first;
                damage.hi = last;
            }
            self.any_damage = true;
        }
        consumed
    }

    /// Write one complete grapheme with a display width of one or two cells.
    pub fn set_grapheme(&mut self, x: u16, y: u16, text: &str, mut cell: Cell, width: u8) {
        if x >= self.width || y >= self.height {
            return;
        }
        let width = width.clamp(1, 2);
        if width == 2 && x + 1 >= self.width {
            return;
        }
        let blank = Cell {
            fg: cell.fg,
            bg: cell.bg,
            ..Cell::default()
        };
        // Only erase halves outside the replacement span. Clearing cells
        // inside it would turn identical wide-glyph redraws into damage.
        let previous = self.get(x, y);
        if previous.is_continuation() && x > 0 {
            self.set(x - 1, y, blank);
        }
        let last = x + u16::from(width - 1);
        if self.get(last, y).width == 2 && last + 1 < self.width {
            self.set(last + 1, y, blank);
        }
        let mut chars = text.chars();
        cell.ch = chars.next().unwrap_or(' ');
        cell.width = width;
        cell.cluster = if chars.next().is_none() {
            0
        } else if self
            .clusters
            .get(previous.cluster as usize)
            .is_some_and(|old| old == text)
        {
            previous.cluster
        } else {
            self.intern(text)
        };
        self.set(x, y, cell);
        if width == 2 {
            self.set(
                x + 1,
                y,
                Cell {
                    ch: ' ',
                    fg: cell.fg,
                    bg: cell.bg,
                    attrs: cell.attrs,
                    width: 0,
                    underline_color: cell.underline_color,
                    cluster: 0,
                    hyperlink: cell.hyperlink,
                },
            );
        }
    }

    /// Whether appending `ch` to this lead cell remains a single grapheme.
    #[inline]
    pub fn grapheme_extends(&self, cell: Cell, ch: char) -> bool {
        if cell.is_continuation() {
            return false;
        }
        if cell.cluster == 0 {
            // ASCII has a boundary between every pair except CR/LF. Do not
            // apply this shortcut across Unicode: Prepend characters, among
            // others, can join even an ASCII character to the preceding cell.
            if cell.ch.is_ascii() && ch.is_ascii() {
                return cell.ch == '\r' && ch == '\n';
            }
            let mut bytes = [0; 8];
            let first_len = cell.ch.encode_utf8(&mut bytes).len();
            let len = first_len + ch.encode_utf8(&mut bytes[first_len..]).len();
            let text = std::str::from_utf8(&bytes[..len]).expect("encoded scalar pair");
            return text.graphemes(true).count() == 1;
        }
        let mut text = self.cell_text_owned(cell);
        text.push(ch);
        text.graphemes(true).count() == 1
    }

    /// Extend a previously written grapheme and repair its continuation width.
    pub fn append_to_grapheme(&mut self, x: u16, y: u16, ch: char) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let mut lead_x = x;
        let mut cell = self.get(lead_x, y);
        if cell.is_continuation() && lead_x > 0 {
            lead_x -= 1;
            cell = self.get(lead_x, y);
        }
        if !self.grapheme_extends(cell, ch) {
            return false;
        }
        let mut text = self.cell_text_owned(cell);
        text.push(ch);
        let width = text.as_str().width().clamp(1, 2) as u8;
        self.set_grapheme(lead_x, y, &text, cell, width);
        true
    }

    /// Scroll the whole screen up, preserving the departing line in history.
    pub fn scroll_up(&mut self, blank: Cell) {
        if self.height == 0 {
            return;
        }
        let id = self.next_line_id;
        self.next_line_id += 1;
        let mut departing = self.lines.remove(0);
        let keep = if self.scrollback_limit == 0 {
            0
        } else {
            departing.retained_len()
        };
        // Retain no spare capacity in history. A full-width visible allocation
        // can become the blank row only after the retained text has an exact
        // destination, or when this grid deliberately keeps no history.
        let reusable = if departing.cells.len() != usize::from(self.width) {
            false
        } else if self.scrollback_limit == 0 {
            true
        } else if self.scrollback.len() == self.scrollback_limit
            && self
                .scrollback
                .front()
                .is_some_and(|line| line.cells.len() == keep)
        {
            if let Some(mut recycled) = self.scrollback.pop_front() {
                recycled.cells.copy_from_slice(&departing.cells[..keep]);
                recycled.id = departing.id;
                recycled.wrapped = departing.wrapped;
                self.scrollback.push_back(recycled);
                true
            } else {
                false
            }
        } else {
            false
        };
        let replacement = if reusable {
            // Retention already proved that this suffix contains only default
            // cells. Avoid rewriting it when the replacement uses that same
            // blank; styled blanks and uninspected rows still reset in full.
            let reset_len = if self.scrollback_limit != 0 && blank == Cell::default() {
                debug_assert!(departing.cells[keep..]
                    .iter()
                    .all(|cell| *cell == Cell::default()));
                keep
            } else {
                departing.cells.len()
            };
            departing.cells[..reset_len].fill(blank);
            departing.id = id;
            departing.wrapped = false;
            departing
        } else {
            let replacement = Line::blank(self.width, blank, id);
            departing.trim_to(keep);
            self.push_scrollback(departing);
            replacement
        };
        self.lines.push(replacement);
        self.damage.rotate_left(1);
        if let Some(row) = self.damage.last_mut() {
            *row = RowDamage::clean();
        }
        self.pending_scroll_up = self.pending_scroll_up.saturating_add(1).min(self.height);
        self.mark_rows_damaged(self.height - 1, self.height - 1);
    }

    /// Scroll a vertical region upward. A region anchored at the screen top
    /// preserves its departing line in history, matching DECSTBM behavior used
    /// by inline terminal applications.
    pub fn scroll_region_up(&mut self, top: u16, bottom: u16, blank: Cell) {
        self.scroll_region_up_inner(top, bottom, blank, top == 0);
    }

    /// Scroll a vertical region upward without preserving the departing line.
    ///
    /// Terminal line-editing commands use this path because deleting a line is
    /// a viewport edit, even when the edit begins at the top of the screen.
    pub fn scroll_region_up_discarding(&mut self, top: u16, bottom: u16, blank: Cell) {
        self.scroll_region_up_inner(top, bottom, blank, false);
    }

    fn scroll_region_up_inner(
        &mut self,
        top: u16,
        bottom: u16,
        blank: Cell,
        preserve_history: bool,
    ) {
        if top >= self.height || bottom >= self.height || top > bottom {
            return;
        }
        if preserve_history && top == 0 && bottom == self.height - 1 {
            self.scroll_up(blank);
            return;
        }
        let departing = self.lines.remove(top as usize);
        if preserve_history {
            self.push_scrollback(departing);
        }
        let id = self.alloc_line_id();
        self.lines
            .insert(bottom as usize, Line::blank(self.width, blank, id));
        // Region damage is relative to any whole-screen scroll still pending.
        self.mark_rows_damaged(top, bottom);
    }

    fn push_scrollback(&mut self, departing: Line) {
        if self.scrollback_limit == 0 {
            return;
        }
        self.scrollback.push_back(departing);
        while self.scrollback.len() > self.scrollback_limit {
            self.scrollback.pop_front();
        }
    }

    /// Scroll a vertical region downward, blanking its top row.
    pub fn scroll_region_down(&mut self, top: u16, bottom: u16, blank: Cell) {
        if top >= self.height || bottom >= self.height || top > bottom {
            return;
        }
        self.lines.remove(bottom as usize);
        let id = self.alloc_line_id();
        self.lines
            .insert(top as usize, Line::blank(self.width, blank, id));
        // Region damage is relative to any whole-screen scroll still pending.
        self.mark_rows_damaged(top, bottom);
    }

    fn mark_rows_damaged(&mut self, top: u16, bottom: u16) {
        if self.width == 0 {
            return;
        }
        for y in top..=bottom {
            let row = &mut self.damage[y as usize];
            row.dirty = true;
            row.lo = 0;
            row.hi = self.width - 1;
        }
        self.any_damage = true;
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.any_damage
    }

    #[inline]
    pub fn row_damage(&self, y: u16) -> Option<(u16, u16)> {
        let row = self.damage[y as usize];
        row.dirty.then_some((row.lo, row.hi))
    }

    /// Number of whole-grid upward scrolls pending in the damage projection.
    /// Renderers that cannot safely express a pane-local scroll must repaint
    /// the full pane instead.
    #[inline]
    pub fn pending_scroll_up(&self) -> u16 {
        self.pending_scroll_up
    }

    /// Export recent physical lines with resolved graphemes and wrap metadata.
    pub fn export_lines(&self, max: usize) -> Vec<StoredLine> {
        let start = self.total_lines().saturating_sub(max);
        (start..self.total_lines())
            .map(|line| self.store_line(line))
            .collect()
    }

    fn store_line(&self, line: usize) -> StoredLine {
        let source = self.line(line);
        let wrapped = source.is_some_and(|line| line.wrapped);
        let mut cells: Vec<StoredCell> = (0..self.width)
            .map(|x| {
                let cell = self.line_cell(line, x);
                StoredCell {
                    text: self.cell_text_owned(cell),
                    fg: cell.fg,
                    bg: cell.bg,
                    attrs: cell.attrs,
                    underline_color: self.underline_color(cell.underline_color),
                    width: cell.width,
                    continuation: cell.is_continuation(),
                }
            })
            .collect();
        if !wrapped {
            while cells.last().is_some_and(stored_cell_is_default_blank) {
                cells.pop();
            }
        }
        StoredLine { cells, wrapped }
    }

    /// Copy the live screen rows into a standalone grid of the same size with
    /// no scrollback. Grapheme, underline-colour, and hyperlink handles are
    /// re-interned, so the copy stays valid after this grid compacts an arena
    /// or swaps to the alternate screen. Copy-mode holds one while a text
    /// selection is in progress with `freeze-on-select` on, so an application
    /// that keeps painting cannot move the text under the pointer
    /// (`docs/04-multiplexer-core.md`).
    pub fn freeze_screen(&self) -> Grid {
        let mut frozen = Grid::new(self.width, self.height);
        frozen.set_scrollback_limit(0);
        for (y, line) in self.lines.iter().enumerate() {
            frozen.lines[y].wrapped = line.wrapped;
            for (x, &cell) in line.cells.iter().enumerate().take(self.width as usize) {
                let mut copy = cell;
                if cell.cluster != 0 {
                    match self.clusters.get(cell.cluster as usize) {
                        Some(text) => copy.cluster = frozen.intern(text),
                        None => {
                            copy.cluster = 0;
                            copy.ch = '\u{fffd}';
                        }
                    }
                }
                if cell.underline_color != 0 {
                    copy.underline_color =
                        frozen.intern_underline_color(self.underline_color(cell.underline_color));
                }
                if cell.hyperlink != 0 {
                    copy.hyperlink = self
                        .hyperlink(cell.hyperlink)
                        .map_or(0, |uri| frozen.intern_hyperlink(uri));
                }
                frozen.lines[y].cells[x] = copy;
            }
        }
        frozen
    }

    /// Resize the normal terminal buffer with logical-line reflow. Historical
    /// and visible soft-wrapped rows are joined, then wrapped to the new width.
    /// A taller viewport extends below the live screen instead of pulling
    /// history above it, matching tmux and keeping a fresh prompt in place.
    /// Returns the cursor mapped into the resized viewport.
    pub fn resize_reflow(
        &mut self,
        width: u16,
        height: u16,
        blank: Cell,
        cursor: (u16, u16),
        cursor_pending: bool,
    ) -> (u16, u16, bool) {
        let (width, height) = (width.max(1), height.max(1));
        if width == self.width && height == self.height {
            return (cursor.0, cursor.1, cursor_pending);
        }

        // Grow vertically before doing any width reflow. This preserves the
        // live viewport's top row and cursor position. A combined width and
        // height change must go through reflow below so the added height can
        // hold newly wrapped rows instead of becoming premature blank lines.
        if height > self.height && width == self.width {
            while self.lines.len() < height as usize {
                let line_id = self.alloc_line_id();
                self.lines.push(Line::blank(width, blank, line_id));
            }
            self.height = height;
            self.damage = vec![RowDamage::clean(); height as usize];
            self.mark_all_damaged();
            let cursor_x = if cursor_pending {
                cursor.0.saturating_sub(1)
            } else {
                cursor.0
            };
            return (
                cursor_x.min(width - 1),
                cursor.1.min(height - 1),
                cursor_pending,
            );
        }

        // A vertical split first consumes unused rows below the cursor. Keep
        // painted blanks and soft-wrap continuations as part of the output.
        if height < self.height && width == self.width {
            let excess = (self.height - height) as usize;
            let cursor_row = (cursor.1 as usize).min(self.lines.len() - 1);
            let mut blank_tail = 0;
            for index in (cursor_row + 1..self.lines.len()).rev() {
                let line = &self.lines[index];
                // A row a soft wrap continues into belongs to that line.
                if blank_tail == excess
                    || line.wrapped
                    || self.lines[index - 1].wrapped
                    || line.retained_len() != 0
                {
                    break;
                }
                blank_tail += 1;
            }
            self.lines.truncate(self.lines.len() - blank_tail);
            let removed = excess - blank_tail;
            let departing: Vec<Line> = self.lines.drain(..removed).collect();
            for mut line in departing {
                line.trim_default_tail();
                self.push_scrollback(line);
            }
            self.height = height;
            self.damage = vec![RowDamage::clean(); height as usize];
            self.mark_all_damaged();
            let cursor_x = if cursor_pending {
                cursor.0.saturating_sub(1)
            } else {
                cursor.0
            };
            let cursor_y = (cursor.1 as usize).saturating_sub(removed) as u16;
            return (cursor_x.min(width - 1), cursor_y, cursor_pending);
        }

        self.reflow_width(width, height, blank, cursor, cursor_pending)
    }

    /// Reflow every retained line to a new width, streaming `Cell` to `Cell`.
    ///
    /// Old rows are consumed front to back and freed as soon as their glyph
    /// leads are copied into one reusable scratch buffer per logical line;
    /// new rows are cut from that buffer at the new width. Nothing here builds
    /// a persisted `StoredCell` or a `String`, and hard-newline rows keep only
    /// their content, so a reflow costs a copy of the retained cells rather
    /// than three String-per-cell snapshots of the whole history. Grapheme,
    /// hyperlink, and underline-colour handles stay valid because the grid's
    /// arenas are kept rather than rebuilt.
    fn reflow_width(
        &mut self,
        width: u16,
        height: u16,
        blank: Cell,
        cursor: (u16, u16),
        cursor_pending: bool,
    ) -> (u16, u16, bool) {
        let old_width = self.width;
        let old_height = self.height;
        let old_cursor_line = self.scrollback.len() + cursor.1 as usize;
        let old_screen_line = self.scrollback.len();
        let old_scrollback = std::mem::take(&mut self.scrollback);
        let old_lines = std::mem::take(&mut self.lines);
        let total = old_scrollback.len() + old_lines.len();

        // Glyph leads of the logical line under construction, and the physical
        // row being cut from it. Both are reused for every line.
        let mut leads: Vec<Cell> = Vec::with_capacity(old_width as usize * 2);
        let mut row: Vec<Cell> = Vec::with_capacity(width as usize);
        let mut physical: VecDeque<Line> = VecDeque::with_capacity(total);
        // Sum of the leads' stored widths across the finished rows of the
        // current logical line: the cursor's offset into it is measured in
        // these cells.
        let mut current_width = 0usize;
        let mut cursor_offset = 0usize;
        let mut screen_offset = 0usize;
        let mut anchors = ReflowAnchors::default();

        for (line_idx, line) in old_scrollback.into_iter().chain(old_lines).enumerate() {
            if line_idx == old_cursor_line {
                anchors.cursor_logical = anchors.logical_index;
                cursor_offset = current_width + cursor.0 as usize;
            }
            if line_idx == old_screen_line {
                anchors.screen_logical = anchors.logical_index;
                screen_offset = current_width;
            }
            let before = leads.len();
            leads.extend(line.cells.iter().copied().filter(|c| !c.is_continuation()));
            if line.wrapped {
                // A soft-wrapped row spans the full width; a short one is
                // padded like its persisted form would be.
                let missing = (old_width as usize).saturating_sub(line.cells.len());
                leads.extend(std::iter::repeat_n(Cell::default(), missing));
            } else {
                while leads.len() > before && self.is_default_blank(leads[leads.len() - 1]) {
                    leads.pop();
                }
            }
            current_width += leads[before..]
                .iter()
                .map(|c| c.width.max(1) as usize)
                .sum::<usize>();
            let wrapped = line.wrapped;
            drop(line);
            if !wrapped {
                let span = self.emit_logical_line(&leads, width, &mut row, &mut physical);
                anchors.record(span);
                leads.clear();
                current_width = 0;
            }
        }
        if !leads.is_empty() {
            let span = self.emit_logical_line(&leads, width, &mut row, &mut physical);
            anchors.record(span);
            leads.clear();
        }
        if anchors.logical_index == 0 {
            let span = self.emit_logical_line(&leads, width, &mut row, &mut physical);
            anchors.record(span);
        }

        // Map the cursor through its logical offset. A pending wrap whose
        // offset lands exactly on a row boundary belongs at the end of the row
        // before that boundary, still pending; anything else lands where the
        // offset falls and the pending state is consumed by the reflow.
        let w = width as usize;
        let (cursor_start, cursor_count) = anchors.cursor_span;
        let mut cursor_row = cursor_offset / w;
        let mut cursor_x = (cursor_offset % w) as u16;
        let mut mapped_pending = false;
        if cursor_pending && cursor_x == 0 && cursor_offset != 0 {
            cursor_row -= 1;
            cursor_x = width - 1;
            mapped_pending = true;
        }
        let mut cursor_global = cursor_start + cursor_row.min(cursor_count - 1);

        let (screen_first, screen_count) = anchors.screen_span;
        let reflowed_screen_start = screen_first + (screen_offset / w).min(screen_count - 1);
        let screen_start = if height != old_height {
            // Preserve the former viewport top when possible. If narrower
            // reflow puts the cursor or the last row with content below the
            // resized viewport, advance only far enough to keep them visible;
            // the rows that then fall off the bottom are blank.
            let mut start =
                reflowed_screen_start.max((cursor_global + 1).saturating_sub(height as usize));
            if physical.len() > start + height as usize {
                let content_end = physical
                    .iter()
                    .rposition(|line| line.wrapped || !line.cells.is_empty())
                    .map_or(0, |index| index + 1);
                let needed_end = content_end.max(cursor_global + 1);
                start = start.max(needed_end.saturating_sub(height as usize));
                physical.truncate(start + height as usize);
            }
            while physical.len() < start + height as usize {
                let id = self.alloc_line_id();
                physical.push_back(Line::blank(width, blank, id));
            }
            start
        } else {
            while physical.len() < height as usize {
                let id = self.alloc_line_id();
                physical.push_front(Line::blank(width, blank, id));
                cursor_global += 1;
            }
            physical.len() - height as usize
        };
        let history_start = screen_start.saturating_sub(self.scrollback_limit);
        cursor_global = cursor_global.saturating_sub(history_start);
        physical.drain(..history_start);
        let retained_screen_start = screen_start - history_start;

        self.lines = physical.split_off(retained_screen_start).into();
        self.scrollback = physical;
        // Visible rows are addressed by column, so restore the default cells
        // trimmed from their tails; history rows stay trimmed.
        for line in &mut self.lines {
            if line.cells.len() < w {
                let mut cells = std::mem::take(&mut line.cells).into_vec();
                cells.resize(w, Cell::default());
                line.cells = cells.into_boxed_slice();
            }
        }
        self.width = width;
        self.height = height;
        self.damage = vec![RowDamage::clean(); height as usize];
        self.mark_all_damaged();
        let cursor_y = cursor_global
            .saturating_sub(retained_screen_start)
            .min(height as usize - 1) as u16;
        (cursor_x.min(width - 1), cursor_y, mapped_pending)
    }

    /// Cut one logical line's glyph leads into physical rows of `width`,
    /// appending them to `physical`. Returns the first row and the row count.
    /// A hard-newline row keeps only its content; wrapped rows are full width,
    /// with a column left empty by a wide glyph that did not fit holding a
    /// terminal-default cell. Cells are never restyled: what was empty stays
    /// empty in its own colours rather than taking the current erase colour.
    fn emit_logical_line(
        &mut self,
        leads: &[Cell],
        width: u16,
        row: &mut Vec<Cell>,
        physical: &mut VecDeque<Line>,
    ) -> (usize, usize) {
        let start = physical.len();
        self.wrap_logical_line(leads, width, row, |line| physical.push_back(line));
        (start, physical.len() - start)
    }

    fn wrap_logical_line(
        &mut self,
        leads: &[Cell],
        width: u16,
        row: &mut Vec<Cell>,
        mut emit: impl FnMut(Line),
    ) {
        row.clear();
        let mut x = 0u16;
        for &lead in leads {
            let glyph_width = self.glyph_width(lead).min(width);
            if glyph_width > width - x {
                row.resize(width as usize, Cell::default());
                let id = self.alloc_line_id();
                emit(Line {
                    cells: row.as_slice().into(),
                    wrapped: true,
                    id,
                });
                row.clear();
                x = 0;
            }
            row.push(Cell {
                width: glyph_width as u8,
                ..lead
            });
            if glyph_width == 2 {
                row.push(Cell {
                    ch: ' ',
                    width: 0,
                    cluster: 0,
                    ..lead
                });
            }
            x += glyph_width;
        }
        let keep = row
            .iter()
            .rposition(|cell| *cell != Cell::default())
            .map_or(0, |index| index + 1);
        let id = self.alloc_line_id();
        emit(Line {
            cells: row[..keep].into(),
            wrapped: false,
            id,
        });
        row.clear();
    }

    /// Natural display width of a glyph lead, from its text: one or two cells.
    /// A wide glyph squeezed into a one-column grid regains its width here.
    fn glyph_width(&self, cell: Cell) -> u16 {
        if cell.cluster != 0 {
            self.clusters
                .get(cell.cluster as usize)
                .map_or(1, |text| text.as_str().width().clamp(1, 2) as u16)
        } else if cell.ch.is_ascii() {
            // All ASCII scalars occupy one cell after the minimum-width clamp.
            1
        } else {
            let mut bytes = [0u8; 4];
            cell.ch.encode_utf8(&mut bytes).width().clamp(1, 2) as u16
        }
    }

    /// A plain space in terminal-default style, whose absence at the end of a
    /// hard-newline line changes nothing visible.
    fn is_default_blank(&self, cell: Cell) -> bool {
        cell.ch == ' '
            && cell.cluster == 0
            && !cell.is_continuation()
            && cell.fg == Color::Default
            && cell.bg == Color::Default
            && cell.attrs == Attrs::NONE
            && cell.hyperlink == 0
            && self.underline_color(cell.underline_color) == Color::Default
    }

    /// Load saved content into history, leaving the fresh viewport blank.
    pub fn load_scrollback(&mut self, lines: &[StoredLine]) {
        self.scrollback.clear();
        if self.scrollback_limit == 0 {
            return;
        }
        let width = usize::from(self.width.max(1));
        let reflow = lines
            .iter()
            .any(|line| line.cells.len() > width || (line.wrapped && line.cells.len() != width));
        let start = if reflow {
            0
        } else {
            lines.len().saturating_sub(self.scrollback_limit)
        };
        for stored in &lines[start..] {
            self.append_stored_line(stored, stored.cells.len());
        }
        if reflow {
            // Join using the original physical boundaries before cutting rows
            // at the destination width. Intern all glyphs before moving rows
            // out of the grid so arena compaction can still visit every cell.
            let original = std::mem::take(&mut self.scrollback);
            let mut physical = VecDeque::new();
            let mut leads = Vec::new();
            let mut row = Vec::new();
            let limit = self.scrollback_limit;
            let mut keep = |line| {
                if physical.len() == limit {
                    physical.pop_front();
                }
                physical.push_back(line);
            };
            for line in original {
                leads.extend(line.cells.iter().filter(|c| !c.is_continuation()).copied());
                if !line.wrapped {
                    self.wrap_logical_line(&leads, self.width.max(1), &mut row, &mut keep);
                    leads.clear();
                }
            }
            if !leads.is_empty() {
                self.wrap_logical_line(&leads, self.width.max(1), &mut row, &mut keep);
            }
            self.scrollback = physical;
        }
    }

    fn alloc_line_id(&mut self) -> u64 {
        let id = self.next_line_id;
        self.next_line_id += 1;
        id
    }

    fn append_stored_line(&mut self, stored: &StoredLine, columns: usize) {
        let id = self.alloc_line_id();
        let line = Line {
            cells: vec![Cell::default(); columns].into_boxed_slice(),
            wrapped: stored.wrapped,
            id,
        };
        // Interning can compact either arena. Include the partially restored
        // row in that traversal so its earlier cells keep the correct handles.
        self.scrollback.push_back(line);
        for (x, saved) in stored.cells.iter().take(columns).enumerate() {
            let mut chars = saved.text.chars();
            let Some(ch) = chars.next() else { continue };
            if saved.continuation {
                continue;
            }
            let cluster = if chars.next().is_some() {
                self.intern(&saved.text)
            } else {
                0
            };
            let width = if saved.width >= 2 && x + 1 < columns {
                2
            } else {
                1
            };
            let cell = Cell {
                ch,
                fg: saved.fg,
                bg: saved.bg,
                attrs: saved.attrs,
                underline_color: self.intern_underline_color(saved.underline_color),
                width,
                cluster,
                hyperlink: 0,
            };
            let row = &mut self.scrollback.back_mut().unwrap().cells;
            row[x] = cell;
            if width == 2 {
                row[x + 1] = Cell {
                    ch: ' ',
                    width: 0,
                    cluster: 0,
                    ..cell
                };
            }
        }
    }

    pub fn mark_all_damaged(&mut self) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        self.pending_scroll_up = 0;
        for row in &mut self.damage {
            row.dirty = true;
            row.lo = 0;
            row.hi = self.width - 1;
        }
        self.any_damage = true;
    }

    pub fn clear_damage(&mut self) {
        if self.any_damage {
            for row in &mut self.damage {
                row.dirty = false;
            }
            self.any_damage = false;
        }
        self.pending_scroll_up = 0;
    }
}

fn stored_cell_is_default_blank(cell: &StoredCell) -> bool {
    cell.text == " "
        && cell.fg == Color::Default
        && cell.bg == Color::Default
        && cell.attrs == Attrs::NONE
        && cell.underline_color == Color::Default
        && !cell.continuation
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_remain_compact_with_grapheme_and_hyperlink_handles() {
        assert!(
            std::mem::size_of::<Cell>() <= 24,
            "Cell grew to {} bytes",
            std::mem::size_of::<Cell>()
        );
    }

    #[test]
    fn underline_styles_pack_without_disturbing_other_attributes() {
        for style in [
            UnderlineStyle::None,
            UnderlineStyle::Single,
            UnderlineStyle::Double,
            UnderlineStyle::Curly,
            UnderlineStyle::Dotted,
            UnderlineStyle::Dashed,
        ] {
            let mut attrs = Attrs::BOLD;
            attrs.set_underline_style(style);
            assert_eq!(attrs.underline_style(), style);
            assert_ne!(attrs.0 & Attrs::BOLD.0, 0);
        }
    }

    #[test]
    fn underline_colours_are_interned_without_growing_cells() {
        let mut grid = Grid::new(2, 1);
        let red = grid.intern_underline_color(Color::Rgb(255, 0, 0));
        assert_ne!(red, 0);
        assert_eq!(grid.intern_underline_color(Color::Rgb(255, 0, 0)), red);
        assert_eq!(grid.underline_color(red), Color::Rgb(255, 0, 0));
        assert_eq!(grid.intern_underline_color(Color::Default), 0);
    }

    fn cell(ch: char) -> Cell {
        Cell {
            ch,
            ..Cell::default()
        }
    }

    #[test]
    fn a_frozen_screen_survives_arena_compaction_and_later_output() {
        let mut grid = Grid::new(6, 2);
        let red = grid.intern_underline_color(Color::Rgb(255, 0, 0));
        let link = grid.intern_hyperlink("https://example.test/");
        let styled = Cell {
            fg: Color::Idx(3),
            underline_color: red,
            hyperlink: link,
            ..Cell::default()
        };
        grid.set_grapheme(0, 0, "e\u{301}", styled, 1);
        grid.set_grapheme(1, 0, "\u{754c}", Cell::default(), 2);
        grid.set(3, 0, cell('x'));
        grid.set_row_wrapped(0, true);
        grid.set(0, 1, cell('y'));

        let frozen = grid.freeze_screen();
        assert_eq!((frozen.width(), frozen.height()), (6, 2));
        assert_eq!(frozen.total_lines(), 2);
        assert_eq!(frozen.scrollback_len(), 0);

        // Retire the source handles: overwrite the cells that used them, then
        // push enough distinct graphemes through one cell to compact the
        // arena, and scroll the live rows away entirely.
        grid.set(0, 0, cell('-'));
        for i in 0..5000u32 {
            let text = format!(
                "a{}{}",
                char::from_u32(0x300 + i % 112).unwrap(),
                char::from_u32(0x300 + i / 112).unwrap()
            );
            grid.set_grapheme(5, 1, &text, Cell::default(), 1);
        }
        grid.scroll_up(Cell::default());
        grid.scroll_up(Cell::default());
        assert_eq!(grid.line_cell(2, 3), Cell::default());

        let lead = frozen.line_cell(0, 0);
        assert_eq!(frozen.cell_text_owned(lead), "e\u{301}");
        assert_eq!(lead.fg, Color::Idx(3));
        assert_eq!(
            frozen.underline_color(lead.underline_color),
            Color::Rgb(255, 0, 0)
        );
        assert_eq!(
            frozen.hyperlink(lead.hyperlink),
            Some("https://example.test/")
        );
        let wide = frozen.line_cell(0, 1);
        assert_eq!((wide.ch, wide.width), ('\u{754c}', 2));
        assert!(frozen.line_cell(0, 2).is_continuation());
        assert_eq!(frozen.line_cell(0, 3).ch, 'x');
        assert!(frozen.line_wrapped(0));
        assert_eq!(frozen.line_cell(1, 0).ch, 'y');
        assert!(!frozen.line_wrapped(1));
    }

    #[test]
    fn damage_and_idle_contract() {
        let mut grid = Grid::new(10, 4);
        assert!(!grid.is_dirty());
        grid.set(3, 1, cell('x'));
        assert_eq!(grid.row_damage(1), Some((3, 3)));
        grid.clear_damage();
        grid.set(3, 1, cell('x'));
        assert!(!grid.is_dirty());
    }

    #[test]
    fn scalar_grapheme_boundaries_match_unicode_segmentation() {
        let grid = Grid::new(1, 1);
        let mut chars: Vec<char> = (0..=127).map(char::from).collect();
        // Prepend, Extend, ZWJ, regional indicators, Hangul and spacing marks
        // exercise boundaries where "ASCII means a new glyph" is insufficient.
        chars.extend(
            "é界\u{600}\u{301}\u{200d}👩💻🇬🇧\u{1100}\u{1161}\u{11a8}\u{903}\u{fe0f}".chars(),
        );
        for &first in &chars {
            for &next in &chars {
                let text = format!("{first}{next}");
                assert_eq!(
                    grid.grapheme_extends(cell(first), next),
                    text.graphemes(true).count() == 1,
                    "{text:?}"
                );
            }
        }
    }

    #[test]
    fn grapheme_replacement_preserves_styles_and_precise_damage() {
        let mut grid = Grid::new(6, 1);
        let styled = Cell {
            fg: Color::Idx(3),
            bg: Color::Idx(4),
            attrs: Attrs::BOLD,
            hyperlink: grid.intern_hyperlink("https://example.test/"),
            underline_color: grid.intern_underline_color(Color::Idx(5)),
            ..Cell::default()
        };
        for text in ["x", "é", "e\u{301}"] {
            grid.set_grapheme(2, 0, text, styled, 1);
            assert_eq!(grid.row_damage(0), Some((2, 2)));
            grid.clear_damage();
            grid.set_grapheme(2, 0, text, styled, 1);
            assert!(!grid.is_dirty(), "unchanged {text:?}");
            assert_eq!(grid.get(2, 0).attrs, styled.attrs);
            assert_eq!(grid.get(2, 0).hyperlink, styled.hyperlink);
            assert_eq!(grid.get(2, 0).underline_color, styled.underline_color);
        }
        // Replacing either half must still clear the other half of a wide glyph.
        for column in [1, 2] {
            grid.set_grapheme(1, 0, "界", styled, 2);
            grid.clear_damage();
            grid.set_grapheme(column, 0, "x", styled, 1);
            assert_eq!(grid.row_damage(0), Some((1, 2)));
            assert_eq!(grid.get(column, 0).ch, 'x');
            assert_eq!(grid.get(3 - column, 0).ch, ' ');
            assert_eq!(grid.get(3 - column, 0).width, 1);
        }
    }

    #[test]
    fn identical_wide_glyphs_stay_clean_and_overlaps_repair_both_edges() {
        let mut grid = Grid::new(6, 1);
        let styled = Cell {
            bg: Color::Idx(4),
            attrs: Attrs::BOLD,
            ..Cell::default()
        };
        for text in ["界", "👩‍💻"] {
            grid.set_grapheme(1, 0, text, styled, 2);
            grid.set_grapheme(3, 0, text, styled, 2);
            grid.clear_damage();
            grid.set_grapheme(1, 0, text, styled, 2);
            assert!(!grid.is_dirty());
            grid.set_grapheme(2, 0, text, styled, 2);
            assert_eq!(grid.row_damage(0), Some((1, 4)));
            assert_eq!(grid.cell_text_owned(grid.get(2, 0)), text);
            assert!(grid.get(3, 0).is_continuation());
            for edge in [1, 4] {
                assert_eq!(
                    grid.get(edge, 0),
                    Cell {
                        bg: styled.bg,
                        ..Cell::default()
                    }
                );
            }
        }
    }

    #[test]
    fn delete_columns_cannot_splice_halves_of_different_wide_glyphs() {
        let mut grid = Grid::new(6, 1);
        grid.set_grapheme(0, 0, "界", Cell::default(), 2);
        grid.set_grapheme(2, 0, "語", Cell::default(), 2);
        grid.set_grapheme(4, 0, "文", Cell::default(), 2);
        grid.delete_cells(0, 1, 2, Cell::default());
        assert_eq!(grid.get(0, 0), Cell::default());
        assert_eq!(grid.get(1, 0), Cell::default());
        assert_eq!(grid.get(2, 0).ch, '文');
        assert!(grid.get(3, 0).is_continuation());
    }

    #[test]
    fn full_width_edits_and_reflow_keep_the_right_edge_addressable() {
        let mut grid = Grid::new(u16::MAX, 1);
        grid.set(u16::MAX - 1, 0, cell('x'));
        grid.delete_cells(0, 0, u16::MAX - 1, Cell::default());
        assert_eq!(grid.get(0, 0), cell('x'));
        assert_eq!(grid.get(u16::MAX - 1, 0), Cell::default());

        let mut grid = Grid::new(u16::MAX - 1, 2);
        grid.set_row_wrapped(0, true);
        grid.set_grapheme(0, 1, "界", Cell::default(), 2);
        grid.resize_reflow(u16::MAX, 2, Cell::default(), (0, 1), false);
        assert_eq!(grid.get(0, 1).ch, '界');
        assert!(grid.get(1, 1).is_continuation());
    }

    #[test]
    fn scalar_writes_match_grapheme_writes_including_damage_and_wide_repairs() {
        let mut seed = Grid::new(6, 2);
        let styled = Cell {
            fg: Color::Idx(3),
            bg: Color::Idx(4),
            attrs: Attrs::BOLD,
            hyperlink: seed.intern_hyperlink("https://example.test/scalar"),
            underline_color: seed.intern_underline_color(Color::Idx(5)),
            ..Cell::default()
        };
        seed.set_grapheme(1, 0, "界", styled, 2);
        seed.set_grapheme(3, 0, "e\u{301}", styled, 1);
        seed.set_grapheme(4, 0, "X", styled, 1);
        seed.clear_damage();
        // Include a stale cluster/width in the supplied style: the new scalar
        // owns these fields, while colours, attributes and links must survive.
        let supplied = Cell {
            width: 2,
            cluster: seed.get(3, 0).cluster,
            ..styled
        };
        for ch in ['X', 'é', '界', '�'] {
            for width in [0, 1, 2, 3] {
                for y in 0..=seed.height() {
                    for x in 0..=seed.width() {
                        let mut scalar = seed.clone();
                        let mut grapheme = seed.clone();
                        for _ in 0..2 {
                            scalar.set_scalar(x, y, ch, supplied, width);
                            grapheme.set_grapheme(
                                x,
                                y,
                                ch.encode_utf8(&mut [0; 4]),
                                supplied,
                                width,
                            );
                            assert_eq!(scalar.export_lines(2), grapheme.export_lines(2));
                            assert_eq!(scalar.is_dirty(), grapheme.is_dirty());
                            for row in 0..seed.height() {
                                assert_eq!(scalar.row_damage(row), grapheme.row_damage(row));
                                for col in 0..seed.width() {
                                    assert_eq!(scalar.get(col, row), grapheme.get(col, row));
                                }
                            }
                            scalar.clear_damage();
                            grapheme.clear_damage();
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn ascii_prefix_matches_scalar_cells_and_exact_damage() {
        let mut seed = Grid::new(8, 2);
        let styled = Cell {
            fg: Color::Idx(3),
            bg: Color::Rgb(7, 8, 9),
            attrs: Attrs(Attrs::BOLD.0 | Attrs::ITALIC.0),
            hyperlink: seed.intern_hyperlink("https://example.test/ascii"),
            underline_color: seed.intern_underline_color(Color::Idx(5)),
            ..Cell::default()
        };
        seed.set_grapheme(2, 0, "界", styled, 2);
        seed.set_grapheme(5, 0, "e\u{301}", styled, 1);
        seed.set_row_wrapped(0, true);
        let template = Cell {
            width: 0,
            cluster: seed.get(5, 0).cluster,
            ..styled
        };
        let printable: Vec<u8> = (b' '..=b'~').collect();
        for bytes in [
            &b""[..],
            &b"A"[..],
            &b" A X   Z more"[..],
            &b"AB\x00CD"[..],
            &b"\x7fAB"[..],
            &b"AB\xffCD"[..],
            printable.as_slice(),
        ] {
            for dirty in 0..3 {
                for y in 0..=seed.height() {
                    for x in 0..=seed.width() {
                        let mut batched = seed.clone();
                        batched.clear_damage();
                        if dirty == 1 {
                            batched.set(7, 0, cell('!'));
                        } else if dirty == 2 {
                            batched.mark_all_damaged();
                        }
                        let mut scalar = batched.clone();
                        for _ in 0..2 {
                            let count = batched.set_ascii_prefix(x, y, bytes, template);
                            let mut expected = 0;
                            if y < scalar.height() && x < scalar.width() {
                                for &byte in bytes.iter().take(usize::from(scalar.width() - x)) {
                                    let column = x + expected as u16;
                                    if !(b' '..=b'~').contains(&byte)
                                        || scalar.get(column, y).width != 1
                                    {
                                        break;
                                    }
                                    scalar.set_scalar(column, y, char::from(byte), template, 1);
                                    expected += 1;
                                }
                            }
                            assert_eq!(count, expected);
                            assert_eq!(batched.export_lines(8), scalar.export_lines(8));
                            assert_eq!(batched.retained_cell_count(), scalar.retained_cell_count());
                            assert_eq!(batched.is_dirty(), scalar.is_dirty());
                            assert_eq!(batched.pending_scroll_up(), scalar.pending_scroll_up());
                            for row in 0..seed.height() {
                                assert_eq!(batched.row_damage(row), scalar.row_damage(row));
                                assert_eq!(
                                    batched.line_id(row as usize),
                                    scalar.line_id(row as usize)
                                );
                                for col in 0..seed.width() {
                                    assert_eq!(batched.get(col, row), scalar.get(col, row));
                                }
                            }
                            batched.clear_damage();
                            scalar.clear_damage();
                        }
                    }
                }
            }
        }

        let mut grid = Grid::new(8, 1);
        assert_eq!(grid.set_ascii_prefix(0, 0, b"abcdefgh", Cell::default()), 8);
        grid.clear_damage();
        assert_eq!(grid.set_ascii_prefix(0, 0, b"abXdeYgh", Cell::default()), 8);
        assert_eq!(grid.row_damage(0), Some((2, 5)));
        grid.clear_damage();
        grid.set_ascii_prefix(0, 0, b"abXdeYgh", Cell::default());
        assert!(!grid.is_dirty());
        for byte in b' '..=b'~' {
            assert_eq!(grid.set_ascii_prefix(0, 0, &[byte], template), 1);
            assert_eq!(grid.get(0, 0).ch, char::from(byte));
            grid.clear_damage();
            assert_eq!(grid.set_ascii_prefix(0, 0, &[byte], template), 1);
            assert!(!grid.is_dirty());
        }
        assert_eq!(Grid::new(0, 0).set_ascii_prefix(0, 0, b"x", template), 0);
    }

    #[test]
    fn wide_grapheme_owns_a_continuation() {
        let mut grid = Grid::new(6, 2);
        grid.set_grapheme(1, 0, "界", cell('界'), 2);
        assert_eq!(grid.get(1, 0).display_width(), 2);
        assert!(grid.get(2, 0).is_continuation());
        grid.clear_glyph_at(2, 0, Cell::default());
        assert_eq!(grid.get(1, 0).ch, ' ');
        assert_eq!(grid.get(2, 0).ch, ' ');
    }

    #[test]
    fn combining_and_emoji_sequences_live_in_the_arena() {
        let mut grid = Grid::new(8, 2);
        grid.set_grapheme(0, 0, "e", cell('e'), 1);
        assert!(grid.append_to_grapheme(0, 0, '\u{301}'));
        assert_eq!(grid.cell_text_owned(grid.get(0, 0)), "e\u{301}");

        grid.set_grapheme(2, 0, "👩", cell('👩'), 2);
        assert!(grid.append_to_grapheme(2, 0, '\u{200d}'));
        assert!(grid.append_to_grapheme(2, 0, '💻'));
        assert_eq!(grid.cell_text_owned(grid.get(2, 0)), "👩\u{200d}💻");
        assert!(grid.get(3, 0).is_continuation());
    }

    #[test]
    fn scrollback_keeps_wrap_flags_and_stable_ids() {
        let mut grid = Grid::new(4, 2);
        let first = grid.line_id(0).unwrap();
        grid.set_row_wrapped(0, true);
        grid.scroll_up(Cell::default());
        assert_eq!(grid.line_id(0), Some(first));
        assert!(grid.line_wrapped(0));
        assert_eq!(grid.scrollback_len(), 1);
    }

    // Preserve the pre-reuse algorithm as an independent oracle, including its
    // trimming and eviction order rather than invoking the new helpers.
    fn scroll_up_allocating_reference(grid: &mut Grid, blank: Cell) {
        if grid.height == 0 {
            return;
        }
        let replacement = Line::blank(grid.width, blank, grid.next_line_id);
        grid.next_line_id += 1;
        let mut departing = grid.lines.remove(0);
        if !departing.wrapped {
            let keep = departing
                .cells
                .iter()
                .rposition(|cell| *cell != Cell::default())
                .map_or(0, |index| index + 1);
            if keep < departing.cells.len() {
                let mut cells = std::mem::take(&mut departing.cells).into_vec();
                cells.truncate(keep);
                departing.cells = cells.into_boxed_slice();
            }
        }
        if grid.scrollback_limit != 0 {
            grid.scrollback.push_back(departing);
            while grid.scrollback.len() > grid.scrollback_limit {
                grid.scrollback.pop_front();
            }
        }
        grid.lines.push(replacement);
        grid.damage.rotate_left(1);
        if let Some(row) = grid.damage.last_mut() {
            *row = RowDamage::clean();
        }
        grid.pending_scroll_up = grid.pending_scroll_up.saturating_add(1).min(grid.height);
        grid.mark_rows_damaged(grid.height - 1, grid.height - 1);
    }

    fn assert_same_scroll_storage(actual: &Grid, expected: &Grid) {
        assert_eq!(
            (actual.width, actual.height),
            (expected.width, expected.height)
        );
        assert_eq!(actual.next_line_id, expected.next_line_id);
        assert_eq!(actual.scrollback_limit, expected.scrollback_limit);
        assert_eq!(actual.scrollback.len(), expected.scrollback.len());
        assert_eq!(actual.lines.len(), expected.lines.len());
        assert_eq!(actual.pending_scroll_up, expected.pending_scroll_up);
        assert_eq!(actual.any_damage, expected.any_damage);
        assert_eq!(actual.retained_cell_count(), expected.retained_cell_count());
        assert_eq!(
            actual.export_lines(usize::MAX),
            expected.export_lines(usize::MAX)
        );
        assert_eq!(actual.clusters, expected.clusters);
        assert_eq!(actual.hyperlinks, expected.hyperlinks);
        assert_eq!(actual.underline_colors, expected.underline_colors);
        // Box<[Cell]> has no hidden spare capacity; every retained allocation
        // must have exactly the same length as the compact reference row.
        for (a, b) in actual
            .scrollback
            .iter()
            .chain(&actual.lines)
            .zip(expected.scrollback.iter().chain(&expected.lines))
        {
            assert_eq!(a.cells.len(), b.cells.len());
            assert_eq!(a.cells, b.cells);
            assert_eq!((a.id, a.wrapped), (b.id, b.wrapped));
        }
        for (a, b) in actual.damage.iter().zip(&expected.damage) {
            assert_eq!((a.dirty, a.lo, a.hi), (b.dirty, b.lo, b.hi));
        }
    }

    #[test]
    fn reused_scroll_storage_matches_allocating_reference_and_memory_bounds() {
        for (width, height) in [(0, 0), (0, 2), (1, 1), (2, 3), (8, 3), (160, 4)] {
            for limit in [0, 1, 3, 10_000] {
                let mut actual = Grid::new(width, height);
                actual.set_scrollback_limit(limit);
                let styled = Cell {
                    fg: Color::Idx(3),
                    bg: Color::Rgb(4, 5, 6),
                    attrs: Attrs::BOLD,
                    hyperlink: actual.intern_hyperlink("https://example.test/scroll"),
                    underline_color: actual.intern_underline_color(Color::Idx(7)),
                    ..Cell::default()
                };
                let mut expected = actual.clone();
                for round in 0..32 {
                    for grid in [&mut actual, &mut expected] {
                        if round % 3 == 0 {
                            grid.clear_damage();
                        }
                        let width = grid.width;
                        if grid.height != 0 {
                            grid.erase_cells(0, 0, width, Cell::default());
                            let prefix = match round % 5 {
                                0 => 0,
                                1 => 3.min(width),
                                2 => width,
                                3 => width / 2,
                                _ => width.saturating_sub(1),
                            };
                            for x in 0..prefix {
                                grid.set_scalar(x, 0, 'x', styled, 1);
                            }
                            if width > 0 && round % 7 == 0 {
                                grid.set_grapheme(0, 0, "e\u{301}", styled, 1);
                            }
                            if width >= 2 && round % 7 == 1 {
                                grid.set_grapheme(width - 2, 0, "界", styled, 2);
                            }
                            if width > 0 && round % 7 == 2 {
                                // A coloured, linked trailing space is retained.
                                grid.set(width - 1, 0, styled);
                            }
                            grid.set_row_wrapped(0, round % 6 == 0);
                        }
                    }
                    let blank = if round % 4 == 0 {
                        styled
                    } else {
                        Cell::default()
                    };
                    actual.scroll_up(blank);
                    scroll_up_allocating_reference(&mut expected, blank);
                    assert_same_scroll_storage(&actual, &expected);
                    // These grids started with equal container capacities;
                    // reuse must not grow a hidden allocation cache either.
                    assert!(actual.scrollback.capacity() <= expected.scrollback.capacity());
                    assert!(actual.lines.capacity() <= expected.lines.capacity());
                    if [7, 15, 23].contains(&round) {
                        let new_limit = match round {
                            7 => 0,
                            15 => 3,
                            _ => limit,
                        };
                        actual.set_scrollback_limit(new_limit);
                        expected.set_scrollback_limit(new_limit);
                        assert_same_scroll_storage(&actual, &expected);
                    }
                    if round == 12 {
                        actual.clear_scrollback();
                        expected.clear_scrollback();
                        assert_same_scroll_storage(&actual, &expected);
                    }
                    if round == 20 && height > 0 && width > 0 {
                        let a = actual.resize_reflow(width + 2, height + 1, blank, (0, 0), false);
                        let b = expected.resize_reflow(width + 2, height + 1, blank, (0, 0), false);
                        assert_eq!(a, b);
                        assert_same_scroll_storage(&actual, &expected);
                    }
                }
            }
        }
    }

    #[test]
    fn scroll_reuses_only_exact_boxes_and_preserves_line_ownership() {
        for limit in [0, 1] {
            for wrapped in [false, true] {
                let mut grid = Grid::new(8, 1);
                grid.set_scrollback_limit(limit);
                grid.set_ascii_prefix(0, 0, b"abc", Cell::default());
                grid.set_row_wrapped(0, wrapped);
                grid.scroll_up(Cell::default());
                for _ in 0..8 {
                    grid.set_ascii_prefix(0, 0, b"abc", Cell::default());
                    grid.set_row_wrapped(0, wrapped);
                    let visible = grid.lines[0].cells.as_ptr();
                    let old_id = grid.lines[0].id;
                    let next_id = grid.next_line_id;
                    let history = grid.scrollback.front().map(|line| line.cells.as_ptr());
                    grid.scroll_up(Cell::default());
                    assert_eq!(grid.lines[0].cells.as_ptr(), visible);
                    assert_eq!(grid.lines[0].id, next_id);
                    assert!(!grid.lines[0].wrapped);
                    assert!(grid.lines[0]
                        .cells
                        .iter()
                        .all(|cell| *cell == Cell::default()));
                    if let Some(history) = history {
                        let retained = grid.scrollback.back().unwrap();
                        assert_eq!(retained.cells.as_ptr(), history);
                        assert_eq!(retained.id, old_id);
                        assert_eq!(retained.wrapped, wrapped);
                        assert_eq!(retained.cells.len(), if wrapped { 8 } else { 3 });
                    }
                }
            }
        }
        // A mismatched eviction must not leave a larger box in compact history.
        let mut grid = Grid::new(8, 1);
        grid.set_scrollback_limit(1);
        grid.set_ascii_prefix(0, 0, b"abcdef", Cell::default());
        grid.scroll_up(Cell::default());
        grid.set_ascii_prefix(0, 0, b"xy", Cell::default());
        let mut expected = grid.clone();
        grid.scroll_up(Cell::default());
        scroll_up_allocating_reference(&mut expected, Cell::default());
        assert_same_scroll_storage(&grid, &expected);
        assert_eq!(grid.scrollback[0].cells.len(), 2);
    }

    #[test]
    fn partial_region_history_keeps_its_existing_full_row_policy() {
        let mut grid = Grid::new(8, 3);
        grid.set_scrollback_limit(1);
        for _ in 0..3 {
            grid.set_ascii_prefix(0, 0, b"abc", Cell::default());
            grid.scroll_region_up(0, 1, Cell::default());
            assert_eq!(grid.scrollback[0].cells.len(), 8);
        }
        let history = grid.export_lines(usize::MAX)[0].clone();
        let id = grid.first_line_id();
        grid.scroll_region_up_discarding(0, 1, Cell::default());
        grid.scroll_region_down(0, 1, Cell::default());
        assert_eq!(grid.first_line_id(), id);
        assert_eq!(grid.export_lines(usize::MAX)[0], history);
    }

    #[test]
    fn hard_newline_history_drops_unused_trailing_cells() {
        let mut grid = Grid::new(200, 2);
        for (x, ch) in "short log line".chars().enumerate() {
            grid.set(x as u16, 0, cell(ch));
        }
        grid.scroll_up(Cell::default());

        assert_eq!(grid.scrollback[0].cells.len(), "short log line".len());
        assert_eq!(grid.line_cell(0, 199), Cell::default());
        let exported = grid.export_lines(3);
        assert_eq!(exported[0].cells.len(), "short log line".len());
    }

    #[test]
    fn whole_grid_scroll_tracks_only_the_exposed_row_as_cell_damage() {
        let mut grid = Grid::new(80, 24);
        grid.clear_damage();
        grid.scroll_up(Cell::default());

        assert_eq!(grid.pending_scroll_up(), 1);
        assert_eq!(grid.row_damage(0), None);
        assert_eq!(grid.row_damage(23), Some((0, 79)));
        grid.clear_damage();
        assert_eq!(grid.pending_scroll_up(), 0);
    }

    #[test]
    fn top_anchored_scroll_region_preserves_history_and_lower_rows() {
        let mut grid = Grid::new(4, 4);
        for (row, ch) in ['A', 'B', 'C', 'D'].into_iter().enumerate() {
            grid.set(0, row as u16, cell(ch));
        }
        grid.clear_damage();

        grid.scroll_region_up(0, 2, Cell::default());

        assert_eq!(grid.scrollback_len(), 1);
        assert_eq!(grid.line_cell(0, 0).ch, 'A');
        assert_eq!(grid.get(0, 0).ch, 'B');
        assert_eq!(grid.get(0, 1).ch, 'C');
        assert_eq!(grid.get(0, 2).ch, ' ');
        assert_eq!(grid.get(0, 3).ch, 'D');
        assert_eq!(grid.row_damage(0), Some((0, 3)));
        assert_eq!(grid.row_damage(2), Some((0, 3)));
        assert_eq!(grid.row_damage(3), None);
    }

    #[test]
    fn restoring_a_row_keeps_graphemes_and_colours_through_arena_compaction() {
        let mut source = Grid::new(4, 1);
        for (x, text, color) in [
            (0, "a\u{301}", Color::Idx(7)),
            (1, "e\u{301}", Color::Rgb(1, 2, 3)),
        ] {
            let underline_color = source.intern_underline_color(color);
            source.set_grapheme(
                x,
                0,
                text,
                Cell {
                    underline_color,
                    ..Cell::default()
                },
                1,
            );
        }
        source.set_grapheme(2, 0, "界", Cell::default(), 2);
        let saved = source.export_lines(1);
        let mut dest = Grid::new(4, 1);
        dest.cluster_gc_at = 2;
        for color in 0..255 {
            dest.intern_underline_color(Color::Idx(color));
        }
        dest.load_scrollback(&saved);
        assert_eq!(dest.export_lines(2)[0], saved[0]);

        let mut narrow = Grid::new(3, 1);
        narrow.load_scrollback(&saved);
        assert!(narrow.line_wrapped(0));
        let wide = narrow.line_cell(1, 0);
        assert_eq!(wide.width, 2);
        assert_eq!(narrow.cell_text_owned(wide), "界");
        assert!(narrow.line_cell(1, 1).is_continuation());
    }

    #[test]
    fn wide_checkpoint_reflows_without_losing_the_right_edge_after_a_second_restore() {
        let mut original = Grid::new(640, 2);
        original.set_scalar(639, 0, 'X', Cell::default(), 1);
        original.set_row_wrapped(0, true);
        original.set_grapheme(0, 1, "界", Cell::default(), 2);
        let saved = original.export_lines(2);
        for width in [1, 20, 80, 375, 640, 1024] {
            let mut dest = Grid::new(width, 3);
            dest.load_scrollback(&saved);
            assert!(dest.valid_live_geometry());
            let history: Vec<_> = dest
                .export_lines(dest.total_lines())
                .into_iter()
                .take(dest.scrollback_len())
                .collect();
            let text: String = history
                .iter()
                .flat_map(|line| &line.cells)
                .map(|cell| cell.text.as_str())
                .collect();
            assert!(text.ends_with("X界"), "width {width}");
            let mut second = Grid::new(512, 1);
            second.load_scrollback(&history);
            let text: String = second
                .export_lines(second.total_lines())
                .into_iter()
                .flat_map(|line| line.cells)
                .map(|cell| cell.text)
                .collect();
            assert!(text.ends_with("X界"), "second restore from {width}");
        }
    }

    #[test]
    fn persisted_graphemes_resolve_across_grids() {
        let mut source = Grid::new(6, 2);
        source.set_grapheme(0, 0, "e\u{301}", cell('e'), 1);
        source.set_row_wrapped(0, true);
        let lines = source.export_lines(2);
        let mut restored = Grid::new(6, 2);
        restored.load_scrollback(&lines);
        assert_eq!(
            restored.cell_text_owned(restored.line_cell(0, 0)),
            "e\u{301}"
        );
        assert!(restored.line_wrapped(0));
    }

    #[test]
    fn ed3_support_clears_only_history() {
        let mut grid = Grid::new(3, 1);
        grid.set(0, 0, cell('x'));
        grid.scroll_up(Cell::default());
        grid.set(0, 0, cell('y'));
        grid.clear_scrollback();
        assert_eq!(grid.scrollback_len(), 0);
        assert_eq!(grid.get(0, 0).ch, 'y');
    }

    #[test]
    fn growing_height_keeps_the_live_viewport_at_the_top() {
        for width in [8, 12] {
            let mut grid = Grid::new(8, 3);
            for _ in 0..31 {
                grid.set(0, 0, cell('h'));
                grid.scroll_up(Cell::default());
            }
            grid.set(0, 0, cell('$'));

            let cursor = grid.resize_reflow(width, 34, Cell::default(), (1, 0), false);

            assert_eq!(cursor, (1, 0, false), "target width {width}");
            assert_eq!(grid.get(0, 0).ch, '$', "target width {width}");
            assert_eq!(grid.scrollback_len(), 31, "target width {width}");
        }
    }

    #[test]
    fn shrinking_height_at_equal_width_moves_top_rows_into_history() {
        let mut grid = Grid::new(5, 4);
        for (y, ch) in ['a', 'b', 'c', 'd'].into_iter().enumerate() {
            grid.set(0, y as u16, cell(ch));
        }
        grid.set_row_wrapped(0, true);
        let cursor = grid.resize_reflow(5, 2, Cell::default(), (1, 3), false);
        assert_eq!(cursor, (1, 1, false));
        assert_eq!(grid.height(), 2);
        assert_eq!(grid.scrollback_len(), 2);
        let rows: Vec<char> = (0..grid.total_lines())
            .map(|line| grid.line_cell(line, 0).ch)
            .collect();
        assert_eq!(rows, vec!['a', 'b', 'c', 'd']);
        assert!(grid.line_wrapped(0));
        assert_eq!(grid.retained_cell_count(), 5 + 1 + 5 + 5);
        assert!(grid.is_dirty());

        // A cursor on a departing row lands on the new top row, and a pending
        // wrap survives with its column.
        let mut grid = Grid::new(5, 3);
        grid.set(4, 0, cell('x'));
        grid.set(0, 1, cell('y'));
        grid.set(0, 2, cell('z'));
        let cursor = grid.resize_reflow(5, 1, Cell::default(), (5, 0), true);
        assert_eq!(cursor, (4, 0, true));
        assert_eq!(grid.scrollback_len(), 2);
        assert_eq!(grid.get(0, 0).ch, 'z');

        // The alternate screen keeps no history, so departing rows vanish.
        let mut grid = Grid::new(5, 3);
        grid.set_scrollback_limit(0);
        grid.resize_reflow(5, 2, Cell::default(), (0, 2), false);
        assert_eq!(grid.scrollback_len(), 0);
        assert_eq!(grid.total_lines(), 2);
    }

    #[test]
    fn shrinking_height_gives_up_blank_rows_below_the_cursor_first() {
        // `seq 1 3` and a fresh prompt in a ten-row Pane split to four rows:
        // the blank rows below the prompt go, the output stays in view.
        let rows = |grid: &Grid| -> Vec<char> {
            (0..grid.total_lines())
                .map(|line| grid.line_cell(line, 0).ch)
                .collect()
        };
        let mut grid = Grid::new(5, 10);
        for (y, ch) in ['1', '2', '3', '$'].into_iter().enumerate() {
            grid.set(0, y as u16, cell(ch));
        }
        let cursor = grid.resize_reflow(5, 4, Cell::default(), (2, 3), false);
        assert_eq!(cursor, (2, 3, false));
        assert_eq!(grid.scrollback_len(), 0);
        assert_eq!(rows(&grid), vec!['1', '2', '3', '$']);
        // Shrinking past the cursor still sends the oldest rows to history.
        let cursor = grid.resize_reflow(5, 2, Cell::default(), (2, 3), false);
        assert_eq!(cursor, (2, 1, false));
        assert_eq!(grid.scrollback_len(), 2);
        assert_eq!(rows(&grid), vec!['1', '2', '3', '$']);
        // Growing back appends blank rows below the live screen.
        let cursor = grid.resize_reflow(5, 10, Cell::default(), (2, 1), false);
        assert_eq!(cursor, (2, 1, false));
        assert_eq!(grid.get(0, 0).ch, '3');
        assert_eq!(grid.get(0, 1).ch, '$');
        assert_eq!(grid.scrollback_len(), 2);

        // Content below the cursor is kept, and so is a blank row that a soft
        // wrap continues into: only the rows past them may go.
        let mut grid = Grid::new(5, 6);
        grid.set(0, 0, cell('$'));
        grid.set(0, 2, cell('f'));
        for x in 0..5 {
            grid.set(x, 3, cell('w'));
        }
        grid.set_row_wrapped(3, true);
        let cursor = grid.resize_reflow(5, 3, Cell::default(), (1, 0), false);
        assert_eq!(cursor, (1, 0, false));
        assert_eq!(grid.scrollback_len(), 2);
        assert_eq!(grid.get(0, 0).ch, 'f');
        assert!(grid.line_wrapped(grid.scrollback_len() + 1));

        // Styled blanks are content, as on the alternate screen of a TUI that
        // painted its background.
        let mut grid = Grid::new(5, 3);
        grid.set_scrollback_limit(0);
        let painted = Cell {
            bg: Color::Rgb(0, 0, 40),
            ..Cell::default()
        };
        grid.set(0, 2, painted);
        grid.resize_reflow(5, 2, Cell::default(), (0, 0), false);
        assert_eq!(grid.get(0, 1).bg, Color::Rgb(0, 0, 40));
    }

    #[test]
    fn grapheme_arena_compacts_unreferenced_overwrites() {
        let mut grid = Grid::new(2, 1);
        for idx in 0..5000u32 {
            let mark = char::from_u32(0x300 + idx % 0x300).unwrap();
            let text = format!("x{mark}{idx}");
            grid.set_grapheme(0, 0, &text, cell('x'), 1);
        }
        assert!(grid.clusters.len() < 2000, "arena did not compact");
        assert!(grid.cell_text_owned(grid.get(0, 0)).starts_with('x'));
    }

    #[test]
    fn ascii_reflow_width_matches_unicode_measurement() {
        let grid = Grid::new(1, 1);
        for ch in (0..=127).map(char::from) {
            let cell = Cell {
                ch,
                ..Cell::default()
            };
            assert_eq!(
                grid.glyph_width(cell),
                ch.to_string().width().clamp(1, 2) as u16
            );
        }
    }

    #[test]
    fn one_column_reflow_preserves_wide_text_for_later_growth() {
        let mut grid = Grid::new(2, 1);
        grid.set_grapheme(0, 0, "界", cell('界'), 2);
        grid.resize_reflow(1, 1, Cell::default(), (2, 0), true);
        assert_eq!(grid.cell_text_owned(grid.get(0, 0)), "界");
        assert_eq!(grid.get(0, 0).width, 1);
        let mut display = Vec::new();
        grid.write_cell_display_text(grid.get(0, 0), &mut display);
        assert_eq!(String::from_utf8(display).unwrap(), "�");
        grid.resize_reflow(2, 1, Cell::default(), (1, 0), false);
        assert_eq!(grid.cell_text_owned(grid.get(0, 0)), "界");
        assert_eq!(grid.get(0, 0).width, 2);
        assert!(grid.get(1, 0).is_continuation());
    }

    /// The reflow that shipped before the streaming rewrite, kept as the
    /// oracle for `streaming_reflow_matches_the_reference_on_random_grids`.
    /// It is the removed implementation verbatim, materializing every line as
    /// `StoredCell`s and rebuilding the grid, except for two marked
    /// corrections of behaviour the rewrite deliberately changed. Line ids and
    /// hyperlinks are not comparable: this path restarts ids and drops links.
    impl Grid {
        fn resize_reflow_reference(
            &mut self,
            width: u16,
            height: u16,
            blank: Cell,
            cursor: (u16, u16),
            cursor_pending: bool,
        ) -> (u16, u16, bool) {
            let (width, height) = (width.max(1), height.max(1));
            if width == self.width && height == self.height {
                return (cursor.0, cursor.1, cursor_pending);
            }
            if height > self.height && width == self.width {
                while self.lines.len() < height as usize {
                    let line_id = self.alloc_line_id();
                    self.lines.push(Line::blank(width, blank, line_id));
                }
                self.height = height;
                self.damage = vec![RowDamage::clean(); height as usize];
                self.mark_all_damaged();
                let cursor_x = if cursor_pending {
                    cursor.0.saturating_sub(1)
                } else {
                    cursor.0
                };
                return (
                    cursor_x.min(width - 1),
                    cursor.1.min(height - 1),
                    cursor_pending,
                );
            }
            let old_cursor_line = self.scrollback.len() + cursor.1 as usize;
            let old_screen_line = self.scrollback.len();
            let stored: Vec<StoredLine> = (0..self.total_lines())
                .map(|line| self.store_line(line))
                .collect();
            let blank_saved = StoredCell {
                text: " ".into(),
                fg: blank.fg,
                bg: blank.bg,
                attrs: blank.attrs,
                underline_color: self.underline_color(blank.underline_color),
                width: 1,
                continuation: false,
            };
            // Correction 3: the shipped code seeded every rewrapped row with
            // the current erase colour, restyling each trailing empty cell of
            // history and screen alike on every resize. Rows now keep their
            // cells; only whole padding rows take the erase colour.
            let default_saved = StoredCell {
                text: " ".into(),
                fg: Color::Default,
                bg: Color::Default,
                attrs: Attrs::NONE,
                underline_color: Color::Default,
                width: 1,
                continuation: false,
            };

            let mut logical: Vec<Vec<StoredCell>> = Vec::new();
            let mut current = Vec::new();
            let mut current_width = 0usize;
            let mut cursor_logical = 0usize;
            let mut cursor_offset = 0usize;
            let mut screen_logical = 0usize;
            let mut screen_offset = 0usize;
            for (line_idx, line) in stored.iter().enumerate() {
                if line_idx == old_cursor_line {
                    cursor_logical = logical.len();
                    cursor_offset = current_width + cursor.0 as usize;
                }
                if line_idx == old_screen_line {
                    screen_logical = logical.len();
                    screen_offset = current_width;
                }
                let mut leads: Vec<StoredCell> = line
                    .cells
                    .iter()
                    .filter(|cell| !cell.continuation)
                    .cloned()
                    .collect();
                if !line.wrapped {
                    while leads.last().is_some_and(stored_cell_is_default_blank) {
                        leads.pop();
                    }
                }
                current_width += leads
                    .iter()
                    .map(|cell| cell.width.max(1) as usize)
                    .sum::<usize>();
                current.extend(leads);
                if !line.wrapped {
                    logical.push(std::mem::take(&mut current));
                    current_width = 0;
                }
            }
            if !current.is_empty() {
                logical.push(current);
            }
            if logical.is_empty() {
                logical.push(Vec::new());
            }

            let mut physical = Vec::new();
            let mut logical_starts = Vec::with_capacity(logical.len());
            let mut logical_counts = Vec::with_capacity(logical.len());
            for glyphs in &logical {
                logical_starts.push(physical.len());
                let before = physical.len();
                let mut row = stored_blank_line(width, &default_saved);
                let mut x = 0u16;
                for glyph in glyphs {
                    let natural_width = glyph.text.as_str().width().clamp(1, 2) as u16;
                    let glyph_width = natural_width.min(width);
                    if x > 0 && x + glyph_width > width {
                        row.wrapped = true;
                        physical.push(row);
                        row = stored_blank_line(width, &default_saved);
                        x = 0;
                    }
                    row.cells[x as usize] = glyph.clone();
                    row.cells[x as usize].width = glyph_width as u8;
                    row.cells[x as usize].continuation = false;
                    if glyph_width == 2 {
                        row.cells[x as usize + 1] = StoredCell {
                            text: String::new(),
                            fg: glyph.fg,
                            bg: glyph.bg,
                            attrs: glyph.attrs,
                            underline_color: glyph.underline_color,
                            width: 0,
                            continuation: true,
                        };
                    }
                    x += glyph_width;
                }
                physical.push(row);
                logical_counts.push(physical.len() - before);
            }

            let cursor_logical = cursor_logical.min(logical_starts.len() - 1);
            let logical_count = logical_counts[cursor_logical].max(1);
            // Correction 1: the shipped code clamped the row to the logical line
            // before stepping back for a pending wrap, so a cursor pending at the
            // very end of its line landed one row too high.
            let mut cursor_row_in_logical = cursor_offset / width as usize;
            let mut cursor_x = (cursor_offset % width as usize) as u16;
            let mut mapped_pending = false;
            if cursor_pending && cursor_x == 0 && cursor_offset != 0 {
                cursor_row_in_logical -= 1;
                cursor_x = width - 1;
                mapped_pending = true;
            }
            let cursor_row_in_logical = cursor_row_in_logical.min(logical_count - 1);
            let mut cursor_global = logical_starts[cursor_logical] + cursor_row_in_logical;

            let screen_logical = screen_logical.min(logical_starts.len() - 1);
            let reflowed_screen_start = logical_starts[screen_logical]
                + (screen_offset / width as usize).min(logical_counts[screen_logical] - 1);
            let screen_start = if height != self.height {
                // Preserve the former viewport top across growth. If narrower
                // reflow puts the cursor below the enlarged viewport, advance only
                // far enough to keep the cursor visible.
                let cursor_start = cursor_global
                    .saturating_add(1)
                    .saturating_sub(height as usize);
                let mut start = reflowed_screen_start.max(cursor_start);
                // Correction 2: the shipped code kept every reflowed row of the
                // old viewport as a visible line even when there were more than
                // `height` of them, leaving rows nothing could ever paint.
                if physical.len() > start + height as usize {
                    let content_end = physical
                        .iter()
                        .rposition(|row| {
                            row.wrapped || !row.cells.iter().all(stored_cell_is_default_blank)
                        })
                        .map_or(0, |index| index + 1);
                    let needed_end = content_end.max(cursor_global + 1);
                    start = start.max(needed_end.saturating_sub(height as usize));
                    physical.truncate(start + height as usize);
                }
                while physical.len() < start + height as usize {
                    physical.push(stored_blank_line(width, &blank_saved));
                }
                start
            } else {
                while physical.len() < height as usize {
                    physical.insert(0, stored_blank_line(width, &blank_saved));
                    cursor_global += 1;
                }
                physical.len().saturating_sub(height as usize)
            };
            let history_start = screen_start.saturating_sub(self.scrollback_limit);
            cursor_global = cursor_global.saturating_sub(history_start);
            let retained: Vec<StoredLine> = physical.into_iter().skip(history_start).collect();
            let retained_screen_start = screen_start - history_start;

            let mut replacement = Grid::new(width, height);
            replacement.set_scrollback_limit(self.scrollback_limit);
            replacement.scrollback.clear();
            replacement.lines.clear();
            for (idx, stored) in retained.iter().enumerate() {
                replacement.append_stored_line(stored, usize::from(width));
                if idx >= retained_screen_start {
                    let line = replacement.scrollback.pop_back().unwrap();
                    replacement.lines.push(line);
                }
            }
            while replacement.lines.len() < height as usize {
                let line_id = replacement.alloc_line_id();
                replacement
                    .lines
                    .insert(0, Line::blank(width, blank, line_id));
            }
            replacement.damage = vec![RowDamage::clean(); height as usize];
            replacement.mark_all_damaged();
            let cursor_y = cursor_global
                .saturating_sub(retained_screen_start)
                .min(height as usize - 1) as u16;
            *self = replacement;
            (cursor_x.min(width - 1), cursor_y, mapped_pending)
        }
    }

    fn stored_blank_line(width: u16, blank: &StoredCell) -> StoredLine {
        StoredLine {
            cells: vec![blank.clone(); width as usize],
            wrapped: false,
        }
    }

    /// xorshift64*, so a failing case is reproducible from its seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
    }

    fn random_style(rng: &mut Rng) -> Cell {
        let mut cell = Cell::default();
        match rng.below(6) {
            0 => cell.fg = Color::Idx(rng.below(256) as u8),
            1 => cell.bg = Color::Rgb(rng.below(256) as u8, 0, 7),
            2 => cell.attrs = Attrs::BOLD,
            3 => cell.attrs = Attrs::ITALIC,
            _ => {}
        }
        cell
    }

    /// Fill row `y` with random glyphs: ASCII, spaces, wide CJK, combining
    /// sequences, underline colours, and short lines. Returns whether the row
    /// was filled to its last column. Glyphs go through `set_grapheme`, as
    /// the emulator's own writes do, so overwriting half of a wide glyph
    /// clears its other half instead of leaving an orphan continuation.
    fn random_row(grid: &mut Grid, rng: &mut Rng, y: u16) -> bool {
        let width = grid.width();
        let mut x = 0u16;
        while x < width {
            let style = random_style(rng);
            match rng.below(12) {
                0..=5 => {
                    let ch = (b'a' + rng.below(26) as u8) as char;
                    grid.set_grapheme(x, y, ch.encode_utf8(&mut [0; 4]), style, 1);
                    x += 1;
                }
                6 => x += 1,
                7 if x + 1 < width => {
                    grid.set_grapheme(x, y, "界", style, 2);
                    x += 2;
                }
                8 => {
                    grid.set_grapheme(x, y, "e\u{301}", style, 1);
                    x += 1;
                }
                9 => {
                    let handle = grid.intern_underline_color(Color::Idx(rng.below(16) as u8));
                    let styled = Cell {
                        underline_color: handle,
                        ..style
                    };
                    grid.set_grapheme(x, y, "u", styled, 1);
                    x += 1;
                }
                10 => return false,
                _ => x += 1,
            }
        }
        true
    }

    fn random_grid(rng: &mut Rng) -> (Grid, Cell, (u16, u16), bool) {
        let width = 1 + rng.below(20) as u16;
        let height = 1 + rng.below(6) as u16;
        let mut grid = Grid::new(width, height);
        grid.set_scrollback_limit([0usize, 2, 5, 10_000][rng.below(4) as usize]);
        let blank = if rng.chance(25) {
            Cell {
                bg: Color::Rgb(0, 0, 40),
                ..Cell::default()
            }
        } else {
            Cell::default()
        };
        for _ in 0..rng.below(12) {
            let full = random_row(&mut grid, rng, height - 1);
            if full && rng.chance(50) {
                grid.set_row_wrapped(height - 1, true);
            }
            grid.scroll_up(blank);
        }
        for y in 0..height {
            let full = random_row(&mut grid, rng, y);
            // The emulator only marks a row wrapped once the cursor has moved
            // to the row below it, so the last row is never wrapped.
            if full && y + 1 < height && rng.chance(50) {
                grid.set_row_wrapped(y, true);
            }
        }
        let pending = rng.chance(20);
        let cy = rng.below(height as u64) as u16;
        let cx = if pending {
            width
        } else {
            rng.below(width as u64) as u16
        };
        (grid, blank, (cx, cy), pending)
    }

    type CellView = (String, u8, bool, Color, Color, Attrs, Color);

    /// Everything a reader can observe about a line: wrap flag plus each
    /// cell's text, width, continuation, colours, attributes, and underline
    /// colour resolved through the grid's own arena.
    fn visible(grid: &Grid) -> Vec<(bool, Vec<CellView>)> {
        (0..grid.total_lines())
            .map(|line| {
                let cells = (0..grid.width())
                    .map(|x| {
                        let cell = grid.line_cell(line, x);
                        (
                            grid.cell_text_owned(cell),
                            cell.width,
                            cell.is_continuation(),
                            cell.fg,
                            cell.bg,
                            cell.attrs,
                            grid.underline_color(cell.underline_color),
                        )
                    })
                    .collect();
                (grid.line_wrapped(line), cells)
            })
            .collect()
    }

    #[test]
    fn streaming_reflow_matches_the_reference_on_random_grids() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for case in 0..3000 {
            let seed = rng.next();
            let mut case_rng = Rng(seed);
            let (mut grid, blank, mut cursor, mut pending) = random_grid(&mut case_rng);
            let mut reference = grid.clone();
            for step in 0..1 + case_rng.below(3) {
                // Height-only changes take the fast paths, which keep rows
                // verbatim; the old rewrap is not idempotent there (it drops a
                // soft-wrapped line's trailing blank row), so those are
                // specified by `height_only_resizes_keep_every_row_verbatim`.
                let width = loop {
                    let width = 1 + case_rng.below(24) as u16;
                    if width != grid.width() {
                        break width;
                    }
                };
                let height = 1 + case_rng.below(8) as u16;
                let expected =
                    reference.resize_reflow_reference(width, height, blank, cursor, pending);
                let actual = grid.resize_reflow(width, height, blank, cursor, pending);
                let context = format!(
                    "case {case} seed {seed:#x} step {step}: resize to {width}x{height}, cursor {cursor:?} pending {pending}"
                );
                assert_eq!(actual, expected, "cursor differs: {context}");
                assert_eq!(grid.width(), reference.width(), "{context}");
                assert_eq!(grid.height(), reference.height(), "{context}");
                assert_eq!(
                    grid.scrollback_len(),
                    reference.scrollback_len(),
                    "history differs: {context}"
                );
                let (actual_lines, expected_lines) = (visible(&grid), visible(&reference));
                if actual_lines != expected_lines {
                    let first = actual_lines
                        .iter()
                        .zip(&expected_lines)
                        .position(|(a, e)| a != e)
                        .unwrap_or(actual_lines.len().min(expected_lines.len()));
                    panic!(
                        "content differs at line {first} of {} vs {}: {context}\n  new: {:?}\n  ref: {:?}",
                        actual_lines.len(),
                        expected_lines.len(),
                        actual_lines.get(first),
                        expected_lines.get(first)
                    );
                }
                assert_eq!(grid.lines.len(), height as usize, "{context}");
                assert!(
                    grid.lines
                        .iter()
                        .all(|line| line.cells.len() == width as usize),
                    "a visible row is not full width: {context}"
                );
                assert!(
                    grid.retained_cell_count() <= reference.retained_cell_count(),
                    "{context}"
                );
                cursor = (actual.0 + u16::from(actual.2), actual.1);
                pending = actual.2;
            }
        }
    }

    #[test]
    fn height_only_resizes_keep_every_row_verbatim() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        for case in 0..2000 {
            let seed = rng.next();
            let mut case_rng = Rng(seed);
            let (mut grid, blank, cursor, pending) = random_grid(&mut case_rng);
            let width = grid.width();
            let old_height = grid.height();
            if case_rng.chance(50) {
                // A shell that has only used the top of its Pane.
                for y in cursor.1 + 1..old_height {
                    grid.erase_cells(y, 0, width, Cell::default());
                    if case_rng.chance(80) {
                        grid.set_row_wrapped(y, false);
                    }
                }
            }
            let before = visible(&grid);
            let height = 1 + case_rng.below(8) as u16;
            if height == old_height {
                // Same size: the terminal never calls into the grid.
                continue;
            }
            let blank_row = |y: usize| {
                !grid.lines[y].wrapped
                    && !grid.lines[y - 1].wrapped
                    && grid.lines[y].cells.iter().all(|c| *c == Cell::default())
            };
            let blank_tail = (cursor.1 as usize + 1..old_height as usize)
                .rev()
                .take_while(|&y| blank_row(y))
                .count()
                .min(old_height.saturating_sub(height) as usize);
            let old_history = before.len() - old_height as usize;
            let mapped = grid.resize_reflow(width, height, blank, cursor, pending);
            let after = visible(&grid);
            let context =
                format!("case {case} seed {seed:#x}: {width}x{old_height} to {width}x{height}");
            if height < old_height {
                // Blank rows below the cursor go first, bottom up; the rest
                // leave the top of the viewport into history, where only the
                // history cap can drop any of them, and only the oldest.
                let removed = (old_height - height) as usize - blank_tail;
                assert_eq!(
                    grid.scrollback_len(),
                    (old_history + removed).min(grid.scrollback_limit),
                    "{context}"
                );
                let kept = grid.scrollback_len() + height as usize;
                assert_eq!(after.len(), kept, "{context}");
                let end = before.len() - blank_tail;
                assert_eq!(
                    after[..],
                    before[end - kept..end],
                    "rows changed: {context}"
                );
                let cursor_x = if pending { cursor.0 - 1 } else { cursor.0 };
                assert_eq!(
                    mapped,
                    (
                        cursor_x,
                        (cursor.1 as usize).saturating_sub(removed) as u16,
                        pending
                    ),
                    "{context}"
                );
            } else {
                // Growth appends blank rows below the live screen.
                assert_eq!(
                    after.len(),
                    before.len() + (height - old_height) as usize,
                    "{context}"
                );
                assert_eq!(after[..before.len()], before[..], "rows changed: {context}");
                let cursor_x = if pending { cursor.0 - 1 } else { cursor.0 };
                assert_eq!(mapped, (cursor_x, cursor.1, pending), "{context}");
            }
            assert_eq!(grid.lines.len(), height as usize, "{context}");
        }
    }

    #[test]
    fn a_pending_cursor_at_the_end_of_its_line_stays_on_its_last_row() {
        let mut grid = Grid::new(6, 1);
        for (x, ch) in "abcdef".chars().enumerate() {
            grid.set(x as u16, 0, cell(ch));
        }
        let cursor = grid.resize_reflow(3, 3, Cell::default(), (6, 0), true);
        assert_eq!(cursor, (2, 1, true));
        let rows: Vec<String> = (0..grid.total_lines())
            .map(|line| (0..3).map(|x| grid.line_cell(line, x).ch).collect())
            .collect();
        assert_eq!(rows, vec!["abc", "def", "   "]);
        assert!(grid.line_wrapped(0));
        assert!(!grid.line_wrapped(1));
    }

    #[test]
    fn growing_while_narrowing_keeps_every_row_reachable() {
        let mut grid = Grid::new(8, 2);
        for y in 0..2 {
            for (x, ch) in "abcdefgh".chars().enumerate() {
                grid.set(x as u16, y, cell(ch));
            }
        }
        let cursor = grid.resize_reflow(4, 3, Cell::default(), (0, 1), false);
        assert_eq!(grid.lines.len(), 3);
        assert_eq!(grid.scrollback_len(), 1);
        let rows: Vec<String> = (0..grid.total_lines())
            .map(|line| (0..4).map(|x| grid.line_cell(line, x).ch).collect())
            .collect();
        assert_eq!(rows, vec!["abcd", "efgh", "abcd", "efgh"]);
        assert_eq!(cursor, (0, 1, false));
        assert_eq!(grid.get(0, 1).ch, 'a');
    }

    #[test]
    fn hyperlinks_and_grapheme_handles_survive_a_reflow() {
        let mut grid = Grid::new(6, 1);
        let link = grid.intern_hyperlink("https://example.test/a");
        grid.set(
            0,
            0,
            Cell {
                ch: 'l',
                hyperlink: link,
                ..Cell::default()
            },
        );
        grid.set_grapheme(1, 0, "e\u{301}", cell('e'), 1);
        grid.set_grapheme(2, 0, "界", cell('界'), 2);
        grid.resize_reflow(2, 3, Cell::default(), (4, 0), false);
        assert_eq!(
            grid.hyperlink(grid.get(0, 0).hyperlink),
            Some("https://example.test/a")
        );
        assert_eq!(grid.cell_text_owned(grid.get(1, 0)), "e\u{301}");
        assert_eq!(grid.cell_text_owned(grid.get(0, 1)), "界");
        assert!(grid.get(1, 1).is_continuation());
        assert!(grid.line_wrapped(0));
    }

    #[test]
    fn reflow_retains_only_content_for_hard_newline_history() {
        let mut grid = Grid::new(80, 3);
        for _ in 0..1000 {
            grid.set(0, 0, cell('h'));
            grid.set(1, 0, cell('i'));
            grid.scroll_up(Cell::default());
        }
        grid.resize_reflow(60, 3, Cell::default(), (0, 0), false);
        assert_eq!(grid.scrollback_len(), 1000);
        assert!(
            grid.retained_cell_count() <= 1000 * 2 + 3 * 60,
            "history was padded to full width: {} cells",
            grid.retained_cell_count()
        );
        assert_eq!(grid.line_cell(0, 1).ch, 'i');
        assert_eq!(grid.line_cell(0, 2), Cell::default());
    }
}
