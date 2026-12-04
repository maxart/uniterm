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
        saved: crate::persist::PaneSnap,
        assistant: bool,
        needs_native_resume: bool,
    },
    /// Clean-definition Pane: starts a fresh shell at its Project root
    /// (falling back to inherited cwd) without carrying prior PTY state.
    CleanShell { cwd: Option<PathBuf> },
}

impl DeferredRestoreKind {
    pub(super) fn snapshot(saved: crate::persist::PaneSnap, assistant: bool) -> Self {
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
}

impl ColdRestoreQueue {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.persist_pending = false;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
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
        if !self.running || self.cold_restore.is_empty() || self.agents.backpressured() {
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
        if !self.running || self.cold_restore.is_empty() || self.agents.backpressured() {
            return 0;
        }
        let started = Instant::now();
        let mut stepped = 0usize;
        let mut visible_changed = false;
        let mut chrome_changed = false;

        while stepped < COLD_RESTORE_BATCH_PANES {
            if stepped > 0 && started.elapsed() >= COLD_RESTORE_BATCH_BUDGET {
                break;
            }
            if self.agents.backpressured() {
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
        stepped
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
                    saved.clone(),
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
                        fallback.term.grid_mut().load_scrollback(&saved.content);
                        fallback.metadata = live_metadata;
                        fallback.editor_file = editor_file;
                        fallback.launch_args = saved.launch_args.clone();
                        let diagnostic = sanitize_chrome_text(&error.to_string(), 300);
                        fallback.recovery = Some(PaneRecovery {
                            diagnostic: format!(
                                "Restore unavailable\n{diagnostic}\nSaved output remains in scrollback.\nRestore the directory or command.\nEnter to retry"
                            ),
                            saved: crate::persist::PaneSnap {
                                id: saved.id,
                                cwd: saved.cwd,
                                content: uniterm_core::GridCapture::from_stored_lines(
                                    saved.content,
                                ),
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
                        let diagnostic = sanitize_chrome_text(&error.to_string(), 300);
                        fallback.recovery = Some(PaneRecovery {
                            diagnostic: format!(
                                "Restore unavailable\n{diagnostic}\nRestore the directory or command.\nEnter to retry"
                            ),
                            saved: crate::persist::PaneSnap {
                                id: pane_id,
                                cwd: effective_cwd
                                    .map(|path| path.to_string_lossy().into_owned()),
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
                content: uniterm_core::GridCapture::from_stored_lines(saved.content.clone()),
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
        let limit = self.config.scrollback_limit;
        let start_retained = saved.content.len().saturating_sub(limit);
        let retained = &saved.content[start_retained..];
        let total = retained.len().saturating_add(1);
        let start = total.saturating_sub(max_lines);
        let mut output = String::new();
        for index in start..total {
            if let Some(stored) = retained.get(index) {
                let mut line = String::new();
                for cell in &stored.cells {
                    if !cell.continuation {
                        line.push_str(&cell.text);
                    }
                }
                while line.ends_with([' ', '\t']) {
                    line.pop();
                }
                output.push_str(&line);
            }
            if index + 1 < total {
                output.push('\n');
            }
        }
        Some(output)
    }

    /// Preserve known failures on an intentional stop. A queued provider has
    /// no failed launch simply because startup has not reached it yet.
    pub(super) fn retain_failed_restore(&self, id: PaneId) -> bool {
        if let Some(recovery) = self.panes.get(&id).and_then(|pane| pane.recovery.as_ref()) {
            return !self.native_restore_pending(id) || known_native_failure(&recovery.saved);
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
        let pane = self.panes.get_mut(&pane_id)?;
        Some(Self::queue_pane_input(reg, pane, bytes))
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
        let pane = self.panes.get_mut(&pane_id)?;
        Some(Self::queue_pane_paste(reg, pane, text, submit))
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
}
