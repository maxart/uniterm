//! Global files share the Providers frame. Index the filtered rows once per
//! edit and resolve pointer, keyboard and refresh selection by the same path.
use super::*;
use crate::overlay::elide;
use crate::text_input::{decode_key, edit_line, line_with_cursor, LineKey};
use unicode_width::UnicodeWidthStr;
use uniterm_proto::AgentConfigFile;

const BUTTONS: &[(&str, &str)] = &[
    ("↑↓", "select"),
    ("/", "find"),
    ("e", "editor"),
    ("r", "refresh"),
    ("PgUp/Dn", "preview"),
    ("Tab", "providers"),
    ("Esc", "close"),
];

fn owners(file: &AgentConfigFile) -> (&str, &str) {
    file.label
        .split_once(" · ")
        .unwrap_or((&file.label, "Global file"))
}

fn display(names: &str) -> String {
    names
        .split(" + ")
        .map(uniterm_core::agent::agent_name)
        .collect::<Vec<_>>()
        .join(" + ")
}

pub(super) fn list_width(r: Rect) -> u16 {
    (r.w / 3).clamp(24, 42)
}

// Preserve whitespace in paths, even across a hard wrap.
fn path_lines(path: &str, width: usize) -> Vec<String> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut lines = vec![];
    let mut line = String::new();
    let mut cells = 0;
    for glyph in path.graphemes(true) {
        if cells + glyph.width() > width {
            lines.push(std::mem::take(&mut line));
            cells = 0;
        }
        line.push_str(glyph);
        cells += glyph.width();
    }
    lines.push(line);
    lines
}

impl AgentsView {
    fn file(&self) -> Option<&AgentConfigFile> {
        self.file_matches
            .get(self.file_sel)
            .map(|i| &self.files[*i])
    }

    fn filter_files(&mut self) {
        let needle = self.query.to_lowercase();
        self.file_matches.clear();
        self.file_matches
            .extend(self.files.iter().enumerate().filter_map(|(index, file)| {
                (needle.is_empty()
                    || file.path.to_lowercase().contains(&needle)
                    || file.label.to_lowercase().contains(&needle)
                    || display(owners(file).0).to_lowercase().contains(&needle))
                .then_some(index)
            }));
        self.select_file(0);
    }

    fn select_file(&mut self, index: usize) {
        self.file_sel = index.min(self.file_matches.len().saturating_sub(1));
        self.preview_scroll = 0;
        self.file_error = None;
    }

    /// A refresh can reorder missing and present files. Retain the path.
    pub fn refresh_files(&mut self, files: Vec<AgentConfigFile>) {
        let keep = self.file().map(|f| f.path.clone());
        self.files = files;
        self.files_loaded = true;
        self.filter_files();
        if let Some(index) = keep.and_then(|path| {
            self.file_matches
                .iter()
                .position(|&i| self.files[i].path == path)
        }) {
            self.select_file(index);
        }
    }

    /// Keep an editor failure visible without discarding the selected file.
    pub fn file_error(&mut self, error: String) {
        self.file_error = Some(error);
    }

    fn open_file(&self) -> AgentsAction {
        self.file()
            .filter(|f| f.error.is_none())
            .map_or(AgentsAction::None, |f| {
                AgentsAction::EditFile(f.path.clone())
            })
    }

    pub(super) fn handle_files(&mut self, input: &[u8], r: Rect) -> AgentsAction {
        if let Some(mut cursor) = self.query_cursor {
            let mut pos = 0;
            while pos < input.len() {
                let (key, used) = decode_key(input, pos);
                pos += used;
                match key {
                    LineKey::Escape | LineKey::Cancel => {
                        self.query.clear();
                        self.query_cursor = None;
                        break;
                    }
                    LineKey::Enter => {
                        self.query_cursor = None;
                        break;
                    }
                    LineKey::Char(_) if self.query.len() >= 256 => continue,
                    _ => {
                        edit_line(&mut self.query, &mut cursor, key);
                        self.query_cursor = Some(cursor);
                    }
                }
            }
            self.filter_files();
            return AgentsAction::Redraw;
        }
        match input {
            b"\x1b" if !self.query.is_empty() => {
                self.query.clear();
                self.filter_files();
            }
            b"q" | b"\x1b" | b"\x03" => return AgentsAction::Close,
            b"/" => self.query_cursor = Some(self.query.len()),
            b"r" => return AgentsAction::LoadFiles,
            b"e" | b"\r" | b"\n" => return self.open_file(),
            b"j" | b"\x1b[B" => self.select_file(self.file_sel + 1),
            b"k" | b"\x1b[A" => self.select_file(self.file_sel.saturating_sub(1)),
            b"\x1b[6~" | b"\x1b[5~" => return self.scroll_files(r, input[2] == b'6', true),
            _ => return AgentsAction::None,
        }
        AgentsAction::Redraw
    }

    fn scroll_files(&mut self, r: Rect, down: bool, page: bool) -> AgentsAction {
        let Some(file) = self.file() else {
            return AgentsAction::None;
        };
        let width = usize::from(r.w - list_width(r) - 5);
        let count = path_lines(&file.path, width).len() + 1 + file.preview.lines().count();
        let visible = Self::visible_rows(r).saturating_sub(2).max(1);
        let step = if page { visible } else { 1 };
        let next = if down {
            self.preview_scroll + step
        } else {
            self.preview_scroll.saturating_sub(step)
        }
        .min(count.saturating_sub(visible));
        if next == self.preview_scroll {
            return AgentsAction::None;
        }
        self.preview_scroll = next;
        AgentsAction::Redraw
    }

    pub(crate) fn wheel(&mut self, cols: u16, rows: u16, x: u16, down: bool) -> AgentsAction {
        let r = Self::rect(cols, rows);
        if self.files_tab {
            if x > r.x + list_width(r) + 1 {
                return self.scroll_files(r, down, false);
            }
            if self.query_cursor.is_some() {
                return AgentsAction::None;
            }
        }
        self.handle(if down { b"j" } else { b"k" }, cols, rows)
    }

    fn first_file(&self, r: Rect) -> usize {
        let visible = Self::visible_rows(r);
        self.file_sel
            .saturating_sub(visible / 2)
            .min(self.file_matches.len().saturating_sub(visible))
    }

    fn editor_button(&self, r: Rect) -> Option<(Rect, &'static str)> {
        let file = self.file()?;
        if file.error.is_some() {
            return None;
        }
        let label = if file.exists {
            " Open in editor  ↵ "
        } else {
            " Create & edit  ↵ "
        };
        let x = r.x + list_width(r) + 3;
        let w = label.width() as u16;
        (x + w < r.x + r.w).then_some((
            Rect {
                x,
                y: r.y + 3,
                w,
                h: 1,
            },
            label,
        ))
    }

    pub(super) fn click_files(&mut self, r: Rect, body: Rect, cx: u16, cy: u16) -> AgentsAction {
        if self
            .editor_button(r)
            .is_some_and(|(b, _)| cy == b.y && (b.x..b.x + b.w).contains(&cx))
        {
            self.query_cursor = None;
            return self.open_file();
        }
        let first = self.first_file(r);
        let width = list_width(r);
        if cx == r.x {
            return AgentsAction::None;
        }
        match modal_hit(body, width + 1, cx, cy) {
            ModalHit::Outside => AgentsAction::Close,
            ModalHit::ListRow(slot) if first + slot < self.file_matches.len() => {
                self.query_cursor = None;
                self.select_file(first + slot);
                AgentsAction::Redraw
            }
            ModalHit::Bar(rel) => {
                self.query_cursor = None;
                match footer_spans(BUTTONS)
                    .into_iter()
                    .find(|(span, _)| span.end + 3 <= usize::from(r.w - 2) && span.contains(&rel))
                    .map(|(_, i)| i)
                {
                    Some(1) => self.handle_files(b"/", r),
                    Some(2) => self.open_file(),
                    Some(3) => AgentsAction::LoadFiles,
                    Some(5) => self.switch_files(false),
                    Some(6) => AgentsAction::Close,
                    _ => AgentsAction::None,
                }
            }
            _ => AgentsAction::None,
        }
    }

    pub(super) fn render_files(&self, cols: u16, rows: u16) -> Vec<u8> {
        let r = Self::rect(cols, rows);
        let visible = Self::visible_rows(r);
        let list = usize::from(list_width(r));
        let width = usize::from(r.w) - list - 3;
        let theme = ui_theme();
        let panel = panel_style();
        let muted = format!(
            "\x1b[0;{};{}m",
            theme.muted.sgr_fg(),
            theme.surface.sgr_bg()
        );
        let accent = format!(
            "\x1b[0;1;{};{}m",
            theme.accent.sgr_fg(),
            theme.surface.sgr_bg()
        );
        let error = format!(
            "\x1b[0;1;{};{}m",
            theme.error.sgr_fg(),
            theme.surface.sgr_bg()
        );
        let selected = format!(
            "\x1b[0;1;{};{}m",
            theme.status_active_fg.sgr_fg(),
            theme.status_active_bg.sgr_bg()
        );
        let mut lines = Vec::new();
        if let Some(file) = self.file() {
            let (ids, role) = owners(file);
            let names = display(ids);
            if let Some((_, label)) = self.editor_button(r) {
                let state = if file.exists {
                    "  ● Present"
                } else {
                    "  ○ Missing"
                };
                lines.push(styled_line(&[
                    (&panel, " "),
                    (&selected, label),
                    (&muted, state),
                ]));
            }
            if let Some(message) = self.file_error.as_ref().or(file.error.as_ref()) {
                lines.push(styled_line(&[(&error, " "), (&error, message)]));
            }
            lines.push(styled_line(&[
                (&accent, " "),
                (&accent, &names),
                (&muted, "  ·  "),
                (&panel, role),
            ]));
            let path = path_lines(&file.path, width - 2);
            let skip = self.preview_scroll.min(
                (path.len() + 1 + file.preview.lines().count())
                    .saturating_sub(visible.saturating_sub(lines.len())),
            );
            let preview_start = path.len() + 1;
            for line in path.into_iter().skip(skip) {
                lines.push(styled_line(&[(&muted, " "), (&muted, &line)]));
            }
            if !file.preview.is_empty() {
                let heading = if file.truncated {
                    " Preview · truncated"
                } else {
                    " Preview"
                };
                if skip < preview_start {
                    lines.push(styled_line(&[(&accent, heading)]));
                }
                lines.extend(
                    file.preview
                        .lines()
                        .skip(skip.saturating_sub(preview_start))
                        .take(visible)
                        .map(|s| styled_line(&[(&panel, " "), (&panel, s)])),
                );
            } else {
                let hint = if !file.exists {
                    " Created only when you open it."
                } else if file.truncated {
                    " Preview limit reached."
                } else {
                    if file.path.to_lowercase().ends_with(".md") {
                        " Empty file."
                    } else {
                        " Settings stay private. Open in editor to view."
                    }
                };
                if file.error.is_none() {
                    lines.push(styled_line(&[(&muted, hint)]));
                }
            }
        } else {
            let hint = if !self.files_loaded {
                " Loading global files…"
            } else if self.files.is_empty() {
                " No global paths available."
            } else {
                " No matches. Esc clears the filter."
            };
            lines.push(styled_line(&[(&muted, hint)]));
        }
        let detail = finish_lines(lines, &panel, width, visible);
        let first = self.first_file(r);
        let title = if let Some(cursor) = self.query_cursor {
            format!(
                " Find files / {} ",
                line_with_cursor(&self.query, cursor, usize::from(r.w - 18))
            )
        } else {
            let position = if self.file_matches.is_empty() {
                0
            } else {
                self.file_sel + 1
            };
            format!(
                "{} · {position}/{}  {}",
                self.title(),
                self.file_matches.len(),
                self.query
            )
        };
        render_tabbed_list_modal(
            (cols, rows),
            &safe_fit(&title, usize::from(r.w - 3)),
            &self.tab_strip(r),
            list,
            |slot| {
                let index = first + slot;
                let file = &self.files[*self.file_matches.get(index)?];
                let ids = owners(file).0;
                let id = ids.split(" + ").next().unwrap_or(ids);
                let shared = if ids != id { "+" } else { "" };
                let mark = if file.error.is_some() {
                    "!"
                } else if file.exists {
                    "●"
                } else {
                    "○"
                };
                let name = file.path.rsplit('/').next().unwrap_or(&file.path);
                // Align filenames when the list has space for the longest
                // built-in provider ID plus its shared-file marker.
                let owner = format!("{id}{shared}");
                let gap = if list >= 30 {
                    11usize.saturating_sub(owner.width()).max(1)
                } else {
                    1
                };
                let text = elide(&format!(" {mark} {owner}{}{name}", " ".repeat(gap)), list);
                let color = agent_color(id).unwrap_or(theme.accent);
                let style = if index == self.file_sel {
                    selected.clone()
                } else if file.error.is_some() {
                    error.clone()
                } else if file.exists {
                    format!("\x1b[0;{};{}m", color.sgr_fg(), theme.surface.sgr_bg())
                } else {
                    muted.clone()
                };
                Some(format!("{style}{}{panel}", safe_fit(&text, list)))
            },
            &detail,
            &bounded_footer(BUTTONS, usize::from(r.w - 2)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn global_search_refresh_and_editor_hits_preserve_the_chosen_path() {
        for (cols, rows) in [(60, 12), (80, 24), (140, 44)] {
            let mut view = AgentsView::new(vec![]);
            let r = AgentsView::rect(cols, rows);
            let file = AgentConfigFile {
                label: "agy + gemini · Instructions".into(),
                path: "/home/工程  team/.gemini/GEMINI.md".into(),
                exists: true,
                preview: (0..50).map(|n| format!("line {n}\n")).collect(),
                error: None,
                truncated: false,
            };
            let other = AgentConfigFile {
                label: "pi · Settings".into(),
                path: "/tmp/settings.json".into(),
                exists: false,
                preview: String::new(),
                error: None,
                truncated: false,
            };
            view.handle(b"\t", cols, rows);
            view.refresh_files(vec![other.clone(), file.clone()]);
            view.handle(b"j", cols, rows);
            view.refresh_files(vec![file.clone(), other.clone()]);
            let edit = AgentsAction::EditFile(file.path.clone());
            assert_eq!(view.handle(b"e", cols, rows), edit);
            let (b, _) = view.editor_button(r).unwrap();
            assert_eq!(view.click(cols, rows, b.x + b.w, b.y), AgentsAction::None);
            assert_eq!(view.click(cols, rows, b.x + b.w - 1, b.y), edit);
            assert_eq!(
                view.click(cols, rows, r.x + list_width(r), r.y + 4),
                AgentsAction::Redraw
            );
            assert_eq!(
                view.handle(b"e", cols, rows),
                AgentsAction::EditFile(other.path)
            );
            view.handle(b"/", cols, rows);
            view.handle(b"antigravity\r", cols, rows);
            assert_eq!(view.file_matches.len(), 1);
            assert_eq!(view.handle(b"\r", cols, rows), edit);
            let out = view.render(cols, rows);
            for (row, col, cells) in crate::overlay::render_segments(&out) {
                if col == r.x && row >= r.y && row < r.y + r.h {
                    assert_eq!(cells, r.w as usize);
                }
            }
            assert!(String::from_utf8_lossy(&out).contains("Open in editor"));
            assert_eq!(view.wheel(cols, rows, b.x, true), AgentsAction::Redraw);
            assert_eq!(view.preview_scroll, 1);
            assert_eq!(view.wheel(cols, rows, r.x + 2, true), AgentsAction::Redraw);
            assert_eq!(view.preview_scroll, 0);
        }
    }
}
