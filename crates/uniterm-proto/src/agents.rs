//! Provider discovery, agent evidence and fleet projections.

use crate::{PaneId, ProjectId, RoleId, RunId};
use serde::{Deserialize, Serialize};
use uniterm_core::AgentStatus;

/// One immutable PATH resolution, scoped to the request's search-path snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct ProviderResolution {
    pub requested: Option<String>,
    pub resolved: Option<(String, String)>,
}

/// One registry provider's on-disk facts, gathered on the agent runtime
/// (PATH stat probes and settings reads never run on the core loop).
#[derive(Clone, Debug)]
pub struct ProviderDiskState {
    /// Registry id (e.g. "claude").
    pub id: String,
    /// Whether the CLI is on `$PATH` right now.
    pub installed: bool,
    pub connector: ConnectorStatus,
}

/// Authority ordering for reconciled agent evidence. Higher-authority signals
/// replace lower-authority ones; permission/question grid evidence may still
/// outrank stale working evidence for safety.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum DetectionAuthority {
    Process,
    Grid,
    Log,
    Osc777,
    KernelExit,
}

/// Origin of the evidence that won agent detection reconciliation.
/// Manifest sources are ordered separately through `precedence`; cooperative
/// and kernel evidence do not come from a manifest at all.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum DetectionSource {
    None,
    Bundled,
    LastKnownGood,
    VerifiedCache,
    LocalOverride,
    Launch,
    Cooperative,
    Kernel,
}

/// Detection surfaces a provider declares. Keeping connector support distinct
/// from process-only recognition prevents a manifest from implying that
/// Uniterm can install a cooperative hook merely because it knows a binary.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum DetectionCapability {
    Process,
    Screen,
    Log,
    Connector,
}

/// Structured explanation for one reconciled detection result.
/// This is carried with the evidence across the runtime seam so the mio core
/// never reads or interprets provider manifests.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DetectionProvenance {
    pub source: DetectionSource,
    pub manifest_version: Option<String>,
    pub matched_rule: Option<String>,
    pub confidence: Option<u8>,
    pub dwell_ms: Option<u64>,
    pub precedence: u8,
    pub capabilities: Vec<DetectionCapability>,
    pub evidence_timestamp_ms: u64,
    pub invocation_pid: Option<i32>,
}

impl DetectionProvenance {
    /// Provenance for an observation that does not originate in a detection
    /// manifest, such as launch, OSC 777, or kernel process exit.
    pub fn direct(source: DetectionSource, timestamp_ms: u64, invocation_pid: Option<i32>) -> Self {
        Self {
            source,
            manifest_version: None,
            matched_rule: None,
            confidence: None,
            dwell_ms: None,
            precedence: u8::MAX,
            capabilities: Vec::new(),
            evidence_timestamp_ms: timestamp_ms,
            invocation_pid,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentDetectionInfo {
    pub pane: PaneId,
    pub project: ProjectId,
    pub tab: u32,
    pub agent: Option<String>,
    pub status: AgentStatus,
    pub authority: DetectionAuthority,
    pub evidence: String,
    pub foreground_pid: Option<i32>,
    pub provenance: DetectionProvenance,
    /// Invocation-scoped details of the live binding (empty when none).
    #[serde(default)]
    pub details: uniterm_core::AgentDetails,
    /// The answerable waiting item for this invocation, if any.
    #[serde(default)]
    pub waiting: Option<u64>,
}

/// The reach of a bulk agent action. The session is the workspace unit today;
/// finer scopes ride the same field, so adding one is additive, not a wire
/// migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopScope {
    /// Every Project, Tab, and Pane in this Workspace.
    Workspace,
    /// Every Tab and Pane owned by one Project.
    Project(ProjectId),
    /// One Tab (0-based ordinal within the active Project).
    Tab(u32),
    /// Compatibility spelling for older clients. New clients send Workspace.
    Session,
    /// Compatibility spelling for older clients. New clients send Tab.
    Window(u32),
}

/// Where the Manage Agents modal starts an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaunchTarget {
    /// Type the launch command into the focused pane's shell.
    CurrentPane,
    /// Split a new pane in the active window (the New Task pattern).
    NewPane,
    /// Open a new window (tab) running the agent.
    NewWindow,
    /// A new child Tab under the launch anchor, preserving background focus.
    NewStack,
}

/// Connector (notify-hook) state for one provider, shown in Manage Agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectorStatus {
    /// The provider's notify hook is installed; OSC 777 status flows live.
    Installed,
    /// The provider supports a notify hook but it is not installed.
    NotInstalled,
    /// This provider has no notify hook to install (status via fallbacks).
    Unsupported,
    /// Our hook is installed but differs from what this build would write,
    /// so newer signals (for example notification details) are missing.
    /// Refreshed by the saved update policy or `ut agent connector install AGENT`.
    Outdated,
}

/// One provider row in the Manage Agents snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentInfo {
    /// Registry id (e.g. "claude").
    pub id: String,
    /// Display name (e.g. "Claude Code").
    pub name: String,
    /// The CLI command that launches it.
    pub command: String,
    /// Whether the CLI is on `$PATH` right now.
    pub installed: bool,
    pub connector: ConnectorStatus,
    /// How many panes in this session are running this agent.
    pub running: u32,
}

/// One agent pane in the Observatory fleet snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FleetEntry {
    /// Agent id (e.g. "claude").
    pub agent: String,
    pub status: AgentStatus,
    pub pane_id: PaneId,
    pub project: ProjectId,
    pub project_name: String,
    /// 1-based Tab ordinal within the Project.
    pub tab: u32,
    pub tab_name: String,
    /// 1-based window and pane ordinals, for locating the pane.
    pub window: u32,
    pub pane: u32,
    pub authority: DetectionAuthority,
    pub evidence: String,
    /// Active native run and role for this Pane, when it owns the live turn.
    pub run: Option<RunId>,
    pub role: Option<RoleId>,
    pub role_name: Option<String>,
    /// Invocation-scoped session, notification, permission, and loop details
    /// (`docs/06-agentic-supervision.md`).
    #[serde(default)]
    pub details: uniterm_core::AgentDetails,
    /// The answerable waiting item for this invocation, if any.
    #[serde(default)]
    pub waiting: Option<u64>,
    /// Delegated answering is armed for this Pane's current invocation.
    #[serde(default)]
    pub delegated: bool,
}

/// One bounded, explicitly requested global instruction/configuration preview.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentConfigFile {
    pub label: String,
    pub path: String,
    pub exists: bool,
    pub preview: String,
    pub truncated: bool,
    pub error: Option<String>,
}
