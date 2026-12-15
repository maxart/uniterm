//! Workflow and relay launches, run history, artifacts and supervision queues.

use crate::{
    ArtifactId, ArtifactKind, PaneId, ProjectId, RoleId, RoleProviderSelection, RunId,
    WorktreeResult,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum OrchestrationKind {
    #[serde(rename = "workflow", alias = "Workflow")]
    Workflow,
    #[serde(rename = "relay", alias = "Relay")]
    Relay,
}

/// Provider-neutral launch vocabulary shared by interactive and automation
/// entry points. Provider ids remain opaque strings until server resolution.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrchestrationLaunch {
    pub kind: OrchestrationKind,
    /// Required for workflows and ignored for relays.
    pub template: Option<String>,
    pub goal: String,
    /// Global fallback provider. `None` selects the first installed provider.
    pub provider: Option<String>,
    /// Explicit role choices overriding `provider`.
    #[serde(default)]
    pub role_providers: Vec<RoleProviderSelection>,
    /// Optional exact Project name or canonical root in the named Workspace.
    /// `None` selects that Workspace's active Project.
    pub project: Option<String>,
}

/// Provider-neutral request to isolate a child of one active native run.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunForkRequest {
    pub parent: RunId,
    /// Display name and source for the derived worktree branch.
    pub name: String,
    /// Absolute path that Git should create.
    pub path: String,
    /// Optional commit-ish checked out into the new branch.
    pub base: Option<String>,
}

/// Complete outcome of worktree creation plus child orchestration launch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunForkResult {
    pub parent: RunId,
    /// Present only after the child has fresh Panes, roles, and activations.
    pub child: Option<RunId>,
    pub worktree: WorktreeResult,
}

/// One provider-neutral artifact declared by a completion submission or
/// workflow template before filesystem authority validates it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactClaim {
    /// Semantic class retained after runtime validation.
    pub kind: ArtifactKind,
    /// User-declared path, resolved only by the runtime inside its Project.
    pub path: String,
}

/// Runtime-authoritative file facts returned after canonical Project-scoped
/// validation and bounded streaming SHA-256 hashing.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactObservation {
    /// Semantic class copied from the validated claim.
    pub kind: ArtifactKind,
    /// Canonical normalized Project-relative path.
    pub path: String,
    /// Lowercase SHA-256 of the bytes read by the runtime.
    pub digest: String,
    /// Number of bytes included in `digest`.
    pub size: u64,
}

/// One current Artifact path assigned to an operating-system watch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactWatchEntry {
    /// Stable identity returned instead of copying path metadata on events.
    pub artifact: ArtifactId,
    /// Canonical Project-relative path previously accepted by the ledger.
    pub path: String,
}

/// Complete event-driven watch ownership for one Project.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactWatchProject {
    /// Project whose root bounds every entry.
    pub project: ProjectId,
    /// Authoritative root resolved on the runtime before watch registration.
    pub root: String,
    /// Current non-superseded paths, bounded by the ledger cap.
    pub artifacts: Vec<ArtifactWatchEntry>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubmissionStatus {
    Done,
    NeedsInput,
    Failed,
}

/// Human action applied to one Workspace waiting item.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum WaitingAction {
    Focus,
    Answer,
    Dismiss,
    Stop,
    Resume,
    Rollback,
    /// Approve only a recognized live permission dialog.
    Approve,
}

/// One role in a run-graph inspection response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunRoleEntry {
    /// Stable role identity.
    pub id: RoleId,
    /// Provider-neutral role name.
    pub name: String,
    /// Stable Pane reserved for this role.
    pub pane: PaneId,
    /// Provider registry identity selected for this role.
    pub provider: String,
    /// Latest public activation, whether live or closed.
    pub activation: Option<uniterm_core::RunActivation>,
}

/// One native run with direct parent, child, Pane, and role relationships.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunEntry {
    /// Stable run identity.
    pub id: RunId,
    /// Delegating run, or `None` for a root.
    pub parent: Option<RunId>,
    /// Retained children in creation order.
    pub children: Vec<RunId>,
    /// Project that owns the run's effects.
    pub project: ProjectId,
    /// Provider-neutral orchestration shape.
    pub kind: uniterm_core::RunKind,
    /// Durable Task associated with this run.
    pub task_id: u64,
    /// Bounded human-readable task title.
    pub title: String,
    /// Current lifecycle state.
    pub status: uniterm_core::RunStatus,
    /// Terminal summary, when the run has closed.
    pub outcome: Option<String>,
    /// Stable Panes reserved by the run.
    pub panes: Vec<PaneId>,
    /// Roles in orchestration order.
    pub roles: Vec<RunRoleEntry>,
}

/// Wire projection of one retained typed artifact record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactEntry {
    /// Stable Artifact identity.
    pub id: ArtifactId,
    /// Canonical Project owner.
    pub project: ProjectId,
    /// Run that produced the observation.
    pub producer_run: RunId,
    /// Role that produced the observation.
    pub producer_role: RoleId,
    /// Provider-neutral semantic class.
    pub kind: ArtifactKind,
    /// Canonical normalized Project-relative path.
    pub path: String,
    /// Lowercase SHA-256 digest of the last available observation.
    pub digest: String,
    /// Bytes represented by `digest`.
    pub size: u64,
    /// Current availability or replacement state.
    pub status: uniterm_core::ArtifactStatus,
    /// Prior identity at the same path, when retained.
    pub supersedes: Option<ArtifactId>,
}

/// Wire projection of one active human-attention item.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WaitingEntry {
    pub id: u64,
    pub pane: PaneId,
    pub kind: uniterm_core::WaitingKind,
    pub summary: String,
    pub agent: Option<String>,
    /// None for a Workspace-owned assistant outside the Project hierarchy.
    pub project: Option<ProjectId>,
    pub project_name: String,
    pub tab: u32,
}

/// Wire projection of one armed delegation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelegationEntry {
    pub pane: PaneId,
    pub agent: String,
    /// Invocation the arm is scoped to; answers never leak across it.
    #[serde(default)]
    pub invocation: Option<i32>,
    /// Milliseconds timestamp of the arm, for audit display.
    pub armed_at_ms: u64,
    /// Approvals typed within the current hourly window.
    pub answers_used: u16,
    /// Approvals still permitted within the current hourly window.
    /// Meaningless while `unlimited` is set.
    pub answers_remaining: u16,
    /// Reserved for wire compatibility; per-pane delegation is always bounded.
    #[serde(default)]
    pub unlimited: bool,
}

/// Wire projection of one queued human instruction.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstructionEntry {
    pub id: u64,
    pub pane: PaneId,
    pub invocation: i32,
    pub author: uniterm_core::InstructionAuthor,
    pub created_sequence: u64,
    pub policy: uniterm_core::InstructionPolicy,
    pub state: uniterm_core::InstructionState,
    pub text: String,
    pub agent: Option<String>,
    /// None for a Workspace-owned assistant outside the Project hierarchy.
    pub project: Option<ProjectId>,
    pub project_name: String,
    pub tab: u32,
}
