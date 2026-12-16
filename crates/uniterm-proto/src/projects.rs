//! Workspace and Project views, worktrees, Panes and detected servers.

use crate::{PaneId, ProjectId};
use serde::{Deserialize, Serialize};

/// One host-owned Workspace shown by the Manage Workspaces surface.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub name: String,
    pub windows: u32,
    pub panes: u32,
    pub projects: u32,
    pub running: bool,
}

/// Which host owns an external entry in one attachment's combined Projects rail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CombinedProjectSource {
    /// The client's originating local Workspace.
    Local,
    /// A saved SSH Server profile and target Workspace on the client machine.
    Remote { profile_id: u64, workspace: String },
}

/// Host badge metadata painted alongside Projects from one server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedServerBadge {
    /// Human-visible server label (for example `Local`, `Build`, or `Build/agents`).
    pub label: String,
    /// Optional single-grapheme icon; defaults to `●` for local or `◆` for remote.
    pub icon: Option<String>,
    /// Optional preset color name or `#rrggbb` hex value.
    pub color: Option<String>,
    /// Whether this host is the client's local machine.
    pub local: bool,
}

/// One external Project card projected into an attachment's combined sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedProjectEntry {
    pub source: CombinedProjectSource,
    pub project: ProjectId,
    pub name: String,
    pub detail: String,
    pub attention: u32,
    pub badge: CombinedServerBadge,
}

/// Attachment-local combined Projects rail projection.
///
/// The attached server injects its own live Projects between `before` and
/// `after`, tagged with `current`, so card positions stay stable across host
/// switches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedProjectsView {
    pub current: CombinedServerBadge,
    pub before: Vec<CombinedProjectEntry>,
    pub after: Vec<CombinedProjectEntry>,
}

/// One Project in a Workspace projection. Tabs are counted within the
/// project, never by their mutable global storage index.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: ProjectId,
    pub name: String,
    pub root: String,
    pub tabs: u32,
    pub panes: u32,
    pub active: bool,
    pub attention: u32,
    /// Durable Git worktree provenance when Uniterm created this Project.
    pub worktree: Option<WorktreeRegistration>,
}

/// Durable identity of a Git worktree owned by one Uniterm Project.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeRegistration {
    /// Stable Workspace-scoped owner used for every later mutation.
    pub project: ProjectId,
    /// Display name captured from the owning Project projection.
    pub project_name: String,
    /// Canonical primary worktree reported first by Git's porcelain list.
    pub repository: String,
    /// Canonical path created for this linked worktree.
    pub path: String,
    /// Short local branch name captured after creation.
    pub branch: String,
    /// Commit checked out when Uniterm registered the worktree.
    pub created_head: String,
}

/// One human or automation operation over the worktree resource lifecycle.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorktreeOperation {
    /// Inspect every registered worktree in the current Workspace.
    List,
    /// Create and register one linked worktree and its Project.
    Add {
        /// Display name and source for the derived `uniterm/<name>` branch.
        name: String,
        /// Any path inside the repository; Git resolves its primary worktree.
        repository: String,
        /// Absolute path that Git should create.
        path: String,
        /// Optional commit-ish checked out into the new branch.
        base: Option<String>,
    },
    /// Revalidate and switch to one worktree Project.
    Open { project: ProjectId },
    /// Remove one worktree through Git before forgetting its Project.
    Remove {
        project: ProjectId,
        /// Permit Git to discard dirty files; the human CLI separately confirms.
        force: bool,
    },
    /// Forget only a worktree that Git proves absent or prunable.
    Cleanup { project: ProjectId },
}

/// Internal runtime form after the core has resolved Workspace-scoped ids.
#[derive(Clone, Debug, Serialize)]
pub enum WorktreeRuntimeOperation {
    /// Perform the blocking Git creation for one already allocated Project id.
    Add {
        registration: WorktreeRegistration,
        base: Option<String>,
    },
    /// Compensate a Git creation that the core could not register as a live
    /// Project. This is internal and never expands the public command surface.
    RollbackAdd { registration: WorktreeRegistration },
    /// Inspect or mutate registrations already resolved by the owning core.
    Inspect {
        action: WorktreeAction,
        registrations: Vec<WorktreeRegistration>,
        force: bool,
    },
}

/// Stable operation label returned by binary and NDJSON clients.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeAction {
    /// Fresh resource inspection.
    List,
    /// Git creation followed by Project registration.
    Add,
    /// Revalidated Project selection.
    Open,
    /// Git removal followed by Project removal.
    Remove,
    /// Stale Git prune followed by Project removal.
    Cleanup,
}

/// Git-authoritative state of one registered worktree.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeState {
    /// Git reports the linked worktree and its path exists.
    Active,
    /// Git no longer reports the registered path.
    Missing,
    /// Git reports an administrative entry eligible for prune.
    Prunable,
}

/// One freshly inspected resource returned to callers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// Durable Uniterm provenance for the inspected resource.
    pub registration: WorktreeRegistration,
    /// Current Git-authoritative lifecycle state.
    pub state: WorktreeState,
    /// Current short branch, which may differ from the creation branch.
    pub current_branch: Option<String>,
    /// Current commit reported by the worktree porcelain record.
    pub head: Option<String>,
    /// Whether tracked or untracked changes make default removal unsafe.
    pub dirty: bool,
}

/// Complete outcome of one lifecycle operation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeResult {
    /// Semantic operation that produced this result.
    pub action: WorktreeAction,
    /// Whether both Git and any required Project projection change succeeded.
    pub accepted: bool,
    /// Human-readable refusal or failure without hiding returned inspection data.
    pub error: Option<String>,
    /// Fresh Git-authoritative resources relevant to the operation.
    pub items: Vec<WorktreeEntry>,
}

/// One live Pane and its stable location in the Workspace hierarchy.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaneInfo {
    /// Stable Pane id accepted by [`crate::ClientMessage::PaneFocus`].
    pub id: PaneId,
    /// Stable id of the owning Project.
    pub project: ProjectId,
    /// Human-readable owning Project name.
    pub project_name: String,
    /// 1-based Tab ordinal within the owning Project.
    pub tab: u32,
    /// Human-readable Tab name, including the generated numbered fallback.
    pub tab_name: String,
    /// 1-based Pane ordinal within the Tab's current layout traversal.
    pub pane: u32,
    /// Whether this is the Workspace's currently focused Pane.
    pub active: bool,
    /// Anchor Pane of the parent Tab, if this Tab belongs to a stack.
    pub stack_parent: Option<PaneId>,
    /// Current arrangement, independent of Pane traversal ordinals.
    pub layout_mode: uniterm_core::layout::PaneLayout,
}

/// One navigation target built from existing authoritative Workspace state.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwitcherEntry {
    /// Stable target and current hierarchy, never a mutable display ordinal.
    pub pane: PaneInfo,
    /// Last cooperatively observed working directory.
    pub cwd: String,
    /// Cached repository branch, without triggering a Git scan.
    pub branch: String,
    /// Provider identity when a live agent owns the Pane.
    pub agent: String,
    /// Reconciled status, rather than an output-volume guess.
    pub status: String,
    /// Bounded recent visible text for an on-demand preview.
    pub preview: String,
}

/// A normalized local server match produced by the runtime-side detector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedDevServer {
    pub label: String,
    pub url: String,
    pub port: u16,
}

/// One live local web server in the Workspace-scoped Observatory projection.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DevServerEntry {
    pub label: String,
    pub url: String,
    pub port: u16,
    pub pane_id: PaneId,
    pub project: ProjectId,
    pub project_name: String,
    pub project_root: String,
    pub tab: u32,
    pub tab_name: String,
    pub pane: u32,
}
