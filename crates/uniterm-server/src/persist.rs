//! Session persistence: atomic snapshots of the session tree (the built-in
//! resurrect/continuum, `docs/05`). It persists structure, per-pane cwd, and
//! resolved grapheme-aware grid and scrollback lines.
//!
//! Q2 decision: a bincode snapshot file written atomically (temp + rename), plus
//! a custom append-only event log. No rusqlite for now.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar as _;
use uniterm_core::{Attrs, Color, LayoutNode, PaneId, ProjectId, StoredCell, StoredLine};
pub use uniterm_proto::checkpoint::{AgentLaunchSnap, PaneSnap, ProjectSnap, Snapshot, WinSnap};

/// Current snapshot schema version (bump on incompatible changes).
/// v15: Persist the Workspace assistant separately from Project Tabs.
/// v14: Retain the secondary row when a stack has only its original Tab.
/// v13: Retain pane display layouts and tab stack ancestry.
/// v12: Checkpoint the typed artifact ledger with its own event cursor.
/// v11: Checkpoint the native run graph with its own applied event cursor.
/// v10: Retain the last event-log sequence included by this checkpoint.
/// v9: Persist extended underline colours alongside the existing cell styles.
/// v8: Panes retain their launch arguments and provider-owned native resume
/// profile, so restore does not have to infer process identity from chrome.
const VERSION: u32 = uniterm_proto::checkpoint::SNAPSHOT_VERSION;

/// Max scrollback+screen lines persisted per pane (bounds the snapshot size).
pub const CONTENT_LINE_CAP: usize = 1000;

#[derive(Deserialize, Serialize)]
struct LegacyWinSnapV12 {
    project: ProjectId,
    layout: LayoutNode,
    active: PaneId,
    zoomed: Option<PaneId>,
    name: Option<String>,
    panes: Vec<PaneSnap>,
}

impl From<LegacyWinSnapV12> for WinSnap {
    fn from(window: LegacyWinSnapV12) -> Self {
        Self {
            stack_expanded: false,
            stack_parent: None,
            layout_mode: Default::default(),
            project: window.project,
            layout: window.layout,
            active: window.active,
            zoomed: window.zoomed,
            name: window.name,
            panes: window.panes,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct LegacyWinSnapV13 {
    stack_parent: Option<PaneId>,
    layout_mode: uniterm_core::layout::PaneLayout,
    project: ProjectId,
    layout: LayoutNode,
    active: PaneId,
    zoomed: Option<PaneId>,
    name: Option<String>,
    panes: Vec<PaneSnap>,
}

impl From<LegacyWinSnapV13> for WinSnap {
    fn from(window: LegacyWinSnapV13) -> Self {
        Self {
            stack_expanded: false,
            stack_parent: window.stack_parent,
            layout_mode: window.layout_mode,
            project: window.project,
            layout: window.layout,
            active: window.active,
            zoomed: window.zoomed,
            name: window.name,
            panes: window.panes,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV14 {
    version: u32,
    event_sequence: u64,
    run_graph_sequence: u64,
    run_graph: uniterm_core::RunGraph,
    artifact_sequence: u64,
    artifacts: uniterm_core::ArtifactLedger,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<WinSnap>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV13 {
    version: u32,
    event_sequence: u64,
    run_graph_sequence: u64,
    run_graph: uniterm_core::RunGraph,
    artifact_sequence: u64,
    artifacts: uniterm_core::ArtifactLedger,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<LegacyWinSnapV13>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV12 {
    version: u32,
    event_sequence: u64,
    run_graph_sequence: u64,
    run_graph: uniterm_core::RunGraph,
    artifact_sequence: u64,
    artifacts: uniterm_core::ArtifactLedger,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<LegacyWinSnapV12>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV11 {
    version: u32,
    event_sequence: u64,
    run_graph_sequence: u64,
    run_graph: uniterm_core::RunGraph,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<LegacyWinSnapV12>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV10 {
    version: u32,
    event_sequence: u64,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<LegacyWinSnapV12>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV9 {
    version: u32,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<LegacyWinSnapV12>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV6 {
    version: u32,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<LegacyProjectSnapV6>,
    windows: Vec<LegacyWinSnapV7>,
}

#[derive(Deserialize, Serialize)]
struct LegacyProjectSnapV6 {
    id: ProjectId,
    name: String,
    root: String,
    metadata: Vec<(String, String)>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV5 {
    version: u32,
    active_window: usize,
    next_pane_id: u64,
    windows: Vec<LegacyWinSnapV5>,
}

#[derive(Deserialize, Serialize)]
struct LegacyWinSnapV5 {
    layout: LayoutNode,
    active: PaneId,
    zoomed: Option<PaneId>,
    name: Option<String>,
    panes: Vec<LegacyPaneSnapV5>,
}

#[derive(Deserialize, Serialize)]
struct LegacyPaneSnapV5 {
    id: PaneId,
    cwd: Option<String>,
    content: Vec<LegacyStoredLineV8>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV8 {
    version: u32,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<LegacyWinSnapV8>,
}

#[derive(Deserialize, Serialize)]
struct LegacyWinSnapV8 {
    project: ProjectId,
    layout: LayoutNode,
    active: PaneId,
    zoomed: Option<PaneId>,
    name: Option<String>,
    panes: Vec<LegacyPaneSnapV8>,
}

#[derive(Deserialize, Serialize)]
struct LegacyPaneSnapV8 {
    id: PaneId,
    cwd: Option<String>,
    content: Vec<LegacyStoredLineV8>,
    metadata: Vec<(String, String)>,
    launch_args: Vec<String>,
    agent_launch: Option<AgentLaunchSnap>,
}

#[derive(Clone, Deserialize, Serialize)]
struct LegacyStoredLineV8 {
    cells: Vec<LegacyStoredCellV8>,
    wrapped: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct LegacyStoredCellV8 {
    text: String,
    fg: Color,
    bg: Color,
    attrs: Attrs,
    width: u8,
    continuation: bool,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV7 {
    version: u32,
    active_window: usize,
    next_pane_id: u64,
    active_project: ProjectId,
    next_project_id: u64,
    projects: Vec<ProjectSnap>,
    windows: Vec<LegacyWinSnapV7>,
}

#[derive(Deserialize, Serialize)]
struct LegacyWinSnapV7 {
    project: ProjectId,
    layout: LayoutNode,
    active: PaneId,
    zoomed: Option<PaneId>,
    name: Option<String>,
    panes: Vec<LegacyPaneSnapV7>,
}

#[derive(Deserialize, Serialize)]
struct LegacyPaneSnapV7 {
    id: PaneId,
    cwd: Option<String>,
    content: Vec<LegacyStoredLineV8>,
    metadata: Vec<(String, String)>,
}

#[derive(Deserialize, Serialize)]
struct LegacySnapshotV4 {
    version: u32,
    active_window: usize,
    next_pane_id: u64,
    windows: Vec<LegacyWinSnapV4>,
}

#[derive(Deserialize, Serialize)]
struct LegacyWinSnapV4 {
    layout: LayoutNode,
    active: PaneId,
    zoomed: Option<PaneId>,
    name: Option<String>,
    panes: Vec<LegacyPaneSnapV4>,
}

#[derive(Deserialize, Serialize)]
struct LegacyPaneSnapV4 {
    id: PaneId,
    cwd: Option<String>,
    content: Vec<Vec<LegacyCellV4>>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct LegacyAttrsV4(u8);

#[derive(Clone, Copy, Deserialize, Serialize)]
struct LegacyCellV4 {
    ch: char,
    fg: Color,
    bg: Color,
    attrs: LegacyAttrsV4,
}

/// `$XDG_STATE_HOME/uniterm/` (or `~/.local/state/uniterm/`).
#[cfg(not(test))]
pub(crate) fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("uniterm");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".local").join("state").join("uniterm")
}

// Library tests share one process. Resolve their state once without consulting
// mutable environment variables, including before any test has set up a server.
// Integration tests exercise the production XDG lookup with `isolate_state()`.
#[cfg(test)]
pub(crate) fn state_dir() -> PathBuf {
    static STATE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    STATE
        .get_or_init(|| {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            std::env::temp_dir().join(format!("uniterm-lib-state-{}-{nonce}", std::process::id()))
        })
        .clone()
}

pub(crate) fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

pub(crate) fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn write_private(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    write(&mut file)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    sync_file_for_crash(&file)
}

/// Flush one durability checkpoint strongly enough for sudden power loss.
///
/// `sync_all` is the portable baseline. macOS additionally exposes
/// `F_FULLFSYNC`, which asks the storage device itself to commit its cache and
/// is therefore the appropriate boundary for a crash-recovery snapshot.
pub(crate) fn sync_file_for_crash(file: &std::fs::File) -> std::io::Result<()> {
    file.sync_all()?;
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd as _;

        // SAFETY: `file` owns a valid descriptor for the duration of this
        // call, and F_FULLFSYNC takes no pointer arguments.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } < 0 {
            let error = std::io::Error::last_os_error();
            if !matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOTSUP | libc::ENOTTY)
            ) {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Persist a newly published filename before acknowledging a durable save.
pub(crate) fn sync_parent_directory(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    match std::fs::File::open(parent).and_then(|directory| directory.sync_all()) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOTSUP | libc::EPERM | libc::EROFS)
            ) =>
        {
            // Some sandboxed and network filesystems reject directory fsync.
            // The fully synced snapshot file and atomic rename still provide
            // the strongest checkpoint that filesystem exposes.
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub fn snapshot_path(name: &str) -> PathBuf {
    state_dir().join(format!("{name}.snap"))
}

/// The sidecar that a running server, or a maintenance command, locks to own
/// the Workspace's durable files. It sits beside them so ownership follows
/// the state directory rather than the runtime directory (see
/// `server::WorkspaceLock`).
pub fn lock_path(name: &str) -> PathBuf {
    state_dir().join("locks").join(format!("{name}.lock"))
}

/// Move a dormant Workspace snapshot without decoding or rewriting it. Live
/// Workspace renames go through the server so its socket and projection move
/// together; this helper is only for conflict-safe migration archives.
pub fn rename(old: &str, new: &str) -> std::io::Result<()> {
    std::fs::rename(snapshot_path(old), snapshot_path(new))
}

/// Write a snapshot atomically (temp file + rename) so a crash mid-write never
/// corrupts the current snapshot.
pub fn save(name: &str, snap: &Snapshot) -> std::io::Result<()> {
    save_bytes(name, &serialize(snap)?)
}

/// Serialize an owned projection on the persistence worker. Compact captures
/// stream the existing cell schema without allocating a String for each cell.
pub fn serialize(snap: &Snapshot) -> std::io::Result<Vec<u8>> {
    bincode::serialize(snap).map_err(|error| std::io::Error::other(error.to_string()))
}

/// Publish a compact capture using the same schema without expanding a fleet
/// of Strings. Called only on the ordered persistence worker.
pub(crate) fn save_capture(
    name: &str,
    snapshot: &Snapshot<uniterm_core::GridCapture>,
) -> std::io::Result<()> {
    if crate::privacy::protection_enabled(name)? {
        let bytes = bincode::serialize(snapshot).map_err(std::io::Error::other)?;
        return save_bytes(name, &bytes);
    }
    atomic_snapshot(name, |file| {
        let mut buffered = std::io::BufWriter::with_capacity(64 * 1024, file);
        bincode::serialize_into(&mut buffered, snapshot).map_err(std::io::Error::other)?;
        buffered.flush()
    })
}

/// Atomically persist bytes prepared by [`serialize`].
pub fn save_bytes(name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let encoded = crate::privacy::encode(name, bytes)?;
    atomic_snapshot(name, |file| file.write_all(&encoded))
}

fn atomic_snapshot(
    name: &str,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let path = snapshot_path(name);
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)?;
    }
    let tmp = path.with_extension("snap.tmp");
    if let Err(error) = write_private(&tmp, write).and_then(|()| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    sync_parent_directory(&path)
}

/// Keep only the most recent abnormal server exit under the Workspace lock.
pub(crate) fn record_last_exit(name: &str, diagnostic: &serde_json::Value) -> std::io::Result<()> {
    let path = snapshot_path(name).with_extension("last-exit.json");
    ensure_private_dir(&state_dir())?;
    let tmp = path.with_extension("tmp");
    write_private(&tmp, |file| {
        serde_json::to_writer(file, diagnostic).map_err(std::io::Error::other)
    })?;
    std::fs::rename(tmp, &path)?;
    sync_parent_directory(&path)
}

/// Load a snapshot for `name`, if a compatible one exists.
pub fn load(name: &str) -> Option<Snapshot> {
    load_checkpoint(name, decode_snapshot).ok().flatten()
}

fn load_checkpoint<C>(
    name: &str,
    decode: impl FnOnce(&[u8]) -> Option<Snapshot<C>>,
) -> std::io::Result<Option<Snapshot<C>>> {
    let bytes = match std::fs::read(snapshot_path(name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(decode(&crate::privacy::decode(&bytes)?))
}

/// Decode each current-format Pane into compact storage before reading its
/// successor. A temporary read failure must never look like an empty Workspace.
pub(crate) fn load_for_recovery(
    name: &str,
) -> std::io::Result<Option<Snapshot<uniterm_core::GridCapture>>> {
    load_checkpoint(name, |bytes| {
        if bytes.starts_with(&VERSION.to_le_bytes()) {
            decode_current(bytes)
        } else {
            decode_legacy(bytes)
                .map(|snap| snap.map_content(uniterm_core::GridCapture::from_stored_lines))
        }
    })
}

/// Read the recoverable hierarchy for offline diagnostics without retaining terminal content.
pub fn inventory_checkpoint(name: &str) -> std::io::Result<Option<Snapshot<()>>> {
    use bincode::Options as _;
    use std::io::{BufRead as _, BufReader};
    struct DiscardedContent;
    impl<'de> Deserialize<'de> for DiscardedContent {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Lines;
            impl<'de> serde::de::Visitor<'de> for Lines {
                type Value = DiscardedContent;
                fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    out.write_str("saved terminal lines")
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut lines: A,
                ) -> Result<Self::Value, A::Error> {
                    while lines.next_element::<StoredLine>()?.is_some() {}
                    Ok(DiscardedContent)
                }
            }
            deserializer.deserialize_seq(Lines)
        }
    }
    let file = match std::fs::File::open(snapshot_path(name)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let length = file.metadata()?.len();
    let mut input = BufReader::new(file);
    if input.fill_buf()?.starts_with(&VERSION.to_le_bytes()) {
        // The v1.2.33 format is also the current format. Stream the pinned inode
        // and release each terminal line before decoding its successor.
        let snap: Snapshot<DiscardedContent> = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(length)
            .deserialize_from(input)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        return Ok(
            (!snap.windows.is_empty() && !snap.projects.is_empty()).then(|| snap.map_content(drop))
        );
    }
    // Authentication covers the whole protected payload, and older binary
    // schemas use the established migration reader. Keep the same pinned file.
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut input, &mut bytes)?;
    let decoded = crate::privacy::decode(&bytes)?;
    Ok(if decoded.starts_with(&VERSION.to_le_bytes()) {
        decode_current::<DiscardedContent>(&decoded).map(|snap| snap.map_content(drop))
    } else {
        decode_legacy(&decoded).map(|snap| snap.map_content(drop))
    })
}

fn decode_current<C: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<Snapshot<C>> {
    bincode::deserialize::<Snapshot<C>>(bytes)
        .ok()
        .filter(|snap| {
            snap.version == VERSION && !snap.windows.is_empty() && !snap.projects.is_empty()
        })
}

fn decode_snapshot(bytes: &[u8]) -> Option<Snapshot> {
    decode_current(bytes).or_else(|| decode_legacy(bytes))
}

fn decode_legacy(bytes: &[u8]) -> Option<Snapshot> {
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV14>(bytes) {
        if legacy.version == 14 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: legacy.event_sequence,
                run_graph_sequence: legacy.run_graph_sequence,
                run_graph: legacy.run_graph,
                artifact_sequence: legacy.artifact_sequence,
                artifacts: legacy.artifacts,
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: legacy.windows,
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV13>(bytes) {
        if legacy.version == 13 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: legacy.event_sequence,
                run_graph_sequence: legacy.run_graph_sequence,
                run_graph: legacy.run_graph,
                artifact_sequence: legacy.artifact_sequence,
                artifacts: legacy.artifacts,
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: legacy.windows.into_iter().map(WinSnap::from).collect(),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV12>(bytes) {
        if legacy.version == 12 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: legacy.event_sequence,
                run_graph_sequence: legacy.run_graph_sequence,
                run_graph: legacy.run_graph,
                artifact_sequence: legacy.artifact_sequence,
                artifacts: legacy.artifacts,
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: legacy.windows.into_iter().map(WinSnap::from).collect(),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV11>(bytes) {
        if legacy.version == 11 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: legacy.event_sequence,
                run_graph_sequence: legacy.run_graph_sequence,
                run_graph: legacy.run_graph,
                artifact_sequence: 0,
                artifacts: uniterm_core::ArtifactLedger::new(),
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: legacy.windows.into_iter().map(WinSnap::from).collect(),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV10>(bytes) {
        if legacy.version == 10 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: legacy.event_sequence,
                run_graph_sequence: 0,
                run_graph: uniterm_core::RunGraph::new(),
                artifact_sequence: 0,
                artifacts: uniterm_core::ArtifactLedger::new(),
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: legacy.windows.into_iter().map(WinSnap::from).collect(),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV9>(bytes) {
        if legacy.version == 9 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: 0,
                run_graph_sequence: 0,
                run_graph: uniterm_core::RunGraph::new(),
                artifact_sequence: 0,
                artifacts: uniterm_core::ArtifactLedger::new(),
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: legacy.windows.into_iter().map(WinSnap::from).collect(),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV8>(bytes) {
        if legacy.version == 8 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: 0,
                run_graph_sequence: 0,
                run_graph: uniterm_core::RunGraph::new(),
                artifact_sequence: 0,
                artifacts: uniterm_core::ArtifactLedger::new(),
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: migrate_v8_windows(legacy.windows),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV7>(bytes) {
        if legacy.version == 7 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: 0,
                run_graph_sequence: 0,
                run_graph: uniterm_core::RunGraph::new(),
                artifact_sequence: 0,
                artifacts: uniterm_core::ArtifactLedger::new(),
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy.projects,
                windows: migrate_v7_windows(legacy.windows),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV6>(bytes) {
        if legacy.version == 6 && !legacy.windows.is_empty() && !legacy.projects.is_empty() {
            return Some(Snapshot {
                overwatch_pane: None,
                version: VERSION,
                event_sequence: 0,
                run_graph_sequence: 0,
                run_graph: uniterm_core::RunGraph::new(),
                artifact_sequence: 0,
                artifacts: uniterm_core::ArtifactLedger::new(),
                active_window: legacy.active_window,
                next_pane_id: legacy.next_pane_id,
                active_project: legacy.active_project,
                next_project_id: legacy.next_project_id,
                projects: legacy
                    .projects
                    .into_iter()
                    .map(|project| ProjectSnap {
                        active_pane: legacy
                            .windows
                            .iter()
                            .find(|tab| tab.project == project.id)
                            .map(|tab| tab.active),
                        id: project.id,
                        name: project.name,
                        root: project.root,
                        metadata: project.metadata,
                    })
                    .collect(),
                windows: migrate_v7_windows(legacy.windows),
            });
        }
    }
    if let Ok(legacy) = bincode::deserialize::<LegacySnapshotV5>(bytes) {
        if legacy.version == 5 && !legacy.windows.is_empty() {
            return Some(migrate_v5(legacy));
        }
    }
    let legacy = bincode::deserialize::<LegacySnapshotV4>(bytes).ok()?;
    if legacy.version != 4 || legacy.windows.is_empty() {
        return None;
    }
    Some(Snapshot {
        overwatch_pane: None,
        version: VERSION,
        event_sequence: 0,
        run_graph_sequence: 0,
        run_graph: uniterm_core::RunGraph::new(),
        artifact_sequence: 0,
        artifacts: uniterm_core::ArtifactLedger::new(),
        active_window: legacy.active_window,
        next_pane_id: legacy.next_pane_id,
        active_project: ProjectId(1),
        next_project_id: 2,
        projects: vec![legacy_project()],
        windows: legacy
            .windows
            .into_iter()
            .map(|window| WinSnap {
                stack_expanded: false,
                stack_parent: None,
                layout_mode: uniterm_core::layout::PaneLayout::default(),
                project: ProjectId(1),
                layout: window.layout,
                active: window.active,
                zoomed: window.zoomed,
                name: window.name,
                panes: window
                    .panes
                    .into_iter()
                    .map(|pane| PaneSnap {
                        id: pane.id,
                        cwd: pane.cwd,
                        content: pane.content.into_iter().map(migrate_legacy_line).collect(),
                        metadata: Vec::new(),
                        launch_args: Vec::new(),
                        agent_launch: None,
                    })
                    .collect(),
            })
            .collect(),
    })
}

fn migrate_v5(legacy: LegacySnapshotV5) -> Snapshot {
    Snapshot {
        overwatch_pane: None,
        version: VERSION,
        event_sequence: 0,
        run_graph_sequence: 0,
        run_graph: uniterm_core::RunGraph::new(),
        artifact_sequence: 0,
        artifacts: uniterm_core::ArtifactLedger::new(),
        active_window: legacy.active_window,
        next_pane_id: legacy.next_pane_id,
        active_project: ProjectId(1),
        next_project_id: 2,
        projects: vec![legacy_project()],
        windows: legacy
            .windows
            .into_iter()
            .map(|window| WinSnap {
                stack_expanded: false,
                stack_parent: None,
                layout_mode: uniterm_core::layout::PaneLayout::default(),
                project: ProjectId(1),
                layout: window.layout,
                active: window.active,
                zoomed: window.zoomed,
                name: window.name,
                panes: window
                    .panes
                    .into_iter()
                    .map(|pane| PaneSnap {
                        id: pane.id,
                        cwd: pane.cwd,
                        content: migrate_stored_lines_v8(pane.content),
                        metadata: Vec::new(),
                        launch_args: Vec::new(),
                        agent_launch: None,
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn migrate_v7_windows(windows: Vec<LegacyWinSnapV7>) -> Vec<WinSnap> {
    windows
        .into_iter()
        .map(|window| WinSnap {
            stack_expanded: false,
            stack_parent: None,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            project: window.project,
            layout: window.layout,
            active: window.active,
            zoomed: window.zoomed,
            name: window.name,
            panes: window
                .panes
                .into_iter()
                .map(|pane| PaneSnap {
                    id: pane.id,
                    cwd: pane.cwd,
                    content: migrate_stored_lines_v8(pane.content),
                    metadata: pane.metadata,
                    launch_args: Vec::new(),
                    agent_launch: None,
                })
                .collect(),
        })
        .collect()
}

fn migrate_v8_windows(windows: Vec<LegacyWinSnapV8>) -> Vec<WinSnap> {
    windows
        .into_iter()
        .map(|window| WinSnap {
            stack_expanded: false,
            stack_parent: None,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            project: window.project,
            layout: window.layout,
            active: window.active,
            zoomed: window.zoomed,
            name: window.name,
            panes: window
                .panes
                .into_iter()
                .map(|pane| PaneSnap {
                    id: pane.id,
                    cwd: pane.cwd,
                    content: migrate_stored_lines_v8(pane.content),
                    metadata: pane.metadata,
                    launch_args: pane.launch_args,
                    agent_launch: pane.agent_launch,
                })
                .collect(),
        })
        .collect()
}

fn migrate_stored_lines_v8(lines: Vec<LegacyStoredLineV8>) -> Vec<StoredLine> {
    lines
        .into_iter()
        .map(|line| StoredLine {
            cells: line
                .cells
                .into_iter()
                .map(|cell| StoredCell {
                    text: cell.text,
                    fg: cell.fg,
                    bg: cell.bg,
                    attrs: cell.attrs,
                    underline_color: Color::Default,
                    width: cell.width,
                    continuation: cell.continuation,
                })
                .collect(),
            wrapped: line.wrapped,
        })
        .collect()
}

fn legacy_project() -> ProjectSnap {
    ProjectSnap {
        id: ProjectId(1),
        name: "Default".into(),
        root: String::new(),
        active_pane: None,
        metadata: Vec::new(),
    }
}

fn migrate_legacy_line(line: Vec<LegacyCellV4>) -> StoredLine {
    let mut cells = Vec::with_capacity(line.len());
    let mut x = 0;
    while x < line.len() {
        let cell = line[x];
        let width = cell.ch.width().unwrap_or(0).clamp(1, 2) as u8;
        cells.push(StoredCell {
            text: cell.ch.to_string(),
            fg: cell.fg,
            bg: cell.bg,
            attrs: Attrs(cell.attrs.0 as u16),
            underline_color: Color::Default,
            width,
            continuation: false,
        });
        if width == 2 && x + 1 < line.len() {
            cells.push(StoredCell {
                text: String::new(),
                fg: cell.fg,
                bg: cell.bg,
                attrs: Attrs(cell.attrs.0 as u16),
                underline_color: Color::Default,
                width: 0,
                continuation: true,
            });
            x += 2;
        } else {
            x += 1;
        }
    }
    StoredLine {
        cells,
        wrapped: false,
    }
}

/// Delete a session's snapshot (on a clean shutdown - the session ended on
/// purpose, so it should not be resurrected next time).
pub fn delete(name: &str) {
    let _ = std::fs::remove_file(snapshot_path(name));
}

/// Move a snapshot that recovery rejected to a timestamped `.snap.corrupt-*`
/// sibling instead of deleting it, so nothing is lost while the Workspace
/// restarts from its catalog definition. Returns the backup path, or `None`
/// when no snapshot existed.
pub fn quarantine(name: &str) -> std::io::Result<Option<PathBuf>> {
    let path = snapshot_path(name);
    if !path.exists() {
        return Ok(None);
    }
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let backup = path.with_extension(format!("snap.corrupt-{suffix}"));
    std::fs::rename(&path, &backup)?;
    Ok(Some(backup))
}

/// Whether a path exists (helper kept here so callers don't import fs).
pub fn exists(name: &str) -> bool {
    Path::new(&snapshot_path(name)).exists()
}

/// Enumerate Workspace names with crash-recovery snapshots so bulk cleanup
/// also covers state whose catalog record was lost or damaged.
pub fn list_names() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(state_dir()) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("snap") {
            if let Some(name) = path.file_stem().and_then(|value| value.to_str()) {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v14_checkpoint_migrates_without_inventing_project_owned_assistant_state() {
        let legacy = LegacySnapshotV14 {
            version: 14,
            event_sequence: 17,
            run_graph_sequence: 0,
            run_graph: uniterm_core::RunGraph::new(),
            artifact_sequence: 0,
            artifacts: uniterm_core::ArtifactLedger::new(),
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(1),
            next_project_id: 2,
            projects: vec![ProjectSnap {
                id: ProjectId(1),
                name: "ordinary".into(),
                root: "/tmp".into(),
                active_pane: Some(PaneId(1)),
                metadata: vec![],
            }],
            windows: vec![WinSnap {
                stack_expanded: false,
                stack_parent: None,
                layout_mode: Default::default(),
                project: ProjectId(1),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: None,
                panes: vec![],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.version, 15);
        assert_eq!(migrated.event_sequence, 17);
        assert_eq!(migrated.windows.len(), 1);
        assert!(migrated.overwatch_pane.is_none());
        assert!(decode_snapshot(&serialize(&migrated).unwrap()).is_some());
    }

    #[test]
    fn state_directories_and_files_are_owner_only() {
        let dir =
            std::env::temp_dir().join(format!("uniterm-private-state-{}", std::process::id()));
        let file = dir.join("events.log");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        open_private_append(&file)
            .unwrap()
            .write_all(b"event\n")
            .unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    use uniterm_core::SplitDir;

    #[test]
    fn snapshot_round_trips() {
        let mut layout = LayoutNode::Leaf(PaneId(1));
        layout.split(PaneId(1), SplitDir::Horizontal, PaneId(2));
        let snap = Snapshot::new_with_sequence(
            0,
            3,
            ProjectId(1),
            2,
            vec![ProjectSnap {
                id: ProjectId(1),
                name: "Uniterm".into(),
                root: "/tmp/uniterm".into(),
                active_pane: Some(PaneId(2)),
                metadata: Vec::new(),
            }],
            vec![WinSnap {
                stack_expanded: false,
                stack_parent: None,
                layout_mode: uniterm_core::layout::PaneLayout::default(),
                project: ProjectId(1),
                layout,
                active: PaneId(2),
                zoomed: None,
                name: Some("build".into()),
                panes: vec![
                    PaneSnap {
                        id: PaneId(1),
                        cwd: Some("/tmp".into()),
                        content: vec![StoredLine {
                            cells: vec![StoredCell {
                                text: "x".into(),
                                fg: uniterm_core::Color::Default,
                                bg: uniterm_core::Color::Default,
                                attrs: uniterm_core::Attrs::NONE,
                                underline_color: uniterm_core::Color::Rgb(10, 20, 30),
                                width: 1,
                                continuation: false,
                            }],
                            wrapped: false,
                        }],
                        metadata: Vec::new(),
                        launch_args: vec!["-l".into()],
                        agent_launch: Some(AgentLaunchSnap {
                            provider: "codex".into(),
                            session_id: Some("session-1".into()),
                            resume_command: vec![
                                "codex".into(),
                                "resume".into(),
                                "session-1".into(),
                            ],
                        }),
                    },
                    PaneSnap {
                        id: PaneId(2),
                        cwd: None,
                        content: vec![],
                        metadata: Vec::new(),
                        launch_args: Vec::new(),
                        agent_launch: None,
                    },
                ],
            }],
            42,
        );
        let mut snap = snap;
        snap.run_graph
            .apply(uniterm_core::RunGraphEvent::Created {
                run: uniterm_core::RunId(1),
                parent: None,
                project: ProjectId(1),
                kind: uniterm_core::RunKind::Workflow,
                task_id: 8,
                title: "persisted run".into(),
            })
            .unwrap();
        snap.run_graph_sequence = 41;
        snap.artifacts
            .apply(uniterm_core::ArtifactEvent::Observed {
                artifact: uniterm_core::ArtifactId(1),
                project: ProjectId(1),
                producer_run: uniterm_core::RunId(1),
                producer_role: uniterm_core::RoleId(1),
                kind: uniterm_core::ArtifactKind::Plan,
                path: "WORKFLOW_PLAN.md".into(),
                digest: "a".repeat(64),
                size: 12,
            })
            .unwrap();
        snap.artifact_sequence = 42;
        let bytes = bincode::serialize(&snap).unwrap();
        let name = format!("streamed-capture-{}", std::process::id());
        let compact = snap
            .clone()
            .map_content(uniterm_core::GridCapture::from_stored_lines);
        save_capture(&name, &compact).unwrap();
        let recovered = load_for_recovery(&name).unwrap().unwrap();
        assert_eq!(bincode::serialize(&recovered).unwrap(), bytes);
        assert_eq!(std::fs::read(snapshot_path(&name)).unwrap(), bytes);
        let partial = atomic_snapshot(&name, |file| {
            file.write_all(b"partial capture")?;
            Err(std::io::Error::other("simulated failure"))
        });
        assert!(partial.is_err());
        assert_eq!(std::fs::read(snapshot_path(&name)).unwrap(), bytes);
        assert!(!snapshot_path(&name).with_extension("snap.tmp").exists());
        delete(&name);
        let back: Snapshot = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back.version, VERSION);
        assert_eq!(back.event_sequence, 42);
        assert_eq!(back.run_graph_sequence, 41);
        assert_eq!(back.artifact_sequence, 42);
        assert_eq!(
            back.artifacts
                .artifact(uniterm_core::ArtifactId(1))
                .unwrap()
                .path,
            "WORKFLOW_PLAN.md"
        );
        assert_eq!(
            back.run_graph.run(uniterm_core::RunId(1)).unwrap().title,
            "persisted run"
        );
        assert_eq!(back.next_pane_id, 3);
        assert_eq!(back.windows.len(), 1);
        assert_eq!(back.projects[0].name, "Uniterm");
        assert_eq!(back.projects[0].active_pane, Some(PaneId(2)));
        assert_eq!(back.windows[0].project, ProjectId(1));
        assert_eq!(back.windows[0].active, PaneId(2));
        assert_eq!(back.windows[0].name.as_deref(), Some("build"));
        assert_eq!(back.windows[0].layout.pane_ids().len(), 2);
        assert_eq!(back.windows[0].panes[0].cwd.as_deref(), Some("/tmp"));
        assert_eq!(back.windows[0].panes[0].content[0].cells[0].text, "x");
        assert_eq!(
            back.windows[0].panes[0].content[0].cells[0].underline_color,
            Color::Rgb(10, 20, 30)
        );
    }

    #[test]
    fn v9_snapshot_migrates_with_an_empty_event_cursor() {
        let legacy = LegacySnapshotV9 {
            version: 9,
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(1),
            next_project_id: 2,
            projects: vec![ProjectSnap {
                id: ProjectId(1),
                name: "Legacy v9".into(),
                root: "/tmp".into(),
                active_pane: Some(PaneId(1)),
                metadata: Vec::new(),
            }],
            windows: vec![LegacyWinSnapV12 {
                project: ProjectId(1),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: None,
                panes: vec![PaneSnap {
                    id: PaneId(1),
                    cwd: None,
                    content: Vec::new(),
                    metadata: Vec::new(),
                    launch_args: Vec::new(),
                    agent_launch: None,
                }],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.version, VERSION);
        assert_eq!(migrated.event_sequence, 0);
        assert_eq!(migrated.projects[0].name, "Legacy v9");
    }

    #[test]
    fn v10_snapshot_retains_its_structural_cursor_and_starts_an_empty_graph() {
        let legacy = LegacySnapshotV10 {
            version: 10,
            event_sequence: 44,
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(1),
            next_project_id: 2,
            projects: vec![ProjectSnap {
                id: ProjectId(1),
                name: "Legacy v10".into(),
                root: "/tmp".into(),
                active_pane: Some(PaneId(1)),
                metadata: Vec::new(),
            }],
            windows: vec![LegacyWinSnapV12 {
                project: ProjectId(1),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: None,
                panes: vec![PaneSnap {
                    id: PaneId(1),
                    cwd: None,
                    content: Vec::new(),
                    metadata: Vec::new(),
                    launch_args: Vec::new(),
                    agent_launch: None,
                }],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.version, VERSION);
        assert_eq!(migrated.event_sequence, 44);
        assert_eq!(migrated.run_graph_sequence, 0);
        assert_eq!(migrated.run_graph.runs().count(), 0);
    }

    #[test]
    fn v13_snapshot_retains_layout_and_ancestry_with_unexpanded_roots() {
        let legacy = LegacySnapshotV13 {
            version: 13,
            event_sequence: 8,
            run_graph_sequence: 7,
            run_graph: uniterm_core::RunGraph::new(),
            artifact_sequence: 6,
            artifacts: uniterm_core::ArtifactLedger::new(),
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(1),
            next_project_id: 2,
            projects: vec![ProjectSnap {
                id: ProjectId(1),
                name: "old".into(),
                root: "/tmp".into(),
                active_pane: Some(PaneId(1)),
                metadata: vec![],
            }],
            windows: vec![LegacyWinSnapV13 {
                stack_parent: Some(PaneId(9)),
                layout_mode: uniterm_core::layout::PaneLayout::Scrolling,
                project: ProjectId(1),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: Some("existing".into()),
                panes: vec![],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.version, VERSION);
        assert_eq!(
            (
                migrated.event_sequence,
                migrated.run_graph_sequence,
                migrated.artifact_sequence
            ),
            (8, 7, 6)
        );
        assert!(!migrated.windows[0].stack_expanded);
        assert_eq!(migrated.windows[0].stack_parent, Some(PaneId(9)));
        assert_eq!(
            migrated.windows[0].layout_mode,
            uniterm_core::layout::PaneLayout::Scrolling
        );
        assert_eq!(migrated.windows[0].name.as_deref(), Some("existing"));
    }

    #[test]
    fn v12_snapshot_migrates_to_manual_unstacked_tabs() {
        let legacy = LegacySnapshotV12 {
            version: 12,
            event_sequence: 8,
            run_graph_sequence: 7,
            run_graph: uniterm_core::RunGraph::new(),
            artifact_sequence: 6,
            artifacts: uniterm_core::ArtifactLedger::new(),
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(1),
            next_project_id: 2,
            projects: vec![ProjectSnap {
                id: ProjectId(1),
                name: "old".into(),
                root: "/tmp".into(),
                active_pane: Some(PaneId(1)),
                metadata: vec![],
            }],
            windows: vec![LegacyWinSnapV12 {
                project: ProjectId(1),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: Some("existing".into()),
                panes: vec![],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.version, VERSION);
        assert_eq!(
            (
                migrated.event_sequence,
                migrated.run_graph_sequence,
                migrated.artifact_sequence
            ),
            (8, 7, 6)
        );
        assert_eq!(migrated.windows[0].stack_parent, None);
        assert_eq!(
            migrated.windows[0].layout_mode,
            uniterm_core::layout::PaneLayout::Split
        );
        assert_eq!(migrated.windows[0].name.as_deref(), Some("existing"));
    }

    #[test]
    fn v11_snapshot_retains_its_graph_and_starts_an_empty_artifact_ledger() {
        let mut run_graph = uniterm_core::RunGraph::new();
        run_graph
            .apply(uniterm_core::RunGraphEvent::Created {
                run: uniterm_core::RunId(1),
                parent: None,
                project: ProjectId(1),
                kind: uniterm_core::RunKind::Workflow,
                task_id: 9,
                title: "legacy graph".into(),
            })
            .unwrap();
        let legacy = LegacySnapshotV11 {
            version: 11,
            event_sequence: 51,
            run_graph_sequence: 49,
            run_graph,
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(1),
            next_project_id: 2,
            projects: vec![ProjectSnap {
                id: ProjectId(1),
                name: "Legacy v11".into(),
                root: "/tmp".into(),
                active_pane: Some(PaneId(1)),
                metadata: Vec::new(),
            }],
            windows: vec![LegacyWinSnapV12 {
                project: ProjectId(1),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: None,
                panes: vec![PaneSnap {
                    id: PaneId(1),
                    cwd: None,
                    content: Vec::new(),
                    metadata: Vec::new(),
                    launch_args: Vec::new(),
                    agent_launch: None,
                }],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.version, VERSION);
        assert_eq!(migrated.event_sequence, 51);
        assert_eq!(migrated.run_graph_sequence, 49);
        assert_eq!(
            migrated
                .run_graph
                .run(uniterm_core::RunId(1))
                .unwrap()
                .title,
            "legacy graph"
        );
        assert_eq!(migrated.artifact_sequence, 0);
        assert_eq!(migrated.artifacts.artifacts().count(), 0);
    }

    #[test]
    fn v8_snapshot_migrates_with_default_underline_colour() {
        let legacy = LegacySnapshotV8 {
            version: 8,
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(1),
            next_project_id: 2,
            projects: vec![ProjectSnap {
                id: ProjectId(1),
                name: "Legacy".into(),
                root: "/tmp".into(),
                active_pane: Some(PaneId(1)),
                metadata: Vec::new(),
            }],
            windows: vec![LegacyWinSnapV8 {
                project: ProjectId(1),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: None,
                panes: vec![LegacyPaneSnapV8 {
                    id: PaneId(1),
                    cwd: None,
                    content: vec![LegacyStoredLineV8 {
                        cells: vec![LegacyStoredCellV8 {
                            text: "x".into(),
                            fg: Color::Default,
                            bg: Color::Default,
                            attrs: Attrs::UNDERLINE,
                            width: 1,
                            continuation: false,
                        }],
                        wrapped: false,
                    }],
                    metadata: Vec::new(),
                    launch_args: vec!["-l".into()],
                    agent_launch: None,
                }],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        let cell = &migrated.windows[0].panes[0].content[0].cells[0];
        assert_eq!(migrated.version, VERSION);
        assert_eq!(
            cell.attrs.underline_style(),
            uniterm_core::UnderlineStyle::Single
        );
        assert_eq!(cell.underline_color, Color::Default);
        assert_eq!(migrated.windows[0].panes[0].launch_args, ["-l"]);
    }

    #[test]
    fn v6_project_focus_is_migrated_from_its_first_tab() {
        let legacy = LegacySnapshotV6 {
            version: 6,
            active_window: 0,
            next_pane_id: 2,
            active_project: ProjectId(7),
            next_project_id: 8,
            projects: vec![LegacyProjectSnapV6 {
                id: ProjectId(7),
                name: "Legacy".into(),
                root: "/tmp".into(),
                metadata: Vec::new(),
            }],
            windows: vec![LegacyWinSnapV7 {
                project: ProjectId(7),
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: None,
                panes: vec![LegacyPaneSnapV7 {
                    id: PaneId(1),
                    cwd: None,
                    content: Vec::new(),
                    metadata: Vec::new(),
                }],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.projects[0].active_pane, Some(PaneId(1)));
        assert!(migrated.windows[0].panes[0].launch_args.is_empty());
    }

    #[test]
    fn v4_snapshot_migrates_without_losing_structure() {
        let legacy = LegacySnapshotV4 {
            version: 4,
            active_window: 0,
            next_pane_id: 2,
            windows: vec![LegacyWinSnapV4 {
                layout: LayoutNode::Leaf(PaneId(1)),
                active: PaneId(1),
                zoomed: None,
                name: Some("legacy".into()),
                panes: vec![LegacyPaneSnapV4 {
                    id: PaneId(1),
                    cwd: Some("/tmp".into()),
                    content: vec![vec![LegacyCellV4 {
                        ch: 'x',
                        fg: Color::Default,
                        bg: Color::Default,
                        attrs: LegacyAttrsV4(1),
                    }]],
                }],
            }],
        };
        let migrated = decode_snapshot(&bincode::serialize(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.version, VERSION);
        assert_eq!(migrated.active_project, ProjectId(1));
        assert_eq!(migrated.windows[0].project, ProjectId(1));
        assert_eq!(migrated.windows[0].name.as_deref(), Some("legacy"));
        assert_eq!(migrated.windows[0].panes[0].content[0].cells[0].text, "x");
        assert_eq!(
            migrated.windows[0].panes[0].content[0].cells[0].attrs,
            Attrs::BOLD
        );
    }
}
