//! Workspace Project manager. It is a projection of server truth and keeps
//! hierarchy operations available without leaving the terminal UI.

use crate::overlay::{footer_width, search_composer, Overlay, OverlayRowStyle};
use crate::text_input::{decode_key, edit_line, line_with_cursor, LineKey};
use std::path::{Path, PathBuf};
use uniterm_core::ProjectId;
use uniterm_proto::{ProjectInfo, ProjectMoveDirection};

const PATH_SUGGESTION_ROWS: usize = 5;
const PATH_WIDTH: usize = 58;
const FILTER_WIDTH: usize = 48;
const PROJECT_ACTION_ROW: usize = 4;
const PROJECT_LIST_START: usize = 6;
const MOVE_BUTTON_INDENT: usize = 2;
const MOVE_BUTTON_GAP: usize = 2;
const MOVE_UP_BUTTON: &str = "[ ↑ Move up ]";
const MOVE_DOWN_BUTTON: &str = "[ ↓ Move down ]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectAction {
    None,
    Redraw,
    Close,
    Switch(ProjectId),
    Create,
    Rename(ProjectId, String),
    Move(ProjectId, ProjectMoveDirection),
    Remove(ProjectId),
}

/// A state transition requested by the folder-first Open Project overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewProjectAction {
    /// Keep the overlay open without repainting it.
    None,
    /// Repaint after input, selection, validation, or a step change.
    Redraw,
    /// Cancel Project creation and reveal the terminal again.
    Close,
    /// Create the Project only after both steps have been validated.
    Submit { name: String, root: String },
    /// Save a new root for an existing Project using the same folder picker.
    ChangeDirectory { project: ProjectId, root: String },
    /// Clone `url` into the new folder `root` on the Workspace host and open
    /// it as a Project. `root` is the full path of a folder that must not exist.
    Clone {
        name: String,
        root: String,
        url: String,
    },
    /// Hide a clone that is still running. The view is kept, because its
    /// result is still owed and it is where a failure will be shown.
    Park,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PathSuggestion {
    label: String,
    completed: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewProjectStep {
    /// Clone only: the repository to fetch.
    Url,
    Path,
    Name,
}

/// The repository half of a clone, and whether the host can run one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CloneSource {
    url: String,
    cursor: usize,
    /// `None` until the host's Settings snapshot says either way.
    supported: Option<bool>,
    /// The folder last suggested from the address, so a corrected address
    /// replaces a suggestion but never a path the user typed.
    derived: String,
}

const CLONE_UNSUPPORTED: &str = "This host's Uniterm is older and cannot clone a repository";

/// Folder-first Project creation. The name is derived from the selected
/// directory, leaving the only required decision - the Project root - as a
/// shell-like path input with case-insensitive Tab completion.
pub struct NewProjectView {
    path: String,
    path_cursor: usize,
    name: String,
    name_cursor: usize,
    home: PathBuf,
    root: Option<PathBuf>,
    step: NewProjectStep,
    suggestions: Vec<PathSuggestion>,
    sel: usize,
    error: Option<String>,
    remote: bool,
    submitting: bool,
    project: Option<ProjectId>,
    /// What the host said about cloning before this flow became a clone.
    clone_hint: Option<bool>,
    /// Present when this flow clones a repository into a new folder instead
    /// of opening one that exists.
    clone: Option<CloneSource>,
}

impl Default for NewProjectView {
    fn default() -> Self {
        Self::new()
    }
}

impl NewProjectView {
    /// Start at the user's home directory, the useful default for discovery.
    pub fn new() -> Self {
        Self::with_home(local_home())
    }

    /// Build a Project flow whose folder belongs to the remote Workspace
    /// host. Local filesystem suggestions and canonicalization would turn a
    /// valid remote `~/...` path into an unrelated client-machine path.
    pub fn for_remote() -> Self {
        Self::build(PathBuf::from("~"), true, false)
    }

    fn with_home(home: PathBuf) -> Self {
        Self::build(home, false, true)
    }

    /// `scan` lists the local home for folder suggestions. A remote flow and
    /// a flow that starts at the repository step show none, so they read
    /// nothing from this machine's disk.
    fn build(home: PathBuf, remote: bool, scan: bool) -> Self {
        let mut view = NewProjectView {
            path: "~/".into(),
            path_cursor: 2,
            name: String::new(),
            name_cursor: 0,
            home,
            root: None,
            step: NewProjectStep::Path,
            suggestions: Vec::new(),
            sel: 0,
            error: None,
            remote,
            submitting: false,
            project: None,
            clone_hint: None,
            clone: None,
        };
        if scan && !remote {
            view.refresh_suggestions();
        }
        view
    }

    /// Clone a repository into a new folder on the Workspace host, then open
    /// it as a Project. `supported` is what the host has said so far.
    pub fn clone_repository(remote: bool, supported: Option<bool>) -> Self {
        let mut view = if remote {
            Self::for_remote()
        } else {
            Self::build(local_home(), false, false)
        };
        view.begin_clone(supported);
        view
    }

    /// An ordinary create is with the host and its receipt has not arrived.
    pub fn is_creating(&self) -> bool {
        self.submitting && self.clone.is_none() && self.project.is_none()
    }

    fn begin_clone(&mut self, supported: Option<bool>) {
        self.clone = Some(CloneSource {
            url: String::new(),
            cursor: 0,
            supported,
            derived: String::new(),
        });
        self.step = NewProjectStep::Url;
        self.suggestions.clear();
        self.sel = 0;
        self.root = None;
        self.error = (supported == Some(false)).then(|| CLONE_UNSUPPORTED.into());
    }

    /// Whether this flow clones, and so needs the host's clone capability.
    pub fn is_clone(&self) -> bool {
        self.clone.is_some()
    }

    /// A clone request is with the host and its result has not arrived.
    pub fn is_cloning(&self) -> bool {
        self.clone.is_some() && self.submitting
    }

    /// The host's Settings snapshot said whether it can clone.
    pub fn set_clone_support(&mut self, supported: bool) {
        if let Some(clone) = &mut self.clone {
            clone.supported = Some(supported);
            if !supported && !self.submitting {
                self.error = Some(CLONE_UNSUPPORTED.into());
            } else if self.error.as_deref() == Some(CLONE_CHECKING) {
                self.error = None;
            }
        }
    }

    /// Switch between opening an existing folder and cloning into a new one,
    /// keeping the host, its home and what is known about it.
    fn toggle_clone(&mut self) {
        let supported = self.clone.as_ref().and_then(|clone| clone.supported);
        // Only the local open-existing flow lists folders when it starts.
        let mut view = Self::build(self.home.clone(), self.remote, self.clone.is_some());
        if self.clone.is_none() {
            view.begin_clone(self.clone_hint.or(supported));
        }
        view.clone_hint = self.clone_hint.or(supported);
        *self = view;
    }

    /// Remember the host's answer while the open-existing flow is showing, so
    /// switching to the clone flow does not have to ask again.
    pub fn hint_clone_support(&mut self, supported: Option<bool>) {
        self.clone_hint = supported;
    }

    fn continue_from_url(&mut self) -> NewProjectAction {
        let Some(clone) = &mut self.clone else {
            return NewProjectAction::Redraw;
        };
        let url = clone.url.trim().to_string();
        // The serving host applies the same shared rule again.
        if let Err(problem) = uniterm_proto::validate_clone_url(&url) {
            self.error = Some(problem.into());
            return NewProjectAction::Redraw;
        }
        clone.url = url;
        clone.cursor = clone.url.len();
        if self.path == clone.derived || self.path.trim().is_empty() || self.path == "~/" {
            clone.derived = format!("~/{}", repository_leaf(&clone.url));
            self.path.clone_from(&clone.derived);
        }
        self.path_cursor = self.path.len();
        self.step = NewProjectStep::Path;
        self.sel = 0;
        self.refresh_suggestions();
        NewProjectAction::Redraw
    }

    /// Validate the folder the clone will create. The host decides for real;
    /// a local Workspace is checked here first so a typo fails at once.
    fn continue_from_clone_path(&mut self) -> NewProjectAction {
        let typed = self.path.trim().trim_end_matches('/').to_string();
        if !(typed.starts_with('/') || typed.starts_with("~/")) {
            self.error = Some("Enter a full path: start with / or ~/".into());
            return NewProjectAction::Redraw;
        }
        let Some(leaf) = Path::new(&typed)
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty() && *value != "~")
            .map(str::to_string)
        else {
            self.error = Some("Name the new folder at the end of the path".into());
            return NewProjectAction::Redraw;
        };
        let root = if self.remote {
            // The host owns `~`; expanding it here would name a client path.
            PathBuf::from(&typed)
        } else {
            let Some(expanded) = expand_path(&typed, &self.home) else {
                self.error = Some("Enter a folder path".into());
                return NewProjectAction::Redraw;
            };
            if expanded.symlink_metadata().is_ok() {
                self.error = Some("That folder already exists; choose a new one".into());
                return NewProjectAction::Redraw;
            }
            if !expanded.parent().is_some_and(Path::is_dir) {
                self.error = Some("The parent folder does not exist".into());
                return NewProjectAction::Redraw;
            }
            expanded
        };
        self.path = typed;
        self.path_cursor = self.path.len();
        self.name = leaf;
        self.name_cursor = self.name.len();
        self.root = Some(root);
        self.step = NewProjectStep::Name;
        self.suggestions.clear();
        self.sel = 0;
        self.error = None;
        NewProjectAction::Redraw
    }

    /// Step back to correct the folder or the address, for example after the
    /// host refused them. From the first step it returns to opening a folder.
    fn back(&mut self) {
        match (self.clone.is_some(), self.step) {
            // A host refusal stays on screen until the field is edited, so
            // the reason is still readable at the step that fixes it.
            (true, NewProjectStep::Name) => {
                let error = self.error.take();
                self.step = NewProjectStep::Path;
                self.root = None;
                self.sel = 0;
                self.refresh_suggestions();
                self.error = error;
            }
            (true, NewProjectStep::Path) => {
                self.step = NewProjectStep::Url;
                self.suggestions.clear();
            }
            _ => self.toggle_clone(),
        }
    }

    /// Activate a footer command with the pointer. Each maps to the key it
    /// names, so the mouse and the keyboard share one path.
    pub fn click(&mut self, cols: u16, rows: u16, x: u16, y: u16) -> NewProjectAction {
        let input: &[u8] = match self.overlay().footer_key_at(cols, rows, x, y) {
            Some("enter") => b"\r",
            Some("esc") => b"\x1b",
            Some("tab") => b"\t",
            Some("shift-tab") => b"\x1b[Z",
            _ => return NewProjectAction::None,
        };
        self.handle(input)
    }

    /// Reuse folder completion and editing for an existing Project.
    pub fn change_directory(project: ProjectId, root: String, remote: bool) -> Self {
        let mut view = if remote {
            Self::for_remote()
        } else {
            Self::new()
        };
        view.project = Some(project);
        view.path = root;
        view.path_cursor = view.path.len();
        view.refresh_suggestions();
        view
    }

    /// Keep an in-flight edit visible until its authoritative result arrives.
    pub fn can_close(&self) -> bool {
        (self.project.is_none() || !self.submitting) && !self.is_cloning()
    }

    /// Correlate host replies with the Project currently being edited.
    pub fn directory_project(&self) -> Option<ProjectId> {
        self.project
    }

    fn refresh_suggestions(&mut self) {
        if self.remote {
            self.suggestions.clear();
            self.sel = 0;
            self.error = None;
            return;
        }
        self.suggestions = path_suggestions(&self.path, &self.home);
        self.sel = self.sel.min(self.suggestions.len().saturating_sub(1));
        self.error = None;
    }

    fn move_selection(&mut self, down: bool) {
        if self.suggestions.is_empty() {
            return;
        }
        self.sel = if down {
            (self.sel + 1) % self.suggestions.len()
        } else {
            (self.sel + self.suggestions.len() - 1) % self.suggestions.len()
        };
    }

    fn complete(&mut self) {
        let Some(suggestion) = self.suggestions.get(self.sel) else {
            return;
        };
        self.path.clone_from(&suggestion.completed);
        self.path_cursor = self.path.len();
        self.sel = 0;
        self.refresh_suggestions();
    }

    fn continue_from_path(&mut self) -> NewProjectAction {
        if let Some(project) = self.project {
            if self.path.trim().is_empty() {
                self.error = Some("Enter a directory path".into());
                return NewProjectAction::Redraw;
            }
            self.submitting = true;
            return NewProjectAction::ChangeDirectory {
                project,
                root: self.path.trim().to_string(),
            };
        }
        if self.remote {
            let path = self.path.trim();
            if path.is_empty() {
                self.error = Some("Enter a folder path on the remote host".into());
                return NewProjectAction::Redraw;
            }
            self.name = Path::new(path.trim_end_matches('/'))
                .file_name()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .unwrap_or("Project")
                .to_string();
            self.name_cursor = self.name.len();
            self.root = Some(PathBuf::from(path));
            self.step = NewProjectStep::Name;
            self.suggestions.clear();
            self.sel = 0;
            self.error = None;
            return NewProjectAction::Redraw;
        }
        let Some(expanded) = expand_path(&self.path, &self.home) else {
            self.error = Some("Enter a folder path".into());
            return NewProjectAction::Redraw;
        };
        let selected_name = expanded
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let Ok(root) = std::fs::canonicalize(&expanded) else {
            self.error = Some("That folder does not exist".into());
            return NewProjectAction::Redraw;
        };
        if !root.is_dir() {
            self.error = Some("The path must be a folder".into());
            return NewProjectAction::Redraw;
        }
        self.name = selected_name.unwrap_or_else(|| {
            root.file_name()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .unwrap_or("Project")
                .to_string()
        });
        self.name_cursor = self.name.len();
        self.root = Some(root);
        self.step = NewProjectStep::Name;
        self.suggestions.clear();
        self.sel = 0;
        self.error = None;
        NewProjectAction::Redraw
    }

    fn submit(&mut self) -> NewProjectAction {
        let name = self.name.trim();
        if name.is_empty() {
            self.error = Some("Enter a Project name".into());
            return NewProjectAction::Redraw;
        }
        let Some(root) = &self.root else {
            self.step = NewProjectStep::Path;
            self.error = Some("Choose the Project folder again".into());
            return NewProjectAction::Redraw;
        };
        if let Some(clone) = &self.clone {
            match clone.supported {
                Some(true) => {}
                Some(false) => {
                    self.error = Some(CLONE_UNSUPPORTED.into());
                    return NewProjectAction::Redraw;
                }
                None => {
                    self.error = Some(CLONE_CHECKING.into());
                    return NewProjectAction::Redraw;
                }
            }
            self.submitting = true;
            return NewProjectAction::Clone {
                name: name.to_string(),
                root: root.to_string_lossy().into_owned(),
                url: clone.url.clone(),
            };
        }
        self.submitting = true;
        NewProjectAction::Submit {
            name: name.to_string(),
            root: root.to_string_lossy().into_owned(),
        }
    }

    /// Keep a rejected create visible and editable using the server's
    /// authoritative host-side failure.
    pub fn reject(&mut self, error: String) {
        self.submitting = false;
        self.error = Some(error);
    }

    /// Apply raw terminal input and return the client-loop action it implies.
    pub fn handle(&mut self, input: &[u8]) -> NewProjectAction {
        let mut index = 0;
        while index < input.len() {
            let (key, used) = decode_key(input, index);
            index += used.max(1);
            if self.submitting {
                if self.is_cloning() && matches!(key, LineKey::Escape | LineKey::Cancel) {
                    // The clone cannot be cancelled and its reply is still
                    // owed, so the dialog steps aside instead of closing.
                    return NewProjectAction::Park;
                }
                if self.project.is_none() && matches!(key, LineKey::Escape | LineKey::Cancel) {
                    return NewProjectAction::Close;
                }
                continue;
            }
            match key {
                LineKey::Escape | LineKey::Cancel => return NewProjectAction::Close,
                LineKey::BackTab if self.project.is_none() => self.back(),
                LineKey::Enter => {
                    return match (self.step, self.clone.is_some()) {
                        (NewProjectStep::Url, _) => self.continue_from_url(),
                        (NewProjectStep::Path, true) => self.continue_from_clone_path(),
                        (NewProjectStep::Path, false) => self.continue_from_path(),
                        (NewProjectStep::Name, _) => self.submit(),
                    };
                }
                LineKey::Tab if self.step == NewProjectStep::Path && !self.remote => {
                    self.complete()
                }
                LineKey::Up if self.step == NewProjectStep::Path && !self.remote => {
                    self.move_selection(false)
                }
                LineKey::Down if self.step == NewProjectStep::Path && !self.remote => {
                    self.move_selection(true)
                }
                key => {
                    let changed = match (self.step, &mut self.clone) {
                        (NewProjectStep::Url, Some(clone)) => {
                            edit_line(&mut clone.url, &mut clone.cursor, key)
                        }
                        (NewProjectStep::Path, _) => {
                            edit_line(&mut self.path, &mut self.path_cursor, key)
                        }
                        _ => edit_line(&mut self.name, &mut self.name_cursor, key),
                    };
                    if changed && self.step == NewProjectStep::Path {
                        self.root = None;
                        self.sel = 0;
                        self.refresh_suggestions();
                    } else if changed {
                        self.error = None;
                    }
                }
            }
        }
        NewProjectAction::Redraw
    }

    /// Render a stable two-step overlay with live folder matches and guidance.
    pub fn overlay(&self) -> Overlay {
        if let Some(clone) = &self.clone {
            return self.clone_overlay(clone);
        }
        let shown_path = if self.step == NewProjectStep::Path {
            line_with_cursor(&self.path, self.path_cursor, PATH_WIDTH.saturating_sub(3))
        } else {
            tail_chars(&self.path, PATH_WIDTH.saturating_sub(3))
        };
        let mut lines = if self.step == NewProjectStep::Path {
            vec![
                " Folder".into(),
                format!(" > {shown_path}"),
                String::new(),
                if self.remote {
                    " Remote host folder".into()
                } else {
                    " Matching folders".into()
                },
            ]
        } else {
            let shown_name =
                line_with_cursor(&self.name, self.name_cursor, PATH_WIDTH.saturating_sub(3));
            vec![
                " Folder".into(),
                format!("   {shown_path}"),
                String::new(),
                " Project name".into(),
                format!(" > {shown_name}"),
            ]
        };
        if self.step == NewProjectStep::Path && !self.remote {
            let first = self
                .sel
                .saturating_sub(PATH_SUGGESTION_ROWS.saturating_sub(1));
            for index in first..first + PATH_SUGGESTION_ROWS {
                let line = self
                    .suggestions
                    .get(index)
                    .map(|suggestion| {
                        let marker = if index == self.sel { '\u{25B8}' } else { ' ' };
                        let label: String = suggestion
                            .label
                            .chars()
                            .take(PATH_WIDTH.saturating_sub(4))
                            .collect();
                        format!(" {marker} {label}")
                    })
                    .unwrap_or_default();
                lines.push(line);
            }
        } else {
            while lines.len() < 4 + PATH_SUGGESTION_ROWS {
                lines.push(String::new());
            }
        }
        lines.push(String::new());
        let summary = self.error.clone().unwrap_or_else(|| {
            if self.submitting {
                return if self.project.is_some() {
                    "Changing directory on the Workspace host..."
                } else {
                    "Adding Project on the Workspace host..."
                }
                .into();
            }
            if self.project.is_some() {
                return "Applies to new launches; running Panes keep their directory".into();
            }
            if self.step == NewProjectStep::Path {
                project_name_preview(&self.path, &self.home)
                    .map(|name| format!("Next: name will start as {name}"))
                    .unwrap_or_else(|| {
                        if self.remote {
                            "Enter a folder path on the remote host".into()
                        } else {
                            "Choose a folder, then confirm its name".into()
                        }
                    })
            } else {
                "Edit the suggested name or accept it".into()
            }
        });
        lines.push(format!(" {summary}"));
        let mut footer = if self.project.is_some() && !self.remote {
            vec![
                ("enter", "continue"),
                ("tab", "complete"),
                ("\u{2191}\u{2193}", "choose"),
                ("esc", "cancel"),
            ]
        } else if self.project.is_some() {
            vec![("enter", "continue"), ("esc", "cancel")]
        } else if self.step == NewProjectStep::Path && !self.remote {
            vec![
                ("enter", "continue"),
                ("tab", "complete"),
                ("\u{2191}\u{2193}", "choose"),
                ("shift-tab", "clone"),
                ("esc", "cancel"),
            ]
        } else if self.step == NewProjectStep::Path {
            vec![
                ("enter", "continue"),
                ("shift-tab", "clone"),
                ("esc", "cancel"),
            ]
        } else {
            vec![("enter", "open Project"), ("esc", "cancel")]
        };
        let title = if self.project.is_some() {
            footer[0] = ("enter", "save directory");
            "Change Project Directory"
        } else {
            "Open Project"
        };
        Overlay::with_footer(title, lines, &footer)
    }

    /// The clone flow in the same frame: repository, new folder, name. Every
    /// step has the same height so the dialog does not jump between them.
    fn clone_overlay(&self, clone: &CloneSource) -> Overlay {
        let width = PATH_WIDTH.saturating_sub(3);
        let field = |active: bool, value: &str, cursor: usize| {
            if active {
                format!(" > {}", line_with_cursor(value, cursor, width))
            } else {
                format!("   {}", tail_chars(value, width))
            }
        };
        let step = self.step;
        let mut lines = vec![" Repository".to_string()];
        lines.push(if step == NewProjectStep::Url {
            field(true, &clone.url, clone.cursor)
        } else {
            // Past its own step the address is shown without any login part.
            field(false, &redacted_url(&clone.url), 0)
        });
        lines.push(String::new());
        if step != NewProjectStep::Url {
            lines.push(" New folder".into());
            lines.push(field(
                step == NewProjectStep::Path && !self.submitting,
                &self.path,
                self.path_cursor,
            ));
        }
        if step == NewProjectStep::Path && !self.remote {
            let first = self
                .sel
                .saturating_sub(CLONE_SUGGESTION_ROWS.saturating_sub(1));
            for index in first..first + CLONE_SUGGESTION_ROWS {
                lines.push(
                    self.suggestions
                        .get(index)
                        .map(|suggestion| {
                            let marker = if index == self.sel { '\u{25B8}' } else { ' ' };
                            // Folder names are host text: fit whole
                            // graphemes into the cells the row has left.
                            let label = crate::overlay::clip_text(
                                &suggestion.label,
                                PATH_WIDTH.saturating_sub(4),
                            );
                            format!(" {marker} {label}")
                        })
                        .unwrap_or_default(),
                );
            }
        } else if step == NewProjectStep::Name {
            lines.push(String::new());
            lines.push(" Project name".into());
            lines.push(field(!self.submitting, &self.name, self.name_cursor));
        }
        while lines.len() < 4 + PATH_SUGGESTION_ROWS {
            lines.push(String::new());
        }
        lines.push(String::new());
        let summary = self.error.clone().unwrap_or_else(|| {
            if self.submitting {
                return "Cloning on the Workspace host... it opens when done".into();
            }
            match step {
                NewProjectStep::Url => {
                    "HTTPS, SSH or a path on the host; its Git logins are used".into()
                }
                NewProjectStep::Path if self.remote => {
                    "A new folder on the remote host; its parent must exist".into()
                }
                NewProjectStep::Path => "A new folder; its parent must exist".into(),
                NewProjectStep::Name => "Edit the suggested name or accept it".into(),
            }
        });
        lines.push(format!(" {summary}"));
        let footer: Vec<(&str, &str)> = if self.submitting {
            vec![("esc", "hide")]
        } else {
            match step {
                NewProjectStep::Url => vec![
                    ("enter", "continue"),
                    ("shift-tab", "open existing"),
                    ("esc", "cancel"),
                ],
                NewProjectStep::Path if !self.remote => vec![
                    ("enter", "continue"),
                    ("tab", "complete"),
                    ("\u{2191}\u{2193}", "choose"),
                    ("shift-tab", "back"),
                    ("esc", "cancel"),
                ],
                NewProjectStep::Path => vec![
                    ("enter", "continue"),
                    ("shift-tab", "back"),
                    ("esc", "cancel"),
                ],
                NewProjectStep::Name => {
                    vec![("enter", "clone"), ("shift-tab", "back"), ("esc", "cancel")]
                }
            }
        };
        Overlay::with_footer("Clone Repository", lines, &footer)
    }
}

const CLONE_CHECKING: &str = "Still asking the host whether it can clone; press Enter again";
const CLONE_SUGGESTION_ROWS: usize = 4;

/// The folder name Git itself would choose: the last path segment without a
/// trailing `.git`.
fn repository_leaf(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let leaf = trimmed
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    if leaf.is_empty() || leaf == "." || leaf == ".." || leaf.starts_with('-') {
        "repository".into()
    } else {
        leaf.into()
    }
}

/// The address without its login part, for anywhere it is shown again.
fn redacted_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.into();
    };
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    match authority.rsplit_once('@') {
        Some((_, host)) if path.is_empty() => format!("{scheme}://{host}"),
        Some((_, host)) => format!("{scheme}://{host}/{path}"),
        None => url.into(),
    }
}

fn local_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn path_suggestions(input: &str, home: &Path) -> Vec<PathSuggestion> {
    let (display_parent, partial) = input
        .rsplit_once('/')
        .map(|(parent, partial)| (format!("{parent}/"), partial))
        .unwrap_or_else(|| (String::new(), input));
    let expanded_parent = if display_parent.is_empty() {
        std::env::current_dir().ok()
    } else {
        expand_path(&display_parent, home)
    };
    let Some(parent) = expanded_parent else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let partial_lower = partial.to_lowercase();
    let mut matches: Vec<(bool, PathSuggestion)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| partial.starts_with('.') || !name.starts_with('.'))
        .filter(|name| name.to_lowercase().starts_with(&partial_lower))
        .map(|name| {
            let exact_case = name.starts_with(partial);
            (
                exact_case,
                PathSuggestion {
                    label: format!("{name}/"),
                    completed: format!("{display_parent}{name}/"),
                },
            )
        })
        .collect();
    matches.sort_by(|(a_exact, a), (b_exact, b)| {
        b_exact
            .cmp(a_exact)
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
            .then_with(|| a.label.cmp(&b.label))
    });
    matches
        .into_iter()
        .map(|(_, suggestion)| suggestion)
        .collect()
}

fn expand_path(input: &str, home: &Path) -> Option<PathBuf> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if input == "~" {
        return Some(home.to_path_buf());
    }
    if let Some(rest) = input.strip_prefix("~/") {
        return Some(home.join(rest));
    }
    Some(PathBuf::from(input))
}

fn project_name_preview(input: &str, home: &Path) -> Option<String> {
    let path = expand_path(input.trim_end_matches('/'), home)?;
    path.file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn tail_chars(value: &str, width: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    chars[chars.len().saturating_sub(width)..].iter().collect()
}

pub struct ProjectsView {
    pub workspace: String,
    pub items: Vec<ProjectInfo>,
    pub sel: usize,
    query: String,
    query_cursor: usize,
    action_pending: bool,
    confirm_remove: bool,
}

impl ProjectsView {
    pub fn new(workspace: String, items: Vec<ProjectInfo>) -> Self {
        let sel = items.iter().position(|project| project.active).unwrap_or(0);
        ProjectsView {
            workspace,
            items,
            sel,
            query: String::new(),
            query_cursor: 0,
            action_pending: false,
            confirm_remove: false,
        }
    }

    pub fn refresh(&mut self, workspace: String, items: Vec<ProjectInfo>) {
        let keep = self.items.get(self.sel).map(|project| project.id);
        self.workspace = workspace;
        self.items = items;
        self.sel = keep
            .and_then(|id| self.items.iter().position(|project| project.id == id))
            .or_else(|| self.items.iter().position(|project| project.active))
            .unwrap_or(0)
            .min(self.items.len().saturating_sub(1));
        self.keep_selection_visible();
        self.confirm_remove = false;
    }

    fn visible_indices(&self) -> Vec<usize> {
        let needle = self.query.trim().to_lowercase();
        if needle.is_empty() {
            return (0..self.items.len()).collect();
        }
        let names: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, project)| {
                project
                    .name
                    .to_lowercase()
                    .contains(&needle)
                    .then_some(index)
            })
            .collect();
        if !names.is_empty() {
            return names;
        }
        let folders: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, project)| {
                Path::new(&project.root)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.to_lowercase().contains(&needle))
                    .then_some(index)
            })
            .collect();
        if !folders.is_empty() {
            return folders;
        }
        let worktrees: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, project)| {
                project
                    .worktree
                    .as_ref()
                    .is_some_and(|worktree| {
                        worktree.branch.to_lowercase().contains(&needle)
                            || worktree.repository.to_lowercase().contains(&needle)
                    })
                    .then_some(index)
            })
            .collect();
        if !worktrees.is_empty() {
            return worktrees;
        }
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, project)| {
                project
                    .root
                    .to_lowercase()
                    .contains(&needle)
                    .then_some(index)
            })
            .collect()
    }

    fn keep_selection_visible(&mut self) {
        let visible = self.visible_indices();
        if !visible.contains(&self.sel) {
            self.sel = visible.first().copied().unwrap_or(0);
        }
    }

    fn selected(&self) -> Option<&ProjectInfo> {
        if self.visible_indices().contains(&self.sel) {
            self.items.get(self.sel)
        } else {
            None
        }
    }

    fn nav(&mut self, down: bool) {
        let visible = self.visible_indices();
        if visible.is_empty() {
            return;
        }
        let position = visible
            .iter()
            .position(|index| *index == self.sel)
            .unwrap_or(0);
        let next = if down {
            (position + 1) % visible.len()
        } else {
            (position + visible.len() - 1) % visible.len()
        };
        self.sel = visible[next];
        self.confirm_remove = false;
    }

    fn move_selected(&mut self, direction: ProjectMoveDirection) -> ProjectAction {
        if self.selected().is_none() {
            return ProjectAction::Redraw;
        }
        let from = self.sel;
        let to = match direction {
            ProjectMoveDirection::Up => from.checked_sub(1),
            ProjectMoveDirection::Down => (from + 1 < self.items.len()).then_some(from + 1),
            ProjectMoveDirection::Top => (from > 0).then_some(0),
            ProjectMoveDirection::Bottom => {
                (from + 1 < self.items.len()).then_some(self.items.len() - 1)
            }
        };
        let Some(to) = to else {
            return ProjectAction::Redraw;
        };
        let project = self.items[from].id;
        let moved = self.items.remove(from);
        self.items.insert(to, moved);
        self.sel = to;
        self.confirm_remove = false;
        ProjectAction::Move(project, direction)
    }

    pub fn handle(&mut self, input: &[u8]) -> ProjectAction {
        let mut index = 0;
        let mut redraw = false;
        while index < input.len() {
            if input[index] == 0x07 {
                self.action_pending = true;
                index += 1;
                continue;
            }
            let (key, used) = decode_key(input, index);
            index += used.max(1);
            if self.confirm_remove {
                self.confirm_remove = false;
                return if key == LineKey::Char('X') {
                    self.selected()
                        .map(|project| ProjectAction::Remove(project.id))
                        .unwrap_or(ProjectAction::None)
                } else {
                    ProjectAction::Redraw
                };
            }
            let action_key = std::mem::take(&mut self.action_pending);
            match key {
                LineKey::Escape | LineKey::Cancel => return ProjectAction::Close,
                // Find is always focused. Tab is intentionally inert so it
                // cannot strand the modal in a mode where typing is ignored.
                LineKey::Tab => {}
                LineKey::Down => {
                    self.nav(true);
                    redraw = true;
                }
                LineKey::Up => {
                    self.nav(false);
                    redraw = true;
                }
                LineKey::Enter => {
                    if let Some(project) = self.selected() {
                        return ProjectAction::Switch(project.id);
                    }
                }
                LineKey::Char('j' | 'J') if action_key => {
                    return self.move_selected(ProjectMoveDirection::Down)
                }
                LineKey::Char('k' | 'K') if action_key => {
                    return self.move_selected(ProjectMoveDirection::Up)
                }
                LineKey::Char('n' | 'N') if action_key => return ProjectAction::Create,
                LineKey::Char('r' | 'R') if action_key => {
                    if let Some(project) = self.selected() {
                        return ProjectAction::Rename(project.id, project.name.clone());
                    }
                }
                LineKey::Char('x' | 'X')
                    if action_key && self.items.len() > 1 && self.selected().is_some() =>
                {
                    self.confirm_remove = true;
                    return ProjectAction::Redraw;
                }
                LineKey::Char('q' | 'Q') if action_key => return ProjectAction::Close,
                key => {
                    if edit_line(&mut self.query, &mut self.query_cursor, key) {
                        self.keep_selection_visible();
                        self.confirm_remove = false;
                        redraw = true;
                    }
                }
            }
        }
        if redraw {
            ProjectAction::Redraw
        } else {
            ProjectAction::None
        }
    }

    pub fn overlay(&self) -> Overlay {
        let mut shown_query = line_with_cursor(&self.query, self.query_cursor, FILTER_WIDTH);
        shown_query.extend(std::iter::repeat_n(
            ' ',
            FILTER_WIDTH.saturating_sub(shown_query.chars().count()),
        ));
        let visible = self.visible_indices();
        let composer = search_composer(
            "Search projects",
            &shown_query,
            FILTER_WIDTH,
            visible.len(),
            self.items.len(),
        );
        let mut lines = vec![format!("  WORKSPACE  \u{00B7}  {}", self.workspace)];
        lines.extend(composer);
        lines.push(move_button_line());
        lines.push(format!("  PROJECTS  \u{00B7}  {} shown", visible.len()));
        let mut styles = vec![
            OverlayRowStyle::Section,
            OverlayRowStyle::ComposerBorder,
            OverlayRowStyle::ComposerInput,
            OverlayRowStyle::ComposerBorder,
            OverlayRowStyle::Action,
            OverlayRowStyle::Section,
        ];
        let list_start = lines.len();
        let columns = project_columns(&self.items);
        for &index in &visible {
            let project = &self.items[index];
            let selected = if index == self.sel { '\u{25B8}' } else { ' ' };
            lines.push(format!(" {selected}  {}", project_title(project, &columns)));
            lines.push(format!("     {}", project_detail(project, &columns)));
            if index == self.sel {
                styles.push(OverlayRowStyle::CardSelected);
                styles.push(OverlayRowStyle::CardSelectedDetail);
            } else {
                styles.push(OverlayRowStyle::Card);
                styles.push(OverlayRowStyle::CardDetail);
            }
        }
        if visible.is_empty() {
            lines.push("  No Projects match. Keep typing or clear the search.".into());
            lines.push(String::new());
            styles.push(OverlayRowStyle::Card);
            styles.push(OverlayRowStyle::CardDetail);
        }
        let stable_list_rows = self.items.len().max(1) * 2;
        while lines.len() - list_start < stable_list_rows {
            lines.push(String::new());
            styles.push(OverlayRowStyle::Plain);
        }
        let normal_footer = [
            ("enter", "switch"),
            ("\u{2191}\u{2193}", "select"),
            ("^G+n/r/K/J/X", "manage"),
            ("esc", "close"),
        ];
        let footer = if self.confirm_remove {
            vec![("X", "confirm remove"), ("any key", "cancel")]
        } else {
            normal_footer.to_vec()
        };
        let mut stable_width = footer_width(&normal_footer);
        for project in &self.items {
            stable_width = stable_width
                .max(4 + project_title(project, &columns).chars().count())
                .max(5 + project_detail(project, &columns).chars().count());
        }
        for line in &lines[..PROJECT_LIST_START] {
            stable_width = stable_width.max(line.chars().count());
        }
        for line in &mut lines {
            line.extend(std::iter::repeat_n(
                ' ',
                stable_width.saturating_sub(line.chars().count()),
            ));
        }
        Overlay::with_footer("Manage Projects", lines, &footer).with_row_styles(styles)
    }

    pub fn click(&mut self, cols: u16, rows: u16, x: u16, y: u16) -> ProjectAction {
        self.action_pending = false;
        let overlay = self.overlay();
        let Some(row) = overlay.row_at(cols, rows, x, y) else {
            return ProjectAction::Close;
        };
        if row == PROJECT_ACTION_ROW {
            let rect = overlay.geometry(cols, rows);
            let Some(column) = x.checked_sub(rect.x + 2).map(usize::from) else {
                return ProjectAction::None;
            };
            if let Some(direction) = move_button_at(column) {
                return self.move_selected(direction);
            }
            return ProjectAction::None;
        }
        let Some(relative) = row.checked_sub(PROJECT_LIST_START) else {
            return ProjectAction::None;
        };
        let visible = self.visible_indices();
        let Some(&index) = visible.get(relative / 2) else {
            return ProjectAction::None;
        };
        if self.sel == index {
            ProjectAction::Switch(self.items[index].id)
        } else {
            self.sel = index;
            ProjectAction::Redraw
        }
    }
}

/// Column widths shared by every Project row.
struct ProjectColumns {
    name: usize,
    path: usize,
    tabs: usize,
    panes: usize,
}

fn project_columns(items: &[ProjectInfo]) -> ProjectColumns {
    let digits = |value: u32| value.to_string().len();
    ProjectColumns {
        name: items
            .iter()
            .map(|project| project.name.chars().count())
            .max()
            .unwrap_or(0)
            .max(8),
        path: items
            .iter()
            .map(|project| display_path(&project.root).chars().count())
            .max()
            .unwrap_or(0),
        tabs: items.iter().map(|p| digits(p.tabs)).max().unwrap_or(1),
        panes: items.iter().map(|p| digits(p.panes)).max().unwrap_or(1),
    }
}

/// The name padded to the name column, then the state flags.
fn project_title(project: &ProjectInfo, columns: &ProjectColumns) -> String {
    let active = if project.active { "  ACTIVE" } else { "" };
    let attention = if project.attention > 0 {
        format!("  !{} ATTENTION", project.attention)
    } else {
        String::new()
    };
    format!(
        "{:<name$}{active}{attention}",
        project.name,
        name = columns.name
    )
}

/// The path column, the counts right-aligned, then worktree provenance.
fn project_detail(project: &ProjectInfo, columns: &ProjectColumns) -> String {
    let mut detail = format!(
        "{:<path$}  \u{00B7}  {}  \u{00B7}  {}",
        display_path(&project.root),
        crate::sessions::count(project.tabs, "tab", columns.tabs),
        crate::sessions::count(project.panes, "pane", columns.panes),
        path = columns.path
    );
    if let Some(worktree) = &project.worktree {
        let repository = Path::new(&worktree.repository)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&worktree.repository);
        detail.push_str(&format!(
            "  \u{00B7}  \u{2387} {}  \u{00B7}  worktree of {repository}",
            worktree.branch
        ));
    }
    detail
}

/// A root shown the way a prompt would: the home directory becomes `~`.
fn display_path(root: &str) -> String {
    match std::env::var_os("HOME").map(|home| home.to_string_lossy().into_owned()) {
        Some(home) if !home.is_empty() && root == home => "~".into(),
        Some(home) if !home.is_empty() && root.starts_with(&format!("{home}/")) => {
            format!("~{}", &root[home.len()..])
        }
        _ => root.to_string(),
    }
}

fn move_button_line() -> String {
    format!(
        "{}{MOVE_UP_BUTTON}{}{MOVE_DOWN_BUTTON}",
        " ".repeat(MOVE_BUTTON_INDENT),
        " ".repeat(MOVE_BUTTON_GAP)
    )
}

fn move_button_at(column: usize) -> Option<ProjectMoveDirection> {
    let up_end = MOVE_BUTTON_INDENT + MOVE_UP_BUTTON.chars().count();
    if (MOVE_BUTTON_INDENT..up_end).contains(&column) {
        return Some(ProjectMoveDirection::Up);
    }
    let down_start = up_end + MOVE_BUTTON_GAP;
    let down_end = down_start + MOVE_DOWN_BUTTON.chars().count();
    (down_start..down_end)
        .contains(&column)
        .then_some(ProjectMoveDirection::Down)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(id: u64, active: bool) -> ProjectInfo {
        ProjectInfo {
            id: ProjectId(id),
            name: format!("Project {id}"),
            root: format!("/tmp/{id}"),
            tabs: 1,
            panes: 1,
            active,
            attention: 0,
            worktree: None,
        }
    }

    #[test]
    fn directory_picker_preserves_target_and_waits_for_host_validation() {
        for remote in [false, true] {
            let mut view =
                NewProjectView::change_directory(ProjectId(7), "/host/project".into(), remote);
            assert_eq!(view.path, "/host/project");
            assert_eq!(view.directory_project(), Some(ProjectId(7)));
            assert_eq!(
                view.handle(b"\r"),
                NewProjectAction::ChangeDirectory {
                    project: ProjectId(7),
                    root: "/host/project".into()
                }
            );
            assert!(!view.can_close());
            assert_eq!(view.handle(b"\r"), NewProjectAction::Redraw);
            view.reject("Directory is unavailable".into());
            assert!(view.can_close());
            assert_eq!(view.error.as_deref(), Some("Directory is unavailable"));
            assert_eq!(view.handle(b"\x1b"), NewProjectAction::Close);
        }
    }

    #[test]
    fn switch_and_remove_are_explicit() {
        let mut view = ProjectsView::new("Work".into(), vec![project(1, true), project(2, false)]);
        view.handle(b"\x1b[B");
        assert_eq!(view.handle(b"\r"), ProjectAction::Switch(ProjectId(2)));
        assert_eq!(view.handle(b"\x07X"), ProjectAction::Redraw);
        assert_eq!(view.handle(b"X"), ProjectAction::Remove(ProjectId(2)));
    }

    #[test]
    fn move_reorders_the_modal_immediately_and_keeps_selection() {
        let mut view = ProjectsView::new(
            "Work".into(),
            vec![project(1, true), project(2, false), project(3, false)],
        );
        view.handle(b"\x1b[B");
        assert_eq!(
            view.handle(b"\x07K"),
            ProjectAction::Move(ProjectId(2), ProjectMoveDirection::Up)
        );
        assert_eq!(
            view.items
                .iter()
                .map(|project| project.id)
                .collect::<Vec<_>>(),
            [ProjectId(2), ProjectId(1), ProjectId(3)]
        );
        assert_eq!(view.sel, 0);
        assert_eq!(
            view.handle(b"\x07J"),
            ProjectAction::Move(ProjectId(2), ProjectMoveDirection::Down)
        );
        assert_eq!(view.sel, 1);
    }

    #[test]
    fn absolute_moves_preserve_other_projects_and_edges_are_noops() {
        let mut view = ProjectsView::new(
            "Work".into(),
            vec![
                project(1, true),
                project(2, false),
                project(3, false),
                project(4, false),
            ],
        );
        view.sel = 2;
        assert_eq!(
            view.move_selected(ProjectMoveDirection::Top),
            ProjectAction::Move(ProjectId(3), ProjectMoveDirection::Top)
        );
        assert_eq!(
            view.items.iter().map(|p| p.id.0).collect::<Vec<_>>(),
            [3, 1, 2, 4]
        );
        assert_eq!(
            view.move_selected(ProjectMoveDirection::Top),
            ProjectAction::Redraw
        );
        assert_eq!(
            view.move_selected(ProjectMoveDirection::Bottom),
            ProjectAction::Move(ProjectId(3), ProjectMoveDirection::Bottom)
        );
        assert_eq!(
            view.items.iter().map(|p| p.id.0).collect::<Vec<_>>(),
            [1, 2, 4, 3]
        );
        assert_eq!(
            view.move_selected(ProjectMoveDirection::Bottom),
            ProjectAction::Redraw
        );
    }

    #[test]
    fn move_buttons_are_visible_and_clickable() {
        let mut view = ProjectsView::new(
            "Work".into(),
            vec![project(1, true), project(2, false), project(3, false)],
        );
        view.handle(b"\x1b[B");
        let overlay = view.overlay();
        let rect = overlay.geometry(120, 40);
        let button_y = rect.y + 1 + PROJECT_ACTION_ROW as u16;
        let up_x = rect.x + 2 + MOVE_BUTTON_INDENT as u16 + 2;

        assert!(overlay.lines[PROJECT_ACTION_ROW].contains(MOVE_UP_BUTTON));
        assert!(overlay.lines[PROJECT_ACTION_ROW].contains(MOVE_DOWN_BUTTON));
        assert_eq!(
            view.click(120, 40, up_x, button_y),
            ProjectAction::Move(ProjectId(2), ProjectMoveDirection::Up)
        );
        assert_eq!(view.sel, 0);

        let overlay = view.overlay();
        let rect = overlay.geometry(120, 40);
        let down_start = MOVE_BUTTON_INDENT + MOVE_UP_BUTTON.chars().count() + MOVE_BUTTON_GAP;
        let down_x = rect.x + 2 + down_start as u16 + 2;
        assert_eq!(
            view.click(120, 40, down_x, button_y),
            ProjectAction::Move(ProjectId(2), ProjectMoveDirection::Down)
        );
        assert_eq!(view.sel, 1);
    }

    #[test]
    fn project_rows_remain_clickable_below_move_buttons() {
        let mut view = ProjectsView::new("Work".into(), vec![project(1, true), project(2, false)]);
        let overlay = view.overlay();
        let rect = overlay.geometry(120, 40);
        let second_project_y = rect.y + 1 + PROJECT_LIST_START as u16 + 2;

        assert_eq!(
            view.click(120, 40, rect.x + 4, second_project_y),
            ProjectAction::Redraw
        );
        assert_eq!(view.sel, 1);
    }

    #[test]
    fn project_cards_and_search_composer_have_semantic_styles() {
        let mut view = ProjectsView::new(
            "Work".into(),
            vec![project(1, true), project(2, false), project(3, false)],
        );
        view.sel = 1;
        let overlay = view.overlay();
        assert!(overlay.lines[1].contains("Search projects"));
        assert!(overlay.lines[2].contains('\u{203A}'));
        assert_eq!(overlay.row_style_at(1), OverlayRowStyle::ComposerBorder);
        assert_eq!(overlay.row_style_at(2), OverlayRowStyle::ComposerInput);
        assert_eq!(
            overlay.row_style_at(PROJECT_LIST_START),
            OverlayRowStyle::Card
        );
        assert_eq!(
            overlay.row_style_at(PROJECT_LIST_START + 2),
            OverlayRowStyle::CardSelected
        );
        assert_eq!(
            overlay.row_style_at(PROJECT_LIST_START + 4),
            OverlayRowStyle::Card
        );
        assert_eq!(
            overlay.row_style_at(PROJECT_LIST_START + 5),
            OverlayRowStyle::CardDetail
        );
    }

    #[test]
    fn typing_filters_projects_by_name_or_folder_and_enter_switches() {
        let mut frontend = project(1, true);
        frontend.name = "Frontend".into();
        frontend.root = "/work/apps/web-client".into();
        let mut backend = project(2, false);
        backend.name = "Payments API".into();
        backend.root = "/work/services/payments".into();

        let mut by_name = ProjectsView::new("Work".into(), vec![frontend.clone(), backend.clone()]);
        assert_eq!(by_name.handle(b"PAYMENTS API"), ProjectAction::Redraw);
        assert_eq!(by_name.sel, 1);
        assert_eq!(by_name.handle(b"\r"), ProjectAction::Switch(ProjectId(2)));
        let text = by_name.overlay().lines.join("\n");
        assert!(text.contains("Payments API"));
        assert!(!text.contains("Frontend"));

        let mut by_folder = ProjectsView::new("Work".into(), vec![frontend, backend]);
        by_folder.handle(b"web-cli");
        assert_eq!(by_folder.sel, 0);
        assert_eq!(by_folder.handle(b"\r"), ProjectAction::Switch(ProjectId(1)));

        by_folder.handle(b"\x15missing");
        assert_eq!(by_folder.handle(b"\r"), ProjectAction::None);
        assert_eq!(by_folder.handle(b"\t"), ProjectAction::None);
        assert_eq!(by_folder.handle(b"X"), ProjectAction::Redraw);
    }

    #[test]
    fn worktree_cards_show_and_search_repository_provenance() {
        let primary = project(1, true);
        let mut review = project(2, false);
        review.name = "Review".into();
        review.root = "/work/review".into();
        review.worktree = Some(uniterm_proto::WorktreeRegistration {
            project: review.id,
            project_name: review.name.clone(),
            repository: "/work/uniterm".into(),
            path: review.root.clone(),
            branch: "uniterm/review".into(),
            created_head: "0123456789abcdef".into(),
        });
        let mut view = ProjectsView::new("Work".into(), vec![primary, review]);
        view.handle(b"uniterm/review");
        assert_eq!(view.sel, 1);
        let rendered = view.overlay().lines.join("\n");
        assert!(rendered.contains("worktree of uniterm"));
        assert!(rendered.contains("uniterm/review"));
        assert!(!rendered.contains("Project 1"));
    }

    #[test]
    fn lowercase_name_match_outranks_a_common_parent_folder() {
        let mut work = project(1, true);
        work.name = "Work".into();
        work.root = "/home/example/Work/client".into();
        let mut personal = project(2, false);
        personal.name = "Personal".into();
        personal.root = "/home/example/Work/personal".into();
        let mut view = ProjectsView::new("Main".into(), vec![work, personal]);

        assert_eq!(view.handle(b"work"), ProjectAction::Redraw);
        assert_eq!(view.visible_indices(), [0]);
        assert_eq!(view.sel, 0);
    }

    #[test]
    fn filtering_and_tab_keep_modal_geometry_stable() {
        let mut view = ProjectsView::new(
            "Work".into(),
            vec![project(1, true), project(2, false), project(3, false)],
        );
        let before = view.overlay().geometry(120, 40);
        assert_eq!(view.handle(b"project 2"), ProjectAction::Redraw);
        assert_eq!(view.overlay().geometry(120, 40), before);
        assert_eq!(view.handle(b"\t"), ProjectAction::None);
        assert_eq!(view.overlay().geometry(120, 40), before);
    }

    #[test]
    fn new_project_starts_at_home_and_completes_case_insensitively() {
        let home = std::env::temp_dir().join(format!(
            "uniterm-new-project-complete-{}",
            std::process::id()
        ));
        let work = home.join("Work");
        std::fs::create_dir_all(&work).unwrap();
        let mut view = NewProjectView::with_home(home.clone());
        assert_eq!(view.path, "~/");

        view.handle(b"work");
        assert_eq!(view.handle(b"\t"), NewProjectAction::Redraw);
        assert_eq!(view.path, "~/Work/");
        assert_eq!(view.handle(b"\r"), NewProjectAction::Redraw);
        assert_eq!(view.name, "Work");
        assert_eq!(
            view.handle(b"\r"),
            NewProjectAction::Submit {
                name: "Work".into(),
                root: std::fs::canonicalize(&work)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            }
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn new_project_rejects_a_missing_folder_without_closing() {
        let home = std::env::temp_dir().join(format!(
            "uniterm-new-project-missing-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let mut view = NewProjectView::with_home(home.clone());
        view.path = "~/missing".into();
        assert_eq!(view.handle(b"\r"), NewProjectAction::Redraw);
        assert!(view
            .overlay()
            .lines
            .iter()
            .any(|line| line.contains("does not exist")));
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn remote_new_project_preserves_the_host_owned_home_path() {
        let mut view = NewProjectView::for_remote();
        view.path = "~/Work/uniterm".into();
        view.path_cursor = view.path.len();
        assert_eq!(view.handle(b"\r"), NewProjectAction::Redraw);
        assert_eq!(view.name, "uniterm");
        assert_eq!(
            view.handle(b"\r"),
            NewProjectAction::Submit {
                name: "uniterm".into(),
                root: "~/Work/uniterm".into(),
            }
        );
        assert!(view.submitting);
        view.reject("remote folder does not exist".into());
        assert!(!view.submitting);
        assert!(view
            .overlay()
            .lines
            .iter()
            .any(|line| line.contains("remote folder does not exist")));
    }

    #[test]
    fn option_delete_edits_path_and_name_without_closing() {
        let mut view = NewProjectView::with_home(PathBuf::from("/tmp"));
        view.path = "~/Work/Uniterm CLI".into();
        view.path_cursor = view.path.len();
        assert_eq!(view.handle(b"\x1b\x7f"), NewProjectAction::Redraw);
        assert_eq!(view.path, "~/Work/Uniterm ");

        view.step = NewProjectStep::Name;
        view.name = "Uniterm CLI".into();
        view.name_cursor = view.name.len();
        assert_eq!(view.handle(b"\x17"), NewProjectAction::Redraw);
        assert_eq!(view.name, "Uniterm ");
    }

    /// A private home folder, removed when the test ends.
    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "uniterm-clone-ui-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempHome(path.canonicalize().unwrap())
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn type_into(view: &mut NewProjectView, text: &str) {
        view.handle(b"\x15");
        view.handle(text.as_bytes());
    }

    fn text(view: &NewProjectView) -> String {
        view.overlay().lines.join("\n")
    }

    #[test]
    fn clone_derives_the_folder_and_name_and_sends_the_full_new_path() {
        let home = TempHome::new();
        let mut view = NewProjectView::with_home(home.path().to_path_buf());
        view.begin_clone(Some(true));
        assert_eq!(view.overlay().title, "Clone Repository");
        view.handle(b"git@forge.example:team/widgets.git");
        assert_eq!(view.handle(b"\r"), NewProjectAction::Redraw);
        assert!(text(&view).contains("~/widgets"));
        // The suggestion is editable; the name follows the edited folder.
        type_into(&mut view, "~/gadgets");
        assert_eq!(view.handle(b"\r"), NewProjectAction::Redraw);
        assert!(text(&view).contains("gadgets"));
        assert_eq!(
            view.handle(b"\r"),
            NewProjectAction::Clone {
                name: "gadgets".into(),
                root: home.path().join("gadgets").to_string_lossy().into_owned(),
                url: "git@forge.example:team/widgets.git".into(),
            }
        );
        assert!(view.is_cloning() && !view.can_close());
        // Nothing can be edited or submitted twice while the host works, and
        // Escape hides the dialog instead of abandoning the owed result.
        assert_eq!(view.handle(b"x\r"), NewProjectAction::Redraw);
        assert_eq!(view.handle(b"\x1b"), NewProjectAction::Park);
        assert!(view.is_cloning());
    }

    #[test]
    fn clone_refuses_what_the_shared_rule_refuses_and_an_existing_folder() {
        let home = TempHome::new();
        std::fs::create_dir(home.path().join("taken")).unwrap();
        let mut view = NewProjectView::with_home(home.path().to_path_buf());
        view.begin_clone(Some(true));
        for bad in [
            "https://host/team/repo.git?signature=example",
            "https://host/team/repo.git#fragment",
            "",
            "--upload-pack=x",
            "https://user:secret@forge.example/r.git",
        ] {
            type_into(&mut view, bad);
            view.handle(b"\r");
            let shown = text(&view);
            assert!(
                shown.contains(uniterm_proto::validate_clone_url(bad).unwrap_err()),
                "{bad}"
            );
            assert!(shown.contains(" Repository") && !shown.contains("New folder"));
        }
        type_into(&mut view, "/srv/git/my repo.git");
        view.handle(b"\r");
        assert!(text(&view).contains("~/my repo"));
        for (path, ok) in [
            ("relative/dir", false),
            ("~/taken", false),
            ("~/missing/child", false),
            ("~/", false),
            ("~/fresh/", true),
        ] {
            type_into(&mut view, path);
            view.handle(b"\r");
            assert_eq!(text(&view).contains("Project name"), ok, "{path}");
        }
    }

    #[test]
    fn clone_folder_suggestions_fit_the_dialog_in_display_cells() {
        use unicode_width::UnicodeWidthStr as _;
        let home = TempHome::new();
        // Forty wide characters are eighty cells: more than the row holds.
        let wide = "\u{6F22}".repeat(40);
        std::fs::create_dir(home.path().join(&wide)).unwrap();
        std::fs::create_dir(home.path().join("plain")).unwrap();
        let mut view = NewProjectView::with_home(home.path().to_path_buf());
        view.begin_clone(Some(true));
        view.handle(b"[2001:db8::7]:team/widgets.git\r");
        assert!(text(&view).contains("~/widgets"));
        type_into(&mut view, "~/");
        let lines = view.overlay().lines;
        let row = |needle: &str| {
            lines
                .iter()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("no suggestion with {needle:?}: {lines:?}"))
                .clone()
        };
        let clipped = row("\u{6F22}");
        assert!(clipped.width() <= PATH_WIDTH, "{} cells", clipped.width());
        // The clipped row keeps whole characters and uses the room it has.
        assert!(clipped.width() >= PATH_WIDTH - 2);
        assert!(!clipped.contains(&wide));
        // A name that fits is shown unchanged.
        assert!(row("plain").width() < PATH_WIDTH - 2);
    }

    #[test]
    fn a_refused_clone_is_corrected_at_any_step_without_resubmitting() {
        let home = TempHome::new();
        let mut view = NewProjectView::with_home(home.path().to_path_buf());
        view.begin_clone(Some(true));
        view.handle(b"https://forge.example/team/wrong.git\r");
        type_into(&mut view, "~/mine");
        view.handle(b"\r");
        assert!(matches!(view.handle(b"\r"), NewProjectAction::Clone { .. }));
        view.reject("repository not found".into());
        assert!(!view.is_cloning() && view.can_close());
        // Back to the folder: the host's reason is still readable there.
        assert_eq!(view.handle(b"\x1b[Z"), NewProjectAction::Redraw);
        assert!(text(&view).contains("repository not found"));
        assert_eq!(view.handle(b"\x1b[Z"), NewProjectAction::Redraw);
        type_into(&mut view, "https://forge.example/team/right.git");
        view.handle(b"\r");
        // A folder the user typed survives a corrected address.
        assert!(text(&view).contains("~/mine"));
        view.handle(b"\r");
        assert_eq!(
            view.handle(b"\r"),
            NewProjectAction::Clone {
                name: "mine".into(),
                root: home.path().join("mine").to_string_lossy().into_owned(),
                url: "https://forge.example/team/right.git".into(),
            }
        );
    }

    #[test]
    fn remote_clone_leaves_the_host_path_alone_and_waits_for_its_capability() {
        let mut view = NewProjectView::clone_repository(true, None);
        view.handle(b"ssh://git@forge.example/team/api.git\r");
        assert!(text(&view).contains("~/api"));
        view.handle(b"\r");
        // Unknown capability: nothing is sent, so an older host never sees it.
        assert_eq!(view.handle(b"\r"), NewProjectAction::Redraw);
        assert!(!view.is_cloning());
        view.set_clone_support(true);
        assert_eq!(
            view.handle(b"\r"),
            NewProjectAction::Clone {
                name: "api".into(),
                root: "~/api".into(),
                url: "ssh://git@forge.example/team/api.git".into(),
            }
        );
        let mut old = NewProjectView::clone_repository(true, Some(false));
        assert!(text(&old).contains("older"));
        old.handle(b"ssh://git@forge.example/team/api.git\r");
        old.handle(b"\r");
        assert_eq!(old.handle(b"\r"), NewProjectAction::Redraw);
        assert!(!old.is_cloning());
    }

    #[test]
    fn the_open_flow_offers_clone_and_footer_commands_are_clickable() {
        let mut view = NewProjectView::for_remote();
        view.hint_clone_support(Some(true));
        let overlay = view.overlay();
        assert_eq!(overlay.title, "Open Project");
        let (cols, rows) = (100, 30);
        let hit = (0..rows)
            .flat_map(|y| (0..cols).map(move |x| (x, y)))
            .find(|&(x, y)| overlay.footer_key_at(cols, rows, x, y) == Some("shift-tab"))
            .expect("the footer names the clone command");
        assert_eq!(
            view.click(cols, rows, hit.0, hit.1),
            NewProjectAction::Redraw
        );
        assert!(view.is_clone());
        assert_eq!(view.overlay().title, "Clone Repository");
        // Shift-Tab at the first clone step returns to the existing flow.
        view.handle(b"\x1b[Z");
        assert!(!view.is_clone());
        assert_eq!(view.overlay().title, "Open Project");
        // The address is shown without its login once it has been entered.
        assert_eq!(
            redacted_url("ssh://git@forge.example/team/api.git"),
            "ssh://forge.example/team/api.git"
        );
        // Neither a remote flow nor one that starts at the repository step
        // lists this machine's folders, including after switching modes.
        assert!(NewProjectView::clone_repository(false, None)
            .suggestions
            .is_empty());
        assert!(view.suggestions.is_empty());
        let home = TempHome::new();
        std::fs::create_dir(home.path().join("visible")).unwrap();
        let mut local = NewProjectView::build(home.path().to_path_buf(), false, false);
        assert!(local.suggestions.is_empty());
        local.begin_clone(Some(true));
        local.handle(b"\x1b[Z");
        assert_eq!(local.suggestions.len(), 1, "open-existing lists folders");
        assert_eq!(repository_leaf("https://h/a/b.git/"), "b");
        assert_eq!(repository_leaf("host:b.git"), "b");
        assert_eq!(repository_leaf("https://h/"), "h");
    }
}
