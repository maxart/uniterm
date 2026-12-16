//! File manager requests and working tree summaries.

use serde::{Deserialize, Serialize};

/// Compact working-tree totals rendered above the visible file manager.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitChangeStats {
    /// Number of tracked files changed against `HEAD`.
    pub files_changed: u32,
    /// Inserted tracked lines against `HEAD`.
    pub insertions: u32,
    /// Deleted tracked lines against `HEAD`.
    pub deletions: u32,
    /// Untracked files, excluding ignored files.
    pub untracked: u32,
}

impl GitChangeStats {
    /// Whether the compact badge has anything to show.
    pub fn has_changes(&self) -> bool {
        self.insertions != 0 || self.deletions != 0 || self.untracked != 0
    }
}

/// One immediate child returned to the integrated file manager.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    /// Modification time collected with the listing on the runtime thread.
    #[serde(default)]
    pub modified_ms: Option<u64>,
}

/// Stable file-tree order, shared by mouse, keyboard, and control commands.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSort {
    /// Folders first, then case-insensitive name order.
    #[default]
    Name,
    /// Folders first, then newest modification time; names break ties.
    Recency,
}

impl FileSort {
    /// The label also defines the clickable header control's width.
    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "By name",
            Self::Recency => "By recency",
        }
    }

    /// Cycle the two orders without changing the file-tree scope.
    pub fn toggle(self) -> Self {
        match self {
            Self::Name => Self::Recency,
            Self::Recency => Self::Name,
        }
    }
}

/// Maximum immediate children retained for one file-manager directory.
/// Oversized directories remain browsable through this bounded prefix rather
/// than exhausting the server's memory.
pub const FILE_LISTING_LIMIT: usize = 10_000;

/// A Project-root-sandboxed file operation.
#[derive(Clone, Debug, Serialize)]
pub enum FileOperation {
    CreateFile { parent: String, name: String },
    CreateDirectory { parent: String, name: String },
    Rename { path: String, name: String },
    Delete { path: String },
}
