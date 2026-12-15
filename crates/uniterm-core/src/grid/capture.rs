//! Owned checkpoint input, detached from the live grid and its arenas.
//!
//! Capturing copies compact cells, not one allocated string per cell. The
//! persistence worker resolves them later without borrowing a live grid.

use super::{stored_cell_is_default_blank, Cell, Color, Grid, StoredCell, StoredLine};
use serde::ser::{Serialize, SerializeSeq, SerializeStruct, Serializer};

/// Immutable terminal content that can cross the runtime seam without sharing
/// a live grid. See `docs/05-session-persistence.md`.
#[derive(Clone, Debug, Default)]
pub struct GridCapture(Option<std::sync::Arc<CapturedGrid>>);

#[derive(Debug, Default)]
struct CapturedGrid {
    cells: Vec<Cell>,
    /// End offsets into `cells`, paired with the physical line's wrap flag.
    lines: Vec<(usize, bool)>,
    clusters: Vec<String>,
    underline_colors: Vec<Color>,
}

// The custom serializer writes the existing StoredLine/StoredCell schema,
// borrowing arena text and using a stack buffer for ordinary characters.
impl Serialize for GridCapture {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(data) = &self.0 else {
            return serializer.serialize_seq(Some(0))?.end();
        };
        let mut sequence = serializer.serialize_seq(Some(data.lines.len()))?;
        let mut start = 0;
        for &(end, wrapped) in &data.lines {
            sequence.serialize_element(&CapturedLine {
                capture: data,
                start,
                end,
                wrapped,
            })?;
            start = end;
        }
        sequence.end()
    }
}

// Decode one Pane at a time. Expanded StoredCells never accumulate across
// the Workspace, while old writers keep their exact on-disk representation.
impl<'de> serde::Deserialize<'de> for GridCapture {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<StoredLine>::deserialize(deserializer).map(Self::from_stored_lines)
    }
}

impl From<Vec<StoredLine>> for GridCapture {
    fn from(lines: Vec<StoredLine>) -> Self {
        Self::from_stored_lines(lines)
    }
}

struct CapturedLine<'a> {
    capture: &'a CapturedGrid,
    start: usize,
    end: usize,
    wrapped: bool,
}

impl Serialize for CapturedLine<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut line = serializer.serialize_struct("StoredLine", 2)?;
        line.serialize_field("cells", &CapturedCells(self))?;
        line.serialize_field("wrapped", &self.wrapped)?;
        line.end()
    }
}

struct CapturedCells<'a>(&'a CapturedLine<'a>);

#[derive(serde::Serialize)]
struct CapturedCell<'a> {
    text: &'a str,
    fg: Color,
    bg: Color,
    attrs: super::Attrs,
    underline_color: Color,
    width: u8,
    continuation: bool,
}

impl Serialize for CapturedCells<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let line = self.0;
        let capture = line.capture;
        let mut end = line.end;
        if !line.wrapped {
            while end > line.start {
                let mut scalar = [0; 4];
                let cell = capture.cell(&capture.cells[end - 1], &mut scalar);
                if cell.text != " "
                    || cell.fg != Color::Default
                    || cell.bg != Color::Default
                    || cell.attrs != super::Attrs::NONE
                    || cell.underline_color != Color::Default
                    || cell.width != 1
                    || cell.continuation
                {
                    break;
                }
                end -= 1;
            }
        }
        let mut sequence = serializer.serialize_seq(Some(end - line.start))?;
        for cell in &capture.cells[line.start..end] {
            let mut scalar = [0; 4];
            sequence.serialize_element(&capture.cell(cell, &mut scalar))?;
        }
        sequence.end()
    }
}

impl Grid {
    /// Capture recent history with a handful of bulk allocations instead of
    /// resolving every grapheme on the core loop. The result owns all data it
    /// needs, including arena entries that the live grid may later compact.
    pub fn capture_lines(&self, max: usize) -> GridCapture {
        let start = self.total_lines().saturating_sub(max);
        // Store exact end offsets first. A sparse screen can have hundreds of
        // allocated columns per row and no durable cells at all.
        let mut lines = Vec::with_capacity(self.total_lines() - start);
        let mut retained = 0;
        for line in (start..self.total_lines()).filter_map(|index| self.line(index)) {
            retained += line.retained_len();
            lines.push((retained, line.wrapped));
        }
        let mut capture = CapturedGrid {
            cells: Vec::with_capacity(retained),
            lines,
            ..CapturedGrid::default()
        };
        let mut has_clusters = false;
        let mut has_underline_colors = false;
        for (line, &(end, _)) in (start..self.total_lines())
            .filter_map(|index| self.line(index))
            .zip(&capture.lines)
        {
            let keep = end - capture.cells.len();
            let cells = &line.cells[..keep];
            if !has_clusters && self.clusters.len() > 1 {
                has_clusters = cells.iter().any(|cell| cell.cluster != 0);
            }
            if !has_underline_colors && self.underline_colors.len() > 1 {
                has_underline_colors = cells.iter().any(|cell| cell.underline_color != 0);
            }
            capture.cells.extend_from_slice(cells);
        }
        if has_clusters {
            capture.clusters.clone_from(&self.clusters);
        }
        if has_underline_colors {
            capture.underline_colors.clone_from(&self.underline_colors);
        }
        GridCapture(Some(std::sync::Arc::new(capture)))
    }
}

impl GridCapture {
    /// True when the checkpoint has no saved rows. An explicitly blank row still counts.
    pub fn is_empty(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|capture| capture.lines.is_empty())
    }

    /// Preserve already recovered content without passing through a narrower
    /// viewport or adding recovery diagnostics to its durable history.
    pub fn from_stored_lines(lines: Vec<StoredLine>) -> Self {
        if lines.is_empty() {
            return Self::default();
        }
        let mut capture = CapturedGrid {
            cells: Vec::with_capacity(lines.iter().map(|line| line.cells.len()).sum()),
            lines: Vec::with_capacity(lines.len()),
            clusters: vec![String::new()],
            underline_colors: vec![Color::Default],
        };
        for line in lines {
            for saved in line.cells {
                let mut chars = saved.text.chars();
                let ch = chars.next().unwrap_or(' ');
                let cluster = if chars.next().is_some() {
                    capture.clusters.push(saved.text);
                    (capture.clusters.len() - 1) as u32
                } else {
                    0
                };
                let underline_color = capture
                    .underline_colors
                    .iter()
                    .position(|color| *color == saved.underline_color)
                    .unwrap_or_else(|| {
                        if capture.underline_colors.len() < 256 {
                            capture.underline_colors.push(saved.underline_color);
                            capture.underline_colors.len() - 1
                        } else {
                            0
                        }
                    }) as u8;
                capture.cells.push(Cell {
                    ch,
                    cluster,
                    underline_color,
                    fg: saved.fg,
                    bg: saved.bg,
                    attrs: saved.attrs,
                    width: if saved.continuation {
                        0
                    } else {
                        saved.width.max(1)
                    },
                    hyperlink: 0,
                });
            }
            capture.lines.push((capture.cells.len(), line.wrapped));
        }
        Self(Some(std::sync::Arc::new(capture)))
    }
}

impl CapturedGrid {
    fn cell<'a>(&'a self, cell: &Cell, scalar: &'a mut [u8; 4]) -> CapturedCell<'a> {
        CapturedCell {
            text: if cell.is_continuation() {
                ""
            } else if cell.cluster != 0 {
                self.clusters
                    .get(cell.cluster as usize)
                    .map(String::as_str)
                    .unwrap_or("�")
            } else {
                cell.ch.encode_utf8(scalar)
            },
            fg: cell.fg,
            bg: cell.bg,
            attrs: cell.attrs,
            underline_color: self
                .underline_colors
                .get(cell.underline_color as usize)
                .copied()
                .unwrap_or_default(),
            width: cell.width,
            continuation: cell.is_continuation(),
        }
    }
}

impl GridCapture {
    /// Read a deferred Pane tail without expanding saved history into per-cell Strings.
    pub fn tail_text(&self, scrollback_limit: usize, max_lines: usize) -> String {
        let Some(data) = &self.0 else {
            return String::new();
        };
        let keep = scrollback_limit.min(max_lines.saturating_sub(1));
        let mut text = String::new();
        for index in data.lines.len().saturating_sub(keep)..data.lines.len() {
            let start = index.checked_sub(1).map_or(0, |prev| data.lines[prev].0);
            for cell in &data.cells[start..data.lines[index].0] {
                let mut scalar = [0; 4];
                text.push_str(data.cell(cell, &mut scalar).text);
            }
            text.truncate(text.trim_end_matches([' ', '\t']).len());
            text.push('\n');
        }
        text
    }

    /// Account for retained allocations without serializing on the hot path.
    /// Capacity, rather than length, keeps runtime backpressure conservative.
    pub fn retained_bytes(&self) -> usize {
        let Some(data) = &self.0 else {
            return std::mem::size_of::<Self>();
        };
        std::mem::size_of::<Self>()
            + std::mem::size_of::<CapturedGrid>()
            + 2 * std::mem::size_of::<usize>()
            + data.cells.capacity() * std::mem::size_of::<Cell>()
            + data.lines.capacity() * std::mem::size_of::<(usize, bool)>()
            + data.clusters.capacity() * std::mem::size_of::<String>()
            + data.clusters.iter().map(String::capacity).sum::<usize>()
            + data.underline_colors.capacity() * std::mem::size_of::<Color>()
    }

    /// Expand detached cells into the existing durable schema on a worker.
    /// No grid handles or runtime-specific types enter the on-disk format.
    pub fn into_stored_lines(self) -> Vec<StoredLine> {
        let Some(data) = self.0 else {
            return Vec::new();
        };
        let mut start = 0;
        data.lines
            .iter()
            .map(|&(end, wrapped)| {
                let mut cells: Vec<_> = data.cells[start..end]
                    .iter()
                    .map(|cell| StoredCell {
                        text: if cell.is_continuation() {
                            String::new()
                        } else if cell.cluster != 0 {
                            data.clusters
                                .get(cell.cluster as usize)
                                .cloned()
                                .unwrap_or_else(|| "�".into())
                        } else {
                            cell.ch.to_string()
                        },
                        fg: cell.fg,
                        bg: cell.bg,
                        attrs: cell.attrs,
                        underline_color: data
                            .underline_colors
                            .get(cell.underline_color as usize)
                            .copied()
                            .unwrap_or_default(),
                        width: cell.width,
                        continuation: cell.is_continuation(),
                    })
                    .collect();
                start = end;
                if !wrapped {
                    while cells.last().is_some_and(stored_cell_is_default_blank) {
                        cells.pop();
                    }
                }
                StoredLine { cells, wrapped }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovered_capture_retains_width_graphemes_styles_and_line_boundaries() {
        let lead = StoredCell {
            text: "👩‍💻".into(),
            fg: Color::Rgb(10, 20, 30),
            bg: Color::Default,
            attrs: super::super::Attrs::UNDERLINE,
            underline_color: Color::Rgb(40, 50, 60),
            width: 2,
            continuation: false,
        };
        let continuation = StoredCell {
            text: String::new(),
            width: 0,
            continuation: true,
            ..lead.clone()
        };
        let lines = vec![
            StoredLine {
                cells: (0..150)
                    .flat_map(|_| [lead.clone(), continuation.clone()])
                    .collect(),
                wrapped: true,
            },
            StoredLine {
                cells: vec![lead, continuation],
                wrapped: false,
            },
            StoredLine {
                cells: vec![],
                wrapped: false,
            },
        ];
        let capture = GridCapture::from_stored_lines(lines.clone());
        assert_eq!(capture.into_stored_lines(), lines);
        assert!(GridCapture::from_stored_lines(vec![])
            .into_stored_lines()
            .is_empty());
    }

    #[test]
    fn capture_is_detached_and_matches_resolved_export() {
        let mut grid = Grid::new(80, 5);
        for row in 0..20 {
            grid.set(
                0,
                4,
                Cell {
                    ch: char::from(b'a' + row),
                    ..Cell::default()
                },
            );
            grid.scroll_up(Cell::default());
        }
        let expected = grid.export_lines(12);
        let capture = grid.capture_lines(12);
        grid.scroll_up(Cell::default());
        drop(grid);
        assert_eq!(capture.into_stored_lines(), expected);
    }

    #[test]
    fn sparse_live_rows_and_recovered_cells_only_reserve_the_saved_prefix() {
        let mut grid = Grid::new(375, 180);
        for row in 0..80 {
            grid.set(
                1,
                row,
                Cell {
                    ch: 'x',
                    ..Cell::default()
                },
            );
        }
        let live = grid.capture_lines(1000);
        assert_eq!(live.0.as_ref().unwrap().cells.capacity(), 160);
        assert_eq!(live.0.as_ref().unwrap().lines.len(), 180);
        let saved = GridCapture::from_stored_lines(live.into_stored_lines());
        assert_eq!(saved.0.as_ref().unwrap().cells.capacity(), 160);
        assert_eq!(saved.into_stored_lines(), grid.export_lines(1000));
    }

    #[test]
    fn empty_capture_is_empty_and_does_not_dirty_the_grid() {
        let grid = Grid::new(80, 24);
        assert!(grid.capture_lines(0).into_stored_lines().is_empty());
        assert_eq!(
            grid.capture_lines(1000).into_stored_lines(),
            grid.export_lines(1000)
        );
        assert!(!grid.is_dirty());
    }
}
