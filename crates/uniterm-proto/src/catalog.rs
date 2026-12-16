//! Durable Workspace definitions, validation and import compatibility.

use crate::{FileSort, ProjectId, SplitDir, WorktreeRegistration};
use serde::{Deserialize, Serialize};

/// Lightweight durable Workspace state used after an intentional stop.
///
/// Terminal content, commands, agents, processes, and detected servers are
/// deliberately absent. Reviving this definition creates fresh shell Panes
/// in each Tab's remembered split layout at its Project root.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceDefinition {
    pub version: u32,
    pub active_project: ProjectId,
    /// Whether the Agents rail includes every Project instead of only active.
    #[serde(default = "WorkspaceDefinition::default_scope_workspace")]
    pub agent_scope_workspace: bool,
    /// Whether Web Servers includes every Project instead of only active.
    #[serde(default = "WorkspaceDefinition::default_scope_workspace")]
    pub server_scope_workspace: bool,
    /// File ordering survives both clean stop and crash recovery.
    #[serde(default)]
    pub file_sort: FileSort,
    pub projects: Vec<WorkspaceProjectDefinition>,
}

impl WorkspaceDefinition {
    // Old catalogs without a saved choice use the same scope as new Workspaces.
    // Explicit saved false values still restore the user's Project selection.
    const fn default_scope_workspace() -> bool {
        true
    }

    pub const VERSION: u32 = 2;

    const LEGACY_SINGLE_PANE_VERSION: u32 = 1;

    pub fn is_valid(&self) -> bool {
        matches!(
            self.version,
            Self::LEGACY_SINGLE_PANE_VERSION | Self::VERSION
        ) && !self.projects.is_empty()
            && self.projects.iter().all(|project| {
                !project.tabs.is_empty() && project.tabs.iter().all(|tab| tab.layout.is_valid())
            })
    }

    pub fn tab_count(&self) -> usize {
        self.projects.iter().map(|project| project.tabs.len()).sum()
    }
}

/// State-directory child containing append-only Workspace definition logs.
pub const WORKSPACE_CATALOG_DIR: &str = "workspaces";

/// Maximum byte length of a Workspace name used in socket and state paths.
/// Keeping this short leaves room under macOS's small Unix-socket path limit.
pub const MAX_WORKSPACE_NAME_BYTES: usize = 64;

/// Machine config key used by every front end to choose the Workspace used
/// when no explicit name is supplied.
pub const DEFAULT_WORKSPACE_KEY: &str = "default-workspace";

/// Why a Workspace name cannot safely become a socket or state-file key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceNameError {
    Empty,
    TooLong,
    SurroundingWhitespace,
    UnsafeCharacter,
    TraversalComponent,
}

impl std::fmt::Display for WorkspaceNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            WorkspaceNameError::Empty => "must not be empty",
            WorkspaceNameError::TooLong => "must be at most 64 bytes",
            WorkspaceNameError::SurroundingWhitespace => "must not start or end with whitespace",
            WorkspaceNameError::UnsafeCharacter => {
                "may contain only ASCII letters, digits, '.', '-', and '_'"
            }
            WorkspaceNameError::TraversalComponent => "must not be '.' or '..'",
        };
        f.write_str(message)
    }
}

impl std::error::Error for WorkspaceNameError {}

/// Validate the one canonical Workspace identity accepted at every path boundary.
/// Restricting the alphabet prevents separators and platform-specific path tricks.
pub fn validate_workspace_name(name: &str) -> Result<(), WorkspaceNameError> {
    if name.is_empty() {
        return Err(WorkspaceNameError::Empty);
    }
    if name.len() > MAX_WORKSPACE_NAME_BYTES {
        return Err(WorkspaceNameError::TooLong);
    }
    if name != name.trim() {
        return Err(WorkspaceNameError::SurroundingWhitespace);
    }
    if matches!(name, "." | "..") {
        return Err(WorkspaceNameError::TraversalComponent);
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(WorkspaceNameError::UnsafeCharacter);
    }
    Ok(())
}

/// Keep Git's normal host credentials and repository transports. In particular,
/// input from a form must never select an executable remote helper or a Git option.
pub fn validate_clone_url(url: &str) -> Result<(), &'static str> {
    let invalid = "Enter an HTTPS, SSH or Git repository URL, an SSH host:path, or an absolute repository path";
    if url.is_empty()
        || url.len() > 8192
        || url.starts_with('-')
        || url.chars().any(char::is_control)
    {
        return Err(invalid);
    }
    if url.starts_with('/') || url.starts_with("~/") {
        return Ok(());
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git" | "file") || rest.is_empty() {
            return Err(invalid);
        }
        // Git persists the original address as remote.origin.url. A signed
        // web link can also leak its query through the suggested Project name.
        if matches!(scheme, "http" | "https") && rest.contains(['?', '#']) {
            return Err("Use the repository clone URL without a query or fragment");
        }
        let host = rest.split('/').next().unwrap_or_default();
        if scheme != "file"
            && (host.rsplit('@').next().unwrap_or("").is_empty()
                || rest.chars().any(char::is_whitespace))
        {
            return Err(invalid);
        }
        if let Some((login, _)) = host.rsplit_once('@') {
            if scheme != "ssh" || login.contains(':') {
                return Err("Use a repository URL without embedded credentials and configure Git authentication on the Workspace host");
            }
        }
        return Ok(());
    }
    // Git reads a leading `[` or any `@[` as a bracketed SSH host, so these
    // forms are judged by the address rule alone and never as `host:path`.
    if url.starts_with('[') || url.contains("@[") {
        return if scp_ipv6_address(url) {
            Ok(())
        } else {
            Err(invalid)
        };
    }
    if let Some((host, path)) = url.split_once(':') {
        // A bracketed host belongs to the address rule above alone, so a
        // malformed one is refused here. The path may still hold brackets.
        if !host.is_empty()
            && !host.contains(['/', '[', ']'])
            && !host.chars().any(char::is_whitespace)
            && !path.is_empty()
            && !path.starts_with(':')
        {
            return Ok(());
        }
    }
    Err(invalid)
}

/// Git's SSH `[address]:path` form with an optional `user@`. The first colon
/// is inside the brackets, so the plain `host:path` rule cannot read it. Only
/// a literal IPv6 address is accepted there: the brackets never carry a port,
/// an option or a remote helper name.
fn scp_ipv6_address(url: &str) -> bool {
    let rest = match url.split_once("@[") {
        Some((user, rest)) => {
            let plain = |c: char| !c.is_whitespace() && !matches!(c, ':' | '/' | '@' | '[');
            if user.is_empty() || !user.chars().all(plain) {
                return false;
            }
            rest
        }
        None => match url.strip_prefix('[') {
            Some(rest) => rest,
            None => return false,
        },
    };
    rest.split_once("]:").is_some_and(|(address, path)| {
        address.parse::<std::net::Ipv6Addr>().is_ok() && !path.is_empty() && !path.starts_with(':')
    })
}

#[cfg(test)]
mod clone_url_tests {
    use super::validate_clone_url;

    #[test]
    fn scp_style_ipv6_is_accepted_with_and_without_a_user() {
        for url in [
            "[::1]:repo.git",
            "[2001:db8::7]:/srv/git/team/widgets.git",
            "git@[2001:db8::7]:team/widgets.git",
            "deploy.bot@[fe80::1]:path with spaces/r",
            "[::ffff:192.0.2.1]:r",
            // Brackets stay legal in the remote path of either form.
            "[::1]:team/[archive]/r.git",
            "git@code.example:team/[archive]/r.git",
            "code.example:[r]",
        ] {
            assert!(validate_clone_url(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn bracketed_forms_that_are_not_an_address_and_a_path_stay_refused() {
        for url in [
            "[::1]",
            "[::1]:",
            "[::1]::helper",
            "[]:repo",
            "[host]:repo",
            "[host:22]:repo",
            "[bad:addr]:repo",
            "[bad]:repo",
            "bad]:repo",
            "git@[bad:addr]:repo",
            "git@[bad]:repo",
            "git@bad]:repo",
            "[::1]x:repo",
            "host:secret@[::1]:repo",
            "git@host:team/a@[::1]:repo",
            "x[::1]:repo",
            "[::1%eth0]:repo",
            "[-oProxyCommand=x]:repo",
            "[::1]repo",
            "[::1:repo",
            "@[::1]:repo",
            "user:secret@[::1]:repo",
            "us er@[::1]:repo",
            "a/b@[::1]:repo",
            "a@b@[::1]:repo",
            "-u@[::1]:repo",
            "ext::sh@[::1]:repo",
            "[::1]:repo\narg",
        ] {
            assert!(validate_clone_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn ordinary_addresses_and_refusals_are_unchanged() {
        for url in [
            "https://github.com/o/r.git",
            "http://code.example/r",
            "ssh://git@gitlab.com:2222/o/r.git",
            "ssh://git@[::1]:2222/o/r.git",
            "git://code.example/r",
            "git@code.example:o/r.git",
            "code.example:r",
            "file:///tmp/repo",
            "/path with spaces/repo",
            "~/src/repo",
        ] {
            assert!(validate_clone_url(url).is_ok(), "{url}");
        }
        for url in [
            "",
            "relative/repo",
            "--upload-pack=other",
            "-oProxyCommand=x:repo",
            "ext::sh -c id",
            "fd::3",
            "helper::https://host/r",
            "foreign://untrusted/a",
            "https://user:token@host/repo",
            "https://token@host/repo",
            "ssh://user:secret@host/repo",
            "https://host/r.git?signature=example",
            "https://host/r.git#fragment",
            "https://host/\narg",
            "host name:repo",
            "host::repo",
            ":repo",
            "host:",
        ] {
            assert!(validate_clone_url(url).is_err(), "{url}");
        }
    }
}

/// Read the last valid default Workspace assignment from config text.
/// Invalid hand-edited names are ignored before they can reach a path boundary.
pub fn configured_default_workspace(text: &str) -> Option<String> {
    text.lines().rev().find_map(|raw| {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if key.trim() != DEFAULT_WORKSPACE_KEY {
            return None;
        }
        let value = value
            .trim()
            .split_once(" #")
            .map_or(value.trim(), |(value, _)| value.trim())
            .trim_matches('"');
        validate_workspace_name(value)
            .is_ok()
            .then(|| value.to_string())
    })
}

/// Replace every default Workspace assignment with one canonical value while
/// retaining comments, unknown keys, and all unrelated settings.
pub fn merge_default_workspace(text: &str, name: &str) -> String {
    let mut output = String::new();
    let mut replaced = false;
    for raw in text.lines() {
        let is_preference = raw
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == DEFAULT_WORKSPACE_KEY);
        if is_preference {
            if !replaced {
                output.push_str(DEFAULT_WORKSPACE_KEY);
                output.push_str(" = ");
                output.push_str(name);
                output.push('\n');
                replaced = true;
            }
        } else {
            output.push_str(raw);
            output.push('\n');
        }
    }
    if !replaced {
        if !output.is_empty() && !output.ends_with("\n\n") {
            output.push('\n');
        }
        output.push_str(DEFAULT_WORKSPACE_KEY);
        output.push_str(" = ");
        output.push_str(name);
        output.push('\n');
    }
    output
}

/// Encode a Workspace name as a path-safe, reversible UTF-8 hex key.
pub fn workspace_catalog_key(name: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut key = String::with_capacity(name.len() * 2);
    for byte in name.as_bytes() {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 0x0f) as usize] as char);
    }
    key
}

/// Decode a path-safe Workspace catalog key back to its original name.
pub fn workspace_name_from_catalog_key(key: &str) -> Option<String> {
    if key.is_empty() || !key.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(key.len() / 2);
    for pair in key.as_bytes().chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        bytes.push(((hi << 4) | lo) as u8);
    }
    String::from_utf8(bytes).ok()
}

/// One remembered Project, including its root and ordered Tabs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceProjectDefinition {
    pub id: ProjectId,
    pub name: String,
    pub root: String,
    /// Worktree provenance survives a clean stop without retaining Pane state.
    #[serde(default)]
    pub worktree: Option<WorktreeRegistration>,
    pub active_tab: usize,
    pub tabs: Vec<WorkspaceTabDefinition>,
}

/// One remembered Tab. A missing name retains the ordinary numbered label.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceTabDefinition {
    /// Keep the secondary row for the original stack member after its children close.
    #[serde(default)]
    pub stack_expanded: bool,

    /// Project-relative parent ordinal, independent of restored Pane ids.
    #[serde(default)]
    pub parent_tab: Option<u32>,
    /// Pane arrangement independent of the remembered split tree.
    #[serde(default)]
    pub layout_mode: uniterm_core::layout::PaneLayout,

    pub name: Option<String>,
    /// Anonymous split geometry. Each leaf becomes one fresh shell Pane.
    #[serde(default)]
    pub layout: WorkspaceLayoutDefinition,
}

/// Pane-free split geometry retained across an intentional Workspace stop.
///
/// Leaves carry no process, terminal content, working directory, or Pane id.
/// Split ratios use fixed-point ten-thousandths so catalog JSON remains stable
/// and exactly comparable without serializing floating-point values.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorkspaceLayoutDefinition {
    /// One fresh shell Pane.
    #[default]
    Pane,
    /// Two child layouts separated in `dir`.
    Split {
        dir: SplitDir,
        /// Fraction assigned to `first`, in ten-thousandths.
        first_ratio: u16,
        first: Box<WorkspaceLayoutDefinition>,
        second: Box<WorkspaceLayoutDefinition>,
    },
}

impl WorkspaceLayoutDefinition {
    /// Maximum fresh Panes one remembered Tab may create during restore.
    pub const MAX_PANES: usize = 64;

    /// Count anonymous Pane leaves, rejecting malformed or excessive trees.
    pub fn pane_count(&self) -> Option<usize> {
        match self {
            WorkspaceLayoutDefinition::Pane => Some(1),
            WorkspaceLayoutDefinition::Split {
                first_ratio,
                first,
                second,
                ..
            } => {
                if !(1..10_000).contains(first_ratio) {
                    return None;
                }
                let panes = first.pane_count()?.checked_add(second.pane_count()?)?;
                (panes <= Self::MAX_PANES).then_some(panes)
            }
        }
    }

    /// Whether the tree can safely be recreated as fresh Panes.
    pub fn is_valid(&self) -> bool {
        self.pane_count().is_some()
    }
}

/// A Desktop Workspace reduced to the durable hierarchy Uniterm CLI can
/// faithfully recreate. Runtime processes, Pane contents, and layouts are
/// deliberately absent.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedWorkspace {
    pub source_id: String,
    pub projects: Vec<ImportedProject>,
}

/// One imported Project and its fresh Tabs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedProject {
    pub source_id: String,
    pub name: String,
    pub root: String,
    pub tabs: Vec<ImportedTab>,
}

/// A Tab needs only its optional user-given name. The target creates one fresh
/// shell Pane at the owning Project root.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedTab {
    pub name: Option<String>,
}

/// Whether an import replaces only a freshly-created bootstrap hierarchy or
/// adds missing Projects and Tabs without modifying existing ones.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorkspaceImportMode {
    Fresh,
    Merge,
}
