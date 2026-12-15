//! Orchestration commands on the owning Workspace loop.

use super::*;

pub(super) struct Submission {
    pub(super) kind: uniterm_proto::OrchestrationKind,
    pub(super) token: u64,
    pub(super) status: uniterm_proto::SubmissionStatus,
    pub(super) verdict: Option<String>,
    pub(super) summary: String,
    pub(super) artifacts: Vec<uniterm_proto::ArtifactClaim>,
}

impl Server {
    pub(super) fn control_run_graph_open(&mut self, call: &Call<'_>) -> ControlResponse {
        if !self.config.run_graph {
            ControlResponse::error(
                call.id,
                "feature_disabled",
                "Enable Graph in Settings first",
            )
        } else {
            self.handle_command(call.reg, Command::RunGraph);
            mutation(call.id, "run_graph", None, true, true)
        }
    }

    pub(super) fn control_run_list(
        &mut self,
        call: &Call<'_>,
        project: Option<ProjectId>,
        active_only: bool,
    ) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Runs {
                workspace: self.name.clone(),
                runs: self.run_snapshot(project, active_only),
            },
        )
    }

    pub(super) fn control_artifact_list(
        &mut self,
        call: &Call<'_>,
        project: Option<ProjectId>,
        run: Option<uniterm_proto::RunId>,
        include_superseded: bool,
    ) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Artifacts {
                workspace: self.name.clone(),
                artifacts: self.artifact_snapshot(project, run, include_superseded),
            },
        )
    }

    pub(super) fn control_orchestration_start(
        &mut self,
        call: &Call<'_>,
        launch: uniterm_proto::OrchestrationLaunch,
    ) -> ControlResponse {
        let result = match launch.kind {
            uniterm_proto::OrchestrationKind::Workflow => match launch.template.as_deref() {
                Some(template) => self.launch_workflow(
                    call.reg,
                    template,
                    launch.provider.as_deref(),
                    &launch.role_providers,
                    &launch.goal,
                    launch.project.as_deref(),
                ),
                None => Err("workflow launch requires a template".into()),
            },
            uniterm_proto::OrchestrationKind::Relay => {
                if launch.template.is_some() {
                    Err("relay launch does not accept a workflow template".into())
                } else {
                    self.launch_relay(
                        call.reg,
                        launch.provider.as_deref(),
                        &launch.role_providers,
                        &launch.goal,
                        launch.project.as_deref(),
                    )
                }
            }
        };
        match result {
            Ok(run) => ControlResponse::ok(call.id, ControlResult::OrchestrationStarted { run }),
            Err(error) => ControlResponse::error(call.id, "invalid_orchestration_launch", error),
        }
    }

    pub(super) fn control_orchestration_submit(
        &mut self,
        call: &Call<'_>,
        submission: Submission,
    ) -> ControlResponse {
        let Submission {
            kind,
            token,
            status,
            verdict,
            summary,
            artifacts,
        } = submission;
        let accepted = match kind {
            uniterm_proto::OrchestrationKind::Workflow => self.workflows.iter().any(|run| {
                run.state.token == token
                    && matches!(run.state.phase, uniterm_core::orchestrate::Phase::Awaiting)
            }),
            uniterm_proto::OrchestrationKind::Relay => self.relays.iter().any(|run| {
                run.state.token == token
                    && matches!(run.state.phase, uniterm_core::orchestrate::Phase::Awaiting)
            }),
        };
        if accepted {
            match kind {
                uniterm_proto::OrchestrationKind::Workflow => self.on_workflow_submit(
                    call.reg, token, status, verdict, summary, artifacts, false,
                ),
                uniterm_proto::OrchestrationKind::Relay => {
                    self.on_relay_submit(call.reg, token, status, summary, artifacts, false)
                }
            }
        }
        ControlResponse::ok(
            call.id,
            ControlResult::OrchestrationSubmitted {
                kind,
                token,
                accepted,
            },
        )
    }
}
