//! Workspace commands on the owning Workspace loop.

use super::*;

impl Server {
    pub(super) fn control_switcher(&mut self, call: &Call<'_>) -> ControlResponse {
        self.handle_command(call.reg, Command::Switcher);
        mutation(
            call.id,
            "switcher",
            None,
            true,
            self.config.switcher_enabled,
        )
    }

    pub(super) fn control_file_sort(
        &mut self,
        call: &Call<'_>,
        sort: uniterm_proto::FileSort,
    ) -> ControlResponse {
        self.handle_command(call.reg, Command::FileSort(sort));
        mutation(call.id, "file_sort", None, true, true)
    }

    pub(super) fn control_servers_open(&mut self, call: &Call<'_>) -> ControlResponse {
        self.handle_command(call.reg, Command::Servers);
        mutation(call.id, "servers", None, true, true)
    }

    pub(super) fn control_doctor(&mut self, call: &Call<'_>, repair: bool) -> ControlResponse {
        match self.doctor_resources(call.reg, repair) {
            Ok(result) => ControlResponse::ok(call.id, result),
            Err(error) => ControlResponse::error(call.id, "doctor_failed", error.to_string()),
        }
    }

    pub(super) fn control_capabilities(&mut self, call: &Call<'_>) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Capabilities {
                server_build: Some(uniterm_proto::WorkspaceBuild {
                    version: uniterm_proto::BUILD_VERSION.into(),
                    wire_protocol: uniterm_proto::WIRE_PROTOCOL_VERSION,
                    live_handoff: crate::server::handoff::capability(),
                }),
                protocol_version: uniterm_proto::CONTROL_API_VERSION,
                capabilities: vec![
                    "overwatch".into(),
                    "overwatch.context".into(),
                    "timeline.query".into(),
                    "timeline.note".into(),
                    "timeline.focus".into(),
                    "workspace.snapshot".into(),
                    "update.tracked_listeners".into(),
                    "workspace.doctor".into(),
                    "workspace.doctor_close".into(),
                    "pane.list".into(),
                    "pane.read".into(),
                    "pane.send".into(),
                    "pane.paste".into(),
                    "pane.attach.binary.v6".into(),
                    "instruction.list".into(),
                    "instruction.add".into(),
                    "instruction.replace".into(),
                    "instruction.cancel".into(),
                    "instruction.send_now".into(),
                    "worktree.list".into(),
                    "worktree.add".into(),
                    "worktree.open".into(),
                    "worktree.remove".into(),
                    "worktree.cleanup".into(),
                    "run.list".into(),
                    "run.graph.open".into(),
                    "artifact.list".into(),
                    "orchestration.start".into(),
                    "run.fork".into(),
                    "project.create".into(),
                    "project.rename".into(),
                    "project.directory".into(),
                    "project.move".into(),
                    "project.switch".into(),
                    "project.remove".into(),
                    "automation.background".into(),
                    "pane.split".into(),
                    "pane.move".into(),
                    "pane.layout".into(),
                    "tab.stack".into(),
                    "agent.launch.stack".into(),
                    "pane.close".into(),
                    "tab.close".into(),
                    "tab.paste".into(),
                    "tab.create".into(),
                    "tab.rename".into(),
                    "tab.move".into(),
                    "hierarchy.focus".into(),
                    "agent.list".into(),
                    "agent.hook.context".into(),
                    "agent.hook.report".into(),
                    "agent.launch".into(),
                    "agent.focus".into(),
                    "agent.stop".into(),
                    "agent.stop_all".into(),
                    "task.list".into(),
                    "task.create".into(),
                    "task.start".into(),
                    "task.notes".into(),
                    "task.set_status".into(),
                    "task.retitle".into(),
                    "task.delete".into(),
                    "waiting.list".into(),
                    "waiting.act".into(),
                    "waiting.approve".into(),
                    "agent.auto_approve".into(),
                    "inbox.retained.v1".into(),
                    "inbox.threads.v1".into(),
                    "inbox.peer.v2".into(),
                    "delegation.arm".into(),
                    "delegation.status".into(),
                    "delegation.explain".into(),
                    "orchestration.submit".into(),
                    "events.subscribe".into(),
                ],
                max_frame_bytes: uniterm_proto::CONTROL_MAX_FRAME_BYTES,
                max_connections: uniterm_proto::CONTROL_MAX_CONNECTIONS,
                max_queued_frames: uniterm_proto::CONTROL_MAX_QUEUED_FRAMES,
                max_queued_requests: uniterm_proto::CONTROL_MAX_QUEUED_REQUESTS,
            },
        )
    }

    pub(super) fn control_workspace_snapshot(&mut self, call: &Call<'_>) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Workspace {
                name: self.name.clone(),
                sequence: self.log.current_sequence(),
                active_project: self.active_project,
                projects: self.workspace_snapshot(),
            },
        )
    }

    pub(super) fn control_subscribe(
        &mut self,
        call: &Call<'_>,
        after_sequence: u64,
    ) -> ControlResponse {
        let current_sequence = self.log.current_sequence();
        if after_sequence > current_sequence {
            ControlResponse::error(
                call.id,
                "invalid_cursor",
                "after_sequence is newer than the Workspace event cursor",
            )
        } else {
            ControlResponse::ok(
                call.id,
                ControlResult::Subscribed {
                    subscription: call.connection,
                    current_sequence,
                },
            )
        }
    }
}
