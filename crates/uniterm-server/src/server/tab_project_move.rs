//! Moving a Tab, with its child Tabs, to another Project of the same Workspace.
//!
//! The Panes, their processes, the split tree, names and stack links inside
//! the moved set are untouched: only the owning Project changes. Every caller
//! (the Tab context menus today) goes through [`Server::move_tab_to_project`],
//! so the checks and the durable event cannot be skipped.

use super::*;
use uniterm_proto::{TabMoveDestination, TabMoveSource};

impl Server {
    /// The Tab at `window` and every Tab below it in its stack, in storage order.
    pub(super) fn tab_subtree(&self, window: usize) -> Vec<usize> {
        let Some(project) = self.windows.get(window).map(|tab| tab.project) else {
            return Vec::new();
        };
        self.project_window_indices(project)
            .into_iter()
            .filter(|index| {
                let mut at = *index;
                for _ in 0..=self.windows.len() {
                    if at == window {
                        return true;
                    }
                    match self.tab_parent(at) {
                        Some(parent) if parent != at => at = parent,
                        _ => break,
                    }
                }
                false
            })
            .collect()
    }

    fn offered_tabs(&self, moved: &[usize]) -> Vec<(Option<PaneId>, Vec<PaneId>)> {
        moved
            .iter()
            .map(|&index| {
                let tab = &self.windows[index];
                (tab.stack_parent, tab.layout.pane_ids())
            })
            .collect()
    }

    fn tab_window(&self, pane: PaneId) -> Option<usize> {
        self.windows
            .iter()
            .position(|tab| tab.layout.contains_pane(pane))
    }

    /// Remember which Tab this attachment opened a context menu on. A Tab has
    /// no identity of its own, so a Pane that lives in it stands for it.
    pub(super) fn pin_tab_menu(
        &mut self,
        client: Token,
        window: usize,
    ) -> Option<(PaneId, String)> {
        let tab = self.windows.get(window)?;
        self.clients.get_mut(&client)?.tab_menu_pin = Some(TabMenuPin {
            window,
            pane: tab.active,
            panes: tab.layout.pane_ids(),
        });
        Some((tab.active, tab.name.clone().unwrap_or_default()))
    }

    /// Spend this attachment's menu pin. Reordering and switching Tabs leave it
    /// valid; closing the Tab or changing its Pane membership invalidates it.
    pub(super) fn take_tab_menu_target(
        &mut self,
        token: Token,
        expected: Option<PaneId>,
    ) -> Option<usize> {
        let pin = self
            .clients
            .get_mut(&token)?
            .tab_menu_pin
            .take_if(|pin| expected.is_none_or(|id| id == pin.pane))?;
        self.resolve_move_target(pin.window, Some(pin.pane))
            .filter(|index| self.windows[*index].layout.pane_ids() == pin.panes)
    }

    /// Moving the anchor to another Tab or Project retires existing menus.
    pub(super) fn invalidate_tab_menus(&mut self, moved: &[PaneId]) {
        for client in self.clients.values_mut() {
            if client
                .tab_menu_pin
                .as_ref()
                .is_some_and(|pin| moved.contains(&pin.pane))
            {
                client.tab_menu_pin = None;
            }
        }
    }

    /// Answer "Move to...". A context menu (`clicked`) is answered only for
    /// the Tab this attachment right-clicked, and only while that Tab still
    /// holds exactly the Panes it had: a pin that closed, split, merged or was
    /// already dropped is refused, never redirected to another Tab. A menu
    /// opened from the keyboard is answered for the active Tab. Either way the
    /// pin is consumed, so no later menu can reuse an old click.
    pub(super) fn reply_tab_move_targets(
        &mut self,
        reg: &Registry,
        token: Token,
        clicked: bool,
        request: u64,
    ) {
        let window = if clicked {
            self.take_tab_menu_target(token, None)
        } else {
            if let Some(client) = self.clients.get_mut(&token) {
                client.tab_menu_pin = None;
            }
            (self.today.is_none() && !self.windows.is_empty()).then_some(self.active_window)
        };
        let moved = window
            .map(|window| self.tab_subtree(window))
            .unwrap_or_default();
        let offer = window.map(|window| TabMoveOffer {
            pane: self.windows[window].active,
            project: self.windows[window].project,
            tabs: self.offered_tabs(&moved),
        });
        if let Some(client) = self.clients.get_mut(&token) {
            client.tab_move_offer = offer;
        }
        let message = match window {
            None => ServerMessage::TabMoveTargets {
                request,
                source: None,
                projects: Vec::new(),
                error: Some("That tab closed or changed; open its menu again".into()),
            },
            Some(window) => {
                let tab = &self.windows[window];
                let owner = tab.project;
                let ordinal = self
                    .project_window_indices(owner)
                    .iter()
                    .position(|index| *index == window)
                    .unwrap_or(0)
                    + 1;
                let name = self.effective_tab_name(window);
                let label = format!(
                    "{ordinal}:{}",
                    super::chrome_ui::sanitize_chrome_text(name.as_deref().unwrap_or("Tab"), 512)
                );
                let projects: Vec<_> = self
                    .projects
                    .iter()
                    .filter(|project| project.id != owner)
                    .map(|project| TabMoveDestination {
                        project: project.id,
                        name: project.name.clone(),
                        root: project.root.clone(),
                    })
                    .collect();
                let error = if projects.is_empty() {
                    Some("This Workspace has no other Project".into())
                } else {
                    self.tab_move_refusal(&moved)
                };
                ServerMessage::TabMoveTargets {
                    request,
                    source: Some(TabMoveSource {
                        pane: tab.active,
                        project: owner,
                        label,
                        children: moved.len().saturating_sub(1) as u32,
                    }),
                    projects,
                    error,
                }
            }
        };
        if let Some(client) = self.clients.get_mut(&token) {
            client.queue(&encode_frame(&message));
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    /// Honour a destination picked for the Tab last offered to this
    /// attachment. The offer is spent either way. A Tab whose Panes changed
    /// since the offer (one left for another Tab, closed, or joined) is not
    /// the Tab the person saw, so it is refused rather than moved.
    pub(super) fn move_offered_tab(
        &mut self,
        reg: &Registry,
        token: Token,
        pane: PaneId,
        from: ProjectId,
        project: ProjectId,
    ) -> Result<(), String> {
        let offer = self
            .clients
            .get_mut(&token)
            .and_then(|client| client.tab_move_offer.take());
        let offer = offer
            .filter(|offer| offer.pane == pane && offer.project == from)
            .ok_or_else(|| "That tab closed or changed; open its menu again".to_string())?;
        self.move_tab_to_project(reg, offer, project)
    }

    /// Why this set of Tabs must stay in `owner`, whatever the destination.
    fn tab_move_refusal(&self, moved: &[usize]) -> Option<String> {
        let panes: Vec<PaneId> = moved
            .iter()
            .flat_map(|index| self.windows[*index].layout.pane_ids())
            .collect();
        // A run owns its effects in one Project, and its roles are reserved Panes.
        let in_run = self.run_graph.runs().any(|run| {
            !run.status.terminal()
                && self
                    .run_graph
                    .panes(run.id)
                    .iter()
                    .any(|pane| panes.contains(pane))
        });
        in_run.then(|| "A tab with a role in an unfinished run stays in its Project".into())
    }

    /// Move the Tab that holds `pane`, and its child Tabs, from `from` to
    /// `project`. Nothing changes unless every check passes.
    ///
    /// The moved Tab becomes a top-level Tab at the end of the destination and
    /// keeps its own children. The view stays on the source Project. A Project
    /// without a Tab is removed, so when the move would take its last Tabs a
    /// fresh shell Tab is opened there first; if that shell cannot start,
    /// nothing moves.
    fn move_tab_to_project(
        &mut self,
        reg: &Registry,
        offer: TabMoveOffer,
        project: ProjectId,
    ) -> Result<(), String> {
        let pane = offer.pane;
        let source = self
            .tab_window(pane)
            .ok_or_else(|| "That tab has closed".to_string())?;
        let owner = self.windows[source].project;
        if owner != offer.project {
            return Err("That tab is no longer in the Project it was offered from".into());
        }
        if owner == project {
            return Err("The tab is already in that Project".into());
        }
        if !self.projects.iter().any(|item| item.id == project) {
            return Err("That Project no longer exists".into());
        }
        let moved = self.tab_subtree(source);
        if self.offered_tabs(&moved) != offer.tabs {
            return Err("That tab or its children changed; open its menu again".into());
        }
        if let Some(reason) = self.tab_move_refusal(&moved) {
            return Err(reason);
        }
        if self.project_window_indices(owner).len() <= moved.len() {
            let root = self
                .projects
                .iter()
                .find(|item| item.id == owner)
                .map(|item| PathBuf::from(&item.root))
                .ok_or_else(|| "The tab's Project no longer exists".to_string())?;
            let shell = self.spawn_pane_at(reg, &[], Some(&root)).map_err(|error| {
                format!("Could not open a replacement tab in the source Project: {error}")
            })?;
            self.append_event(crate::eventlog::LogEvent::WindowNew);
            // Appended in the background: no index above shifts.
            self.insert_tab(reg, shell, owner, true);
            // Checkpoint the replacement before the move is recorded, so a
            // crash between the two can never replay into an empty Project.
            self.persist();
        }
        let panes: Vec<PaneId> = moved
            .iter()
            .flat_map(|index| self.windows[*index].layout.pane_ids())
            .collect();
        // Where the view lands when the visible Tab leaves: its parent, then
        // the nearest remaining Tab to its left, then the first one left.
        let active_pane = self.windows[self.active_window].active;
        let active_moved = moved.contains(&self.active_window);
        let stays = |index: &usize| self.windows[*index].project == owner && !moved.contains(index);
        let focus = self
            .tab_parent(source)
            .filter(|parent| stays(parent))
            .or_else(|| (0..source).rev().find(|index| stays(index)))
            .or_else(|| (0..self.windows.len()).find(|index| stays(index)))
            .map(|index| self.windows[index].active);
        let landing = self.windows[source].active;
        self.append_event(crate::eventlog::LogEvent::TabProjectChanged {
            pane,
            from: owner.0,
            to: project.0,
            panes: panes.clone(),
            focus,
        });
        // A cross-Project stack link is invalid; links inside the set survive.
        self.windows[source].stack_parent = None;
        let mut kept = Vec::with_capacity(self.windows.len());
        let mut leaving = Vec::with_capacity(moved.len());
        for (index, mut tab) in std::mem::take(&mut self.windows).into_iter().enumerate() {
            if moved.contains(&index) {
                tab.project = project;
                leaving.push(tab);
            } else {
                kept.push(tab);
            }
        }
        kept.extend(leaving);
        self.windows = kept;
        self.attention_dirty |= !self.attention.tabs.is_empty();
        // A retry follows the Tab's current owner without searching every
        // layout or retaining a stale Project root across a directory edit.
        for id in &panes {
            if let Some(recovery) = self.panes.get_mut(id).and_then(|p| p.recovery.as_mut()) {
                recovery.project = Some(project);
            }
        }
        // The source forgets a focus that left; the destination opens on the
        // Tab it just received.
        for item in &mut self.projects {
            if item.id == owner && item.active_pane.is_some_and(|pane| panes.contains(&pane)) {
                item.active_pane = focus;
            } else if item.id == project {
                item.active_pane = Some(landing);
            }
        }
        // Positional state that named a moved Tab is no longer valid.
        self.context_menu = None;
        self.tab_drag = None;
        self.last_active_pane = None;
        self.overview = None;
        self.invalidate_tab_menus(&panes);
        self.active_window = self.tab_window(active_pane).unwrap_or(0);
        if active_moved {
            if let Some(index) = focus.and_then(|pane| self.tab_window(pane)) {
                self.active_window = index;
                self.active_project = owner;
                self.promote_window_now(reg, index);
            }
        }
        self.tab_scroll_follow_active = true;
        self.stack_scroll = self.stack_tab_layout(true).scroll;
        self.relayout();
        self.full_repaint_all(reg);
        self.broadcast_dev_servers(reg);
        self.persist();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::reaper::common;
    use super::*;

    #[test]
    fn moved_placeholder_rejects_the_previous_projects_native_resume() {
        common::isolate_state();
        let name = common::unique_workspace_name();
        let root = common::socket_root().join(&name);
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join(format!("{name}.sock"));
        let (mut server, mut poll) =
            Server::bind_internal(&socket, "/bin/sh", &[], 80, 24, false).unwrap();
        server.event_writes_enabled = true;
        let mut snapshot = server
            .snapshot()
            .map_content(uniterm_core::GridCapture::into_stored_lines);
        let saved = &mut snapshot.windows[0].panes[0];
        let pane = saved.id;
        saved.agent_launch = Some(crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: Some("pending".into()),
            resume_command: vec!["codex".into(), "resume".into(), "pending".into()],
        });
        server.restore(poll.registry(), snapshot).unwrap();
        let request = server.native_restore_requests[&pane];
        let offer = TabMoveOffer {
            pane,
            project: server.windows[0].project,
            tabs: server.offered_tabs(&[0]),
        };
        server
            .create_project_with_focus(
                poll.registry(),
                "destination",
                &root.to_string_lossy(),
                true,
            )
            .unwrap();
        let destination = server.projects.last().unwrap().id;
        server
            .move_tab_to_project(poll.registry(), offer, destination)
            .unwrap();
        server.finish_native_resume(poll.registry(), request, Err("stale probe".into()));
        let recovered = server.panes[&pane].recovery.as_ref().unwrap();
        assert_eq!(recovered.project, Some(destination));
        assert!(
            recovered.diagnostic.contains("owning Project changed"),
            "{}",
            recovered.diagnostic
        );
        server.retire_all_ptys(&mut poll);
    }
}
