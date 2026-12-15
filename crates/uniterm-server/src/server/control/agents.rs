//! Agents commands on the owning Workspace loop.

use super::*;

impl Server {
    pub(super) fn control_agent_hook_context(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
    ) -> ControlResponse {
        if let Some(target) = self.panes.get(&pane) {
            ControlResponse::ok(
                call.id,
                ControlResult::AgentHookContext {
                    pane,
                    foreground_pid: target.pty.foreground_process_group(),
                    invocation: self.timeline_invocations.get(&pane).copied(),
                },
            )
        } else {
            ControlResponse::error(call.id, "not_found", "Hook Pane is no longer live")
        }
    }

    pub(super) fn control_agent_hook_report(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        foreground_pid: i32,
        invocation: Option<u64>,
        json: String,
    ) -> ControlResponse {
        let found = self.panes.contains_key(&pane);
        let accepted = self.report_agent_hook(call.reg, pane, foreground_pid, invocation, &json);
        mutation(call.id, "agent_hook", Some(pane.0), found, accepted)
    }

    pub(super) fn control_agent_list(&mut self, call: &Call<'_>) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Fleet {
                entries: self.fleet_snapshot(),
                // The core loop assigns sequences, so this is exactly
                // the last event the snapshot reflects.
                sequence: self.log.current_sequence(),
            },
        )
    }

    pub(super) fn control_agent_launch(
        &mut self,
        call: &Call<'_>,
        agent: String,
        target: uniterm_proto::LaunchTarget,
        pane: Option<PaneId>,
        background: bool,
    ) -> ControlResponse {
        let anchor = pane.unwrap_or(self.windows[self.active_window].active);
        let pane = self.launch_agent_at(call.reg, &agent, target, anchor, background);
        mutation(
            call.id,
            "agent",
            pane.map(|pane| pane.0),
            self.resolved_agent(Some(&agent)).is_some(),
            pane.is_some(),
        )
    }

    pub(super) fn control_agent_focus(&mut self, call: &Call<'_>, pane: PaneId) -> ControlResponse {
        let found = self
            .panes
            .get(&pane)
            .is_some_and(|pane| pane.agent.is_some());
        let accepted = found && self.focus_pane_target(call.reg, pane);
        mutation(call.id, "agent", Some(pane.0), found, accepted)
    }

    pub(super) fn control_agent_stop(&mut self, call: &Call<'_>, pane: PaneId) -> ControlResponse {
        let found = self.stop_agent_pane(call.reg, pane);
        mutation(
            call.id,
            "agent",
            Some(pane.0),
            found,
            found && !self.panes.contains_key(&pane),
        )
    }

    pub(super) fn control_agent_stop_all(
        &mut self,
        call: &Call<'_>,
        scope: uniterm_proto::StopScope,
    ) -> ControlResponse {
        let before = self.fleet_snapshot().len();
        self.stop_all_agents(call.reg, scope);
        let after = self.fleet_snapshot().len();
        mutation(call.id, "agent", None, before > 0, after < before)
    }

    pub(super) fn control_auto_approve(
        &mut self,
        call: &Call<'_>,
        enabled: Option<bool>,
    ) -> ControlResponse {
        self.set_auto_approve(call.reg, enabled);
        ControlResponse::ok(
            call.id,
            ControlResult::AutoApproval {
                enabled: self.auto_approval.enabled(),
                persist: self.config.persist_auto_approve,
                error: None,
            },
        )
    }

    pub(super) fn control_waiting_list(&mut self, call: &Call<'_>) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Waiting {
                items: self.waiting_snapshot(),
            },
        )
    }

    pub(super) fn control_waiting_act(
        &mut self,
        call: &Call<'_>,
        id: u64,
        action: uniterm_proto::WaitingAction,
        text: String,
    ) -> ControlResponse {
        let (found, accepted) = self.waiting_action(call.reg, id, action, &text);
        mutation(call.id, "waiting", Some(id), found, accepted)
    }

    pub(super) fn control_delegation_arm(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        confirmed: bool,
    ) -> ControlResponse {
        if !confirmed {
            ControlResponse::error(
                call.id,
                "confirmation_required",
                "Arming delegated answering needs confirmed: true",
            )
        } else {
            match self.arm_delegation(call.reg, pane) {
                Ok(()) => ControlResponse::ok(
                    call.id,
                    ControlResult::Delegation {
                        entries: self.delegation_entries(Some(pane)),
                    },
                ),
                Err((code, message)) => ControlResponse::error(call.id, code, message),
            }
        }
    }

    pub(super) fn control_delegation_disarm(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
    ) -> ControlResponse {
        let found = self.disarm_delegation(pane, "disarmed");
        mutation(call.id, "delegation", Some(pane.0), found, found)
    }

    pub(super) fn control_delegation_status(
        &mut self,
        call: &Call<'_>,
        pane: Option<PaneId>,
    ) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Delegation {
                entries: self.delegation_entries(pane),
            },
        )
    }

    pub(super) fn control_delegation_explain(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
    ) -> ControlResponse {
        let (found, verdict) = self.explain_delegation(pane);
        ControlResponse::ok(
            call.id,
            ControlResult::DelegationExplanation {
                pane,
                found,
                verdict,
            },
        )
    }
}
