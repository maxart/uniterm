//! Projects commands on the owning Workspace loop.

use super::*;

impl Server {
    pub(super) fn control_tab_stack(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        parent: Option<PaneId>,
    ) -> ControlResponse {
        let found = self.panes.contains_key(&pane);
        let accepted = self.set_tab_parent(call.reg, pane, parent);
        mutation(call.id, "tab_stack", Some(pane.0), found, accepted)
    }

    pub(super) fn control_project_create(
        &mut self,
        call: &Call<'_>,
        name: String,
        root: String,
        background: bool,
    ) -> ControlResponse {
        let accepted = self
            .create_project_with_focus(call.reg, &name, root.trim(), background)
            .is_ok();
        mutation(
            call.id,
            "project",
            accepted
                .then(|| self.projects.last().map(|item| item.id.0))
                .flatten(),
            true,
            accepted,
        )
    }

    pub(super) fn control_project_rename(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        name: String,
    ) -> ControlResponse {
        let found = self.projects.iter().any(|item| item.id == project);
        let accepted = found && !name.trim().is_empty();
        if accepted {
            self.rename_project(call.reg, project, &name);
        }
        mutation(call.id, "project", Some(project.0), found, accepted)
    }

    pub(super) fn control_project_move(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        direction: uniterm_proto::ProjectMoveDirection,
    ) -> ControlResponse {
        let before: Vec<_> = self.projects.iter().map(|item| item.id).collect();
        let found = before.contains(&project);
        self.move_project(call.reg, project, direction);
        let after: Vec<_> = self.projects.iter().map(|item| item.id).collect();
        mutation(
            call.id,
            "project",
            Some(project.0),
            found,
            found && before != after,
        )
    }

    pub(super) fn control_project_switch(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
    ) -> ControlResponse {
        let found = self.projects.iter().any(|item| item.id == project);
        self.switch_project(call.reg, project);
        mutation(
            call.id,
            "project",
            Some(project.0),
            found,
            found && self.active_project == project,
        )
    }

    pub(super) fn control_project_remove(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
    ) -> ControlResponse {
        let found = self.projects.iter().any(|item| item.id == project);
        let worktree = self
            .projects
            .iter()
            .find(|item| item.id == project)
            .and_then(Self::worktree_registration)
            .is_some();
        let allowed = found && !worktree && self.projects.len() > 1;
        if allowed {
            self.remove_project(call.reg, project);
        }
        mutation(
            call.id,
            "project",
            Some(project.0),
            found,
            allowed && !self.projects.iter().any(|item| item.id == project),
        )
    }

    pub(super) fn control_tab_create(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        background: bool,
    ) -> ControlResponse {
        let found = self.projects.iter().any(|item| item.id == project);
        let before = self.project_window_indices(project).len();
        // An unknown Project keeps its `found: false` answer; a
        // shell that could not start reports why. A Tab created
        // around a pending shell is accepted like any other.
        match self.try_create_tab(call.reg, project, background) {
            Err(reason) if found => ControlResponse::error(call.id, "spawn_failed", reason),
            created => {
                let accepted = created.is_ok();
                mutation(
                    call.id,
                    "tab",
                    accepted.then_some((before + 1) as u64),
                    found,
                    accepted,
                )
            }
        }
    }

    pub(super) fn control_tab_rename(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        tab: u32,
        name: String,
    ) -> ControlResponse {
        let target = self.tab_target(project, tab);
        let accepted = target.is_some() && !name.trim().is_empty();
        if let Some(window) = target.filter(|_| accepted) {
            let trimmed = name.trim();
            self.append_event(crate::eventlog::LogEvent::WindowRenamed {
                window: window as u64,
                name: trimmed.to_string(),
            });
            self.windows[window].name = Some(trimmed.to_string());
            self.repaint_chrome_all(call.reg);
            self.persist();
        }
        mutation(
            call.id,
            "tab",
            Some(u64::from(tab)),
            target.is_some(),
            accepted,
        )
    }

    pub(super) fn control_tab_move(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        tab: u32,
        direction: uniterm_proto::TabMoveDirection,
    ) -> ControlResponse {
        let target = self.tab_target(project, tab);
        let accepted = target.is_some_and(|window| self.move_tab(window, direction));
        if accepted {
            self.repaint_chrome_all(call.reg);
        }
        mutation(
            call.id,
            "tab",
            Some(u64::from(tab)),
            target.is_some(),
            accepted,
        )
    }

    pub(super) fn control_tab_paste(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        tab: u32,
        text: String,
        submit: bool,
    ) -> Option<ControlResponse> {
        Some({
            let pane = self
                .tab_target(project, tab)
                .map(|window| self.windows[window].active);
            let accepted = pane
                .and_then(|id| {
                    self.deliver_terminal_input(id, !text.is_empty() || submit, |target| {
                        Self::queue_pane_paste(call.reg, target, &text, submit)
                    })
                })
                .unwrap_or(false);
            if let Some(pending) = pane
                .and_then(|id| self.panes.get_mut(&id))
                .and_then(|p| p.pending_paste.as_mut())
                .filter(|_| accepted)
            {
                pending.reply = Some((call.connection, call.id, true));
                return None;
            }
            mutation(
                call.id,
                "pane",
                pane.map(|pane| pane.0),
                pane.is_some(),
                accepted,
            )
        })
    }

    pub(super) fn control_tab_close(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        tab: u32,
    ) -> ControlResponse {
        let target = self.tab_target(project, tab);
        if let Some(window) = target {
            self.close_tab(call.reg, window);
        }
        mutation(
            call.id,
            "tab",
            Some(u64::from(tab)),
            target.is_some(),
            target.is_some(),
        )
    }

    pub(super) fn control_hierarchy_focus(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        tab: u32,
        pane: Option<u32>,
    ) -> ControlResponse {
        let focused = self.focus_hierarchy_target(call.reg, project, tab, pane);
        mutation(
            call.id,
            "pane",
            focused.map(|pane| pane.0),
            focused.is_some(),
            focused.is_some(),
        )
    }
}
