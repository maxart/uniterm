//! Event-backed workspace projections for the mio server.
//!
//! Append ordering, snapshots, and recovery projections stay here so future
//! control subscriptions can share one event authority.

use super::*;

/// Maximum time newly dirty terminal history waits for a crash checkpoint.
const DIRTY_SNAPSHOT_CADENCE: std::time::Duration = std::time::Duration::from_secs(2);

fn arm_dirty_snapshot(
    current: Option<std::time::Instant>,
    now: std::time::Instant,
) -> std::time::Instant {
    current.unwrap_or(now + DIRTY_SNAPSHOT_CADENCE)
}

impl Server {
    pub(super) fn append_event(&mut self, event: crate::eventlog::LogEvent) {
        if !self.event_writes_enabled {
            return;
        }
        use crate::eventlog::LogEvent;
        self.observe_overwatch_event(&event);
        let task_id = match &event {
            LogEvent::TaskCreated { id, .. }
            | LogEvent::TaskStatusChanged { id, .. }
            | LogEvent::TaskRetitled { id, .. }
            | LogEvent::TaskDetailsUpdated { id, .. } => Some(*id),
            LogEvent::TaskObserved { task } => Some(task.id),
            _ => None,
        };
        self.tasks_dirty |= task_id.is_some()
            || matches!(
                &event,
                LogEvent::TaskDeleted { .. }
                    | LogEvent::ArtifactLedger { .. }
                    | LogEvent::ProjectSelected { .. }
                    | LogEvent::ProjectRenamed { .. }
                    | LogEvent::ProjectDirectoryChanged { .. }
                    | LogEvent::AgentStatus { .. }
                    | LogEvent::AgentBound { .. }
                    | LogEvent::AgentResumed { .. }
                    | LogEvent::AgentUnbound { .. }
                    | LogEvent::PaneClosed { .. }
                    | LogEvent::RunGraph { .. }
                    | LogEvent::WaitingCreated { .. }
                    | LogEvent::WaitingResolved { .. }
                    | LogEvent::WaitingUpdated { .. }
            );
        // Capture transitions before an end event retires the invocation index.
        let observed_status = match &event {
            LogEvent::AgentStatus { pane, status } => Some((PaneId(*pane), *status)),
            LogEvent::AgentUnbound { pane }
            | LogEvent::PaneClosed { pane }
            | LogEvent::AgentBound { pane, .. } => Some((PaneId(*pane), AgentStatus::Exited)),
            _ => None,
        };
        let deleted_task = match &event {
            LogEvent::TaskDeleted { id } => Some(*id),
            _ => None,
        };
        let manual_task = match &event {
            LogEvent::TaskStatusChanged { id, .. } => Some(*id),
            _ => None,
        };
        let replaced_session = match &event {
            LogEvent::AgentSessionObserved {
                pane,
                session_id: Some(session),
                ..
            } => Some((PaneId(*pane), session.clone())),
            _ => None,
        };
        let invocation = match &event {
            LogEvent::AgentBound { pane, .. } | LogEvent::AgentResumed { pane, .. } => {
                Some((PaneId(*pane), true))
            }
            crate::eventlog::LogEvent::AgentUnbound { pane }
            | crate::eventlog::LogEvent::PaneClosed { pane } => Some((PaneId(*pane), false)),
            _ => None,
        };
        let resumed = match &event {
            LogEvent::AgentResumed {
                pane,
                previous_invocation: Some(previous),
                ..
            } => Some((PaneId(*pane), *previous)),
            _ => None,
        };
        // Cache only event-backed Project context, after recording its change.
        // No Project scans or idle invalidation work are added to graph painting.
        let graph_project_event = (self.today.is_some()
            && matches!(
                &event,
                LogEvent::ProjectCreated { .. }
                    | LogEvent::ProjectRenamed { .. }
                    | LogEvent::ProjectDirectoryChanged { .. }
                    | LogEvent::ProjectRemoved { .. }
            ))
        .then(|| event.clone());
        if let Some((name, line)) = self.log.record(event) {
            let sequence = self.log.current_sequence();
            self.agents
                .send(uniterm_proto::CoreToAgent::EventAppend { name, line });
            if let Some((pane, session)) = replaced_session {
                self.retire_task_session(pane, &session);
            }
            if let Some(id) = deleted_task {
                self.dismiss_observed_task(id);
            }
            if let Some(id) = manual_task {
                self.tasks.manual_status(id);
            }
            if let Some((pane, status)) = observed_status {
                self.observe_task_status(pane, status);
            }

            if let (Some(view), Some(event)) = (self.today.as_mut(), graph_project_event.as_ref()) {
                view.project_graph_event(event);
            }
            if let Some((pane, previous)) = resumed {
                self.tasks.rebind_invocation(pane, previous, sequence);
            }
            if let Some((pane, started)) = invocation {
                if started {
                    self.timeline_invocations.insert(pane, sequence);
                } else {
                    self.timeline_invocations.remove(&pane);
                    self.task_evidence.remove(&pane);
                    self.task_owners.remove(&pane);
                }
            }
            if let Some(id) = task_id {
                self.tasks.touch(id, sequence);
            }
        }
    }

    // --- persistence -------------------------------------------------------

    pub(super) fn workspace_definition(&self) -> Option<uniterm_proto::WorkspaceDefinition> {
        let projects: Vec<_> = self
            .projects
            .iter()
            .filter_map(|project| {
                let windows = self.project_window_indices(project.id);
                if windows.is_empty() {
                    return None;
                }
                let active_tab = if project.id == self.active_project {
                    windows
                        .iter()
                        .position(|index| *index == self.active_window)
                        .unwrap_or(0)
                } else {
                    project
                        .active_pane
                        .and_then(|pane| {
                            windows
                                .iter()
                                .position(|index| self.windows[*index].layout.contains_pane(pane))
                        })
                        .unwrap_or(0)
                };
                Some(uniterm_proto::WorkspaceProjectDefinition {
                    id: project.id,
                    name: project.name.clone(),
                    root: project.root.clone(),
                    worktree: Self::worktree_registration(project),
                    active_tab,
                    tabs: windows
                        .iter()
                        .map(|index| uniterm_proto::WorkspaceTabDefinition {
                            stack_expanded: self.windows[*index].stack_expanded,
                            parent_tab: self.windows[*index]
                                .stack_parent
                                .and_then(|parent| {
                                    windows.iter().position(|index| {
                                        self.windows[*index].layout.contains_pane(parent)
                                    })
                                })
                                .map(|index| index as u32 + 1),
                            layout_mode: self.windows[*index].layout_mode,
                            name: self.windows[*index].name.clone(),
                            layout: workspace_layout_definition(&self.windows[*index].layout),
                        })
                        .collect(),
                })
            })
            .collect();
        (!projects.is_empty()).then_some(uniterm_proto::WorkspaceDefinition {
            version: uniterm_proto::WorkspaceDefinition::VERSION,
            active_project: self.active_project,
            agent_scope_workspace: self.sidebar_agent_scope == SidebarScope::Workspace,
            server_scope_workspace: self.sidebar_server_scope == SidebarScope::Workspace,
            file_sort: self.files.sort,
            projects,
        })
    }

    pub(super) fn persist_workspace_definition(&mut self) {
        if !self.workspace_catalog_enabled {
            return;
        }
        let Some(definition) = self.workspace_definition() else {
            return;
        };
        if let Ok(line) = crate::workspace_catalog::encode(&definition) {
            // Every dirty checkpoint records the definition, but only the
            // latest line is ever read back. An unchanged definition would
            // grow the catalog by a full copy every couple of seconds of
            // terminal output for no information, exactly as the event log
            // suppresses identical adjacent records.
            if self.pending_catalog_line.is_none()
                && self.catalog_error.is_none()
                && self.last_catalog_line.as_deref() == Some(line.as_str())
            {
                return;
            }
            self.pending_catalog_line = Some(line.clone());
            self.agents
                .send(uniterm_proto::CoreToAgent::WorkspaceCatalogAppend {
                    name: self.name.clone(),
                    line,
                });
        }
    }

    /// Build a snapshot of the current session structure.
    fn snapshot_pane(
        &self,
        id: PaneId,
        content: bool,
    ) -> crate::persist::PaneSnap<uniterm_core::GridCapture> {
        let pane = self.panes.get(&id);
        if let Some(recovery) = pane.and_then(|pane| pane.recovery.as_ref()) {
            let mut saved = recovery.saved.with_content(if content {
                recovery.saved.content.clone()
            } else {
                Default::default()
            });
            // Metadata can still be changed through normal commands.
            saved.metadata = pane
                .unwrap()
                .metadata
                .iter()
                .filter(|(_, value)| value.expires.is_none())
                .map(|(key, value)| (key.clone(), value.value.clone()))
                .collect();
            if saved.agent_launch.is_some() && self.retain_failed_restore(id) {
                saved.metadata.push((
                    super::cold_restore::FAILED_NATIVE_RESTORE.into(),
                    "true".into(),
                ));
            }
            saved.metadata.sort();
            return saved;
        }
        if let Some(pane) = pane {
            if let Some(saved) = self.deferred_pane_snapshot(id, pane, content) {
                return saved;
            }
        }
        crate::persist::PaneSnap {
            id,
            cwd: pane
                .and_then(|p| p.pty.cwd().or_else(|| p.cwd.clone()))
                .map(|p| p.to_string_lossy().into_owned()),
            content: pane
                .filter(|_| content)
                .map(|p| {
                    p.term
                        .grid()
                        .capture_lines(crate::persist::CONTENT_LINE_CAP)
                })
                .unwrap_or_default(),
            metadata: pane
                .map(|pane| {
                    let mut values: Vec<(String, String)> = pane
                        .metadata
                        .iter()
                        .filter(|(_, value)| value.expires.is_none())
                        .map(|(key, value)| (key.clone(), value.value.clone()))
                        .collect();
                    values.sort();
                    values
                })
                .unwrap_or_default(),
            launch_args: pane
                .map(|pane| pane.launch_args.clone())
                .unwrap_or_default(),
            agent_launch: pane.and_then(|pane| {
                pane.agent
                    .as_ref()
                    .map(|agent| crate::persist::AgentLaunchSnap {
                        provider: agent.id.clone(),
                        session_id: agent.session_id.clone(),
                        resume_command: agent.resume_command.clone(),
                    })
            }),
        }
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> crate::persist::Snapshot<uniterm_core::GridCapture> {
        self.capture_snapshot(true)
    }

    pub(super) fn capture_snapshot(
        &self,
        content: bool,
    ) -> crate::persist::Snapshot<uniterm_core::GridCapture> {
        let windows = self
            .windows
            .iter()
            .map(|w| crate::persist::WinSnap {
                stack_expanded: w.stack_expanded,
                stack_parent: w.stack_parent,
                layout_mode: w.layout_mode,
                project: w.project,
                layout: w.layout.clone(),
                active: w.active,
                zoomed: w.zoomed,
                name: w.name.clone(),
                panes: w
                    .layout
                    .pane_ids()
                    .into_iter()
                    .map(|id| self.snapshot_pane(id, content))
                    .collect(),
            })
            .collect();
        let projects = self
            .projects
            .iter()
            .map(|project| crate::persist::ProjectSnap {
                id: project.id,
                name: project.name.clone(),
                root: project.root.clone(),
                active_pane: if project.id == self.active_project {
                    self.windows.get(self.active_window).map(|tab| tab.active)
                } else {
                    project.active_pane
                },
                metadata: {
                    let mut values: Vec<(String, String)> = project
                        .metadata
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    values.sort();
                    values
                },
            })
            .collect();
        let mut snapshot = crate::persist::Snapshot::new_with_sequence(
            self.active_window,
            self.next_pane_id,
            self.active_project,
            self.next_project_id,
            projects,
            windows,
            self.log.current_sequence(),
        );
        snapshot.overwatch_pane = self
            .overwatch
            .pane
            .filter(|id| {
                self.is_overwatch_pane(*id)
                    && !self.windows.iter().any(|tab| tab.layout.contains_pane(*id))
            })
            .map(|id| self.snapshot_pane(id, content));
        snapshot.run_graph = self.run_graph.clone();
        snapshot.run_graph_sequence = self.log.current_sequence();
        snapshot.artifacts = self.artifacts.clone();
        snapshot.artifact_sequence = self.log.current_sequence();
        snapshot
    }

    /// Persist the current structure atomically (called after structural change).
    pub(super) fn persist(&mut self) {
        self.snapshot_deadline = None;
        // A clean stop has already recorded the definition and queued the
        // deletion of the snapshot and stream; a later checkpoint must not
        // resurrect either.
        if !self.event_writes_enabled {
            return;
        }
        self.persist_workspace_definition();
        self.request_checkpoint();
    }

    fn request_checkpoint(&mut self) {
        if self.journal_failed {
            return;
        }
        // Reserve room for both the structural event and its checkpoint before
        // copying any cells. The core is the sole producer of this transport.
        let ready = !self.checkpoint_in_flight && self.agents.checkpoint_capacity();
        let mut snapshot = self.capture_snapshot(ready);
        self.record_snapshot_projection(&mut snapshot);
        self.checkpoint_pending = !ready;
        if ready {
            self.checkpoint_in_flight = self.agents.send_checkpoint(&self.name, snapshot);
            self.checkpoint_pending = !self.checkpoint_in_flight;
            if self.checkpoint_in_flight {
                self.storage_checkpoint_submitted();
            }
        }
    }

    /// Retain only unavailable process profiles on clean stop. Other Panes
    /// restart as fresh shells, preserving the ordinary intentional-stop rule.
    pub(super) fn persist_unavailable_on_stop(&mut self) {
        let mut snapshot = self.capture_snapshot(false);
        for pane in snapshot
            .windows
            .iter_mut()
            .flat_map(|window| &mut window.panes)
            .chain(snapshot.overwatch_pane.iter_mut())
        {
            let retain =
                self.overwatch.pane == Some(pane.id) || self.retain_failed_restore(pane.id);
            if retain {
                pane.content = self.snapshot_pane(pane.id, true).content;
            } else {
                pane.launch_args.clear();
                pane.agent_launch = None;
                pane.metadata.clear();
            }
        }
        self.record_snapshot_projection(&mut snapshot);
        self.agents.send_final_checkpoint(&self.name, snapshot);
    }

    fn record_snapshot_projection(
        &mut self,
        snapshot: &mut crate::persist::Snapshot<uniterm_core::GridCapture>,
    ) {
        self.append_event(crate::eventlog::LogEvent::WorkspaceProjected {
            state: crate::eventlog::StructuralProjection::from_snapshot(snapshot),
        });
        snapshot.event_sequence = self.log.current_sequence();
    }

    /// Arm one bounded checkpoint after terminal output first makes the
    /// projection dirty. Later output keeps the original deadline, which
    /// guarantees progress even when a Pane streams continuously.
    pub(super) fn mark_snapshot_dirty(&mut self) {
        self.snapshot_deadline = Some(arm_dirty_snapshot(
            self.snapshot_deadline,
            std::time::Instant::now(),
        ));
    }

    /// Persist a due dirty terminal projection and fully disarm when clean.
    pub(super) fn flush_snapshot_due(&mut self) {
        if self
            .snapshot_deadline
            .is_some_and(|deadline| deadline <= std::time::Instant::now())
        {
            self.persist();
        } else if self.checkpoint_pending
            && self.event_writes_enabled
            && !self.checkpoint_in_flight
            && self.agents.checkpoint_capacity()
        {
            self.request_checkpoint();
        }
    }

    /// Build a deferred layout tree for one catalog Tab without spawning OS
    /// PTYs or emitting per-Pane events. Off-screen Panes remain zero-fd
    /// placeholders until promoted or stepped in bounded background turns.
    fn stage_deferred_workspace_layout(
        &mut self,
        definition: &uniterm_proto::WorkspaceLayoutDefinition,
        cwd: Option<&Path>,
    ) -> Option<LayoutNode> {
        let pane_count = definition.pane_count()?;
        let mut panes = Vec::with_capacity(pane_count);
        for _ in 0..pane_count {
            let id = PaneId(self.next_pane_id);
            self.next_pane_id += 1;
            let cwd_buf = cwd.map(Path::to_path_buf);
            self.insert_deferred_pane(id, Vec::new(), cwd_buf.clone(), HashMap::new());
            self.cold_restore.insert(
                id,
                super::cold_restore::DeferredRestoreKind::CleanShell { cwd: cwd_buf },
            );
            panes.push(id);
        }
        let layout = workspace_layout_with_panes(definition, &mut panes.iter().copied());
        if layout.is_none() {
            for pane_id in panes {
                self.panes.remove(&pane_id);
                self.cold_restore.remove(pane_id);
            }
        }
        layout
    }

    /// Recreate a stopped Workspace from its lightweight definition. Every
    /// anonymous layout leaf gets a fresh shell at its Project root; no Pane
    /// content, process, command, metadata, or identity crosses the boundary.
    ///
    /// Only the active Tab's visible Pane(s) spawn synchronously; remaining
    /// Tabs and Projects stay zero-descriptor placeholders and drain in
    /// prioritized, bounded background turns so large catalogs stay responsive
    /// and never burst the agent runtime outbox on startup.
    pub(super) fn restore_workspace_definition(
        &mut self,
        reg: &Registry,
        definition: uniterm_proto::WorkspaceDefinition,
    ) {
        if !definition.is_valid() {
            return;
        }
        self.restore_workspace_preferences(&definition);
        let prev_writes = std::mem::replace(&mut self.event_writes_enabled, false);
        let existing: Vec<PaneId> = self.panes.keys().copied().collect();
        self.terminate_panes(&existing);
        for (_, pane) in std::mem::take(&mut self.panes) {
            Self::deregister_pty(reg, &pane.pty);
            self.retire_pty(reg, pane.pty);
        }
        self.cold_restore.clear();
        self.pane_tokens.clear();
        self.recovery_panes.clear();
        self.native_resumes.clear();
        self.native_restore_requests.clear();
        self.windows.clear();
        self.projects.clear();
        let saved_panes = definition
            .projects
            .iter()
            .flat_map(|project| &project.tabs)
            .filter_map(|tab| tab.layout.pane_count())
            .sum();
        self.preflight_restore_descriptors(saved_panes);

        for project in &definition.projects {
            self.projects.push(Project {
                id: project.id,
                name: project.name.clone(),
                root: project.root.clone(),
                active_pane: None,
                metadata: project
                    .worktree
                    .as_ref()
                    .map(Self::worktree_metadata)
                    .unwrap_or_default(),
            });
        }

        for project in &definition.projects {
            let cwd = Path::new(&project.root)
                .is_dir()
                .then(|| Path::new(&project.root));
            let mut project_panes = Vec::new();
            for tab in &project.tabs {
                let Some(layout) = self.stage_deferred_workspace_layout(&tab.layout, cwd) else {
                    project_panes.push(None);
                    continue;
                };
                let active = layout.first_pane();
                self.windows.push(Win {
                    stack_expanded: tab.stack_expanded,
                    stack_parent: None,
                    layout_scroll: 0,
                    layout_mode: tab.layout_mode,
                    project: project.id,
                    layout,
                    active,
                    zoomed: None,
                    name: tab.name.clone(),
                });
                project_panes.push(Some(active));
            }
            for (index, tab) in project.tabs.iter().enumerate() {
                if let (Some(child), Some(parent)) = (
                    project_panes.get(index).copied().flatten(),
                    tab.parent_tab
                        .and_then(|p| p.checked_sub(1))
                        .and_then(|p| project_panes.get(p as usize))
                        .copied()
                        .flatten(),
                ) {
                    self.assign_tab_parent(child, Some(parent));
                }
            }
            if let Some(active) = project_panes
                .get(
                    project
                        .active_tab
                        .min(project_panes.len().saturating_sub(1)),
                )
                .copied()
                .flatten()
                .or_else(|| project_panes.iter().flatten().copied().next())
            {
                if let Some(restored) = self
                    .projects
                    .iter_mut()
                    .find(|restored| restored.id == project.id)
                {
                    restored.active_pane = Some(active);
                }
            }
        }

        let live_projects: HashSet<ProjectId> =
            self.windows.iter().map(|tab| tab.project).collect();
        self.projects
            .retain(|project| live_projects.contains(&project.id));
        if self.windows.is_empty() || self.projects.is_empty() {
            self.event_writes_enabled = prev_writes;
            return;
        }
        self.next_project_id = self
            .projects
            .iter()
            .map(|project| project.id.0 + 1)
            .max()
            .unwrap_or(2);
        self.active_project = if self
            .projects
            .iter()
            .any(|project| project.id == definition.active_project)
        {
            definition.active_project
        } else {
            self.projects[0].id
        };
        let active_pane = self
            .projects
            .iter()
            .find(|project| project.id == self.active_project)
            .and_then(|project| project.active_pane);
        self.active_window = active_pane
            .and_then(|pane| {
                self.windows
                    .iter()
                    .position(|window| window.layout.contains_pane(pane))
            })
            .unwrap_or(0);

        // Materialize the visible Pane(s) of the active Tab right away so first
        // attach and input are immediately live; queue the rest in priority order.
        let immediate = self.visible_window_panes(self.active_window);
        for pane in immediate
            .into_iter()
            .take(cold_restore::COLD_RESTORE_BATCH_PANES)
        {
            self.promote_pane_now(reg, pane);
        }
        self.schedule_cold_restore_order();
        self.event_writes_enabled = prev_writes;

        if self.file_manager_visible() {
            self.sync_file_manager(false);
        }
        self.relayout();
    }

    /// Rebuild the session from a snapshot, replacing whatever `bind` set up.
    /// Visible Panes in the active Tab (and an enabled Overwatch Pane) restore
    /// synchronously; off-screen Panes stay zero-descriptor placeholders with
    /// saved scrollback and metadata intact and drain in prioritized background
    /// turns without idle polling.
    pub(super) fn restore<C: Into<uniterm_core::GridCapture>>(
        &mut self,
        reg: &Registry,
        snap: crate::persist::Snapshot<C>,
    ) -> std::io::Result<()> {
        let snap = snap.map_content(Into::into);
        // Tear down any default window/pane that `bind` created.
        let existing: Vec<PaneId> = self.panes.keys().copied().collect();
        self.terminate_panes(&existing);
        for (_, pane) in std::mem::take(&mut self.panes) {
            Self::deregister_pty(reg, &pane.pty);
            self.retire_pty(reg, pane.pty);
        }
        self.cold_restore.clear();
        self.pane_tokens.clear();
        self.recovery_panes.clear();
        self.native_resumes.clear();
        self.native_restore_requests.clear();
        self.windows.clear();
        let saved_panes: usize = snap.windows.iter().map(|window| window.panes.len()).sum();
        self.preflight_restore_descriptors(
            saved_panes + usize::from(snap.overwatch_pane.is_some()),
        );
        self.run_graph = snap.run_graph.clone();
        self.run_graph_sequence = snap.run_graph_sequence;
        self.artifacts = snap.artifacts.clone();
        self.artifact_sequence = snap.artifact_sequence;
        self.projects = snap
            .projects
            .iter()
            .map(|project| Project {
                id: project.id,
                name: project.name.clone(),
                root: project.root.clone(),
                active_pane: project.active_pane,
                metadata: project.metadata.iter().cloned().collect(),
            })
            .collect();
        let project_roots: HashMap<ProjectId, PathBuf> = self
            .projects
            .iter()
            .map(|project| (project.id, PathBuf::from(&project.root)))
            .collect();

        for w in snap.windows {
            // Snapshots written on macOS before Pane cwd caching always held
            // `None`, because `/proc/<pid>/cwd` is Linux-only. Project roots
            // are independently durable, so they are the safe migration and
            // last-resort directory for every Pane in that Project.
            let project_cwd = project_roots.get(&w.project).cloned();
            for ps in w.panes {
                let assistant = self.overwatch.pane == Some(ps.id)
                    && ps
                        .metadata
                        .iter()
                        .any(|(key, _)| key == "uniterm.overwatch")
                    && self.overwatch.invocation.is_none_or(|expected| {
                        self.restored_invocations.get(&ps.id) == Some(&expected)
                    });
                let metadata = ps
                    .metadata
                    .iter()
                    .filter(|(key, _)| key != super::cold_restore::FAILED_NATIVE_RESTORE)
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            MetadataValue {
                                value: value.clone(),
                                expires: None,
                            },
                        )
                    })
                    .collect();
                let placeholder_cwd = ps
                    .cwd
                    .as_ref()
                    .map(PathBuf::from)
                    .or_else(|| (!assistant).then(|| project_cwd.clone()).flatten());
                self.insert_deferred_pane(ps.id, ps.launch_args.clone(), placeholder_cwd, metadata);
                self.cold_restore.insert(
                    ps.id,
                    super::cold_restore::DeferredRestoreKind::snapshot(ps, assistant),
                );
            }
            // Invalid checkpoint leaves without a Pane record cannot appear
            // in the layout.
            let mut layout = Some(w.layout);
            for id in layout
                .as_ref()
                .map(LayoutNode::pane_ids)
                .unwrap_or_default()
            {
                if !self.panes.contains_key(&id) {
                    layout = layout.and_then(|tree| tree.without(id));
                }
            }
            if let Some(layout) = layout {
                let active = if layout.contains_pane(w.active) {
                    w.active
                } else {
                    layout.first_pane()
                };
                self.windows.push(Win {
                    stack_expanded: w.stack_expanded,
                    stack_parent: w.stack_parent,
                    layout_scroll: 0,
                    layout_mode: w.layout_mode,
                    project: w.project,
                    layout,
                    active,
                    zoomed: w.zoomed.filter(|pane| self.panes.contains_key(pane)),
                    name: w.name,
                });
            }
        }
        if self.windows.is_empty() {
            return Err(std::io::Error::other(
                "snapshot has no recoverable Panes; original checkpoint retained",
            ));
        }
        self.next_pane_id = snap.next_pane_id.max(self.next_pane_id);
        let mut immediate_overwatch = None;
        if let Some(saved) = snap.overwatch_pane {
            if self.overwatch.enabled && self.overwatch.pane == Some(saved.id) {
                let id = saved.id;
                let metadata = saved
                    .metadata
                    .iter()
                    .filter(|(key, _)| key != super::cold_restore::FAILED_NATIVE_RESTORE)
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            MetadataValue {
                                value: value.clone(),
                                expires: None,
                            },
                        )
                    })
                    .collect();
                let cwd = saved.cwd.as_ref().map(PathBuf::from);
                self.insert_deferred_pane(id, saved.launch_args.clone(), cwd, metadata);
                self.cold_restore.insert(
                    id,
                    super::cold_restore::DeferredRestoreKind::snapshot(saved, true),
                );
                immediate_overwatch = Some(id);
            }
        }
        self.next_project_id = snap.next_project_id.max(
            self.projects
                .iter()
                .map(|project| project.id.0 + 1)
                .max()
                .unwrap_or(2),
        );
        self.active_window = snap.active_window.min(self.windows.len().saturating_sub(1));
        self.active_project = self
            .windows
            .get(self.active_window)
            .map(|tab| tab.project)
            .filter(|project| *project == snap.active_project)
            .unwrap_or_else(|| self.windows[self.active_window].project);

        // Materialize the visible Pane(s) of the active Tab and an enabled
        // Overwatch Pane synchronously so first attach is live immediately. A
        // Pane that cannot get a PTY stays a descriptor-less recovery Pane
        // with its saved output; restore never rewrites the checkpoint.
        let mut immediate = self.visible_window_panes(self.active_window);
        immediate.truncate(cold_restore::COLD_RESTORE_BATCH_PANES);
        if self.overwatch.enabled {
            if let Some(id) = immediate_overwatch.or(self.overwatch.pane) {
                if self.cold_restore.contains(id) && !immediate.contains(&id) {
                    immediate.push(id);
                }
            }
        }
        for id in immediate {
            self.materialize_deferred_pane_strict(reg, id)?;
        }
        self.schedule_cold_restore_order();

        if self.file_manager_visible() {
            self.sync_file_manager(false);
        }
        if let Some(pane) = self
            .overwatch
            .pane
            .filter(|pane| self.is_overwatch_pane(*pane))
        {
            self.detach_overwatch_project(reg, pane)
                .map_err(std::io::Error::other)?;
            if !self.overwatch.enabled {
                self.cancel_native_restore(pane);
                self.close_pane(reg, pane);
            }
        }
        self.relayout();
        Ok(())
    }

    fn restore_pane(
        &mut self,
        reg: &Registry,
        saved: crate::persist::PaneSnap,
        project: Option<ProjectId>,
        project_cwd: Option<&Path>,
    ) -> std::io::Result<()> {
        self.restore_pane_resolved(reg, saved, project, project_cwd, None)
    }

    /// Rebuild a saved Pane only after any native executable check completes.
    pub(super) fn restore_pane_resolved(
        &mut self,
        reg: &Registry,
        saved: crate::persist::PaneSnap,
        project: Option<ProjectId>,
        project_cwd: Option<&Path>,
        resolved: Option<Result<Vec<String>, String>>,
    ) -> std::io::Result<()> {
        let size = Rect::new(0, 0, self.cols.max(1), self.rows.max(1));
        self.restore_pane_resolved_at_size(reg, saved, project, project_cwd, resolved, size)
    }

    /// Rebuild a saved Pane at an explicit terminal size, controlling whether
    /// redundant spawn events are emitted.
    pub(super) fn restore_pane_resolved_at_size(
        &mut self,
        reg: &Registry,
        mut saved: crate::persist::PaneSnap,
        project: Option<ProjectId>,
        project_cwd: Option<&Path>,
        resolved: Option<Result<Vec<String>, String>>,
        size: Rect,
    ) -> std::io::Result<()> {
        if let Some(profile) = saved.agent_launch.as_mut() {
            crate::providers::complete_resume(profile);
        }
        // An agent seen without a session id has nothing to resume, and every
        // retry would fail the same way: start the provider fresh, or, with no
        // provider-owned launch, restore its plain shell.
        let unresumable = saved
            .agent_launch
            .take_if(|profile| {
                profile.resume_command.is_empty()
                    && crate::providers::fresh_argv(&profile.provider).is_none()
            })
            .map(|profile| profile.provider);
        let fresh = saved
            .agent_launch
            .as_ref()
            .filter(|profile| profile.resume_command.is_empty())
            .map(|profile| sanitize_chrome_text(&profile.provider, 40));
        let pending_native = saved.agent_launch.is_some() && resolved.is_none();
        let profile_to_resolve = pending_native.then(|| saved.agent_launch.clone()).flatten();
        let id = saved.id;
        let mut preflight_error = None;
        let mut resume = match resolved {
            Some(Ok(argv)) => saved
                .agent_launch
                .as_ref()
                .and_then(|profile| native_resume::resolved_args(&self.program, profile, &argv)),
            Some(Err(error)) => {
                preflight_error = Some(error);
                None
            }
            None => None,
        };
        if pending_native {
            preflight_error = Some("Checking the saved provider executable".into());
        } else if saved.agent_launch.is_some() && resume.is_none() && preflight_error.is_none() {
            preflight_error = Some("The recorded provider resume command is not trusted".into());
        }
        let project_cwd = project_cwd.filter(|path| path.is_absolute());
        let saved_cwd = saved
            .cwd
            .as_ref()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let cwd = saved_cwd.as_deref().or(project_cwd);
        if saved
            .metadata
            .iter()
            .any(|(key, value)| key == "uniterm.manager.scope" && value == "read_only")
        {
            if let Some(args) = resume.as_mut() {
                self.restrict_manager_resume(args);
            }
        }
        let launch_args = if saved.agent_launch.is_some() {
            resume.unwrap_or_default()
        } else {
            saved.launch_args.clone()
        };
        let args: Vec<_> = launch_args.iter().map(String::as_str).collect();
        let mut result = if let Some(error) = preflight_error.as_ref() {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                error.clone(),
            ))
        } else {
            cwd.map_or_else(
                || {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "no absolute saved or Project directory",
                    ))
                },
                |cwd| self.spawn_pane_with_id_at_size_quiet(reg, saved.id, &args, Some(cwd), size),
            )
        };
        if result.is_err()
            && preflight_error.is_none()
            && project_cwd.is_some()
            && saved_cwd.is_some()
            && saved_cwd.as_deref() != project_cwd
        {
            result = self.spawn_pane_with_id_at_size_quiet(reg, saved.id, &args, project_cwd, size);
        }
        let failure = result.err();
        if failure.is_some() {
            // The placeholder owns no descriptor, so a Workspace that has run
            // out of them still keeps this Pane, its output and its profile.
            let pty = PtyProcess::unavailable(size.w.max(1), size.h.max(1));
            self.insert_pane_at_size(reg, saved.id, &[], saved_cwd.as_deref(), pty, size)?;
        }
        let pane = self
            .panes
            .get_mut(&saved.id)
            .expect("inserted restored Pane");
        pane.term.grid_mut().load_scrollback(&saved.content);
        pane.metadata = saved
            .metadata
            .iter()
            .filter(|(key, _)| key != super::cold_restore::FAILED_NATIVE_RESTORE)
            .map(|(key, value)| {
                (
                    key.clone(),
                    MetadataValue {
                        value: value.clone(),
                        expires: None,
                    },
                )
            })
            .collect();
        if let Some(error) = failure {
            let diagnostic = if pending_native {
                "Restoring saved agent...\nSaved output remains in scrollback.".into()
            } else {
                // A shell that never ran has no output to promise.
                let saved_output = !saved.content.is_empty() || saved.agent_launch.is_some();
                super::cold_restore::unavailable_diagnostic(&error, saved_output)
            };
            pane.launch_args = saved.launch_args.clone();
            pane.recovery = Some(PaneRecovery {
                diagnostic,
                saved: crate::persist::PaneSnap {
                    id: saved.id,
                    cwd: saved.cwd,
                    content: uniterm_core::GridCapture::from_stored_lines(saved.content),
                    metadata: saved.metadata,
                    launch_args: saved.launch_args,
                    agent_launch: saved.agent_launch,
                },
                retry: false,
                pending: self.recovery_pending.clone(),
            });
            pane.paint_recovery_diagnostic();
            if !self.recovery_panes.contains(&saved.id) {
                self.recovery_panes.push(saved.id);
            }
        } else if let Some(provider) = unresumable {
            let provider = sanitize_chrome_text(&provider, 40);
            pane.term.feed(
                format!("Uniterm saved no {provider} session for this Pane.\r\nStarted a shell.\r\nSaved output remains in scrollback.\r\n")
                    .as_bytes(),
            );
        } else if !launch_args.is_empty() {
            if let Some(provider) = fresh {
                pane.term.feed(
                    format!("Uniterm saved no {provider} session for this Pane.\r\nStarted a new {provider} session.\r\nSaved output remains in scrollback.\r\n")
                        .as_bytes(),
                );
            }
            if let Some(profile) = saved.agent_launch {
                let previous = self.restored_invocations.get(&saved.id).copied();
                self.bind_native_agent(saved.id, profile, previous, None);
            }
        }
        if let Some(profile) = profile_to_resolve {
            self.request_native_restore(id, project, project_cwd.map(Path::to_path_buf), profile);
        }
        Ok(())
    }

    /// Retry only on explicit input. No timer or filesystem probe runs while
    /// an unavailable Pane waits for its directory or executable to return.
    pub(super) fn retry_restored_panes(&mut self, reg: &Registry) {
        if !self.running {
            return;
        }
        if !self
            .recovery_pending
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        self.recovery_pending
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let pending = std::mem::take(&mut self.recovery_panes);
        for id in pending {
            if self.native_restore_pending(id) {
                self.recovery_panes.push(id);
                if let Some(recovery) = self
                    .panes
                    .get_mut(&id)
                    .and_then(|pane| pane.recovery.as_mut())
                {
                    recovery.retry = false;
                }
                continue;
            }
            let Some(pane) = self.panes.get_mut(&id) else {
                continue;
            };
            let Some(recovery) = pane.recovery.as_mut() else {
                continue;
            };
            if !std::mem::take(&mut recovery.retry) {
                self.recovery_panes.push(id);
                continue;
            }
            let saved = recovery.saved.clone();
            let saved = crate::persist::PaneSnap {
                id: saved.id,
                cwd: saved.cwd,
                content: saved.content.into_stored_lines(),
                metadata: pane
                    .metadata
                    .iter()
                    .filter(|(_, value)| value.expires.is_none())
                    .map(|(key, value)| (key.clone(), value.value.clone()))
                    .collect(),
                launch_args: saved.launch_args,
                agent_launch: saved.agent_launch,
            };
            let project = self
                .windows
                .iter()
                .find(|window| window.layout.contains_pane(id))
                .map(|window| window.project);
            let project_cwd = self
                .windows
                .iter()
                .find(|window| window.layout.contains_pane(id))
                .and_then(|window| {
                    self.projects
                        .iter()
                        .find(|project| project.id == window.project)
                })
                .map(|project| PathBuf::from(&project.root));
            // The old quiet placeholder remains usable if even allocating a
            // replacement PTY fails. Deregister only after replacement succeeds.
            let old = self.panes.remove(&id).expect("retry Pane exists");
            if let Err(error) = self.restore_pane(reg, saved, project, project_cwd.as_deref()) {
                eprintln!("uniterm: Pane {} retry failed: {error}", id.0);
                self.panes.insert(id, old);
                self.recovery_panes.push(id);
            } else {
                Self::deregister_pty(reg, &old.pty);
                self.pane_tokens.remove(&old.token);
                // A retry that changed nothing must still answer the Enter
                // that asked for it, or the Pane looks dead.
                let still_waiting = self
                    .panes
                    .get(&id)
                    .and_then(|pane| pane.recovery.as_ref())
                    .map(|recovery| {
                        let mut lines = recovery.diagnostic.lines();
                        (
                            lines.next().unwrap_or_default().to_string(),
                            lines.next().unwrap_or_default().to_string(),
                        )
                    });
                if let Some((title, body)) = still_waiting {
                    self.notification = Some(AgentToast {
                        pane: id,
                        title: format!("Retried: {title}"),
                        body,
                        expires: std::time::Instant::now() + std::time::Duration::from_secs(8),
                    });
                }
                self.relayout();
                self.persist();
                self.full_repaint_all(reg);
            }
        }
    }

    /// Restore durable Observatory filters that are independent of terminal
    /// process state and therefore apply to both clean and crash recovery.
    pub(super) fn restore_workspace_preferences(
        &mut self,
        definition: &uniterm_proto::WorkspaceDefinition,
    ) {
        self.files.set_sort(definition.file_sort);
        self.sidebar_agent_scope = if definition.agent_scope_workspace {
            SidebarScope::Workspace
        } else {
            SidebarScope::Project
        };
        self.sidebar_server_scope = if definition.server_scope_workspace {
            SidebarScope::Workspace
        } else {
            SidebarScope::Project
        };
    }

    /// Repair and rebuild every durable projection before the event loop starts.
    ///
    /// Every projection is replayed into scratch state first and only then
    /// applied, so a damaged stream cannot leave half-restored Panes behind.
    /// A stream this binary cannot interpret is quarantined together with its
    /// snapshot and the Workspace starts from its catalog definition; only a
    /// stream written by a newer schema stays fatal, because a newer binary can
    /// still read it and an older one must not touch it.
    pub(super) fn recover_workspace(
        &mut self,
        reg: &Registry,
        restore: bool,
        args: &[&str],
    ) -> std::io::Result<()> {
        let workspace = self.name.clone();
        match crate::eventlog::repair_consistent_prefix(&workspace) {
            Ok(Some(report)) => {
                eprintln!(
                    "uniterm: repaired Workspace {workspace} to its last consistent event prefix; discarded {} bytes and preserved the original at {}",
                    report.discarded_bytes,
                    report.backup.display()
                );
                // `bind_internal` opened its in-memory sequence projection
                // while taking the Workspace lock. Reopen it after truncation
                // so the next event is exactly the repaired prefix's successor.
                self.log = crate::eventlog::EventLog::open(&workspace);
            }
            Ok(None) => {}
            Err(error) if preserve_durable_files(&error) => return Err(error),
            // Ownership damage (a stream that names another Workspace, an
            // invalid rename record) is not something a truncation can fix,
            // but it must not lock the user out either.
            Err(error) => self.quarantine_durable_state(&workspace, &error)?,
        }

        // A crash snapshot is the richer recovery source when enabled.
        // Otherwise a remembered clean-stop definition recreates Projects
        // and Tabs without resurrecting stale process state.
        let mut restored_snapshot = false;
        if restore {
            let recovered = match RecoveredProjections::load(&workspace) {
                Ok(recovered) => Some(recovered),
                Err(error) if preserve_durable_files(&error) => {
                    return Err(error);
                }
                Err(error) => {
                    self.quarantine_durable_state(&workspace, &error)?;
                    None
                }
            };
            if let Some(recovered) = recovered {
                restored_snapshot = recovered.snapshot.is_some();
                self.restored_invocations = recovered.invocations;
                self.overwatch = recovered.overwatch;
                if let Some(snapshot) = recovered.snapshot {
                    self.restore(reg, snapshot)?;
                }
                let saved_invocation = self.overwatch.invocation;
                self.overwatch.recovered();
                if restored_snapshot {
                    // Keep the saved ownership guard until a validated native
                    // continuation explicitly transfers it to its new invocation.
                    self.overwatch.invocation = saved_invocation;
                }
                if !restored_snapshot {
                    self.overwatch.pane = None;
                }
                if self.overwatch.enabled
                    && self.overwatch.phase != uniterm_core::overwatch::Phase::Attention
                {
                    self.overwatch_due = Some(std::time::Instant::now());
                }
                self.tasks = recovered.tasks;
                self.rebuild_task_owners();
                self.waiting = recovered.waiting;
                self.instructions = recovered.instructions;
                self.run_graph = recovered.run_graph;
                self.run_graph_sequence = self.log.current_sequence();
                self.artifacts = recovered.artifacts;
                self.artifact_sequence = self.log.current_sequence();
                self.event_writes_enabled = true;
                let instruction_panes: Vec<_> = self
                    .instructions
                    .items()
                    .iter()
                    .map(|item| item.pane)
                    .collect();
                for pane in instruction_panes {
                    let invocation = self
                        .panes
                        .get(&pane)
                        .and_then(|pane| pane.agent.as_ref())
                        .and_then(|agent| agent.foreground_pid);
                    self.cancel_stale_instructions(pane, invocation);
                }
                self.resolve_stale_waiting_items();
                self.restore_orchestrations(recovered.runs);
            } else {
                self.event_writes_enabled = true;
            }
        } else {
            crate::persist::delete(self.name());
            self.event_writes_enabled = true;
            let mut saved = crate::eventlog::replay_overwatch(&workspace)?;
            if saved.enabled {
                saved.disable();
                saved.message = "Session restore is disabled; enable Overwatch explicitly".into();
                self.append_event(crate::eventlog::LogEvent::OverwatchChanged {
                    state: saved.clone(),
                });
            }
            self.overwatch = saved;
        }

        // Catalogs written before identical definitions were suppressed can
        // hold thousands of dead copies; fold them once, atomically, so every
        // later load and listing parses one line.
        if let Err(error) = crate::workspace_catalog::compact(self.name()) {
            eprintln!(
                "uniterm: could not compact the Workspace {} definition catalog: {error}",
                self.name()
            );
        }
        let workspace_definition = crate::workspace_catalog::load(self.name());
        if restored_snapshot {
            if let Some(definition) = workspace_definition.as_ref() {
                self.restore_workspace_preferences(definition);
            }
        } else if let Some(definition) = workspace_definition {
            self.restore_workspace_definition(reg, definition);
        }

        // Only spawn a default Project/Pane if neither snapshot nor catalog
        // populated the Workspace.
        if self.windows.is_empty() {
            self.bootstrap_default_project(reg, args)?;
        }

        // The ledger is recovered before the runtime receives filesystem
        // ownership. Rebuild its complete watch set once, after Projects have
        // also been restored, without polling or touching files on the core.
        self.sync_artifact_watches();
        Ok(())
    }

    /// A waiting item belongs to one agent invocation in one Pane. After any
    /// restart that invocation is gone (a clean stop closed it, a crash lost
    /// it, a resumed agent is a new invocation), so an item whose Pane no
    /// longer runs that exact invocation is resolved before fresh shells can
    /// reuse its Pane id and wear a prompt that was never theirs.
    fn resolve_stale_waiting_items(&mut self) {
        let stale: Vec<u64> = self
            .waiting
            .items()
            .iter()
            .filter(|item| {
                let live = self
                    .panes
                    .get(&item.pane)
                    .and_then(|pane| pane.agent.as_ref())
                    .and_then(|agent| agent.foreground_pid);
                item.invocation.is_none() || live != item.invocation
            })
            .map(|item| item.id)
            .collect();
        for id in stale {
            if self.waiting.resolve(id).is_some() {
                self.append_event(crate::eventlog::LogEvent::WaitingResolved {
                    id,
                    resolution: uniterm_core::WaitingResolution::PaneClosed,
                });
            }
        }
    }

    /// Set aside a stream and snapshot that recovery rejected, keeping every
    /// byte under a timestamped name, and restart the in-memory sequence so
    /// the fresh stream is self-consistent from its first record.
    fn quarantine_durable_state(
        &mut self,
        workspace: &str,
        error: &std::io::Error,
    ) -> std::io::Result<()> {
        let log_backup = crate::eventlog::quarantine(workspace)?;
        let snapshot_backup = crate::persist::quarantine(workspace)?;
        let preserved = log_backup
            .iter()
            .chain(snapshot_backup.iter())
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(" and ");
        eprintln!(
            "uniterm: Workspace {workspace} crash-recovery state could not be replayed ({error}); starting from the Workspace definition and preserving the original at {preserved}"
        );
        self.log = crate::eventlog::EventLog::open(workspace);
        Ok(())
    }
}

/// Resource failures provide no evidence that the files themselves are damaged.
fn preserve_durable_files(error: &std::io::Error) -> bool {
    crate::eventlog::is_future_schema_error(error)
        || matches!(
            error.raw_os_error(),
            Some(
                libc::EMFILE
                    | libc::ENFILE
                    | libc::EACCES
                    | libc::EPERM
                    | libc::EIO
                    | libc::ENOMEM
                    | libc::ENOSPC
                    | libc::EINTR
            )
        )
}

/// Every durable projection replayed into scratch state, so recovery either
/// applies all of them or none.
struct RecoveredProjections {
    overwatch: uniterm_core::overwatch::State,
    invocations: HashMap<PaneId, u64>,
    snapshot: Option<crate::persist::Snapshot<uniterm_core::GridCapture>>,
    tasks: uniterm_core::TaskList,
    waiting: uniterm_core::WaitingQueue,
    instructions: uniterm_core::InstructionQueue,
    run_graph: uniterm_core::RunGraph,
    artifacts: uniterm_core::ArtifactLedger,
    runs: Vec<crate::eventlog::DurableOrchestration>,
}

impl RecoveredProjections {
    fn load(workspace: &str) -> std::io::Result<Self> {
        // The snapshot is the crash marker. A clean stop deletes it and keeps
        // the stream, so without one the structure comes from the catalog and
        // the stream contributes only the agentic projections below.
        let checkpoint = crate::persist::load_for_recovery(workspace)?;
        let snapshot = match checkpoint {
            Some(checkpoint) => {
                crate::eventlog::recover_snapshot_content(workspace, Some(checkpoint))?
            }
            None => None,
        };
        let invocations = snapshot
            .as_ref()
            .map(|snapshot| crate::eventlog::replay_invocations(workspace, snapshot.event_sequence))
            .transpose()?
            .unwrap_or_default();
        // Each reducer streams independently, so recovery memory is bounded
        // by live projection size rather than lifetime history.
        let mut tasks = uniterm_core::TaskList::new();
        crate::eventlog::replay_tasks(workspace, &mut tasks)?;
        let mut waiting = uniterm_core::WaitingQueue::new();
        crate::eventlog::replay_waiting(workspace, &mut waiting)?;
        let mut instructions = uniterm_core::InstructionQueue::new();
        crate::eventlog::replay_instructions(workspace, &mut instructions)?;
        let (mut run_graph, run_graph_sequence) = snapshot
            .as_ref()
            .map(|snapshot| (snapshot.run_graph.clone(), snapshot.run_graph_sequence))
            .unwrap_or_else(|| (uniterm_core::RunGraph::new(), 0));
        crate::eventlog::replay_run_graph(workspace, run_graph_sequence, &mut run_graph)?;
        let (mut artifacts, artifact_sequence) = snapshot
            .as_ref()
            .map(|snapshot| (snapshot.artifacts.clone(), snapshot.artifact_sequence))
            .unwrap_or_else(|| (uniterm_core::ArtifactLedger::new(), 0));
        crate::eventlog::replay_artifacts(workspace, artifact_sequence, &mut artifacts)?;
        let runs = crate::eventlog::replay_orchestrations(workspace)?;
        Ok(Self {
            overwatch: crate::eventlog::replay_overwatch(workspace)?,
            invocations,
            snapshot,
            tasks,
            waiting,
            instructions,
            run_graph,
            artifacts,
            runs,
        })
    }
}

#[cfg(test)]
use super::reaper::common;

#[cfg(test)]
mod tests {
    use super::*;

    fn recovery_fixture() -> (Server, Poll, PathBuf) {
        common::isolate_state();
        let name = common::unique_workspace_name();
        let dir = common::socket_root().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(format!("{name}.sock"));
        let (server, poll) = Server::bind_internal(&socket, "/bin/sh", &[], 80, 24, false).unwrap();
        (server, poll, dir)
    }

    #[test]
    fn today_storage_warning_clears_per_writer_and_preserves_the_first_append_error() {
        use uniterm_proto::AgentToCore;
        let (mut server, mut poll, _) = recovery_fixture();
        let requests = server.agents.capture_requests();
        server.event_writes_enabled = true;
        let has_note = |text: &str| {
            requests.try_iter().any(|request| {
            let uniterm_proto::CoreToAgent::EventAppend { line, .. } = request else { return false; };
            serde_json::from_str::<crate::eventlog::EventEnvelope>(&line).is_ok_and(|record| {
                matches!(record.event, crate::eventlog::LogEvent::TimelineNote { text: saved, .. } if saved == text)
            })
        })
        };
        server.open_today(poll.registry());
        let name = server.name.clone();
        let checkpoint = |error| AgentToCore::CheckpointFinished {
            workspace: name.clone(),
            sequence: 7,
            error,
        };
        let catalog = |error| AgentToCore::WorkspaceCatalogSaved {
            name: name.clone(),
            line: "line".into(),
            error,
        };
        server.on_agent_reply(
            poll.registry(),
            checkpoint(Some(("snapshot save".into(), "out of space".into()))),
        );
        server.on_agent_reply(poll.registry(), catalog(Some("catalog error".into())));
        server.on_agent_reply(poll.registry(), checkpoint(None));
        assert!(server.storage_error().unwrap().contains("catalog error"));
        assert!(server
            .today
            .as_ref()
            .unwrap()
            .message
            .contains("catalog error"));
        server.today_input(poll.registry(), b"n");
        server.today_input(poll.registry(), b"healthy journal\r");
        assert!(has_note("healthy journal"));
        server.on_agent_reply(poll.registry(), catalog(None));
        assert!(server.storage_error().is_none());
        assert!(server.today.as_ref().unwrap().message.is_empty());
        server.durability_error = Some("catalog rename failed".into());
        server.today_input(poll.registry(), b"n");
        server.today_input(poll.registry(), b"journal still available\r");
        assert!(has_note("journal still available"));
        server.durability_error = None;
        for (operation, error) in [
            ("event append", "Too many open files"),
            ("event append skipped after prior failure", "frozen"),
        ] {
            server.on_agent_reply(
                poll.registry(),
                AgentToCore::DurabilityError {
                    workspace: name.clone(),
                    operation: operation.into(),
                    error: error.into(),
                },
            );
        }
        server.on_agent_reply(
            poll.registry(),
            checkpoint(Some((
                "snapshot skipped after event-log failure".into(),
                "unrecorded sequence".into(),
            ))),
        );
        server.on_agent_reply(poll.registry(), checkpoint(None));
        assert!(server
            .storage_error()
            .unwrap()
            .contains("Too many open files"));
        assert!(server
            .today
            .as_ref()
            .unwrap()
            .message
            .contains("Too many open files"));
        server.today_input(poll.registry(), b"n");
        server.today_input(poll.registry(), b"keep this draft\r");
        assert!(!has_note("keep this draft"));
        // Re-enable this fixture's writer and submit without typing the draft again.
        server.journal_failed = false;
        server.durability_error = None;
        server.today_input(poll.registry(), b"\r");
        assert!(has_note("keep this draft"));
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn slow_checkpoint_coalesces_future_saves_and_captures_current_cells_after_ack() {
        use uniterm_proto::{AgentToCore, CoreToAgent};
        let (mut server, mut poll, _) = recovery_fixture();
        let requests = server.agents.capture_requests();
        server.event_writes_enabled = true;
        server.persist();
        let initial: Vec<_> = requests.try_iter().collect();
        assert!(matches!(
            initial.last(),
            Some(CoreToAgent::SnapshotSave { .. })
        ));
        let previous = server.log.current_sequence();
        let id = server.windows[0].active;
        server
            .panes
            .get_mut(&id)
            .unwrap()
            .term
            .feed(b"later output");
        server.windows[0].name = Some("later tab".into());
        for _ in 0..8 {
            server.persist();
        }
        assert!(server.checkpoint_pending);
        assert!(requests
            .try_iter()
            .all(|m| !matches!(m, CoreToAgent::SnapshotSave { .. })));
        assert!(server.log.current_sequence() > previous);
        server.on_agent_reply(
            poll.registry(),
            AgentToCore::CheckpointFinished {
                workspace: server.name.clone(),
                sequence: previous,
                error: None,
            },
        );
        server.flush_snapshot_due();
        let next = requests
            .try_iter()
            .find_map(|m| match m {
                CoreToAgent::SnapshotSave { snapshot, .. } => Some(snapshot),
                _ => None,
            })
            .unwrap();
        assert_eq!(next.event_sequence, server.log.current_sequence());
        assert_eq!(next.windows[0].name.as_deref(), Some("later tab"));
        assert!(next.windows[0].panes[0]
            .content
            .tail_text(1000, 1001)
            .contains("later output"));
        server.on_agent_reply(
            poll.registry(),
            AgentToCore::CheckpointFinished {
                workspace: server.name.clone(),
                sequence: next.event_sequence,
                error: None,
            },
        );
        server.flush_snapshot_due();
        assert!(!server.checkpoint_pending && !server.checkpoint_in_flight);
        assert!(server.snapshot_deadline.is_none() && requests.is_empty());
        server.record_exit_diagnostic(
            "event_loop",
            &std::io::Error::from_raw_os_error(libc::EMFILE),
            286,
            100,
        );
        let path = crate::persist::snapshot_path(server.name()).with_extension("last-exit.json");
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.len() < 4096);
        let info: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(info["errno"], libc::EMFILE);
        assert_eq!(info["last_acknowledged_checkpoint"], next.event_sequence);
        assert!(!info.to_string().contains("later output"));
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn unavailable_restore_retains_history_profile_and_retries_through_shared_input() {
        let (mut server, mut poll, dir) = recovery_fixture();
        let id = server.windows[0].active;
        server
            .panes
            .get_mut(&id)
            .unwrap()
            .term
            .feed(b"irreplaceable saved output");
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        let root = dir.join("missing-project");
        snapshot.projects[0].root = root.to_string_lossy().into_owned();
        snapshot.windows[0].panes[0].cwd =
            Some(root.join("missing-child").to_string_lossy().into_owned());
        snapshot.windows[0].panes[0].launch_args = vec![
            "-c".into(),
            "printf restored-ok; while read -r line; do :; done".into(),
        ];
        snapshot.windows[0].panes[0].metadata = vec![("task-note".into(), "keep-me".into())];
        let saved = snapshot.windows[0].panes[0].clone();
        server.restore(poll.registry(), snapshot).unwrap();
        server.drain_retiring_ptys(&mut poll);
        assert_eq!(server.panes[&id].pty.child_pid(), None);
        assert!(server.panes[&id].agent.is_none());
        let diagnostic = server.panes[&id].term.dump_text();
        let diagnostic_words = diagnostic.split_whitespace().collect::<String>();
        assert!(
            diagnostic_words.contains("PTYprocessspawnfailed"),
            "missing recovery failure: {diagnostic:?}"
        );
        assert!(
            diagnostic_words.contains("Entertoretry"),
            "missing retry instruction: {diagnostic:?}"
        );
        assert_eq!(server.windows[0].layout.pane_ids(), vec![id]);
        for (width, height) in [(20, 2), (40, 8), (72, 16), (80, 24)] {
            let pane = server.panes.get_mut(&id).unwrap();
            pane.resize_terminal(width, height);
            let diagnostic = pane.term.dump_text();
            let words = diagnostic.split_whitespace().collect::<String>();
            assert!(words.contains("Restoreunavailable"), "{diagnostic}");
            if height > 2 {
                assert!(words.contains("PTYprocessspawnfailed"), "{diagnostic}");
            }
            assert!(words.contains("Entertoretry"), "{diagnostic}");
            pane.term.grid_mut().clear_damage();
            pane.resize_terminal(width, height);
            assert!((0..height).all(|row| pane.term.grid().row_damage(row).is_none()));
        }
        for _ in 0..3 {
            // The automation send path retries, but a failed attempt must not
            // replace original args/cwd/history with diagnostics or an empty shell.
            server.handle_msg(
                poll.registry(),
                Token(usize::MAX),
                ClientMessage::PaneSend {
                    pane: id,
                    bytes: b"\r".to_vec(),
                },
                &mut false,
            );
            server.retry_restored_panes(poll.registry());
            let current = server
                .snapshot()
                .map_content(uniterm_core::GridCapture::into_stored_lines);
            let pane = &current.windows[0].panes[0];
            assert_eq!(pane.content, saved.content);
            assert_eq!(pane.cwd, saved.cwd);
            assert_eq!(pane.launch_args, saved.launch_args);
            assert_eq!(pane.metadata, saved.metadata);
            assert_eq!(pane.agent_launch, saved.agent_launch);
            assert!(!server
                .recovery_pending
                .load(std::sync::atomic::Ordering::Relaxed));
        }
        // No ordinary key is buffered to be run as a command after recovery.
        assert!(!Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&id).unwrap(),
            b"unsafe command"
        ));
        assert!(server.panes[&id].input.is_empty());
        std::fs::create_dir_all(&root).unwrap();
        // Human Enter follows the same semantic input path as the targeted CLI.
        server.handle_msg(
            poll.registry(),
            Token(usize::MAX),
            ClientMessage::Input(b"\r".to_vec()),
            &mut false,
        );
        server.retry_restored_panes(poll.registry());
        assert!(server.panes[&id].recovery.is_none());
        assert!(server.panes[&id].pty.child_pid().is_some());
        assert_eq!(server.panes[&id].cwd.as_deref(), Some(root.as_path()));
        assert!(server.recovery_panes.is_empty());
        let token = server.panes[&id].token;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !server.panes[&id].term.dump_text().contains("restored-ok") {
            assert!(std::time::Instant::now() < deadline);
            server.on_pty(poll.registry(), token, true, false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(server.panes[&id].metadata["task-note"].value, "keep-me");
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn clean_stop_retains_unavailable_profiles_but_clears_live_commands() {
        let (mut server, mut poll, dir) = recovery_fixture();
        let first = server.windows[0].active;
        let second = server.spawn_pane(poll.registry(), &[]).unwrap();
        server.push_window(second);
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        snapshot.projects[0].root = dir.join("still-missing").to_string_lossy().into_owned();
        snapshot.windows[0].panes[0].cwd =
            Some(dir.join("missing-pane").to_string_lossy().into_owned());
        snapshot.windows[0].panes[0].launch_args =
            vec!["-c".into(), "printf recover-original; read -r line".into()];
        snapshot.windows[1].panes[0].cwd = Some(dir.to_string_lossy().into_owned());
        snapshot.windows[1].panes[0].launch_args =
            vec!["-c".into(), "printf live-command; read -r line".into()];
        let original_args = snapshot.windows[0].panes[0].launch_args.clone();
        server.restore(poll.registry(), snapshot).unwrap();
        server.event_writes_enabled = true;
        server.shutdown(poll.registry());
        server.retire_all_ptys(&mut poll);
        server.agents.shutdown();
        let saved =
            crate::persist::load(server.name()).expect("unavailable Pane checkpoint retained");
        assert_eq!(saved.windows[0].panes[0].id, first);
        assert_eq!(saved.windows[0].panes[0].launch_args, original_args);
        assert_eq!(saved.windows[1].panes[0].id, second);
        assert!(saved.windows[1].panes[0].launch_args.is_empty());
        assert!(saved.windows[1].panes[0].agent_launch.is_none());
        assert!(saved.windows[1].panes[0].content.is_empty());
    }

    #[test]
    fn deferred_failed_provider_survives_clean_stop_but_unattempted_provider_does_not() {
        let (mut server, mut poll, dir) = recovery_fixture();
        let first = server.windows[0].active;
        let second = server.spawn_pane(poll.registry(), &[]).unwrap();
        server.push_window(second);
        let active = server.spawn_pane(poll.registry(), &[]).unwrap();
        server.push_window(active);
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        snapshot.active_window = 2;
        snapshot.projects[0].root = dir.to_string_lossy().into_owned();
        let profile = crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: Some("saved".into()),
            resume_command: vec!["codex".into(), "resume".into(), "saved".into()],
        };
        for window in &mut snapshot.windows[..2] {
            window.panes[0].agent_launch = Some(profile.clone());
            window.panes[0].cwd = Some(dir.to_string_lossy().into_owned());
        }
        snapshot.windows[0].panes[0].metadata.push((
            super::super::cold_restore::FAILED_NATIVE_RESTORE.into(),
            "true".into(),
        ));
        server.restore(poll.registry(), snapshot).unwrap();
        assert_eq!(server.cold_restore.queued_order(), vec![first, second]);
        for id in [first, second] {
            assert!(server.panes[&id].pty.is_deferred());
            assert!(server.panes[&id].pty.registered_fd().is_none());
        }
        assert!(server.retain_failed_restore(first));
        assert!(!server.retain_failed_restore(second));
        server.event_writes_enabled = true;
        server.shutdown(poll.registry());
        server.retire_all_ptys(&mut poll);
        server.agents.shutdown();
        let saved = crate::persist::load(server.name()).unwrap();
        assert_eq!(saved.windows[0].panes[0].agent_launch, Some(profile));
        assert!(saved.windows[1].panes[0].agent_launch.is_none());
    }

    #[test]
    fn missing_executable_keeps_agent_profile_without_claiming_a_live_agent() {
        let (mut server, mut poll, dir) = recovery_fixture();
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        snapshot.projects[0].root = dir.to_string_lossy().into_owned();
        let id = snapshot.windows[0].panes[0].id;
        let profile = crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: Some("saved-session".into()),
            resume_command: vec!["codex".into(), "resume".into(), "saved-session".into()],
        };
        snapshot.windows[0].panes[0].agent_launch = Some(profile.clone());
        server.agent_search_path = vec![dir.to_string_lossy().into_owned()];
        server.restore(poll.registry(), snapshot).unwrap();
        assert!(server.panes[&id].agent.is_none());
        assert_eq!(server.panes[&id].pty.child_pid(), None);
        assert_eq!(
            server.snapshot().windows[0].panes[0].agent_launch,
            Some(profile)
        );
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn unlaunchable_agent_without_a_session_restores_its_shell_instead_of_waiting_for_retry() {
        let (mut server, mut poll, dir) = recovery_fixture();
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        snapshot.projects[0].root = dir.to_string_lossy().into_owned();
        let id = snapshot.windows[0].panes[0].id;
        snapshot.windows[0].panes[0].cwd = Some(dir.to_string_lossy().into_owned());
        snapshot.windows[0].panes[0].agent_launch = Some(crate::persist::AgentLaunchSnap {
            provider: "custom-agent".into(),
            session_id: None,
            resume_command: Vec::new(),
        });
        server.restore(poll.registry(), snapshot).unwrap();
        let pane = &server.panes[&id];
        assert!(pane.pty.child_pid().is_some());
        assert!(pane.recovery.is_none());
        assert!(pane.agent.is_none());
        assert!(!server.recovery_panes.contains(&id));
        assert!(!server.native_restore_pending(id));
        let text = pane.term.dump_text();
        assert!(text.contains("Started a shell."), "{text:?}");
        assert!(!text.contains("press Enter to retry"));
        assert!(server.snapshot().windows[0].panes[0].agent_launch.is_none());
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn exhausted_pty_allocation_preserves_checkpoint_and_cleans_up() {
        const CHILD: &str = "UNITERM_RECOVERY_FD_EXHAUSTION_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let state = common::isolate_state();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "server::event_projection::tests::exhausted_pty_allocation_preserves_checkpoint_and_cleans_up", "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_STATE_HOME", &state)
                .env("XDG_RUNTIME_DIR", common::socket_root())
                .status().unwrap();
            assert!(status.success());
            return;
        }
        let (mut server, mut poll, dir) = recovery_fixture();
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        // A valid directory leaves descriptor exhaustion as the only failure.
        snapshot.windows[0].panes[0].cwd = Some(dir.to_string_lossy().into_owned());
        crate::persist::save(server.name(), &snapshot).unwrap();
        let path = crate::persist::snapshot_path(server.name());
        let before = std::fs::read(&path).unwrap();
        // Run in a separate test process so descriptor exhaustion cannot race
        // another test's runtime, state directory, or socket registration.
        let mut original = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: these are valid output/input pointers and affect only this child.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
            0
        );
        let limit = libc::rlimit {
            rlim_cur: original.rlim_cur.min(256),
            // This child models a real ceiling. A soft-only limit can grow on retry.
            rlim_max: original.rlim_cur.min(256),
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut files = Vec::new();
        while let Ok(file) = std::fs::File::open("/dev/null") {
            files.push(file);
        }
        let unreadable = crate::persist::load_for_recovery(server.name()).unwrap_err();
        assert_eq!(unreadable.raw_os_error(), Some(libc::EMFILE));
        assert!(preserve_durable_files(&unreadable));
        let saved = snapshot.windows[0].panes[0].clone();
        let result = server.restore(poll.registry(), snapshot);
        // With every descriptor taken, the Pane is still retained: it owns no
        // PTY, keeps its identity and saved output, and waits for capacity.
        let retained = server
            .panes
            .get(&saved.id)
            .map(|pane| (pane.pty.registered_fd(), pane.recovery.is_some()));
        let blocked = server.cold_restore.capacity_blocked();
        let runnable = server.can_step_cold_restore();
        drop(files);
        result.unwrap();
        assert_eq!(retained, Some((None, true)));
        assert_eq!(blocked, vec![saved.id]);
        assert!(!runnable, "an exhausted descriptor table must not spin");
        let current = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        assert_eq!(current.windows[0].panes[0].id, saved.id);
        assert_eq!(current.windows[0].panes[0].content, saved.content);
        assert_eq!(current.windows[0].panes[0].launch_args, saved.launch_args);
        assert!(server.agents.check_health().is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // Enter is an explicit request and tries again now that room exists.
        assert!(Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&saved.id).unwrap(),
            b"\r"
        ));
        server.retry_restored_panes(poll.registry());
        assert!(server.panes[&saved.id].pty.child_pid().is_some());
        assert!(server.panes[&saved.id].recovery.is_none());
        assert!(server.cold_restore.capacity_blocked().is_empty());
        server.retire_all_ptys(&mut poll);
        assert!(server.panes.is_empty());
        assert!(server.retiring_ptys.is_empty());
    }

    #[test]
    fn empty_restore_returns_error_and_preserves_the_checkpoint() {
        let (mut server, mut poll, _) = recovery_fixture();
        let snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        crate::persist::save(server.name(), &snapshot).unwrap();
        let path = crate::persist::snapshot_path(server.name());
        let before = std::fs::read(&path).unwrap();
        let mut empty = snapshot;
        empty.windows.clear();
        assert!(server.restore(poll.registry(), empty).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn continuous_output_does_not_postpone_the_first_dirty_checkpoint() {
        let now = std::time::Instant::now();
        let first = arm_dirty_snapshot(None, now);
        assert_eq!(first, now + DIRTY_SNAPSHOT_CADENCE);
        assert_eq!(
            arm_dirty_snapshot(Some(first), now + std::time::Duration::from_secs(1)),
            first
        );
    }
}
