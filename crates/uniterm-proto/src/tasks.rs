//! Task launches, queries and paginated results.

use crate::{
    ArtifactEntry, FleetEntry, LaunchTarget, RoleProviderSelection, RunEntry, WaitingEntry,
};
use serde::{Deserialize, Serialize};

/// One provider-neutral task launch, shared by the TUI and control API.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TaskLaunchRequest {
    pub prompt: String,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub workflow: Option<String>,
    pub relay: bool,
    pub role_providers: Vec<RoleProviderSelection>,
    pub options: TaskLaunchOptions,
}

/// Explicit optional launch choices shared by human and automation clients.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TaskLaunchOptions {
    pub save: bool,
    pub target: Option<LaunchTarget>,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub source_task: Option<u64>,
}

/// Provider-declared options, never inferred from a provider name by the UI.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskProviderOptions {
    pub id: String,
    pub model: bool,
    pub profile: bool,
}

/// Maximum summaries returned by either the attach or control protocol.
pub const TASK_PAGE_SIZE: usize = 32;
/// Pull-based detail keeps any one reply below transport backpressure limits.
pub const TASK_DETAIL_CHUNK_SIZE: usize = 32 * 1024;

/// Global task filtering precedes pagination so older records remain reachable.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(default)]
pub struct TaskQuery {
    /// Echoed generation lets a client discard replies to superseded searches.
    pub generation: u64,
    /// Keep this selection visible when live sorting moves it to another page.
    pub selected: Option<u64>,
    pub offset: usize,
    pub search: String,
    /// Zero is all, one active, two planned, three finished.
    pub filter: u8,
    pub project_only: bool,
    pub recent: bool,
}

/// A byte range from one JSON-encoded TaskEntry; no durable text is truncated.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskDetailChunk {
    pub id: u64,
    pub offset: usize,
    pub total: usize,
    pub revision: u64,
    pub bytes: Vec<u8>,
    /// True when the completed transfer should open a new-task draft.
    pub compose: bool,
}

/// One task in the task-management snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskEntry {
    pub id: u64,
    pub title: String,
    pub status: uniterm_core::TaskStatus,
    /// Free-form notes shown in the task manager's detail pane.
    pub notes: String,
    pub context: uniterm_core::tasks::TaskContext,
    pub updated: u64,
    pub project_name: Option<String>,
    pub active_project: bool,
    pub run: Option<RunEntry>,
    pub agents: Vec<FleetEntry>,
    pub artifacts: Vec<ArtifactEntry>,
    pub waiting: Vec<WaitingEntry>,
}
