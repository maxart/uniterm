//! Floating overlay windows (client-side compositing over the pane frame).
//!
//! A centered popup box with a title, a border, padded interior, and an ASCII
//! drop-shadow (offset one cell down-right), zellij/tmux-popup style. It is
//! drawn purely on the client on top of whatever the server sent, so pane
//! content on the server is untouched. This is the reusable substrate for New
//! Task (AG4), the Observatory (AG6), and task management (AG7).

use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

/// A rectangle in 1-based terminal cell coordinates (as ANSI cursor moves use).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// A floating overlay: a title, content lines, and an optional action-bar
/// footer (keycap + caption pairs) drawn below a separator - the shared modal
/// structure, so every surface reads the same.
#[derive(Clone, Debug, Default)]
pub struct Overlay {
    pub title: String,
    pub lines: Vec<String>,
    pub footer: Vec<(String, String)>,
    row_styles: Vec<OverlayRowStyle>,
    min_content_width: u16,
    focused_row: usize,
    wrap_footer: bool,
    /// Near-fullscreen ([`modal_rect`]) instead of content-sized. The big
    /// working surfaces (Observatory) use this; small inputs stay compact.
    full: bool,
}

/// Semantic styling for one plain-text overlay row. Keeping style metadata
/// separate from text preserves exact geometry and mouse hit-testing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OverlayRowStyle {
    #[default]
    Plain,
    ComposerBorder,
    ComposerInput,
    Section,
    /// Full-width, non-interactive divider inside a grouped action list.
    Separator,
    Action,
    Card,
    CardDetail,
    CardSelected,
    CardSelectedDetail,
    Error,
}

/// The shared near-fullscreen modal rectangle: most of the screen, but with a
/// clear gutter on every side (plus room for the drop shadow below-right) so
/// it still reads as a modal floating over the panes, not a screen takeover.
/// Never smaller than 48x10: the frame math (borders + separator + action
/// bar) subtracts up to 4 rows in `u16`, so a shrunken rect must stay above
/// that, and on a terminal tinier than the minimum the box overhangs - which
/// terminals clip harmlessly - rather than underflowing.
pub fn modal_rect(cols: u16, rows: u16) -> Rect {
    let w = cols.saturating_sub(10).max(48);
    let h = rows.saturating_sub(5).max(10);
    let x = (cols.saturating_sub(w) / 2).max(1) + 1;
    let y = (rows.saturating_sub(h) / 2).max(1) + 1;
    Rect { x, y, w, h }
}

static UI_THEME: std::sync::RwLock<uniterm_core::Theme> =
    std::sync::RwLock::new(uniterm_core::Theme::dark());

/// Update the semantic palette shared by every client-side surface. Client UI
/// is low frequency, so this lock is intentionally outside the pane hot path.
pub fn set_ui_theme(theme: uniterm_core::Theme) {
    if let Ok(mut current) = UI_THEME.write() {
        *current = theme;
    }
}

pub(crate) fn ui_theme() -> uniterm_core::Theme {
    UI_THEME
        .read()
        .map(|theme| *theme)
        .unwrap_or_else(|_| uniterm_core::Theme::dark())
}

pub(crate) fn shadow_style() -> String {
    format!("\x1b[{}m", ui_theme().background.sgr_bg())
}

/// Hides the terminal cursor while a client surface is up.
pub(crate) const HIDE_CURSOR: &[u8] = b"\x1b[?25l";

/// Start the bytes of a floating surface: hide the terminal cursor, then
/// paint the drop shadow, a filled rectangle offset one cell down-right that
/// the box drawn next covers on all but its offset edge.
///
/// Surfaces draw their own input cursors, and the server stops streaming to a
/// client while one is open, so a visible terminal cursor would otherwise sit
/// on the cell after the last one painted. Hiding it in the same write as
/// every paint also covers a server frame composited underneath that showed
/// the pane cursor again. Closing a surface requests a full server frame,
/// which restores the focused pane's cursor position and visibility.
pub(crate) fn begin_floating_surface(r: Rect, cols: u16, rows: u16) -> Vec<u8> {
    let mut o = HIDE_CURSOR.to_vec();
    let sh = shadow_style();
    let width = r.w.min(cols.saturating_sub(r.x));
    for row in 0..r.h.min(rows.saturating_sub(r.y)) {
        let (sy, sx) = (r.y + 1 + row, r.x.saturating_add(1));
        o.extend_from_slice(format!("\x1b[{sy};{sx}H{sh}").as_bytes());
        o.extend(std::iter::repeat_n(b' ', usize::from(width)));
    }
    o
}

pub(crate) fn panel_style() -> String {
    let theme = ui_theme();
    format!(
        "\x1b[0;{};{}m",
        theme.foreground.sgr_fg(),
        theme.surface.sgr_bg()
    )
}

pub(crate) fn panel_style_no_reset() -> String {
    let theme = ui_theme();
    format!(
        "\x1b[{};{}m",
        theme.foreground.sgr_fg(),
        theme.surface.sgr_bg()
    )
}

/// Row styles paint on the modal's own surface. List rows used to sit on a
/// darker blended strip inset from the frame, which read as a second box
/// inside the modal; selection is the only row that changes background.
pub(crate) fn overlay_row_style(style: OverlayRowStyle) -> String {
    let theme = ui_theme();
    match style {
        OverlayRowStyle::Plain => panel_style_no_reset(),
        OverlayRowStyle::ComposerBorder => format!(
            "\x1b[0;1;{};{}m",
            theme.accent.sgr_fg(),
            theme.background.sgr_bg()
        ),
        OverlayRowStyle::ComposerInput => format!(
            "\x1b[0;1;{};{}m",
            theme.foreground.sgr_fg(),
            theme.background.sgr_bg()
        ),
        OverlayRowStyle::Separator => format!(
            "\x1b[0;{};{}m",
            theme.divider.sgr_fg(),
            theme.surface.sgr_bg()
        ),
        OverlayRowStyle::Section => format!(
            "\x1b[0;1;{};{}m",
            theme.muted.sgr_fg(),
            theme.surface.sgr_bg()
        ),
        OverlayRowStyle::Action => format!(
            "\x1b[0;1;{};{}m",
            theme.status_active_fg.sgr_fg(),
            theme.accent_muted.sgr_bg()
        ),
        OverlayRowStyle::Card => format!(
            "\x1b[0;{};{}m",
            theme.foreground.sgr_fg(),
            theme.surface.sgr_bg()
        ),
        OverlayRowStyle::CardDetail => format!(
            "\x1b[0;{};{}m",
            theme.muted.sgr_fg(),
            theme.surface.sgr_bg()
        ),
        OverlayRowStyle::CardSelected => format!(
            "\x1b[0;1;{};{}m",
            theme.status_active_fg.sgr_fg(),
            theme.selection_bg.sgr_bg()
        ),
        // Selected detail drops the bold, not the contrast: terminals blend
        // faint text toward the accent until it is unreadable.
        OverlayRowStyle::CardSelectedDetail => format!(
            "\x1b[0;{};{}m",
            theme.status_active_fg.sgr_fg(),
            theme.selection_bg.sgr_bg()
        ),
        OverlayRowStyle::Error => format!(
            "\x1b[0;1;{};{}m",
            theme.error.sgr_fg(),
            theme.background.sgr_bg()
        ),
    }
}

/// Build a three-row search composer with an active border and a right-aligned
/// result count. `shown_query` must already be padded to `query_width` cells.
pub(crate) fn search_composer(
    label: &str,
    shown_query: &str,
    query_width: usize,
    visible: usize,
    total: usize,
) -> [String; 3] {
    let heading = format!("─ {label} ");
    let result = format!(" {visible}/{total} ");
    let inside = (query_width + 4)
        .max(heading.chars().count())
        .max(result.chars().count());
    let top = format!(
        "  \u{256D}{heading}{}\u{256E}",
        "─".repeat(inside.saturating_sub(heading.chars().count()))
    );
    let input = format!(" \u{203A} {shown_query}");
    let middle = format!(
        "  \u{2502}{input}{}\u{2502}",
        " ".repeat(inside.saturating_sub(input.chars().count()))
    );
    let bottom = format!(
        "  \u{2570}{}{}\u{256F}",
        "─".repeat(inside.saturating_sub(result.chars().count())),
        result
    );
    [top, middle, bottom]
}

/// The styled text of an action bar (`  key caption   key caption ...`),
/// padded to `width` visible cells. Layout mirrors [`footer_spans`].
pub(crate) fn footer_text(pairs: &[(&str, &str)], width: usize) -> String {
    let palette = ui_theme();
    let panel = panel_style_no_reset();
    let mut text = String::from("  ");
    let mut used = 2;
    for (key, caption) in pairs {
        text.push_str(&format!(
            "\x1b[1;{}m{key}\x1b[22;{}m {caption}{panel}   ",
            palette.accent.sgr_fg(),
            palette.muted.sgr_fg(),
        ));
        used += key.width() + caption.width() + 4;
    }
    text.push_str(&" ".repeat(width.saturating_sub(used)));
    fit_styled(&text, width)
}

/// The clickable interior-column span of each action-bar pair, mirroring
/// [`footer_text`]'s layout (2 leading cells, `key caption`, 3-cell gaps).
pub(crate) fn footer_spans(pairs: &[(&str, &str)]) -> Vec<(std::ops::Range<usize>, usize)> {
    let mut spans = Vec::new();
    let mut col = 2;
    for (i, (key, caption)) in pairs.iter().enumerate() {
        let len = key.width() + 1 + caption.width();
        spans.push((col..col + len, i));
        col += len + 3;
    }
    spans
}

/// The visible width an action bar needs (before padding).
pub(crate) fn footer_width(pairs: &[(&str, &str)]) -> usize {
    footer_spans(pairs).last().map(|(r, _)| r.end).unwrap_or(0)
}

/// Small touch layouts give their body two extra rows while retaining the shadow gutter.
pub(crate) fn wrapped_modal_height(rows: u16) -> u16 {
    rows.saturating_sub(if rows < 15 { 2 } else { 4 })
}

/// Partition a command footer at action boundaries so touch controls stay reachable.
pub(crate) fn wrapped_footer_rows(
    pairs: &[(&str, &str)],
    width: usize,
) -> Vec<std::ops::Range<usize>> {
    let mut rows = Vec::new();
    let mut first = 0;
    let mut used = 2;
    for (i, (key, caption)) in pairs.iter().enumerate() {
        let cells = key.width() + 1 + caption.width();
        if i > first && used + cells > width {
            rows.push(first..i);
            first = i;
            used = 2;
        }
        used += cells + 3;
    }
    if first < pairs.len() {
        rows.push(first..pairs.len());
    }
    rows
}

// ---------------------------------------------------------------------------
// The shared list+detail modal (task manager, Manage Agents): one definition
// of the frame, the scrolling list column, and the hit-testing, so the two
// surfaces cannot drift apart.
// ---------------------------------------------------------------------------

/// List rows visible inside a `modal_rect` of height `h` (interior minus the
/// separator and action-bar rows).
pub(crate) fn modal_visible_rows(h: u16) -> usize {
    h.saturating_sub(4) as usize
}

/// Move a list selection up/down and keep it scrolled into view.
pub(crate) fn nav_list(
    sel: &mut usize,
    scroll: &mut usize,
    down: bool,
    len: usize,
    visible: usize,
) {
    if len == 0 {
        return;
    }
    *sel = if down {
        (*sel + 1).min(len - 1)
    } else {
        sel.saturating_sub(1)
    };
    if *sel < *scroll {
        *scroll = *sel;
    }
    if *sel >= *scroll + visible {
        *scroll = *sel + 1 - visible;
    }
}

/// Where a click at 1-based `(cx, cy)` lands inside a list modal.
pub(crate) enum ModalHit {
    Outside,
    /// The action bar; the payload is the interior column (for [`footer_spans`]).
    Bar(usize),
    /// A visible list slot (scroll not yet applied).
    ListRow(usize),
    None,
}

/// Shared hit-testing for the list modal's frame, mirroring
/// [`render_list_modal`]'s layout exactly.
pub(crate) fn modal_hit(r: Rect, list_w: u16, cx: u16, cy: u16) -> ModalHit {
    if cx < r.x || cx >= r.x + r.w || cy < r.y || cy >= r.y + r.h {
        return ModalHit::Outside;
    }
    if cy == r.y + r.h - 2 {
        return ModalHit::Bar(cx.saturating_sub(r.x + 1) as usize);
    }
    // List rows: interior starts one row below the top border.
    if cx < r.x + list_w && cy > r.y && cy < r.y + r.h - 3 {
        return ModalHit::ListRow((cy - r.y - 1) as usize);
    }
    ModalHit::None
}

/// Terminal-bound user text cannot carry control sequences into chrome.
pub(crate) fn plain_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Greedy word wrap (words longer than `width` are hard-split).
pub(crate) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in plain_text(text).split_whitespace() {
        if !current.is_empty() {
            if current.width() + 1 + word.width() > width {
                lines.push(std::mem::take(&mut current));
            } else {
                current.push(' ');
            }
        }
        for g in word.graphemes(true) {
            if current.width() + g.width() > width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            if g.width() <= width {
                current.push_str(g);
            }
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Clip user text at grapheme boundaries and measure terminal cells.
pub(crate) fn clip_text(text: &str, width: usize) -> String {
    let text = plain_text(text);
    let mut used = 0;
    text.graphemes(true)
        .take_while(|g| {
            used += g.width();
            used <= width
        })
        .collect()
}

/// Signal clipped card labels while keeping complete graphemes.
pub(crate) fn elide(label: &str, available: usize) -> String {
    let clean = crate::overlay::plain_text(label);
    if clean.width() <= available {
        clean
    } else if available == 0 {
        String::new()
    } else {
        format!("{}…", clip_text(&clean, available - 1))
    }
}

/// Clip trusted styled output while retaining SGR, then fill the exact width.
fn fit_styled(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut remaining = text;
    let mut used = 0;
    while !remaining.is_empty() {
        if let Some(rest) = remaining.strip_prefix("\x1b[") {
            if let Some(end) = rest.find('m').filter(|end| {
                rest[..*end]
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == ';' || c == ':')
            }) {
                out.push_str(&remaining[..end + 3]);
                remaining = &remaining[end + 3..];
                continue;
            }
        }
        let Some(g) = remaining.graphemes(true).next() else {
            break;
        };
        let w = g.width();
        if used + w > width {
            break;
        }
        out.push_str(g);
        used += w;
        remaining = &remaining[g.len()..];
    }
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

/// One styled detail line: concatenated `(style, text)` parts plus the
/// visible width, tracked so the trailing pad is exact by construction -
/// hand-counted paddings previously came up short and let the pane bleed
/// through the modal.
pub(crate) fn styled_line(parts: &[(&str, &str)]) -> (String, usize) {
    let mut text = String::new();
    let mut vis = 0;
    for (style, s) in parts {
        text.push_str(style);
        let safe = plain_text(s);
        text.push_str(&safe);
        vis += safe.width();
    }
    (text, vis)
}

/// Pad every styled detail line to exactly `width` visible cells (clipping
/// nothing: builders keep content within width), prefix the panel colours,
/// and fill/truncate to `count` rows.
pub(crate) fn finish_lines(
    mut lines: Vec<(String, usize)>,
    panel: &str,
    width: usize,
    count: usize,
) -> Vec<String> {
    while lines.len() < count {
        lines.push((String::new(), 0));
    }
    lines.truncate(count);
    lines
        .into_iter()
        .map(|(text, _)| format!("{panel}{}", fit_styled(&text, width)))
        .collect()
}

/// Paint the shared two-column modal: drop shadow, bordered box with a title,
/// a fixed-width list column, a divider, the detail pane, a separator, and
/// the action bar.
///
/// `list_cell(slot)` returns the styled cell for visible list slot `slot`
/// (the caller applies its scroll offset), padded to EXACTLY `list_w` visible
/// cells - a short cell shifts the divider left and lets the pane underneath
/// bleed through. `detail` lines come padded from [`finish_lines`]; `bar`
/// comes padded from [`footer_text`].
pub(crate) fn render_list_modal(
    cols: u16,
    rows: u16,
    title: &str,
    list_w: usize,
    list_cell: impl Fn(usize) -> Option<String>,
    detail: &[String],
    bar: &str,
) -> Vec<u8> {
    render_list_modal_content(
        (cols, rows),
        modal_rect(cols, rows),
        (title, None),
        list_w,
        list_cell,
        detail,
        bar,
    )
}

/// Reserve a full-width tab strip above the list and detail content.
pub(crate) fn render_tabbed_list_modal(
    size: (u16, u16),
    title: &str,
    tabs: &str,
    list_w: usize,
    list_cell: impl Fn(usize) -> Option<String>,
    detail: &[String],
    bar: &str,
) -> Vec<u8> {
    render_list_modal_content(
        size,
        modal_rect(size.0, size.1),
        (title, Some(tabs)),
        list_w,
        list_cell,
        detail,
        bar,
    )
}

/// Paint at the same rectangle used by the caller for pointer and scroll geometry.
pub(crate) fn render_list_modal_content(
    size: (u16, u16),
    r: Rect,
    header: (&str, Option<&str>),
    list_w: usize,
    list_cell: impl Fn(usize) -> Option<String>,
    detail: &[String],
    bar: &str,
) -> Vec<u8> {
    let (title, tabs) = header;
    // Tabbed callers fit their title to the viewport; its padding must not
    // replace the horizontal border that continues after the title.
    let title = if tabs.is_some() {
        title.trim_end()
    } else {
        title
    };
    render_modal_frame(size, r, title, Some(list_w), &[bar], |o, panel, inner| {
        let header_rows = if tabs.is_some() { 2 } else { 0 };
        if let Some(tabs) = tabs {
            o.extend_from_slice(
                format!(
                    "\x1b[{};{}H{panel}\u{2502}{tabs}{panel}\u{2502}",
                    r.y + 1,
                    r.x
                )
                .as_bytes(),
            );
            let mut separator = String::from("\u{251C}");
            for column in 0..inner {
                separator.push(if column == list_w {
                    '\u{252C}'
                } else {
                    '\u{2500}'
                });
            }
            separator.push('\u{2524}');
            o.extend_from_slice(format!("\x1b[{};{}H{panel}{separator}", r.y + 2, r.x).as_bytes());
        }
        // Interior: list cell, divider, detail cell.
        for row in 0..modal_visible_rows(r.h).saturating_sub(header_rows) {
            let y = r.y + 1 + header_rows as u16 + row as u16;
            o.extend_from_slice(format!("\x1b[{};{}H{panel}\u{2502}", y, r.x).as_bytes());
            match list_cell(row) {
                Some(cell) => o.extend_from_slice(cell.as_bytes()),
                None => o.extend(std::iter::repeat_n(b' ', list_w)),
            }
            o.extend_from_slice("\u{2502}".as_bytes());
            let line = detail.get(row).map(String::as_str).unwrap_or_default();
            o.extend_from_slice(line.as_bytes());
            o.extend_from_slice(format!("{panel}\u{2502}").as_bytes());
        }
    })
}

/// A common floating frame for column lists and full-width boards. The caller
/// paints the body between the title and the wrapped command footer.
pub(crate) fn render_modal_frame(
    size: (u16, u16),
    r: Rect,
    title: &str,
    divider: Option<usize>,
    bars: &[&str],
    body: impl FnOnce(&mut Vec<u8>, &str, usize),
) -> Vec<u8> {
    let mut o = begin_floating_surface(r, size.0, size.1);
    let panel = panel_style();
    let inner = r.w.saturating_sub(2) as usize;
    // Top border with the title.
    let mut top = String::from("\u{250C}\u{2500}");
    let title = clip_text(title, inner.saturating_sub(1));
    top.push_str(&title);
    for _ in 0..inner.saturating_sub(1 + title.width()) {
        top.push('\u{2500}');
    }
    top.push('\u{2510}');
    o.extend_from_slice(panel.as_bytes());
    o.extend_from_slice(format!("\x1b[{};{}H{}", r.y, r.x, top).as_bytes());
    body(&mut o, &panel, inner);
    let bar_y = r.y + r.h - 1 - bars.len() as u16;
    // Separator row above the action bar.
    let mut sep = String::from("\u{251C}");
    for i in 0..inner {
        sep.push(if Some(i) == divider {
            '\u{2534}'
        } else {
            '\u{2500}'
        });
    }
    sep.push('\u{2524}');
    o.extend_from_slice(format!("\x1b[{};{}H{panel}{}", bar_y - 1, r.x, sep).as_bytes());
    for (offset, bar) in bars.iter().enumerate() {
        // Action bar.
        o.extend_from_slice(
            format!(
                "\x1b[{};{}H{panel}\u{2502}{bar}\u{2502}",
                bar_y + offset as u16,
                r.x
            )
            .as_bytes(),
        );
    }
    // Bottom border.
    let mut bot = String::from("\u{2514}");
    for _ in 0..inner {
        bot.push('\u{2500}');
    }
    bot.push('\u{2518}');
    o.extend_from_slice(format!("\x1b[{};{}H{panel}{}\x1b[0m", r.y + r.h - 1, r.x, bot).as_bytes());
    o
}

/// Parse render output into (row, col, visible-char-count) segments: a CUP
/// (`ESC[r;cH`) starts a segment; other escapes are skipped; every printable
/// char counts one cell. Shared by the modals' anti-bleed-through tests.
#[cfg(test)]
pub(crate) fn render_segments(bytes: &[u8]) -> Vec<(u16, u16, usize)> {
    let s = String::from_utf8_lossy(bytes);
    let mut out: Vec<(u16, u16, usize)> = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                let mut body = String::new();
                for c2 in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c2) {
                        if c2 == 'H' {
                            let mut it = body.split(';');
                            let row: u16 = it.next().unwrap_or("1").parse().unwrap_or(1);
                            let col: u16 = it.next().unwrap_or("1").parse().unwrap_or(1);
                            out.push((row, col, 0));
                        }
                        break;
                    }
                    body.push(c2);
                }
            }
            continue;
        }
        if let Some(last) = out.last_mut() {
            last.2 += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        }
    }
    out
}

impl Overlay {
    pub fn new(title: impl Into<String>, lines: Vec<String>) -> Self {
        Overlay {
            title: title.into(),
            lines,
            footer: Vec::new(),
            row_styles: Vec::new(),
            min_content_width: 0,
            focused_row: 0,
            wrap_footer: false,
            full: false,
        }
    }

    /// An overlay with the shared action-bar footer.
    pub fn with_footer(
        title: impl Into<String>,
        lines: Vec<String>,
        footer: &[(&str, &str)],
    ) -> Self {
        Overlay {
            title: title.into(),
            lines,
            footer: footer
                .iter()
                .map(|(k, c)| (k.to_string(), c.to_string()))
                .collect(),
            row_styles: Vec::new(),
            min_content_width: 0,
            focused_row: 0,
            wrap_footer: false,
            full: false,
        }
    }

    /// Apply semantic styles by content-row index. Missing entries remain
    /// plain, which keeps existing overlays source-compatible.
    pub(crate) fn with_row_styles(mut self, styles: Vec<OverlayRowStyle>) -> Self {
        self.row_styles = styles;
        self
    }

    /// Reserve a stable input width while the user types, within the terminal margins.
    pub(crate) fn with_min_content_width(mut self, width: u16) -> Self {
        self.min_content_width = width;
        self
    }

    /// Keep a selected or diagnostic row visible when footer actions reduce body height.
    pub(crate) fn with_focused_row(mut self, row: usize) -> Self {
        self.focused_row = row.min(self.lines.len().saturating_sub(1));
        self
    }

    fn first_body_row(&self, height: u16) -> usize {
        self.focused_row
            .saturating_sub(usize::from(height.saturating_sub(1)))
    }

    /// Wrap actions together with their key hints on narrower terminals.
    pub(crate) fn with_wrapped_footer(mut self) -> Self {
        self.wrap_footer = true;
        self
    }

    fn footer_ranges(&self, pairs: &[(&str, &str)], width: usize) -> Vec<std::ops::Range<usize>> {
        if self.wrap_footer {
            wrapped_footer_rows(pairs, width)
        } else {
            std::iter::once(0..pairs.len()).collect()
        }
    }

    fn footer_height(&self, inner: usize) -> u16 {
        if self.footer.is_empty() {
            0
        } else if self.wrap_footer {
            1 + wrapped_footer_rows(&self.footer_pairs(), inner).len() as u16
        } else {
            2
        }
    }

    #[cfg(test)]
    pub(crate) fn row_style_at(&self, row: usize) -> OverlayRowStyle {
        self.row_styles.get(row).copied().unwrap_or_default()
    }

    /// Make this overlay near-fullscreen (the shared large-modal geometry).
    pub fn fullscreen(mut self) -> Self {
        self.full = true;
        self
    }

    fn footer_pairs(&self) -> Vec<(&str, &str)> {
        self.footer
            .iter()
            .map(|(k, c)| (k.as_str(), c.as_str()))
            .collect()
    }

    /// The box rectangle, centered in a `cols` x `rows` screen, sized to fit its
    /// content but always leaving a 2-cell margin (so the shadow has room).
    /// Fullscreen overlays take the shared near-fullscreen rect instead.
    pub fn geometry(&self, cols: u16, rows: u16) -> Rect {
        if self.full {
            return modal_rect(cols, rows);
        }
        let content_w = self
            .lines
            .iter()
            .map(|l| l.width())
            .chain(std::iter::once(self.title.width() + 2))
            .chain(std::iter::once(footer_width(&self.footer_pairs())))
            .max()
            .unwrap_or(10)
            .max(10)
            .max(usize::from(self.min_content_width))
            .min(usize::from(u16::MAX)) as u16;
        // border (2) + padding (2)
        let w = content_w
            .saturating_add(4)
            .min(cols.saturating_sub(4))
            .max(6);
        // The footer adds a separator row + the bar row.
        let footer_rows = self.footer_height(usize::from(w.saturating_sub(2)));
        let available_h = if self.wrap_footer {
            wrapped_modal_height(rows)
        } else {
            rows.saturating_sub(4)
        };
        let h = (self.lines.len() as u16 + 2 + footer_rows)
            .min(available_h)
            .max(3);
        // Center, then shift up-left by half the shadow so the whole thing
        // (box + 1-cell shadow) stays visually centered. 1-based coordinates.
        let x = (cols.saturating_sub(w) / 2).max(1) + 1;
        let y = (rows.saturating_sub(h) / 2).max(1) + 1;
        Rect { x, y, w, h }
    }

    /// Whether the 1-based cell `(cx, cy)` is inside the overlay box.
    pub fn contains(&self, cols: u16, rows: u16, cx: u16, cy: u16) -> bool {
        let r = self.geometry(cols, rows);
        cx >= r.x && cx < r.x + r.w && cy >= r.y && cy < r.y + r.h
    }

    /// The 0-based content-line index under the 1-based cell `(cx, cy)`, or
    /// `None` if the cell is on the title/border or outside the box. Line `i`
    /// corresponds to `self.lines[i]` as drawn by [`Overlay::render`].
    pub fn row_at(&self, cols: u16, rows: u16, cx: u16, cy: u16) -> Option<usize> {
        let r = self.geometry(cols, rows);
        if cx < r.x || cx >= r.x + r.w {
            return None; // outside horizontally
        }
        if cy <= r.y || cy >= r.y + r.h - 1 {
            return None; // title row, bottom border, or outside vertically
        }
        let height =
            r.h.saturating_sub(2 + self.footer_height(usize::from(r.w - 2)));
        Some(self.first_body_row(height) + usize::from(cy - r.y - 1))
    }

    /// Resolve a painted body row, excluding side borders, the divider and the footer.
    pub(crate) fn content_row_at(&self, cols: u16, rows: u16, cx: u16, cy: u16) -> Option<usize> {
        let r = self.geometry(cols, rows);
        let footer_rows = self.footer_height(usize::from(r.w.saturating_sub(2)));
        if cx <= r.x
            || cx >= r.x + r.w - 1
            || cy <= r.y
            || cy >= r.y + r.h.saturating_sub(1 + footer_rows)
        {
            return None;
        }
        let row =
            self.first_body_row(r.h.saturating_sub(2 + footer_rows)) + usize::from(cy - r.y - 1);
        (row < self.lines.len()).then_some(row)
    }

    /// Resolve only visible action-bar cells against the same spans used to paint them.
    pub(crate) fn footer_key_at(&self, cols: u16, rows: u16, cx: u16, cy: u16) -> Option<&str> {
        let r = self.geometry(cols, rows);
        if self.footer.is_empty() || cx <= r.x || cx >= r.x + r.w - 1 {
            return None;
        }
        let pairs = self.footer_pairs();
        let ranges = self.footer_ranges(&pairs, usize::from(r.w - 2));
        let visible = ranges.len().min(usize::from(r.h.saturating_sub(3)));
        let first = r.y + r.h - 1 - visible as u16;
        let row = cy
            .checked_sub(first)
            .map(usize::from)
            .filter(|row| *row < visible)?;
        let range = &ranges[row];
        let col = usize::from(cx - r.x - 1);
        let (_, i) = footer_spans(&pairs[range.clone()])
            .into_iter()
            .find(|(span, _)| span.contains(&col))?;
        Some(&self.footer[range.start + i].0)
    }

    /// Render the overlay to escape bytes: the drop-shadow first, then the box
    /// with title, then the centered content. Coordinates are absolute, so the
    /// caller can append this after the pane frame to composite on top.
    pub fn render(&self, cols: u16, rows: u16) -> Vec<u8> {
        let r = self.geometry(cols, rows);
        let mut o = begin_floating_surface(r, cols, rows);

        // Box.
        // Reset every attribute before painting the frame. Detail rows use
        // dim text, and restoring only the panel colors would leave that
        // attribute active on the right border and the next row's left one.
        let panel = panel_style();
        let inner = r.w.saturating_sub(2) as usize;
        // Top border with an embedded title: "┌─ Title ─…─┐".
        let mut top = String::from("\u{250C}");
        let title = if self.title.is_empty() {
            String::new()
        } else {
            format!(" {} ", clip_text(&self.title, inner.saturating_sub(3)))
        };
        let tlen = title.width();
        top.push('\u{2500}');
        top.push_str(&title);
        for _ in 0..inner.saturating_sub(1 + tlen) {
            top.push('\u{2500}');
        }
        top.push('\u{2510}');
        o.extend_from_slice(format!("\x1b[{};{}H{panel}{top}", r.y, r.x).as_bytes());

        // Interior rows (minus the footer's separator + bar rows).
        let footer_rows = self.footer_height(inner);
        let visible = r.h.saturating_sub(2 + footer_rows);
        let start = self.first_body_row(visible);
        for i in 0..visible {
            let row_y = r.y + 1 + i;
            let index = start + usize::from(i);
            let text = plain_text(self.lines.get(index).map_or("", String::as_str));
            let mut used = 0;
            let mut clipped = String::new();
            for grapheme in text.graphemes(true) {
                let width = grapheme.width();
                if used + width > inner.saturating_sub(2) {
                    break;
                }
                clipped.push_str(grapheme);
                used += width;
            }
            for _ in 0..inner.saturating_sub(2).saturating_sub(used) {
                clipped.push(' ');
            }
            let row_style = self.row_styles.get(index).copied().unwrap_or_default();
            let styled = overlay_row_style(row_style);
            if row_style == OverlayRowStyle::Separator {
                o.extend_from_slice(
                    format!(
                        "\x1b[{};{}H{styled}├{}┤{panel}",
                        row_y,
                        r.x,
                        "─".repeat(inner)
                    )
                    .as_bytes(),
                );
                continue;
            }

            // The one-cell padding on each side takes the row's style too, so
            // a selected row is highlighted edge to edge instead of leaving a
            // panel-coloured gutter around it.
            o.extend_from_slice(
                format!(
                    "\x1b[{};{}H{panel}\u{2502}{styled} {clipped} {panel}\u{2502}",
                    row_y, r.x
                )
                .as_bytes(),
            );
        }

        // Optional action-bar footer: a separator row, then the keycap bar.
        if !self.footer.is_empty() {
            let mut sep = String::from("\u{251C}");
            for _ in 0..inner {
                sep.push('\u{2500}');
            }
            sep.push('\u{2524}');
            let pairs = self.footer_pairs();
            let ranges = self.footer_ranges(&pairs, inner);
            let visible = ranges.len().min(usize::from(r.h.saturating_sub(3)));
            let sep_y = r.y + r.h - 2 - visible as u16;
            o.extend_from_slice(format!("\x1b[{sep_y};{}H{panel}{sep}", r.x).as_bytes());
            for (index, range) in ranges.into_iter().take(visible).enumerate() {
                let y = sep_y + 1 + index as u16;
                o.extend_from_slice(
                    format!(
                        "\x1b[{y};{}H{panel}│{}{panel}│",
                        r.x,
                        footer_text(&pairs[range], inner)
                    )
                    .as_bytes(),
                );
            }
        }
        // Bottom border.
        let mut bot = String::from("\u{2514}");
        for _ in 0..inner {
            bot.push('\u{2500}');
        }
        bot.push('\u{2518}');
        o.extend_from_slice(format!("\x1b[{};{}H{panel}{bot}", r.y + r.h - 1, r.x).as_bytes());

        o.extend_from_slice(b"\x1b[0m");
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_and_single_line_footers_use_their_rendered_spans() {
        let actions = &[("Enter", "Save"), ("Esc", "Cancel"), ("Tab", "Next field")];
        let original = Overlay::with_footer("Form", vec!["body".into()], actions);
        for (cols, overlay) in [(60, original.clone()), (32, original.with_wrapped_footer())] {
            let rect = overlay.geometry(cols, 20);
            let output = String::from_utf8(overlay.render(cols, 20)).unwrap();
            let rows = wrapped_footer_rows(actions, usize::from(rect.w - 2));
            assert_eq!(rows.len(), if cols == 60 { 1 } else { 2 });
            for (i, range) in rows.into_iter().enumerate() {
                let y = rect.y + 3 + i as u16;
                for (span, index) in footer_spans(&actions[range.clone()]) {
                    let key = actions[range.start + index].0;
                    assert!(output.contains(key));
                    for col in [span.start, span.end - 1] {
                        let x = rect.x + 1 + col as u16;
                        assert_eq!(overlay.footer_key_at(cols, 20, x, y), Some(key));
                        assert_eq!(overlay.content_row_at(cols, 20, x, y), None);
                    }
                    assert_eq!(
                        overlay.footer_key_at(cols, 20, rect.x + 1 + span.end as u16, y),
                        None
                    );
                }
            }
            assert_eq!(
                overlay.content_row_at(cols, 20, rect.x + 1, rect.y + 1),
                Some(0)
            );
            assert_eq!(overlay.content_row_at(cols, 20, rect.x, rect.y + 1), None);
            assert_eq!(
                overlay.content_row_at(cols, 20, rect.x + 1, rect.y + 2),
                None
            );
        }
    }

    #[test]
    fn overlay_clips_wide_and_combining_query_text_by_cells() {
        let overlay = Overlay::new("Quick actions", vec!["界e\u{301}👩‍💻".repeat(20)]);
        let rendered = String::from_utf8(overlay.render(24, 12)).unwrap();
        let rect = overlay.geometry(24, 12);
        assert_eq!(rect.w, 20);
        let expected = format!(
            "│{} {}  {}│",
            overlay_row_style(OverlayRowStyle::Plain),
            "界e\u{301}👩‍💻".repeat(3),
            panel_style()
        );
        assert!(rendered.contains(&expected));
        assert_eq!("界e\u{301}👩‍💻".repeat(3).width(), 15);
    }

    #[test]
    fn dynamic_titles_are_control_free_and_clipped_by_display_cells() {
        let title = format!("\x1b]52;secret\x07 Overwatch {}", "界e\u{301}".repeat(40));
        let overlay = Overlay::new(title, vec!["one".into()]);
        let rendered = String::from_utf8(overlay.render(24, 12)).unwrap();
        assert!(!rendered.contains("\x1b]52;secret"));
        let rect = overlay.geometry(24, 12);
        assert!(rect.x + rect.w <= 24);
        let top = rendered
            .split("┌─")
            .nth(1)
            .unwrap()
            .split('┐')
            .next()
            .unwrap();
        assert_eq!(top.width(), usize::from(rect.w - 3));
    }

    #[test]
    fn box_is_centered_within_bounds() {
        let ov = Overlay::new("New Task", vec!["one".into(), "two".into()]);
        let r = ov.geometry(80, 24);
        // Fits with margin, and the box + shadow stay on-screen.
        assert!(r.x >= 1 && r.y >= 1);
        assert!(r.x + r.w <= 80);
        assert!(r.y + r.h <= 24);
        // Roughly centered.
        let cx = r.x + r.w / 2;
        assert!((cx as i32 - 40).abs() <= 3);
    }

    #[test]
    fn shadow_is_offset_and_present() {
        let ov = Overlay::new("T", vec!["hello".into()]);
        let bytes = ov.render(80, 24);
        let s = String::from_utf8_lossy(&bytes);
        // Shadow uses the shadow bg colour, box uses the panel bg + border char.
        assert!(s.contains(&shadow_style()));
        assert!(s.contains(&panel_style_no_reset()));
        assert!(s.contains('\u{250C}')); // top-left corner
        assert!(s.contains("T")); // title
    }

    #[test]
    fn every_floating_surface_hides_the_terminal_cursor_before_painting() {
        // Each paint root, in the form callers write or composite over a
        // server frame. List modals back Settings, the theme picker, Tasks,
        // Agents, and the Observatory; the palette is an Overlay.
        let list = |slot: usize| (slot == 0).then(|| "row".to_string());
        let mut palette = crate::menu::MenuState::open(0);
        palette.palette = Some(crate::palette::Palette::new(&[]));
        let surfaces = [
            (
                "overlay",
                Overlay::new("New Task", vec!["> ".into()]).render(213, 54),
            ),
            (
                "list modal",
                render_list_modal(213, 54, " Settings ", 30, list, &[], ""),
            ),
            (
                "tabbed list modal",
                render_tabbed_list_modal((213, 54), " Agents ", "tabs", 30, list, &[], ""),
            ),
            (
                "dropdown menu",
                crate::menu::render_menu(&crate::menu::MenuState::open(1), 213, 54, false, 1),
            ),
            (
                "quick actions",
                crate::menu::render_menu(&palette, 213, 54, false, 1),
            ),
            ("about", crate::about::AboutView::new().render(213, 54)),
        ];
        for (name, bytes) in surfaces {
            assert!(
                bytes.starts_with(HIDE_CURSOR),
                "{name} paints with a cursor"
            );
            assert!(
                !bytes.windows(6).any(|window| window == b"\x1b[?25h"),
                "{name} shows the cursor"
            );
        }
    }

    #[test]
    fn row_at_maps_interior_only() {
        let ov = Overlay::new("T", vec!["l0".into(), "l1".into(), "l2".into()]);
        let r = ov.geometry(80, 24);
        // Interior line 0 is at box row r.y + 1.
        assert_eq!(ov.row_at(80, 24, r.x + 2, r.y + 1), Some(0));
        assert_eq!(ov.row_at(80, 24, r.x + 2, r.y + 2), Some(1));
        // Title row and bottom border are not content lines.
        assert_eq!(ov.row_at(80, 24, r.x + 2, r.y), None);
        assert_eq!(ov.row_at(80, 24, r.x + 2, r.y + r.h - 1), None);
        // Outside the box horizontally -> None; and contains() agrees.
        assert_eq!(ov.row_at(80, 24, 1, r.y + 1), None);
        assert!(ov.contains(80, 24, r.x, r.y));
        assert!(!ov.contains(80, 24, 1, 1));
    }

    #[test]
    fn semantic_styles_do_not_change_composer_geometry() {
        let composer = search_composer("Search projects", "abc█      ", 10, 2, 7);
        assert_eq!(composer[0].chars().count(), composer[1].chars().count());
        assert_eq!(composer[1].chars().count(), composer[2].chars().count());

        let plain = Overlay::new("Search", composer.to_vec());
        let styled = Overlay::new("Search", composer.to_vec()).with_row_styles(vec![
            OverlayRowStyle::ComposerBorder,
            OverlayRowStyle::ComposerInput,
            OverlayRowStyle::ComposerBorder,
        ]);
        assert_eq!(plain.geometry(80, 24), styled.geometry(80, 24));
        let rendered = String::from_utf8_lossy(&styled.render(80, 24)).into_owned();
        assert!(rendered.contains(&overlay_row_style(OverlayRowStyle::ComposerBorder)));
        assert!(rendered.contains(&overlay_row_style(OverlayRowStyle::ComposerInput)));
    }

    #[test]
    fn styled_rows_reassert_panel_colors_at_both_vertical_borders() {
        let overlay = Overlay::with_footer(
            "Cards",
            vec!["detail".into(), "plain".into()],
            &[("esc", "close")],
        )
        .with_row_styles(vec![OverlayRowStyle::CardDetail, OverlayRowStyle::Card]);
        let rect = overlay.geometry(80, 24);
        let rendered = String::from_utf8_lossy(&overlay.render(80, 24)).into_owned();
        let panel = panel_style();
        assert!(panel.starts_with("\x1b[0;"));

        assert!(rendered.contains(&format!("\x1b[{};{}H{panel}\u{250C}", rect.y, rect.x)));
        for row in 0..2 {
            let prefix = format!("\x1b[{};{}H{panel}\u{2502}", rect.y + 1 + row, rect.x);
            assert!(rendered.contains(&prefix));
        }
        assert!(rendered.contains(&format!(
            "\x1b[{};{}H{panel}\u{251C}",
            rect.y + rect.h - 3,
            rect.x
        )));
        assert!(rendered.contains(&format!(
            "\x1b[{};{}H{panel}\u{2502}",
            rect.y + rect.h - 2,
            rect.x
        )));
        assert!(rendered.contains(&format!(
            "\x1b[{};{}H{panel}\u{2514}",
            rect.y + rect.h - 1,
            rect.x
        )));
        assert!(rendered.matches(&format!(" {panel}\u{2502}")).count() >= 2);
        assert!(rendered.contains(&format!("{panel}\u{2502}\x1b[")));
    }

    #[test]
    fn long_content_is_clipped_to_interior() {
        let ov = Overlay::new("t", vec!["x".repeat(500)]);
        let bytes = ov.render(40, 12);
        let r = ov.geometry(40, 12);
        // No interior line may exceed the inner width; the box fits the screen.
        assert!(r.x + r.w <= 40);
        assert!(!String::from_utf8_lossy(&bytes).is_empty());
    }
}
