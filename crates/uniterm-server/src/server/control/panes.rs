//! Panes commands on the owning Workspace loop.

use super::*;

impl Server {
    pub(super) fn control_pane_move(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        project: ProjectId,
        tab: Option<u32>,
    ) -> ControlResponse {
        let found = self.panes.contains_key(&pane);
        let accepted = self
            .windows
            .iter()
            .any(|tab| tab.project == project && tab.layout.contains_pane(pane))
            && match tab {
                Some(tab) => self
                    .tab_target(project, tab)
                    .is_some_and(|target| self.move_pane_to_window(call.reg, pane, target)),
                None => self.move_pane_to_new_window(call.reg, pane),
            };
        mutation(call.id, "pane", Some(pane.0), found, accepted)
    }

    pub(super) fn control_pane_layout(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        mode: uniterm_core::layout::PaneLayout,
    ) -> ControlResponse {
        let found = self.set_pane_layout(call.reg, pane, mode);
        mutation(call.id, "pane_layout", Some(pane.0), found, found)
    }

    pub(super) fn control_pane_split(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        axis: uniterm_proto::SplitAxis,
        background: bool,
    ) -> ControlResponse {
        let found = self.panes.contains_key(&pane);
        match self.try_split_pane(call.reg, pane, axis, background) {
            Err(reason) if found => ControlResponse::error(call.id, "spawn_failed", reason),
            created => mutation(
                call.id,
                "pane",
                created.as_ref().ok().map(|pane| pane.0),
                found,
                created.is_ok(),
            ),
        }
    }

    pub(super) fn control_pane_close(&mut self, call: &Call<'_>, pane: PaneId) -> ControlResponse {
        let found = self.panes.contains_key(&pane);
        if found {
            self.release_storage_capacity();
            self.close_pane(call.reg, pane);
            self.begin_storage_repair();
        }
        mutation(call.id, "pane", Some(pane.0), found, found)
    }

    pub(super) fn control_pane_list(&mut self, call: &Call<'_>) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Panes {
                workspace: self.name.clone(),
                panes: self.pane_snapshot(),
            },
        )
    }

    pub(super) fn control_pane_read(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        lines: u32,
    ) -> ControlResponse {
        let (found, text, truncated) = self
            .bounded_pane_output(pane, lines)
            .map_or((false, String::new(), false), |(text, truncated)| {
                (true, text, truncated)
            });
        ControlResponse::ok(
            call.id,
            ControlResult::PaneOutput {
                pane,
                found,
                text,
                truncated,
            },
        )
    }

    pub(super) fn control_pane_paste(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        text: String,
        submit: bool,
    ) -> Option<ControlResponse> {
        Some({
            let (found, accepted) = match self.send_pane_paste(call.reg, pane, &text, submit) {
                Some(accepted) => (true, accepted),
                None => (false, false),
            };
            if let Some(pending) = self
                .panes
                .get_mut(&pane)
                .and_then(|p| p.pending_paste.as_mut())
                .filter(|_| accepted)
            {
                pending.reply = Some((call.connection, call.id, false));
                return None;
            }
            ControlResponse::ok(
                call.id,
                ControlResult::PaneSent {
                    pane,
                    found,
                    accepted,
                },
            )
        })
    }

    pub(super) fn control_pane_send(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        text: String,
    ) -> ControlResponse {
        let (found, accepted) = match self.send_pane_input(call.reg, pane, text.as_bytes()) {
            Some(accepted) => (true, accepted),
            None => (false, false),
        };
        ControlResponse::ok(
            call.id,
            ControlResult::PaneSent {
                pane,
                found,
                accepted,
            },
        )
    }
}
