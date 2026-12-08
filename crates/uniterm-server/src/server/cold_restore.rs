//! Prioritized, bounded, event-driven cold restore for large Workspaces.
//!
//! Cold start (both crash snapshots and clean catalog definitions) materializes
//! a bounded first batch from the active Tab so first attach and input stay
//! immediate, installs off-screen Panes as zero-descriptor placeholders with
//! full layout and metadata intact, and drains the remaining shells and
//! eligible agent resumes in bounded turns without idle polling.

use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// Maximum deferred Panes materialized per event-loop turn so interactive
/// input, accepts, and PTY reads remain responsive during large restores.
pub(super) const COLD_RESTORE_BATCH_PANES: usize = 2;

/// Wall-clock budget per event-loop turn for background cold-restore work.
pub(super) const COLD_RESTORE_BATCH_BUDGET: Duration = Duration::from_millis(8);

/// Maximum concurrent background native-resume probes dispatched by cold
/// restore. Promoted/visible Panes bypass this cap immediately.
pub(super) const MAX_BACKGROUND_NATIVE_RESTORES: usize = 2;

/// Durable only for a provider that actually failed validation or launch.
pub(super) const FAILED_NATIVE_RESTORE: &str = "uniterm.restore.failed_native";

/// Descriptors one live Pane can hold at once: its PTY master, its shell exit
/// watch and its foreground watch. Matches the handoff reservation.
const DESCRIPTORS_PER_PANE: usize = 3;

/// Headroom background restore leaves for listeners, attached and control
/// clients, the runtime, watchers, persistence writes and the short-lived
/// descriptors of a spawn (the PTY slave, the exec status pipe). Equal to the
/// handoff reservation, so a fully reserved restore admits its last Pane.
const BACKGROUND_DESCRIPTOR_RESERVE: usize = 64;

/// Smaller floor for a Pane the user asked for directly. Even an explicit
/// promotion may not consume the descriptors a checkpoint write needs.
const INTERACTIVE_DESCRIPTOR_RESERVE: usize = 32;

/// Who is asking for a restore PTY, which decides how much headroom remains.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RestoreDemand {
    /// Off-screen Panes drained by the bounded background step.
    Background,
    /// A visible, focused, typed-into or explicitly retried Pane.
    Interactive,
}

/// The soft descriptor limit this process may reach. An unreadable or
/// unlimited value imposes no budget; a real shortage is still non-fatal.
fn descriptor_soft_limit() -> libc::rlim_t {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only the valid, initialized struct passed here.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return libc::RLIM_INFINITY;
    }
    limit.rlim_cur
}

/// A process, PTY or file-table limit may prevent a valid launch temporarily.
fn descriptor_exhausted(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOSPC | libc::EAGAIN)
    )
}

/// A refusal by the descriptor budget, before any allocation was attempted.
/// It travels inside the `io::Error` so callers recognize it without text.
#[derive(Debug)]
struct DescriptorShortage(libc::rlim_t);

impl std::fmt::Display for DescriptorShortage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "No free file descriptors for this Pane (limit {}).",
            self.0
        )
    }
}

impl std::error::Error for DescriptorShortage {}

/// Whether a Pane lacks a PTY only because descriptors ran out, by the budget
/// or in the kernel. Such a Pane waits for capacity; nothing is wrong with
/// its directory or command.
pub(super) fn is_descriptor_shortage(error: &std::io::Error) -> bool {
    descriptor_exhausted(error)
        || error
            .get_ref()
            .is_some_and(|inner| inner.is::<DescriptorShortage>())
}

/// The text painted in a Pane that has no PTY. The last line is the retry
/// hint that short viewports keep; a capacity wait must not send the user to
/// repair a directory or command that is fine.
pub(super) fn unavailable_diagnostic(error: &std::io::Error, saved_output: bool) -> String {
    let reason = sanitize_chrome_text(&error.to_string(), 300);
    let output = if saved_output {
        "Saved output remains in scrollback.\n"
    } else {
        ""
    };
    if is_descriptor_shortage(error) {
        format!("Waiting for a free file descriptor\n{reason}\n{output}Starts by itself when a Pane or Tab closes.\nEnter to retry")
    } else {
        format!("Restore unavailable\n{reason}\n{output}Restore the directory or command.\nEnter to retry")
    }
}

fn known_native_failure<C>(saved: &crate::persist::PaneSnap<C>) -> bool {
    saved.agent_launch.is_some()
        && saved
            .metadata
            .iter()
            .any(|(key, _)| key == FAILED_NATIVE_RESTORE)
}

pub(super) fn copy_failure_marker<C>(
    saved: &crate::persist::PaneSnap<C>,
    metadata: &mut Vec<(String, String)>,
) {
    if known_native_failure(saved) {
        metadata.push((FAILED_NATIVE_RESTORE.into(), "true".into()));
    }
}

/// Saved materialization work for a cold-restored Pane whose OS PTY has not
/// been started yet.
pub(super) enum DeferredRestoreKind {
    /// Crash-snapshot Pane: preserves saved scrollback, cwd, launch args, and
    /// optional agent resume profile until materialized.
    Snapshot {
        saved: crate::persist::PaneSnap<uniterm_core::GridCapture>,
        assistant: bool,
        needs_native_resume: bool,
    },
    /// Clean-definition Pane: starts a fresh shell at its Project root
    /// (falling back to inherited cwd) without carrying prior PTY state.
    CleanShell { cwd: Option<PathBuf> },
}

impl DeferredRestoreKind {
    pub(super) fn snapshot(
        saved: crate::persist::PaneSnap<uniterm_core::GridCapture>,
        assistant: bool,
    ) -> Self {
        // Queue scans while probes are saturated must not allocate launch argv.
        let needs_native_resume = saved.agent_launch.as_ref().is_some_and(|profile| {
            !profile.resume_command.is_empty()
                || crate::providers::fresh_argv(&profile.provider).is_some()
                || profile.session_id.as_deref().is_some_and(|session| {
                    crate::providers::resume_argv(&profile.provider, session).is_some()
                })
        });
        Self::Snapshot {
            saved,
            assistant,
            needs_native_resume,
        }
    }

    fn needs_native_resume(&self) -> bool {
        matches!(
            self,
            Self::Snapshot {
                needs_native_resume: true,
                ..
            }
        )
    }
}

/// Prioritized queue of cold-restored Panes awaiting PTY materialization.
#[derive(Default)]
pub(super) struct ColdRestoreQueue {
    entries: HashMap<PaneId, DeferredRestoreKind>,
    order: VecDeque<PaneId>,
    persist_pending: bool,
    /// Soft descriptor limit read at the restore preflight, so the per-turn
    /// budget check costs no system call.
    descriptor_limit: std::cell::Cell<Option<libc::rlim_t>>,
    /// Estimated usage when a spawn really ran out of descriptors. Automatic
    /// restore waits until usage falls below it, which only a release can do.
    exhausted_at: Option<usize>,
    /// Recovery Panes refused a PTY for lack of descriptors, oldest first.
    /// They retry on their own once a release frees capacity.
    capacity_blocked: VecDeque<PaneId>,
}

impl ColdRestoreQueue {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.persist_pending = false;
        self.descriptor_limit.set(None);
        self.exhausted_at = None;
        self.capacity_blocked.clear();
    }

    fn descriptor_limit(&self) -> libc::rlim_t {
        if let Some(limit) = self.descriptor_limit.get() {
            return limit;
        }
        let limit = descriptor_soft_limit();
        self.descriptor_limit.set(Some(limit));
        limit
    }

    /// Remember a Pane that was denied a PTY only because descriptors ran out.
    pub(super) fn note_capacity_blocked(&mut self, pane: PaneId) {
        if !self.capacity_blocked.contains(&pane) {
            self.capacity_blocked.push_back(pane);
        }
    }

    fn has_capacity_blocked(&self) -> bool {
        !self.capacity_blocked.is_empty()
    }

    #[cfg(test)]
    pub(super) fn capacity_blocked(&self) -> Vec<PaneId> {
        self.capacity_blocked.iter().copied().collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn contains(&self, pane: PaneId) -> bool {
        self.entries.contains_key(&pane)
    }

    pub(super) fn get(&self, pane: PaneId) -> Option<&DeferredRestoreKind> {
        self.entries.get(&pane)
    }

    pub(super) fn insert(&mut self, pane: PaneId, kind: DeferredRestoreKind) {
        self.entries.insert(pane, kind);
    }

    pub(super) fn remove(&mut self, pane: PaneId) -> Option<DeferredRestoreKind> {
        let removed = self.entries.remove(&pane);
        if removed.is_some() && self.order.len() > self.entries.len().saturating_mul(2) + 16 {
            self.order.retain(|id| self.entries.contains_key(id));
        }
        removed
    }

    pub(super) fn set_order(&mut self, order: VecDeque<PaneId>) {
        self.order = order;
    }

    pub(super) fn promote_front(&mut self, panes: &[PaneId]) {
        if panes.is_empty() || self.entries.is_empty() {
            return;
        }
        let promoted: HashSet<PaneId> = panes
            .iter()
            .copied()
            .filter(|pane| self.entries.contains_key(pane))
            .collect();
        if promoted.is_empty() {
            return;
        }
        let mut next = VecDeque::with_capacity(self.entries.len());
        let mut seen = HashSet::with_capacity(self.entries.len());
        for &pane in panes {
            if promoted.contains(&pane) && seen.insert(pane) {
                next.push_back(pane);
            }
        }
        for pane in self.order.drain(..) {
            if self.entries.contains_key(&pane) && seen.insert(pane) {
                next.push_back(pane);
            }
        }
        self.order = next;
    }

    /// Whether at least one queued Pane can be stepped right now without
    /// exceeding the background native-resume concurrency cap.
    fn has_runnable(&self, allow_native_resume: bool) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        if allow_native_resume {
            return true;
        }
        self.entries
            .values()
            .any(|kind| !kind.needs_native_resume())
    }

    /// Pop the highest-priority runnable Pane. When background native-resume
    /// slots are saturated, non-agent shells still advance ahead of blocked
    /// agent probes while preserving relative priority order.
    fn pop_next_runnable(
        &mut self,
        allow_native_resume: bool,
    ) -> Option<(PaneId, DeferredRestoreKind)> {
        if self.entries.is_empty() {
            self.order.clear();
            return None;
        }
        // Drop stale entries from the front first.
        while let Some(&front) = self.order.front() {
            if self.entries.contains_key(&front) {
                break;
            }
            self.order.pop_front();
        }
        let selected_index = self.order.iter().position(|pane| {
            self.entries
                .get(pane)
                .is_some_and(|kind| allow_native_resume || !kind.needs_native_resume())
        });
        let pane = if let Some(index) = selected_index {
            self.order.remove(index)?
        } else if !self.entries.is_empty() {
            // Safety fallback for any entry inserted without `set_order`.
            let fallback = self
                .entries
                .iter()
                .filter(|(_, kind)| allow_native_resume || !kind.needs_native_resume())
                .map(|(id, _)| *id)
                .min_by_key(|id| id.0)?;
            fallback
        } else {
            return None;
        };
        let kind = self.entries.remove(&pane)?;
        Some((pane, kind))
    }

    pub(super) fn mark_persist_pending(&mut self) {
        self.persist_pending = true;
    }

    pub(super) fn take_persist_pending(&mut self) -> bool {
        std::mem::take(&mut self.persist_pending)
    }

    #[cfg(test)]
    pub(super) fn queued_order(&self) -> Vec<PaneId> {
        let mut seen = HashSet::new();
        self.order
            .iter()
            .copied()
            .filter(|id| self.entries.contains_key(id) && seen.insert(*id))
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StorageRepair {
    PriorWrites,
    QueuePriorCheckpoint,
    QueueRetryCheckpoint,
    RetryWrites,
}

impl Server {
    pub(super) fn has_deferred_restore(&self) -> bool {
        !self.cold_restore.is_empty()
    }

    pub(super) fn is_deferred_restore(&self, pane: PaneId) -> bool {
        self.cold_restore.contains(pane)
    }

    pub(super) fn remove_deferred_restore(&mut self, pane: PaneId) -> bool {
        self.cold_restore.remove(pane).is_some()
    }

    /// Whether the event loop should schedule an immediate turn to advance
    /// background cold restore. Returns `false` when the queue is empty, when
    /// the agent runtime outbox is backpressured, or when only agent resumes
    /// remain while background probe slots are saturated (avoiding busy-spin).
    pub(super) fn can_step_cold_restore(&self) -> bool {
        if !self.running || self.agents.backpressured() {
            return false;
        }
        // A Pane that waited for descriptors is runnable only once a release
        // has made room, so a spent budget blocks in poll instead of spinning.
        if self.cold_restore.has_capacity_blocked()
            && self.restore_capacity_available(RestoreDemand::Interactive)
        {
            return true;
        }
        if self.cold_restore.is_empty()
            || !self.restore_capacity_available(RestoreDemand::Background)
        {
            return false;
        }
        let allow_native = self.native_restore_requests.len() < MAX_BACKGROUND_NATIVE_RESTORES;
        self.cold_restore.has_runnable(allow_native)
    }

    /// Visible Panes of `window`, with the active Pane first. A zoomed Tab
    /// exposes only its zoomed Pane until unzoomed.
    pub(super) fn visible_window_panes(&self, window: usize) -> Vec<PaneId> {
        let Some(win) = self.windows.get(window) else {
            return Vec::new();
        };
        if let Some(zoomed) = win.zoomed.filter(|pane| win.layout.contains_pane(*pane)) {
            return vec![zoomed];
        }
        ordered_tab_panes(win)
    }

    /// Whether `pane` is currently visible in the active Tab or visible
    /// Overwatch split.
    pub(super) fn is_pane_visible(&self, pane: PaneId) -> bool {
        self.windows
            .get(self.active_window)
            .is_some_and(|win| match win.zoomed {
                Some(z) => z == pane,
                None => win.layout.contains_pane(pane),
            })
            || (self.overwatch_chat_pane() == Some(pane) && self.overwatch_rect().is_some())
    }

    /// Order all remaining deferred Panes:
    /// 1. Unmaterialized siblings in the active Tab.
    /// 2. Remaining Tabs in the active Project (active Pane of each Tab first).
    /// 3. Remaining Projects in order (each Project's active Tab first, then
    ///    its other Tabs).
    /// 4. Any detached deferred Pane as a safety fallback.
    pub(super) fn schedule_cold_restore_order(&mut self) {
        if self.cold_restore.is_empty() {
            return;
        }
        let mut order = VecDeque::with_capacity(self.cold_restore.entries.len());
        let mut seen = HashSet::with_capacity(self.cold_restore.entries.len());
        let mut push_window = |win: &Win| {
            for pane in ordered_tab_panes(win) {
                if self.cold_restore.contains(pane) && seen.insert(pane) {
                    order.push_back(pane);
                }
            }
        };

        if let Some(active) = self.windows.get(self.active_window) {
            push_window(active);
        }
        for index in self.project_window_indices(self.active_project) {
            if index != self.active_window {
                push_window(&self.windows[index]);
            }
        }
        for project in &self.projects {
            if project.id == self.active_project {
                continue;
            }
            let tabs = self.project_window_indices(project.id);
            let preferred = project.active_pane.and_then(|pane| {
                tabs.iter()
                    .copied()
                    .find(|&index| self.windows[index].layout.contains_pane(pane))
            });
            if let Some(index) = preferred {
                push_window(&self.windows[index]);
            }
            for index in tabs {
                if Some(index) != preferred {
                    push_window(&self.windows[index]);
                }
            }
        }
        let mut leftovers: Vec<PaneId> = self
            .cold_restore
            .entries
            .keys()
            .copied()
            .filter(|pane| !seen.contains(pane))
            .collect();
        leftovers.sort_by_key(|pane| pane.0);
        for pane in leftovers {
            order.push_back(pane);
        }
        self.cold_restore.set_order(order);
    }

    /// Move all still-deferred Panes owned by `project` ahead of other
    /// Projects in the background queue (preserving that Project's active Tab
    /// first, then its remaining Tabs).
    pub(super) fn promote_project_priority(&mut self, project: ProjectId) {
        if self.cold_restore.is_empty() {
            return;
        }
        let tabs = self.project_window_indices(project);
        if tabs.is_empty() {
            return;
        }
        let preferred = self
            .projects
            .iter()
            .find(|item| item.id == project)
            .and_then(|item| item.active_pane)
            .and_then(|pane| {
                tabs.iter()
                    .copied()
                    .find(|&index| self.windows[index].layout.contains_pane(pane))
            });
        let mut panes = Vec::new();
        if let Some(index) = preferred {
            for pane in ordered_tab_panes(&self.windows[index]) {
                if self.cold_restore.contains(pane) {
                    panes.push(pane);
                }
            }
        }
        for index in tabs {
            if Some(index) == preferred {
                continue;
            }
            for pane in ordered_tab_panes(&self.windows[index]) {
                if self.cold_restore.contains(pane) {
                    panes.push(pane);
                }
            }
        }
        self.cold_restore.promote_front(&panes);
    }

    /// Immediately materialize one deferred Pane (e.g. direct input, send,
    /// paste, attach, or focus). O(1) no-op if already materialized.
    pub(super) fn promote_pane_now(&mut self, reg: &Registry, pane: PaneId) -> bool {
        if !self.cold_restore.contains(pane) {
            return false;
        }
        let Some(kind) = self.cold_restore.remove(pane) else {
            return false;
        };
        let _ = self.materialize_deferred_pane(reg, pane, kind, false);
        self.note_cold_restore_progress();
        true
    }

    /// Immediately materialize a bounded first batch of visible Pane(s) of
    /// `window`, keep any remaining visible siblings at the very front of the
    /// queue, and promote its Project's remaining Tabs ahead of other Projects.
    pub(super) fn promote_window_now(&mut self, reg: &Registry, window: usize) -> bool {
        if self.cold_restore.is_empty() {
            return false;
        }
        let Some(project) = self.windows.get(window).map(|win| win.project) else {
            return false;
        };
        let visible = self.visible_window_panes(window);
        let mut materialized = false;
        for &pane in visible.iter().take(COLD_RESTORE_BATCH_PANES) {
            if let Some(kind) = self.cold_restore.remove(pane) {
                let _ = self.materialize_deferred_pane(reg, pane, kind, false);
                materialized = true;
            }
        }
        self.promote_project_priority(project);
        if visible.len() > COLD_RESTORE_BATCH_PANES {
            self.cold_restore
                .promote_front(&visible[COLD_RESTORE_BATCH_PANES..]);
        }
        if materialized {
            self.note_cold_restore_progress();
        }
        materialized
    }

    /// Advance one bounded batch of background cold-restore work. Runs after
    /// ready mio events so client input and PTY reads are never starved.
    pub(super) fn step_cold_restore(&mut self, reg: &Registry) -> usize {
        if !self.running || self.agents.backpressured() {
            return 0;
        }
        let retried = self.retry_capacity_blocked(reg);
        if self.cold_restore.is_empty() {
            return retried;
        }
        let started = Instant::now();
        let mut stepped = 0usize;
        let mut visible_changed = false;
        let mut chrome_changed = false;

        while stepped + retried < COLD_RESTORE_BATCH_PANES {
            if stepped > 0 && started.elapsed() >= COLD_RESTORE_BATCH_BUDGET {
                break;
            }
            if self.agents.backpressured() {
                break;
            }
            // Off-screen Panes stay descriptor-less placeholders, with their
            // output and profile intact, until a release restores headroom.
            if !self.restore_capacity_available(RestoreDemand::Background) {
                break;
            }
            let allow_native = self.native_restore_requests.len() < MAX_BACKGROUND_NATIVE_RESTORES;
            let Some((pane, kind)) = self.cold_restore.pop_next_runnable(allow_native) else {
                break;
            };
            let was_visible = self.is_pane_visible(pane);
            let _ = self.materialize_deferred_pane(reg, pane, kind, false);
            stepped += 1;
            if was_visible {
                visible_changed = true;
            } else if self.overview.is_some()
                || self
                    .panes
                    .get(&pane)
                    .is_some_and(|p| p.recovery.is_some() || p.agent.is_some())
            {
                chrome_changed = true;
            }
        }

        if stepped > 0 {
            if visible_changed {
                self.relayout();
                self.full_repaint_all(reg);
            } else if chrome_changed {
                self.repaint_chrome_all(reg);
            }
            self.note_cold_restore_progress();
        }
        stepped + retried
    }

    /// Raise the soft descriptor limit toward what `panes` saved Panes need,
    /// with the same reservation a live handoff uses, then fix the budget the
    /// restore is measured against. Called once per restore, never on a timer.
    pub(super) fn preflight_restore_descriptors(&mut self, panes: usize) {
        // A refused increase is not an error: the budget below reflects the
        // limit actually in force and excess Panes simply wait.
        // Panes being retired still hold descriptors until the kernel reports
        // their exit, so they are reserved alongside the saved ones.
        let panes = panes.saturating_add(self.retiring_ptys.len());
        let _ = super::handoff::reserve_descriptors(panes, self.clients.len());
        let limit = descriptor_soft_limit();
        self.cold_restore.descriptor_limit.set(Some(limit));
    }

    pub(super) fn release_storage_capacity(&mut self) {
        // Leave half a full bootstrap reserve protected from other runtime
        // activity. The catalog and atomic checkpoint open only a few files.
        if self.storage_repair.is_none() {
            self.upgrade_reserve
                .truncate(self.upgrade_reserve.len().saturating_sub(6));
        }
    }

    pub(super) fn begin_storage_repair(&mut self) {
        self.storage_repair_timeout = false;
        self.storage_repair_deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
        // A checkpoint may still be queued on the core behind an earlier
        // snapshot. Place the fence after the actual write reaches the outbox.
        if self.checkpoint_pending && self.event_writes_enabled && !self.journal_failed {
            self.storage_repair = Some(StorageRepair::QueuePriorCheckpoint);
        } else {
            self.fence_storage(StorageRepair::PriorWrites);
        }
    }

    pub(super) fn storage_checkpoint_submitted(&mut self) {
        match self.storage_repair {
            Some(StorageRepair::QueuePriorCheckpoint) => {
                self.fence_storage(StorageRepair::PriorWrites)
            }
            Some(StorageRepair::QueueRetryCheckpoint) => {
                self.fence_storage(StorageRepair::RetryWrites)
            }
            _ => {}
        }
    }

    fn fence_storage(&mut self, phase: StorageRepair) {
        self.storage_repair = Some(phase);
        self.storage_fence = self.storage_fence.wrapping_add(1);
        self.agents
            .send(uniterm_proto::CoreToAgent::StorageRepairFence {
                request: self.storage_fence,
            });
    }

    pub(super) fn storage_fenced(&mut self, request: u64) {
        if request != self.storage_fence
            || !matches!(
                self.storage_repair,
                Some(StorageRepair::PriorWrites | StorageRepair::RetryWrites)
            )
        {
            return;
        }
        if self.storage_repair == Some(StorageRepair::PriorWrites) {
            // All earlier errors, including any racing the doctor's request,
            // are now known. Allow at most one retry per operator request.
            if self.checkpoint_error.is_some() && !self.journal_failed && self.event_writes_enabled
            {
                self.storage_repair = Some(StorageRepair::QueueRetryCheckpoint);
                self.persist();
                return;
            }
            if self.catalog_error.is_some() {
                self.persist_workspace_definition();
                self.fence_storage(StorageRepair::RetryWrites);
                return;
            }
        }
        self.finish_storage_repair();
    }

    fn finish_storage_repair(&mut self) {
        self.storage_repair = None;
        self.storage_repair_deadline = None;
        self.reserve_upgrade_capacity();
    }

    pub(super) fn expire_storage_repair(&mut self) {
        if self
            .storage_repair_deadline
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            // A stopped or stuck worker cannot retain the admission fence.
            // Its eventual replies still update the authoritative disk errors.
            self.storage_repair_timeout = true;
            self.finish_storage_repair();
        }
    }

    /// An explicit repair gives deferred launches another opportunity and requests
    /// headroom for the existing fleet without changing the machine's hard limit.
    pub(super) fn doctor_resources(
        &mut self,
        reg: &Registry,
        repair: bool,
    ) -> std::io::Result<uniterm_proto::ControlResult> {
        if repair {
            self.preflight_restore_descriptors(self.panes.len());
            if self.cold_restore.exhausted_at.is_some() {
                self.grow_descriptor_limit();
                // A user-triggered repair can probe a previously full table once.
                self.cold_restore.exhausted_at = None;
            }
            self.retry_capacity_blocked(reg);
            if self.storage_repair.is_none() {
                self.release_storage_capacity();
                self.begin_storage_repair();
            }
        }
        let mut limits = std::mem::MaybeUninit::uninit();
        // SAFETY: the kernel initializes the result on success.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limits.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let limits = unsafe { limits.assume_init() };
        Ok(uniterm_proto::ControlResult::Doctor {
            soft_limit: limits.rlim_cur,
            hard_limit: limits.rlim_max,
            pending_panes: self.cold_restore.capacity_blocked.len(),
            durability_error: self
                .storage_error()
                .or(self
                    .storage_repair_timeout
                    .then_some("Workspace storage repair timed out before acknowledgement"))
                .map(str::to_owned),
            storage_repair_pending: self.storage_repair.is_some(),
        })
    }

    /// Descriptors the core loop's own Panes and clients can hold right now,
    /// derived from the owning maps in constant time rather than by asking
    /// the kernel. A live Pane is charged its full allowance up front.
    pub(super) fn descriptor_usage(&self) -> usize {
        self.pane_tokens
            .len()
            .saturating_mul(DESCRIPTORS_PER_PANE)
            .saturating_add(self.retiring_ptys.len().saturating_mul(2))
            .saturating_add(self.clients.len())
    }

    /// Whether one more restored Pane fits under the soft limit while leaving
    /// the reserve that `demand` must not touch.
    pub(super) fn descriptor_headroom(&self, demand: RestoreDemand) -> bool {
        let reserve = match demand {
            RestoreDemand::Background => BACKGROUND_DESCRIPTOR_RESERVE,
            RestoreDemand::Interactive => INTERACTIVE_DESCRIPTOR_RESERVE,
        };
        let needed = self
            .descriptor_usage()
            .saturating_add(DESCRIPTORS_PER_PANE)
            .saturating_add(reserve);
        let needed = needed as libc::rlim_t;
        needed <= self.cold_restore.descriptor_limit()
    }

    /// Headroom for work nobody is waiting on at the keyboard. After a real
    /// shortage it also requires that this server released something since,
    /// so automatic restore never retries into the same exhausted table.
    fn restore_capacity_available(&self, demand: RestoreDemand) -> bool {
        let exhausted_at = self.cold_restore.exhausted_at;
        self.descriptor_headroom(demand)
            && exhausted_at.is_none_or(|at| self.descriptor_usage() < at)
    }

    /// Reserve enough descriptors for a requested launch and its control connections.
    pub(super) fn ensure_interactive_headroom(&mut self) -> bool {
        let estimated_room = self.descriptor_headroom(RestoreDemand::Interactive);
        let kernel_was_full = self
            .cold_restore
            .exhausted_at
            .is_some_and(|at| self.descriptor_usage() >= at);
        if estimated_room && !kernel_was_full {
            return true;
        }
        let grew = self.grow_descriptor_limit();
        // Other descriptors may have closed since the kernel refused. A
        // human retry can probe once even when policy forbids an increase.
        estimated_room || grew && self.descriptor_headroom(RestoreDemand::Interactive)
    }

    /// The reason shown in a Pane that was refused a PTY by the budget.
    pub(super) fn descriptor_shortage(&self) -> std::io::Error {
        std::io::Error::other(DescriptorShortage(self.cold_restore.descriptor_limit()))
    }

    /// Raise the soft limit for a Pane the user is asking for now, as far as
    /// the hard limit allows, and report whether it rose. Called only from an
    /// explicit creation, promotion or retry that found no room.
    pub(super) fn grow_descriptor_limit(&mut self) -> bool {
        let before = descriptor_soft_limit();
        if before == libc::RLIM_INFINITY {
            return false;
        }
        // Grow in steps of several Panes so a run of new Tabs costs one call.
        // Starting from the limit in force also covers descriptors the
        // estimate cannot see, which is what a real shortage means.
        let held = self
            .pane_tokens
            .len()
            .saturating_add(self.retiring_ptys.len());
        let covered = usize::try_from(before).unwrap_or(usize::MAX) / DESCRIPTORS_PER_PANE;
        let panes = held.max(covered).saturating_add(16);
        let _ = super::handoff::reserve_descriptors(panes, self.clients.len());
        let after = descriptor_soft_limit();
        self.cold_restore.descriptor_limit.set(Some(after));
        if after <= before {
            return false;
        }
        // The table that was full is larger now.
        self.cold_restore.exhausted_at = None;
        true
    }

    /// Learn from a restore spawn. Success proves capacity returned; a real
    /// shortage records the usage at which the descriptor table was full.
    pub(super) fn note_restore_spawn(&mut self, pane: PaneId, result: &std::io::Result<()>) {
        match result {
            Ok(()) => {
                self.cold_restore.exhausted_at = None;
                self.cold_restore.capacity_blocked.retain(|id| *id != pane);
            }
            Err(error) if descriptor_exhausted(error) => {
                self.cold_restore.exhausted_at = Some(self.descriptor_usage());
                self.cold_restore.note_capacity_blocked(pane);
            }
            Err(_) => {}
        }
    }

    /// Retry one Pane that was waiting only for descriptors, through the same
    /// path as a human Enter. Runs only after a release made room; with no
    /// capacity it does nothing and arms nothing.
    fn retry_capacity_blocked(&mut self, reg: &Registry) -> usize {
        while self.cold_restore.has_capacity_blocked() {
            if !self.restore_capacity_available(RestoreDemand::Interactive) {
                return 0;
            }
            let Some(id) = self.cold_restore.capacity_blocked.pop_front() else {
                return 0;
            };
            // A closed Pane, or one whose executable check is still running,
            // needs no retry from here.
            if self.native_restore_pending(id) {
                continue;
            }
            let Some(recovery) = self
                .panes
                .get_mut(&id)
                .and_then(|pane| pane.recovery.as_mut())
            else {
                continue;
            };
            recovery.retry = true;
            self.recovery_pending
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.retry_restored_panes(reg);
            return 1;
        }
        0
    }

    /// Coalesce snapshot persistence while cold restore is draining, flushing
    /// one final snapshot once all deferred Panes and native resumes settle.
    pub(super) fn note_cold_restore_progress(&mut self) {
        if !self.event_writes_enabled {
            return;
        }
        if self.cold_restore.is_empty() && self.native_restore_requests.is_empty() {
            if self.cold_restore.take_persist_pending() {
                self.persist();
            }
        } else {
            self.cold_restore.mark_persist_pending();
            self.mark_snapshot_dirty();
        }
    }

    /// Strictly materialize one deferred Pane during initial startup. Fatal
    /// PTY allocation failures return `Err` so `restore()` can abort cleanly
    /// and preserve the original checkpoint on disk.
    pub(super) fn materialize_deferred_pane_strict(
        &mut self,
        reg: &Registry,
        pane: PaneId,
    ) -> std::io::Result<()> {
        let Some(kind) = self.cold_restore.remove(pane) else {
            return Ok(());
        };
        self.materialize_deferred_pane(reg, pane, kind, true)
    }

    fn materialize_deferred_pane(
        &mut self,
        reg: &Registry,
        pane_id: PaneId,
        kind: DeferredRestoreKind,
        strict: bool,
    ) -> std::io::Result<()> {
        let Some(mut old) = self.panes.remove(&pane_id) else {
            return Ok(());
        };
        let live_metadata = std::mem::take(&mut old.metadata);
        let auto_name_enabled = old.auto_name_enabled;
        let editor_file = old.editor_file.take();
        let size = old.pty.size();
        let rect = Rect::new(0, 0, size.0.max(1), size.1.max(1));

        let current_project = self
            .windows
            .iter()
            .find(|window| window.layout.contains_pane(pane_id))
            .map(|window| window.project);
        let current_root = current_project.and_then(|project| {
            self.projects
                .iter()
                .find(|item| item.id == project)
                .map(|item| PathBuf::from(&item.root))
        });

        match kind {
            DeferredRestoreKind::Snapshot {
                mut saved,
                assistant,
                ..
            } => {
                // Preserve any live non-expiring metadata edits made while deferred.
                let mut metadata = non_expiring_metadata(&live_metadata);
                copy_failure_marker(&saved, &mut metadata);
                saved.metadata = metadata;
                let (project, project_cwd) = if assistant {
                    (None, None)
                } else {
                    (current_project, current_root)
                };
                match self.restore_pane_resolved_at_size(
                    reg,
                    saved.with_content(saved.content.clone().into_stored_lines()),
                    project,
                    project_cwd.as_deref(),
                    None,
                    rect,
                ) {
                    Ok(()) => {
                        if let Some(pane) = self.panes.get_mut(&pane_id) {
                            pane.metadata = live_metadata;
                            pane.auto_name_enabled = auto_name_enabled;
                            pane.editor_file = editor_file;
                        }
                        Ok(())
                    }
                    Err(error) if strict => {
                        old.metadata = live_metadata;
                        old.editor_file = editor_file;
                        self.panes.insert(pane_id, old);
                        Err(error)
                    }
                    Err(error) => {
                        // Even under descriptor exhaustion in the background,
                        // retain the Pane and its saved history for Enter retry.
                        let mut fallback = old;
                        fallback
                            .term
                            .grid_mut()
                            .load_scrollback(&saved.content.clone().into_stored_lines());
                        fallback.metadata = live_metadata;
                        fallback.editor_file = editor_file;
                        fallback.launch_args = saved.launch_args.clone();
                        fallback.recovery = Some(PaneRecovery {
                            diagnostic: unavailable_diagnostic(&error, true),
                            saved: crate::persist::PaneSnap {
                                id: saved.id,
                                cwd: saved.cwd,
                                content: saved.content,
                                metadata: saved.metadata,
                                launch_args: saved.launch_args,
                                agent_launch: saved.agent_launch,
                            },
                            retry: false,
                            pending: self.recovery_pending.clone(),
                        });
                        fallback.paint_recovery_diagnostic();
                        self.panes.insert(pane_id, fallback);
                        if !self.recovery_panes.contains(&pane_id) {
                            self.recovery_panes.push(pane_id);
                        }
                        Ok(())
                    }
                }
            }
            DeferredRestoreKind::CleanShell { cwd } => {
                let effective_cwd = current_root
                    .filter(|path| path.is_dir())
                    .or_else(|| cwd.filter(|path| path.is_dir()));
                let spawned = self
                    .spawn_pane_with_id_at_size_quiet(
                        reg,
                        pane_id,
                        &[],
                        effective_cwd.as_deref(),
                        rect,
                    )
                    .or_else(|error| {
                        if effective_cwd.is_some() {
                            self.spawn_pane_with_id_at_size_quiet(reg, pane_id, &[], None, rect)
                        } else {
                            Err(error)
                        }
                    });
                match spawned {
                    Ok(()) => {
                        if let Some(pane) = self.panes.get_mut(&pane_id) {
                            pane.metadata = live_metadata;
                            pane.auto_name_enabled = auto_name_enabled;
                            pane.editor_file = editor_file;
                        }
                        Ok(())
                    }
                    Err(error) if strict => {
                        old.metadata = live_metadata;
                        old.editor_file = editor_file;
                        self.panes.insert(pane_id, old);
                        Err(error)
                    }
                    Err(error) => {
                        let mut fallback = old;
                        fallback.metadata = live_metadata;
                        fallback.editor_file = editor_file;
                        fallback.recovery = Some(PaneRecovery {
                            diagnostic: unavailable_diagnostic(&error, false),
                            saved: crate::persist::PaneSnap {
                                id: pane_id,
                                cwd: effective_cwd.map(|path| path.to_string_lossy().into_owned()),
                                content: Default::default(),
                                metadata: non_expiring_metadata(&fallback.metadata),
                                launch_args: Vec::new(),
                                agent_launch: None,
                            },
                            retry: false,
                            pending: self.recovery_pending.clone(),
                        });
                        fallback.paint_recovery_diagnostic();
                        self.panes.insert(pane_id, fallback);
                        if !self.recovery_panes.contains(&pane_id) {
                            self.recovery_panes.push(pane_id);
                        }
                        Ok(())
                    }
                }
            }
        }
    }

    /// Build a snapshot record for a still-deferred Pane without materializing
    /// it or re-scanning an empty grid. Preserves saved scrollback, cwd,
    /// launch_args, agent_launch, and any live non-expiring metadata edits.
    pub(super) fn deferred_pane_snapshot(
        &self,
        id: PaneId,
        pane: &Pane,
        content: bool,
    ) -> Option<crate::persist::PaneSnap<uniterm_core::GridCapture>> {
        let kind = self.cold_restore.get(id)?;
        let mut metadata = non_expiring_metadata(&pane.metadata);
        if let DeferredRestoreKind::Snapshot { saved, .. } = kind {
            copy_failure_marker(saved, &mut metadata);
        }
        match kind {
            DeferredRestoreKind::Snapshot { saved, .. } => Some(crate::persist::PaneSnap {
                id,
                cwd: saved.cwd.clone(),
                content: if content {
                    saved.content.clone()
                } else {
                    Default::default()
                },
                metadata,
                launch_args: saved.launch_args.clone(),
                agent_launch: saved.agent_launch.clone(),
            }),
            DeferredRestoreKind::CleanShell { cwd } => Some(crate::persist::PaneSnap {
                id,
                cwd: cwd
                    .as_ref()
                    .or(pane.cwd.as_ref())
                    .map(|path| path.to_string_lossy().into_owned()),
                content: Default::default(),
                metadata,
                launch_args: Vec::new(),
                agent_launch: None,
            }),
        }
    }

    /// Format saved scrollback lines for `PaneRead` while a crash-snapshot Pane
    /// is still deferred, matching `Terminal::automation_output_text`.
    pub(super) fn deferred_pane_output_text(&self, id: PaneId, max_lines: usize) -> Option<String> {
        let DeferredRestoreKind::Snapshot { saved, .. } = self.cold_restore.get(id)? else {
            return None;
        };
        Some(
            saved
                .content
                .tail_text(self.config.scrollback_limit, max_lines),
        )
    }

    /// Preserve known failures on an intentional stop. A queued provider has
    /// no failed launch simply because startup has not reached it yet.
    pub(super) fn retain_failed_restore(&self, id: PaneId) -> bool {
        if let Some(pane) = self.panes.get(&id) {
            if let Some(recovery) = pane.recovery.as_ref() {
                if self.is_unstarted_plain_shell(id, pane, &recovery.saved) {
                    return false;
                }
                return !self.native_restore_pending(id) || known_native_failure(&recovery.saved);
            }
        }
        let Some(DeferredRestoreKind::Snapshot {
            saved, assistant, ..
        }) = self.cold_restore.get(id)
        else {
            return false;
        };
        if known_native_failure(saved) {
            return true;
        }
        let project_cwd = if *assistant {
            None
        } else {
            self.windows
                .iter()
                .find(|window| window.layout.contains_pane(id))
                .and_then(|window| {
                    self.projects
                        .iter()
                        .find(|project| project.id == window.project)
                })
                .map(|project| PathBuf::from(&project.root))
                .filter(|path| path.is_absolute())
        };
        let saved_cwd = saved
            .cwd
            .as_ref()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let has_valid_dir = saved_cwd.as_deref().is_some_and(Path::is_dir)
            || project_cwd.as_deref().is_some_and(Path::is_dir);
        (saved_cwd.is_some() || project_cwd.is_some()) && !has_valid_dir
    }

    /// A shell that never ran and holds nothing a fresh shell in its Project
    /// would lack: no profile, command, output or metadata, and no directory
    /// of its own. The Workspace definition already restores exactly that, so
    /// it must not turn an intentional stop into a retained checkpoint. Any
    /// saved data keeps the Pane retained.
    fn is_unstarted_plain_shell(
        &self,
        id: PaneId,
        pane: &Pane,
        saved: &crate::persist::PaneSnap<uniterm_core::GridCapture>,
    ) -> bool {
        if saved.agent_launch.is_some()
            || !saved.launch_args.is_empty()
            || !saved.metadata.is_empty()
            || !saved.content.is_empty()
            || pane.metadata.values().any(|value| value.expires.is_none())
        {
            return false;
        }
        let Some(cwd) = saved.cwd.as_deref() else {
            return true;
        };
        self.windows
            .iter()
            .find(|window| window.layout.contains_pane(id))
            .and_then(|window| {
                self.projects
                    .iter()
                    .find(|project| project.id == window.project)
            })
            .is_some_and(|project| project.root == cwd)
    }

    /// Whether any Pane requires unavailable-profile retention on clean stop.
    pub(super) fn has_unavailable_panes_on_stop(&self) -> bool {
        self.panes.keys().any(|&id| self.retain_failed_restore(id))
    }

    /// Promote a deferred Pane before delivering input through the shared path.
    pub(super) fn send_pane_input(
        &mut self,
        reg: &Registry,
        pane_id: PaneId,
        bytes: &[u8],
    ) -> Option<bool> {
        self.promote_pane_now(reg, pane_id);
        self.deliver_terminal_keys(reg, pane_id, bytes)
    }

    /// Promote a deferred Pane before delivering a paste through the shared path.
    pub(super) fn send_pane_paste(
        &mut self,
        reg: &Registry,
        pane_id: PaneId,
        text: &str,
        submit: bool,
    ) -> Option<bool> {
        self.promote_pane_now(reg, pane_id);
        self.deliver_terminal_input(pane_id, !text.is_empty() || submit, |pane| {
            Self::queue_pane_paste(reg, pane, text, submit)
        })
    }
}

fn ordered_tab_panes(win: &Win) -> Vec<PaneId> {
    let mut panes = Vec::new();
    if win.layout.contains_pane(win.active) {
        panes.push(win.active);
    }
    for id in win.layout.pane_ids() {
        if id != win.active {
            panes.push(id);
        }
    }
    panes
}

fn non_expiring_metadata(metadata: &HashMap<String, MetadataValue>) -> Vec<(String, String)> {
    let mut values: Vec<(String, String)> = metadata
        .iter()
        .filter(|(_, value)| value.expires.is_none())
        .map(|(key, value)| (key.clone(), value.value.clone()))
        .collect();
    values.sort();
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::reaper::common;
    use uniterm_proto::{
        CoreToAgent, ProjectId, WorkspaceDefinition, WorkspaceLayoutDefinition,
        WorkspaceProjectDefinition, WorkspaceTabDefinition,
    };

    fn cold_restore_fixture() -> (Server, Poll, PathBuf) {
        common::isolate_state();
        let name = common::unique_workspace_name();
        let dir = common::socket_root().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(format!("{name}.sock"));
        let (server, poll) =
            Server::bind_for_recovery(&socket, "/bin/sh", 80, 24, false, false).unwrap();
        (server, poll, dir)
    }

    fn single_pane_tab(name: Option<&str>) -> WorkspaceTabDefinition {
        WorkspaceTabDefinition {
            stack_expanded: false,
            parent_tab: None,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            name: name.map(str::to_string),
            layout: WorkspaceLayoutDefinition::Pane,
        }
    }

    fn three_pane_tab(name: &str) -> WorkspaceTabDefinition {
        WorkspaceTabDefinition {
            stack_expanded: false,
            parent_tab: None,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            name: Some(name.into()),
            layout: WorkspaceLayoutDefinition::Split {
                dir: SplitDir::Vertical,
                first_ratio: 5000,
                first: Box::new(WorkspaceLayoutDefinition::Pane),
                second: Box::new(WorkspaceLayoutDefinition::Split {
                    dir: SplitDir::Horizontal,
                    first_ratio: 5000,
                    first: Box::new(WorkspaceLayoutDefinition::Pane),
                    second: Box::new(WorkspaceLayoutDefinition::Pane),
                }),
            },
        }
    }

    #[test]
    fn catalog_restore_264_panes_stages_offscreen_with_bounded_outbox_and_priority_order() {
        let (mut server, mut poll, dir) = cold_restore_fixture();
        let requests = server.agents.capture_requests();
        let root = dir.to_string_lossy().into_owned();

        let projects: Vec<WorkspaceProjectDefinition> = (1..=12)
            .map(|p| WorkspaceProjectDefinition {
                id: ProjectId(p),
                name: format!("project-{p}"),
                root: root.clone(),
                worktree: None,
                active_tab: if p == 2 {
                    3
                } else if p == 1 {
                    2
                } else {
                    0
                },
                tabs: (0..22).map(|_| single_pane_tab(None)).collect(),
            })
            .collect();
        let definition = WorkspaceDefinition {
            version: WorkspaceDefinition::VERSION,
            active_project: ProjectId(2),
            agent_scope_workspace: true,
            server_scope_workspace: true,
            file_sort: uniterm_proto::FileSort::default(),
            projects,
        };

        server.event_writes_enabled = true;
        server.restore_workspace_definition(poll.registry(), definition);

        // Only the 1 visible active Pane launches synchronously; all 263
        // off-screen Panes remain zero-descriptor placeholders.
        assert_eq!(server.panes.len(), 264);
        assert_eq!(server.cold_restore.len(), 263);
        let active_pane = server.windows[server.active_window].active;
        assert_eq!(server.active_project, ProjectId(2));
        assert!(server.panes[&active_pane].pty.child_pid().is_some());
        assert!(!server.panes[&active_pane].pty.is_deferred());

        let deferred_count = server
            .panes
            .iter()
            .filter(|(id, pane)| {
                **id != active_pane
                    && pane.pty.is_deferred()
                    && pane.pty.registered_fd().is_none()
                    && pane.pty.child_pid().is_none()
            })
            .count();
        assert_eq!(deferred_count, 263);

        // Outbox stays healthy and O(1) during bulk 264-pane catalog staging.
        assert!(server.agents.check_health().is_ok());
        let startup_messages: Vec<CoreToAgent> = requests.try_iter().collect();
        assert!(
            startup_messages.len() <= 2,
            "expected O(1) runtime messages for 264 staged panes, got {}",
            startup_messages.len()
        );
        assert!(startup_messages
            .iter()
            .all(|msg| !matches!(msg, CoreToAgent::EventAppend { .. })));

        // Provider evidence refresh must skip all 263 childless placeholders.
        server.refresh_provider_evidence();
        let evidence_messages: Vec<CoreToAgent> = requests.try_iter().collect();
        assert_eq!(evidence_messages.len(), 1);
        assert!(matches!(
            evidence_messages[0],
            CoreToAgent::PaneEvidence { pane, .. } if pane == active_pane
        ));

        // Priority order drains active Project 2's remaining 21 tabs first,
        // then Project 1 starting with its preferred active tab (index 2).
        let order = server.cold_restore.queued_order();
        assert_eq!(order.len(), 263);
        let project2_remaining: Vec<PaneId> = server
            .project_window_indices(ProjectId(2))
            .into_iter()
            .filter(|&index| index != server.active_window)
            .map(|index| server.windows[index].active)
            .collect();
        assert_eq!(&order[..21], project2_remaining.as_slice());
        let project1_tabs = server.project_window_indices(ProjectId(1));
        assert_eq!(order[21], server.windows[project1_tabs[2]].active);

        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn promotion_on_tab_project_split_and_direct_input_materializes_and_reprioritizes() {
        let (mut server, mut poll, dir) = cold_restore_fixture();
        let requests = server.agents.capture_requests();
        let root = dir.to_string_lossy().into_owned();

        let definition = WorkspaceDefinition {
            version: WorkspaceDefinition::VERSION,
            active_project: ProjectId(1),
            agent_scope_workspace: true,
            server_scope_workspace: true,
            file_sort: uniterm_proto::FileSort::default(),
            projects: vec![
                WorkspaceProjectDefinition {
                    id: ProjectId(1),
                    name: "one".into(),
                    root: root.clone(),
                    worktree: None,
                    active_tab: 0,
                    tabs: vec![
                        single_pane_tab(Some("p1-t0")),
                        single_pane_tab(Some("p1-t1")),
                    ],
                },
                WorkspaceProjectDefinition {
                    id: ProjectId(2),
                    name: "two".into(),
                    root: root.clone(),
                    worktree: None,
                    active_tab: 0,
                    tabs: vec![three_pane_tab("p2-split"), single_pane_tab(Some("p2-t1"))],
                },
                WorkspaceProjectDefinition {
                    id: ProjectId(3),
                    name: "three".into(),
                    root,
                    worktree: None,
                    active_tab: 0,
                    tabs: vec![
                        single_pane_tab(Some("p3-t0")),
                        single_pane_tab(Some("p3-t1")),
                    ],
                },
            ],
        };

        server.restore_workspace_definition(poll.registry(), definition);
        let _drain: Vec<_> = requests.try_iter().collect();

        // Switch to Project 2's 3-pane split tab.
        let p2_tabs = server.project_window_indices(ProjectId(2));
        let split_window = p2_tabs[0];
        let split_panes = server.windows[split_window].layout.pane_ids();
        assert_eq!(split_panes.len(), 3);
        let p2_other_pane = server.windows[p2_tabs[1]].active;

        server.activate_window(poll.registry(), split_window);

        // First COLD_RESTORE_BATCH_PANES (2) visible panes launch immediately;
        // the 3rd sibling stays at the very front ahead of Project 2's other tab.
        assert!(server.panes[&split_panes[0]].pty.child_pid().is_some());
        assert!(server.panes[&split_panes[1]].pty.child_pid().is_some());
        assert!(server.panes[&split_panes[2]].pty.is_deferred());
        let order = server.cold_restore.queued_order();
        assert_eq!(order[0], split_panes[2]);
        assert_eq!(order[1], p2_other_pane);

        // Direct input to a still-deferred Pane in Project 3 promotes it immediately.
        let p3_tabs = server.project_window_indices(ProjectId(3));
        let p3_target = server.windows[p3_tabs[0]].active;
        let p3_close_target = server.windows[p3_tabs[1]].active;
        assert!(server.panes[&p3_target].pty.is_deferred());
        assert_eq!(
            server.send_pane_input(poll.registry(), p3_target, b"echo hi\n"),
            Some(true)
        );
        assert!(server.panes[&p3_target].pty.child_pid().is_some());
        assert!(!server.is_deferred_restore(p3_target));

        // Closing a still-deferred Pane removes it without sending PaneClosed.
        let _drain: Vec<_> = requests.try_iter().collect();
        server.close_pane(poll.registry(), p3_close_target);
        assert!(!server.is_deferred_restore(p3_close_target));
        assert!(!server.panes.contains_key(&p3_close_target));
        let close_messages: Vec<CoreToAgent> = requests.try_iter().collect();
        assert!(close_messages.iter().all(
            |msg| !matches!(msg, CoreToAgent::PaneClosed { pane } if *pane == p3_close_target)
        ));

        // Each background step stays within COLD_RESTORE_BATCH_PANES and
        // materializes the 3rd visible split sibling first, followed by
        // Project 2's other tab.
        let first_step = server.step_cold_restore(poll.registry());
        assert!((1..=COLD_RESTORE_BATCH_PANES).contains(&first_step));
        assert!(server.panes[&split_panes[2]].pty.child_pid().is_some());
        if first_step == 1 {
            let next_step = server.step_cold_restore(poll.registry());
            assert!((1..=COLD_RESTORE_BATCH_PANES).contains(&next_step));
        }
        assert!(server.panes[&p2_other_pane].pty.child_pid().is_some());

        // Drain remaining deferred pane and verify idle state disarms stepping.
        while server.can_step_cold_restore() {
            assert!(server.step_cold_restore(poll.registry()) <= COLD_RESTORE_BATCH_PANES);
        }
        assert!(!server.has_deferred_restore());
        assert!(!server.can_step_cold_restore());

        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn snapshot_cold_restore_preserves_output_metadata_handoff_and_agent_concurrency_bound() {
        let (mut server, mut poll, dir) = cold_restore_fixture();
        let _requests = server.agents.capture_requests();
        let root = dir.to_string_lossy().into_owned();

        // Build a 6-window snapshot:
        //   0 (active): plain shell
        //   1: deferred shell with saved scrollback & metadata
        //   2, 3, 4: deferred resumable agent Panes
        //   5: deferred shell behind the agents
        server
            .bootstrap_default_project(poll.registry(), &[])
            .unwrap();
        let p0 = server.windows[0].active;
        server.projects[0].root = root.clone();
        let mut ids = vec![p0];
        for _ in 0..5 {
            let id = server.spawn_pane(poll.registry(), &[]).unwrap();
            server.push_window(id);
            ids.push(id);
        }
        server
            .panes
            .get_mut(&ids[1])
            .unwrap()
            .term
            .feed(b"saved-line-alpha\r\nsaved-line-beta\r\n");

        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        snapshot.active_window = 0;
        snapshot.windows[1].panes[0].cwd = Some(root.clone());
        snapshot.windows[1].panes[0].metadata = vec![("saved-key".into(), "saved-val".into())];
        let profile = crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: Some("session-1".into()),
            resume_command: vec!["codex".into(), "resume".into(), "session-1".into()],
        };
        for idx in 2..=4 {
            snapshot.windows[idx].panes[0].cwd = Some(root.clone());
            snapshot.windows[idx].panes[0].agent_launch = Some(profile.clone());
        }
        snapshot.windows[5].panes[0].cwd = Some(root);

        server.restore(poll.registry(), snapshot).unwrap();

        // Active window launches; the 5 off-screen windows stay deferred.
        assert!(server.panes[&ids[0]].pty.child_pid().is_some());
        assert_eq!(server.cold_restore.len(), 5);
        for &id in &ids[1..] {
            assert!(server.panes[&id].pty.is_deferred());
        }

        // PaneRead returns saved scrollback without materializing the deferred Pane,
        // matching Terminal::automation_output_text once materialized.
        let (output, _) = server.bounded_pane_output(ids[1], 50).unwrap();
        assert!(output.contains("saved-line-alpha"));
        assert!(output.contains("saved-line-beta"));
        assert!(server.panes[&ids[1]].pty.is_deferred());

        // Live metadata edit on a deferred Pane survives mid-restore snapshot capture.
        server.panes.get_mut(&ids[1]).unwrap().metadata.insert(
            "live-edit".into(),
            MetadataValue {
                value: "kept".into(),
                expires: None,
            },
        );
        let mid_snap = server.snapshot();
        assert!(mid_snap.windows[1].panes[0]
            .metadata
            .iter()
            .any(|(k, v)| k == "saved-key" && v == "saved-val"));
        assert!(mid_snap.windows[1].panes[0]
            .metadata
            .iter()
            .any(|(k, v)| k == "live-edit" && v == "kept"));

        // Seamless handoff refuses mid-restore while deferred Panes remain.
        server.event_writes_enabled = true;
        let Err(handoff_err) = super::handoff::WorkspaceModel::capture(&server) else {
            panic!("handoff must report busy while cold restore is active");
        };
        assert!(
            handoff_err.to_string().contains("recovering"),
            "unexpected handoff error: {handoff_err}"
        );

        // Drain runnable background work in bounded steps until only the
        // 3rd agent remains blocked behind MAX_BACKGROUND_NATIVE_RESTORES.
        let mut total_stepped = 0usize;
        while server.can_step_cold_restore() {
            let stepped = server.step_cold_restore(poll.registry());
            assert!((1..=COLD_RESTORE_BATCH_PANES).contains(&stepped));
            assert!(server.native_restore_requests.len() <= MAX_BACKGROUND_NATIVE_RESTORES);
            total_stepped += stepped;
        }
        assert_eq!(total_stepped, 4);

        // Deferred shell ids[1] preserved live metadata, both agent slots
        // filled (ids[2], ids[3]), deferred shell ids[5] still advanced ahead
        // of the 3rd agent ids[4], and the loop now disarms without spinning.
        assert!(server.panes[&ids[1]].pty.child_pid().is_some());
        assert_eq!(
            server.panes[&ids[1]]
                .metadata
                .get("live-edit")
                .map(|m| m.value.as_str()),
            Some("kept")
        );
        assert_eq!(
            server.native_restore_requests.len(),
            MAX_BACKGROUND_NATIVE_RESTORES
        );
        assert!(server.panes[&ids[5]].pty.child_pid().is_some());
        assert!(server.is_deferred_restore(ids[4]));
        assert!(!server.can_step_cold_restore());

        server.retire_all_ptys(&mut poll);
    }

    fn live_panes(server: &Server) -> usize {
        server
            .panes
            .values()
            .filter(|pane| pane.pty.child_pid().is_some())
            .count()
    }

    #[test]
    fn storage_repair_fences_delayed_checkpoints_and_releases_stalled_admission() {
        use uniterm_proto::AgentToCore;
        let (mut server, mut poll, _) = cold_restore_fixture();
        server
            .bootstrap_default_project(poll.registry(), &[])
            .unwrap();
        let requests = server.agents.capture_requests();
        server.event_writes_enabled = true;
        server.checkpoint_pending = true;
        server.checkpoint_in_flight = true;
        server.begin_storage_repair();
        let reg = poll.registry();
        assert!(!server.on_accept(reg));
        assert!(server.accept_after_storage);
        assert!(requests.try_iter().next().is_none());

        let ack = |server: &mut Server, error| {
            server.on_agent_reply(
                reg,
                AgentToCore::CheckpointFinished {
                    workspace: server.name.clone(),
                    sequence: server.log.current_sequence(),
                    error,
                },
            );
        };
        let next_fence = || {
            let mut checkpoint = false;
            for request in requests.try_iter() {
                match request {
                    CoreToAgent::SnapshotSave { .. } => checkpoint = true,
                    CoreToAgent::StorageRepairFence { request } => {
                        assert!(checkpoint);
                        return request;
                    }
                    _ => {}
                }
            }
            panic!("missing ordered checkpoint and fence");
        };
        ack(&mut server, None);
        server.flush_snapshot_due();
        let first = next_fence();
        ack(&mut server, Some(("snapshot save".into(), "EMFILE".into())));
        server.storage_fenced(first);
        let retry = next_fence();
        assert!(server.storage_repair.is_some());
        ack(&mut server, None);
        server.storage_fenced(retry);
        assert!(server.storage_repair.is_none() && server.storage_error().is_none());
        assert!(server.storage_repair_deadline.is_none());

        server.begin_storage_repair();
        let stale = server.storage_fence;
        assert!(!server.on_accept(reg));
        server.storage_repair_deadline = Some(Instant::now());
        server.expire_storage_repair();
        assert!(server.storage_repair_timeout);
        assert!(!server.on_accept(reg) && !server.accept_after_storage);
        server.storage_fenced(stale);
        assert!(server.storage_repair_timeout);

        server.checkpoint_pending = true;
        server.begin_storage_repair();
        server.on_agent_reply(
            reg,
            AgentToCore::DurabilityError {
                workspace: server.name.clone(),
                operation: "event append".into(),
                error: "unrecorded sequence".into(),
            },
        );
        server.storage_fenced(server.storage_fence);
        assert!(server.journal_failed && server.storage_repair.is_none());
        assert!(server
            .storage_error()
            .unwrap()
            .contains("unrecorded sequence"));
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn doctor_repairs_prior_and_racing_catalog_failures_at_hard_limit() {
        use std::os::fd::AsFd;
        use std::time::{Duration, Instant};
        use uniterm_proto::AgentToCore;
        const CHILD: &str = "UNITERM_STORAGE_REPAIR_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let state = common::isolate_state();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "server::cold_restore::tests::doctor_repairs_prior_and_racing_catalog_failures_at_hard_limit", "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_STATE_HOME", state)
                .env("XDG_RUNTIME_DIR", common::socket_root())
                .status().unwrap();
            assert!(status.success());
            return;
        }

        let limits = libc::rlimit {
            rlim_cur: 96,
            rlim_max: 96,
        };
        // SAFETY: lower only the disposable re-executed process's limits.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
        super::super::handoff::register_launcher(|_, _, _| Ok(None));
        let (mut server, mut poll, _) = cold_restore_fixture();
        let reg = poll.registry();
        server.bootstrap_default_project(reg, &[]).unwrap();
        server.workspace_catalog_enabled = true;
        server.agents.activate_prepared_runtime();
        server.reserve_upgrade_capacity();
        let slots = server.upgrade_reserve.len();
        assert!(slots >= 4);
        let mut filler = Vec::new();
        for race in [false, true] {
            server.projects[0].name = format!("catalog-{race}");
            while let Ok(fd) = server.listener.as_fd().try_clone_to_owned() {
                filler.push(fd);
            }
            server.persist_workspace_definition();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut prior = None;
            while prior.is_none() {
                assert!(Instant::now() < deadline);
                for reply in server.agents.drain() {
                    if let AgentToCore::WorkspaceCatalogSaved { error, .. } = &reply {
                        assert!(error.as_ref().unwrap().contains("Too many open files"));
                        prior = Some(reply);
                    } else {
                        server.on_agent_reply(reg, reply);
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if !race {
                server.on_agent_reply(reg, prior.take().unwrap());
            }
            let result = server.doctor_resources(reg, true).unwrap();
            assert!(matches!(
                result,
                uniterm_proto::ControlResult::Doctor {
                    storage_repair_pending: true,
                    hard_limit: 96,
                    ..
                }
            ));
            if let Some(reply) = prior {
                server.on_agent_reply(reg, reply);
            }
            assert!(server.catalog_error.is_some());
            assert!(!server.on_accept(reg));
            assert!(server.accept_after_storage);
            let mut saw_retry = false;
            while server.storage_repair.is_some() {
                assert!(Instant::now() < deadline);
                for reply in server.agents.drain() {
                    if let AgentToCore::WorkspaceCatalogSaved { error, .. } = &reply {
                        assert!(error.is_none(), "{error:?}");
                        saw_retry = true;
                    }
                    server.on_agent_reply(reg, reply);
                    if server.storage_repair.is_some() {
                        // Client disconnects also try to replenish the pool.
                        server.reserve_upgrade_capacity();
                        assert_eq!(server.upgrade_reserve.len(), slots.saturating_sub(6));
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(saw_retry && server.storage_error().is_none());
            assert_eq!(server.upgrade_reserve.len(), slots);
            filler.clear();
            let saved = crate::workspace_catalog::load(&server.name).unwrap();
            assert_eq!(saved.projects[0].name, format!("catalog-{race}"));
        }
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn low_descriptor_limit_keeps_excess_panes_whole_and_resumes_on_release() {
        const CHILD: &str = "UNITERM_COLD_RESTORE_FD_BUDGET_CHILD";
        const LIMIT: usize = 160;
        const PANES: u64 = 48;
        if std::env::var_os(CHILD).is_none() {
            let state = common::isolate_state();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "server::cold_restore::tests::low_descriptor_limit_keeps_excess_panes_whole_and_resumes_on_release",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("XDG_STATE_HOME", &state)
                .env("XDG_RUNTIME_DIR", common::socket_root())
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        // Lower the hard limit too. It can never be raised again, so the
        // reservation preflight has to live within it, as on a locked-down host.
        let limits = libc::rlimit {
            rlim_cur: LIMIT as libc::rlim_t,
            rlim_max: LIMIT as libc::rlim_t,
        };
        // SAFETY: a valid pointer; the limit affects only this test child.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);

        // A high-resolution client: every restored PTY is opened this large.
        common::isolate_state();
        let name = common::unique_workspace_name();
        let dir = common::socket_root().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(format!("{name}.sock"));
        let (mut server, mut poll) =
            Server::bind_for_recovery(&socket, "/bin/sh", 420, 130, false, false).unwrap();
        let _requests = server.agents.capture_requests();
        let root = dir.to_string_lossy().into_owned();

        // Nothing is pending before a restore: no step, and nothing armed.
        assert!(!server.can_step_cold_restore());
        assert_eq!(server.step_cold_restore(poll.registry()), 0);

        server
            .bootstrap_default_project(poll.registry(), &[])
            .unwrap();
        server.projects[0].root = root.clone();
        let first = server.windows[0].active;
        server
            .panes
            .get_mut(&first)
            .unwrap()
            .term
            .feed(b"saved-output-keep\r\n");
        let profile = crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: Some("session-1".into()),
            resume_command: vec!["codex".into(), "resume".into(), "session-1".into()],
        };
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        let template = snapshot.windows[0].clone();
        snapshot.windows = (1..=PANES)
            .map(|id| {
                let mut window = template.clone();
                let pane = PaneId(id);
                window.active = pane;
                window.layout = LayoutNode::Leaf(pane);
                window.panes[0].id = pane;
                window.panes[0].cwd = Some(root.clone());
                window.panes[0].metadata = vec![("saved-key".into(), format!("pane-{id}"))];
                // The last two are saved agents; they sit at the queue's tail.
                if id + 2 > PANES {
                    window.panes[0].agent_launch = Some(profile.clone());
                }
                window
            })
            .collect();
        snapshot.next_pane_id = PANES + 1;
        snapshot.active_window = 0;
        server.restore(poll.registry(), snapshot).unwrap();
        server.drain_retiring_ptys(&mut poll);

        // Background restore stops at its reserve instead of reaching EMFILE.
        let mut turns = 0;
        while server.can_step_cold_restore() {
            assert!(server.step_cold_restore(poll.registry()) >= 1);
            turns += 1;
            assert!(turns < 200, "cold restore did not settle");
        }
        let background_live = (LIMIT - BACKGROUND_DESCRIPTOR_RESERVE) / DESCRIPTORS_PER_PANE;
        assert_eq!(live_panes(&server), background_live);
        assert_eq!(server.panes.len(), PANES as usize);
        assert_eq!(server.cold_restore.len(), PANES as usize - background_live);
        assert_eq!(server.step_cold_restore(poll.registry()), 0);
        assert!(server.cold_restore.capacity_blocked().is_empty());
        assert!(server.agents.check_health().is_ok());
        for pane in server.panes.values() {
            if pane.pty.child_pid().is_some() {
                let (cols, rows) = pane.pty.size();
                assert!(cols > 200 && rows > 60, "restored at {cols}x{rows}");
            } else {
                assert!(pane.pty.is_deferred());
                assert_eq!(pane.pty.registered_fd(), None);
            }
        }

        // Every excess Pane keeps its identity, metadata, profile and output.
        let waiting = server.snapshot();
        assert_eq!(waiting.windows.len(), PANES as usize);
        for (index, window) in waiting.windows.iter().enumerate() {
            let id = index as u64 + 1;
            assert_eq!(window.panes[0].id, PaneId(id));
            assert!(window.panes[0]
                .metadata
                .iter()
                .any(|(key, value)| key == "saved-key" && value == &format!("pane-{id}")));
            assert_eq!(
                window.panes[0].agent_launch.as_ref(),
                (id + 2 > PANES).then_some(&profile)
            );
        }
        let queued = server.cold_restore.queued_order();
        let (output, _) = server.bounded_pane_output(queued[0], 200).unwrap();
        assert!(output.contains("saved-output-keep"), "{output:?}");

        // Panes the user asks for may use the smaller interactive reserve.
        // The first one past it is refused a PTY and kept, not failed.
        let mut refused = None;
        for &id in queued.iter().filter(|id| id.0 + 2 <= PANES) {
            assert!(server.promote_pane_now(poll.registry(), id));
            if server.panes[&id].recovery.is_some() {
                refused = Some(id);
                break;
            }
            assert!(server.panes[&id].pty.child_pid().is_some());
        }
        let refused = refused.expect("the interactive reserve was never reached");
        let interactive_live = (LIMIT - INTERACTIVE_DESCRIPTOR_RESERVE) / DESCRIPTORS_PER_PANE;
        assert_eq!(live_panes(&server), interactive_live);
        assert_eq!(server.panes[&refused].pty.registered_fd(), None);
        assert_eq!(server.cold_restore.capacity_blocked(), vec![refused]);
        let notice = server.panes[&refused].term.dump_text();
        assert!(
            notice
                .split_whitespace()
                .collect::<String>()
                .contains("Nofreefiledescriptors"),
            "{notice:?}"
        );
        let (output, _) = server.bounded_pane_output(refused, 200).unwrap();
        assert!(output.contains("saved-output-keep"), "{output:?}");
        let kept = server.snapshot();
        assert!(kept
            .windows
            .iter()
            .flat_map(|window| &window.panes)
            .any(|pane| pane.id == refused
                && pane.metadata.iter().any(|(key, _)| key == "saved-key")));
        // A spent budget blocks in poll: nothing is runnable and no step runs.
        assert!(!server.can_step_cold_restore());
        assert_eq!(server.step_cold_restore(poll.registry()), 0);
        assert!(server.agents.check_health().is_ok());

        // Closing a live Pane is the capacity signal. The refused Pane retries
        // by itself, while off-screen Panes keep waiting for the full reserve.
        let closed = server
            .panes
            .iter()
            .find(|(id, pane)| **id != first && pane.pty.child_pid().is_some())
            .map(|(id, _)| *id)
            .unwrap();
        server.close_pane(poll.registry(), closed);
        server.drain_retiring_ptys(&mut poll);
        assert!(server.can_step_cold_restore());
        assert_eq!(server.step_cold_restore(poll.registry()), 1);
        assert!(server.panes[&refused].pty.child_pid().is_some());
        assert!(server.panes[&refused].recovery.is_none());
        assert!(server.cold_restore.capacity_blocked().is_empty());
        assert_eq!(live_panes(&server), interactive_live);
        assert!(!server.can_step_cold_restore());
        assert!(server.has_deferred_restore());
        assert!(server.agents.check_health().is_ok());

        server.retire_all_ptys(&mut poll);
    }

    /// Re-run `test` in a child process, because a descriptor limit belongs
    /// to the whole process. Returns true inside that child.
    fn in_limit_child(marker: &str, test: &str) -> bool {
        if std::env::var_os(marker).is_some() {
            return true;
        }
        let state = common::isolate_state();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(marker, "1")
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", common::socket_root())
            .status()
            .unwrap();
        assert!(status.success());
        false
    }

    fn compact(text: &str) -> String {
        text.split_whitespace().collect()
    }

    #[test]
    fn new_tab_and_split_without_descriptors_become_pending_shells_that_resume() {
        const LIMIT: usize = 160;
        const PANES: u64 = 48;
        if !in_limit_child(
            "UNITERM_PENDING_SHELL_CHILD",
            "server::cold_restore::tests::new_tab_and_split_without_descriptors_become_pending_shells_that_resume",
        ) {
            return;
        }
        // The hard limit is lowered too, so growing the soft limit cannot help.
        let limits = libc::rlimit {
            rlim_cur: LIMIT as libc::rlim_t,
            rlim_max: LIMIT as libc::rlim_t,
        };
        // SAFETY: a valid pointer; the limit affects only this test child.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
        let (mut server, mut poll, dir) = cold_restore_fixture();
        let _requests = server.agents.capture_requests();
        let root = dir.to_string_lossy().into_owned();
        server
            .bootstrap_default_project(poll.registry(), &[])
            .unwrap();
        server.projects[0].root = root.clone();
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        let template = snapshot.windows[0].clone();
        snapshot.windows = (1..=PANES)
            .map(|id| {
                let mut window = template.clone();
                let pane = PaneId(id);
                window.active = pane;
                window.layout = LayoutNode::Leaf(pane);
                window.panes[0].id = pane;
                window.panes[0].cwd = Some(root.clone());
                window
            })
            .collect();
        snapshot.next_pane_id = PANES + 1;
        snapshot.active_window = 0;
        server.restore(poll.registry(), snapshot).unwrap();
        server.drain_retiring_ptys(&mut poll);
        while server.can_step_cold_restore() {
            assert!(server.step_cold_restore(poll.registry()) >= 1);
        }
        let releasable: Vec<PaneId> = server
            .panes
            .iter()
            .filter(|(id, pane)| id.0 != 1 && pane.pty.child_pid().is_some())
            .map(|(id, _)| *id)
            .take(8)
            .collect();
        assert_eq!(releasable.len(), 8);

        // Several restored Panes are already refused a PTY, and an earlier
        // durability error is still flagged: the reported state.
        let mut blocked = Vec::new();
        for id in server.cold_restore.queued_order() {
            assert!(server.promote_pane_now(poll.registry(), id));
            if server.panes[&id].recovery.is_some() {
                blocked.push(id);
                if blocked.len() == 3 {
                    break;
                }
            }
        }
        assert_eq!(server.cold_restore.capacity_blocked(), blocked);
        server.durability_error = Some("checkpoint write failed".into());
        let live = live_panes(&server);
        let tabs = server.windows.len();

        // New Tab still makes a Tab, selects it, and says why it has no shell.
        server.handle_command(poll.registry(), Command::NewWindow);
        assert_eq!(server.windows.len(), tabs + 1);
        assert_eq!(server.active_window, tabs);
        let tab = server.windows[tabs].active;
        assert!(tab.0 > PANES);
        {
            let pane = &server.panes[&tab];
            assert_eq!(pane.pty.registered_fd(), None);
            assert_eq!(pane.pty.child_pid(), None);
            assert!(pane.agent.is_none());
            let text = compact(&pane.term.dump_text());
            assert!(text.contains("Waitingforafreefiledescriptor"), "{text:?}");
            assert!(text.contains("Nofreefiledescriptors"), "{text:?}");
            assert!(text.contains("Entertoretry"), "{text:?}");
            assert!(!text.contains("Restorethedirectory"), "{text:?}");
            assert!(!text.contains("Savedoutput"), "{text:?}");
        }
        assert_eq!(live_panes(&server), live);
        assert!(server.durability_error.is_some());

        // A split of that Tab behaves the same way.
        server.handle_command(poll.registry(), Command::Split(SplitAxis::LeftRight));
        let split = server.windows[tabs].active;
        assert_ne!(split, tab);
        assert_eq!(server.windows[tabs].layout.pane_ids(), vec![tab, split]);
        assert!(server.panes[&split].recovery.is_some());
        assert_eq!(server.panes[&split].pty.registered_fd(), None);
        let mut expected = blocked.clone();
        expected.extend([tab, split]);
        assert_eq!(server.cold_restore.capacity_blocked(), expected);

        // Both are ordinary saved shells: no agent profile, stable ids.
        let saved = server.snapshot();
        let pending: Vec<_> = saved
            .windows
            .last()
            .unwrap()
            .panes
            .iter()
            .map(|pane| {
                (
                    pane.id,
                    pane.cwd.clone(),
                    pane.agent_launch.is_none(),
                    pane.launch_args.is_empty(),
                )
            })
            .collect();
        assert_eq!(
            pending,
            vec![
                (tab, Some(root.clone()), true, true),
                (split, Some(root.clone()), true, true)
            ]
        );

        // Nothing is runnable while the budget is spent, and nothing is armed.
        assert!(!server.can_step_cold_restore());
        assert_eq!(server.step_cold_restore(poll.registry()), 0);
        assert!(server.agents.check_health().is_ok());

        // A shell that never ran holds nothing worth a retained checkpoint, so
        // an intentional stop stays clean. It is retained again as soon as it
        // carries metadata or a directory other than its Project's.
        assert!(!server.retain_failed_restore(tab));
        assert!(!server.retain_failed_restore(split));
        server.panes.get_mut(&tab).unwrap().metadata.insert(
            "task-note".into(),
            MetadataValue {
                value: "keep-me".into(),
                expires: None,
            },
        );
        assert!(server.retain_failed_restore(tab));
        server.panes.get_mut(&tab).unwrap().metadata.clear();
        assert!(!server.retain_failed_restore(tab));
        let elsewhere = dir.join("elsewhere").to_string_lossy().into_owned();
        fn saved_cwd(server: &mut Server, pane: PaneId) -> &mut Option<String> {
            let pane = server.panes.get_mut(&pane).unwrap();
            &mut pane.recovery.as_mut().unwrap().saved.cwd
        }
        let original = saved_cwd(&mut server, split).replace(elsewhere);
        assert!(server.retain_failed_restore(split));
        *saved_cwd(&mut server, split) = original;
        assert!(!server.retain_failed_restore(split));

        // Typed text is refused, not buffered for a shell that does not exist.
        // Enter retries and answers visibly even though nothing changed.
        assert!(!Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&tab).unwrap(),
            b"ls"
        ));
        assert!(!Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&tab).unwrap(),
            b"ls\r"
        ));
        assert!(server.panes[&tab].recovery.as_ref().unwrap().retry);
        server.notification = None;
        server.retry_restored_panes(poll.registry());
        assert!(server.panes[&tab].recovery.is_some());
        assert_eq!(server.panes[&tab].pty.registered_fd(), None);
        let toast = server.notification.as_ref().expect("retry feedback");
        assert_eq!(toast.pane, tab);
        assert!(
            toast.title.starts_with("Retried: Waiting"),
            "{}",
            toast.title
        );
        assert_eq!(live_panes(&server), live);
        assert_eq!(server.cold_restore.capacity_blocked().len(), 5);

        // After one Pane closes, Enter on the new Tab starts its shell.
        server.close_pane(poll.registry(), releasable[0]);
        server.drain_retiring_ptys(&mut poll);
        assert!(!Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&tab).unwrap(),
            b"ls\r"
        ));
        assert!(server.panes[&tab].recovery.as_ref().unwrap().retry);
        server.retry_restored_panes(poll.registry());
        {
            let pane = &server.panes[&tab];
            assert!(pane.pty.child_pid().is_some());
            assert!(pane.pty.registered_fd().is_some());
            assert!(pane.recovery.is_none());
            let text = compact(&pane.term.dump_text());
            assert!(!text.contains("Waitingforafreefiledescriptor"), "{text:?}");
        }
        assert!(Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&tab).unwrap(),
            b"true\r"
        ));
        // Closing a Tab shifts positions; the new Tab is found by its Pane.
        let window = server
            .windows
            .iter()
            .find(|window| window.layout.contains_pane(tab))
            .unwrap();
        assert_eq!(window.layout.pane_ids(), vec![tab, split]);
        assert!(!server.can_step_cold_restore());

        // Each further close is a capacity signal that starts the oldest
        // waiting Pane; the split's shell arrives without any input.
        for &closing in &releasable[1..5] {
            assert!(server.panes[&split].recovery.is_some());
            server.close_pane(poll.registry(), closing);
            server.drain_retiring_ptys(&mut poll);
            assert!(server.can_step_cold_restore());
            assert_eq!(server.step_cold_restore(poll.registry()), 1);
            assert!(!server.can_step_cold_restore());
        }
        assert!(server.panes[&split].pty.child_pid().is_some());
        assert!(server.panes[&split].recovery.is_none());
        assert!(server.cold_restore.capacity_blocked().is_empty());
        assert_eq!(live_panes(&server), live);
        assert!(server.agents.check_health().is_ok());

        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn new_tab_grows_the_soft_limit_when_the_hard_limit_allows() {
        const SOFT: libc::rlim_t = 36;
        if !in_limit_child(
            "UNITERM_GROW_LIMIT_CHILD",
            "server::cold_restore::tests::new_tab_grows_the_soft_limit_when_the_hard_limit_allows",
        ) {
            return;
        }
        let (mut server, mut poll, dir) = cold_restore_fixture();
        let _requests = server.agents.capture_requests();
        server
            .bootstrap_default_project(poll.registry(), &[])
            .unwrap();
        server.projects[0].root = dir.to_string_lossy().into_owned();
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: valid pointers; the limit affects only this test child.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) },
            0
        );
        if limits.rlim_max < 256 {
            // A host this constrained cannot show growth.
            return;
        }
        limits.rlim_cur = SOFT;
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
        server.cold_restore.descriptor_limit.set(None);
        assert!(!server.descriptor_headroom(RestoreDemand::Interactive));

        let tabs = server.windows.len();
        server.handle_command(poll.registry(), Command::NewWindow);
        assert_eq!(server.windows.len(), tabs + 1);
        let tab = server.windows[tabs].active;
        assert!(server.panes[&tab].pty.child_pid().is_some());
        assert!(server.panes[&tab].recovery.is_none());
        assert!(server.cold_restore.capacity_blocked().is_empty());
        assert!(descriptor_soft_limit() > SOFT);
        assert!(descriptor_soft_limit() <= limits.rlim_max);
        assert!(server.descriptor_headroom(RestoreDemand::Interactive));

        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn new_tab_in_a_missing_directory_reports_the_reason() {
        let (mut server, mut poll, dir) = cold_restore_fixture();
        let _requests = server.agents.capture_requests();
        server
            .bootstrap_default_project(poll.registry(), &[])
            .unwrap();
        let missing = dir.join("gone");
        server.projects[0].root = missing.to_string_lossy().into_owned();
        let project = server.active_project;
        let tabs = server.windows.len();
        let panes = server.panes.len();

        server.handle_command(poll.registry(), Command::NewWindow);
        assert_eq!(server.windows.len(), tabs);
        assert_eq!(server.panes.len(), panes);
        let toast = server.notification.as_ref().expect("failure is reported");
        assert_eq!(toast.title, "New Tab failed");
        assert!(toast.body.contains("gone"), "{}", toast.body);
        assert!(server.cold_restore.capacity_blocked().is_empty());

        // A request gets the same reason back instead of a bare refusal.
        let reason = server
            .try_create_tab(poll.registry(), project, true)
            .unwrap_err();
        assert!(reason.contains("Cannot start a shell in"), "{reason}");
        assert!(reason.contains("gone"), "{reason}");

        server.retire_all_ptys(&mut poll);
    }
}
