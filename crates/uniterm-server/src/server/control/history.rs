//! History commands on the owning Workspace loop.

use super::*;

impl Server {
    pub(super) fn control_timeline_query(
        &mut self,
        call: &Call<'_>,
        date: String,
        filter: String,
        before: Option<u64>,
    ) -> Option<ControlResponse> {
        if date.len() > 32 || filter.len() > 256 {
            return Some(ControlResponse::error(
                call.id,
                "invalid_date",
                "date must be today or YYYY-MM-DD",
            ));
        }
        self.agents.send(uniterm_proto::CoreToAgent::TimelineQuery {
            name: self.name.clone(),
            date,
            filter,
            before,
            through: self.log.current_sequence(),
            requester: uniterm_proto::TimelineRequester::Control {
                connection: call.connection,
                id: call.id,
            },
        });
        None
    }

    pub(super) fn control_timeline_resume(
        &mut self,
        call: &Call<'_>,
        sequence: u64,
    ) -> Option<ControlResponse> {
        if sequence == 0 || sequence > self.log.current_sequence() {
            return Some(ControlResponse::error(
                call.id,
                "invalid_event",
                "Choose an existing history event",
            ));
        }
        self.native_history_controls
            .insert((call.connection, call.id));
        self.agents
            .send(uniterm_proto::CoreToAgent::TimelineResume {
                name: self.name.clone(),
                sequence,
                requester: uniterm_proto::TimelineRequester::Control {
                    connection: call.connection,
                    id: call.id,
                },
            });
        None
    }

    pub(super) fn control_overwatch_context(&mut self, call: &Call<'_>) -> ControlResponse {
        ControlResponse::ok(call.id, self.overwatch_context_page(0, 64))
    }

    pub(super) fn control_overwatch_context_page(
        &mut self,
        call: &Call<'_>,
        offset: usize,
        limit: u16,
        expected_sequence: Option<u64>,
    ) -> ControlResponse {
        if offset > 0 && expected_sequence.is_none() {
            ControlResponse::error(
                call.id,
                "context_cursor_required",
                "Continue pages with the sequence returned by the first page",
            )
        } else if expected_sequence.is_some_and(|sequence| sequence != self.log.current_sequence())
        {
            ControlResponse::error(
                call.id,
                "stale_context",
                "Workspace changed while paging; restart from offset zero",
            )
        } else {
            ControlResponse::ok(call.id, self.overwatch_context_page(offset, limit))
        }
    }

    pub(super) fn control_overwatch(
        &mut self,
        call: &Call<'_>,
        operation: uniterm_core::overwatch::Operation,
    ) -> ControlResponse {
        match self.overwatch_operation(call.reg, operation) {
            Ok(()) => ControlResponse::ok(
                call.id,
                ControlResult::Overwatch {
                    state: self.overwatch.clone(),
                },
            ),
            Err(error) => ControlResponse::error(call.id, "overwatch_unavailable", error),
        }
    }

    pub(super) fn control_timeline_manager(
        &mut self,
        call: &Call<'_>,
        agent: String,
        project: ProjectId,
        manage: bool,
        background: bool,
    ) -> ControlResponse {
        let pane = self.launch_today_manager(call.reg, &agent, project, manage, background);
        mutation(
            call.id,
            "manager",
            pane.map(|p| p.0),
            pane.is_some(),
            pane.is_some(),
        )
    }

    pub(super) fn control_timeline_prompt(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        text: String,
    ) -> ControlResponse {
        if !self.state_protected || !self.event_writes_enabled || self.storage_error().is_some() {
            ControlResponse::error(
                call.id,
                "protected_storage_required",
                "Prompt retention requires unlocked protected storage and a healthy event log",
            )
        } else if text.is_empty()
            || text.len() > 4096
            || text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            ControlResponse::error(
                call.id,
                "invalid_prompt",
                "Prompt must contain 1..4096 bytes of text",
            )
        } else if self.panes.get(&pane).is_none_or(|p| p.agent.is_none()) {
            ControlResponse::error(call.id, "not_found", "Choose a live agent Pane")
        } else {
            let context = self.timeline_context(pane);
            let accepted = self
                .deliver_terminal_input(pane, true, |target| {
                    let bytes =
                        crate::server::io::paste_input(&text, target.term.bracketed_paste(), true);
                    Self::queue_pane_input(call.reg, target, &bytes)
                })
                .unwrap_or(false);
            if accepted {
                self.append_event(crate::eventlog::LogEvent::TimelinePrompt { context, text });
            }
            mutation(
                call.id,
                "timeline_prompt",
                accepted.then(|| self.log.current_sequence()),
                true,
                accepted,
            )
        }
    }

    pub(super) fn control_timeline_open(&mut self, call: &Call<'_>) -> ControlResponse {
        self.open_today(call.reg);
        mutation(call.id, "timeline", None, true, true)
    }

    pub(super) fn control_timeline_focus(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        invocation: u64,
    ) -> ControlResponse {
        let found = self.timeline_invocations.get(&pane) == Some(&invocation);
        let accepted = found && self.focus_pane_target(call.reg, pane);
        mutation(call.id, "pane", Some(pane.0), found, accepted)
    }

    pub(super) fn control_timeline_note(
        &mut self,
        call: &Call<'_>,
        project: ProjectId,
        pane: Option<PaneId>,
        text: String,
    ) -> ControlResponse {
        if !self.event_writes_enabled || self.storage_error().is_some() {
            ControlResponse::error(
                call.id,
                "durability_unavailable",
                "Cannot save a note while the event log is unavailable",
            )
        } else if text.trim().is_empty()
            || text.len() > 4096
            || text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            ControlResponse::error(
                call.id,
                "invalid_note",
                "note must contain 1..4096 bytes of text",
            )
        } else if let Some(owner) = self.projects.iter().find(|p| p.id == project) {
            if pane.is_some() {
                ControlResponse::error(call.id, "invalid_note", "Project notes do not accept a mutable Pane target; use the Today inspector for session notes")
            } else {
                let context = uniterm_core::timeline::TimelineContext {
                    project: Some(project),
                    project_name: owner.name.clone(),
                    root: owner.root.clone(),
                    ..Default::default()
                };
                self.append_event(crate::eventlog::LogEvent::TimelineNote { context, text });
                mutation(
                    call.id,
                    "timeline_note",
                    Some(self.log.current_sequence()),
                    true,
                    true,
                )
            }
        } else {
            ControlResponse::error(call.id, "not_found", "Project not found in this Workspace")
        }
    }
}
