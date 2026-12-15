//! Neutral control API dispatch on the mio-owned semantic command path.

use super::*;
mod agents;
mod history;
mod orchestration;
mod panes;
mod projects;
mod tasks;
mod workspace;

use uniterm_core::inbox::{Author, Operation, PostDraft};
use uniterm_proto::{ControlResponse, InboxIdentity};

use uniterm_proto::{ControlCommand, ControlResult};

/// Request identifiers stay together when the runtime will answer later.
struct Call<'a> {
    reg: &'a Registry,
    connection: u64,
    id: u64,
}

fn mutation(
    id: u64,
    resource: &str,
    target: Option<u64>,
    found: bool,
    accepted: bool,
) -> ControlResponse {
    ControlResponse::ok(
        id,
        ControlResult::Mutation {
            resource: resource.into(),
            id: target,
            found,
            accepted,
        },
    )
}

impl Server {
    /// Socket-delivered hooks share OSC's parser and lifecycle path. A report
    /// acquired before a Pane changed owners cannot affect its replacement.
    fn report_agent_hook(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        foreground_pid: i32,
        invocation: Option<u64>,
        json: &str,
    ) -> bool {
        if foreground_pid <= 0 || json.len() > 64 * 1024 {
            return false;
        }
        if invocation.is_some() && self.timeline_invocations.get(&pane).copied() != invocation {
            return false;
        }
        let Some(target) = self.panes.get_mut(&pane) else {
            return false;
        };
        if target.pty.foreground_process_group() != Some(foreground_pid) {
            return false;
        }
        let Some(event) = crate::terminal::parse_osc777(json.as_bytes()) else {
            return false;
        };
        if event
            .agent
            .as_ref()
            .is_none_or(|id| id.is_empty() || id.len() > 64)
        {
            return false;
        }
        let token = target.token;
        target.term.queue_agent_event(event);
        self.on_pty(reg, token, false, false);
        true
    }

    fn inbox_invocation_scope(
        &self,
        project: Option<ProjectId>,
        identity: &InboxIdentity,
        operation: &Operation,
    ) -> Option<(ProjectId, Author)> {
        let pane = self.panes.get(&identity.pane)?;
        let agent = pane.agent.as_ref()?;
        if self.timeline_invocations.get(&identity.pane) != Some(&identity.invocation) {
            return None;
        }
        // A detached tool can carry the live invocation grant already verified by the runtime.
        let live = if identity.capability.is_some() && !matches!(operation, Operation::Credential) {
            agent.status != uniterm_core::AgentStatus::Exited
        } else {
            agent.foreground_pid == Some(identity.foreground_pid)
                && pane.pty.foreground_process_group() == Some(identity.foreground_pid)
        };
        if !live {
            return None;
        }
        let owned = self
            .windows
            .iter()
            .find(|w| w.layout.contains_pane(identity.pane))?
            .project;
        if project.is_some_and(|p| p != owned)
            || (identity.capability.is_some() && identity.capability_project != Some(owned))
        {
            return None;
        }
        Some((
            owned,
            Author::Agent {
                pane: identity.pane,
                invocation: identity.invocation,
            },
        ))
    }

    fn route_inbox(
        &self,
        connection: u64,
        request_id: u64,
        scope: Option<(ProjectId, Author)>,
        peer_proof: Option<String>,
        epoch: Option<u64>,
        operation: Operation,
    ) {
        let response = if let Some((project, author)) =
            scope.filter(|(project, _)| self.projects.iter().any(|p| p.id == *project))
        {
            let task_valid = match &operation {
                Operation::Post { task: Some(id), .. }
                | Operation::Cite(PostDraft { task: Some(id), .. }) => self
                    .tasks
                    .get(*id)
                    .is_some_and(|task| task.context.project.is_none_or(|p| p == project)),
                _ => true,
            };
            let recipient_valid = match &operation {
                Operation::Post {
                    to: Some(Author::Agent { pane, invocation }),
                    ..
                }
                | Operation::Cite(PostDraft {
                    to: Some(Author::Agent { pane, invocation }),
                    ..
                })
                | Operation::Revoke {
                    author: Author::Agent { pane, invocation },
                } => {
                    self.timeline_invocations.get(pane) == Some(invocation)
                        && self
                            .windows
                            .iter()
                            .any(|w| w.project == project && w.layout.contains_pane(*pane))
                }
                _ => true,
            };
            if task_valid && recipient_valid {
                self.agents.send(uniterm_proto::CoreToAgent::Inbox {
                    connection,
                    request_id,
                    project,
                    author,
                    peer_proof,
                    epoch,
                    operation,
                });
                return;
            }
            ControlResponse::error(
                request_id,
                "not_found",
                "Task or recipient is not a live member of this Project",
            )
        } else {
            ControlResponse::error(
                request_id,
                "scope",
                "Inbox requires an authorized invocation in its owning Project",
            )
        };
        self.agents
            .send(uniterm_proto::CoreToAgent::ControlResponse {
                connection,
                response,
            });
    }

    pub(super) fn on_control_request(
        &mut self,
        reg: &Registry,
        connection: u64,
        request: uniterm_proto::ControlRequest,
    ) {
        let response = if request.version != uniterm_proto::CONTROL_API_VERSION {
            ControlResponse::error(
                request.id,
                "unsupported_version",
                "unsupported control API version",
            )
        } else if request.workspace != self.name {
            ControlResponse::error(
                request.id,
                "workspace_mismatch",
                "request does not own this Workspace",
            )
        } else {
            if self.defer_control_operation(reg, connection, &request) {
                return;
            }
            let call = Call {
                reg,
                connection,
                id: request.id,
            };
            let Some(response) = self.dispatch_control(&call, request.command) else {
                return;
            };
            response
        };
        self.agents
            .send(uniterm_proto::CoreToAgent::ControlResponse {
                connection,
                response,
            });
    }
    fn defer_control_operation(
        &mut self,
        reg: &Registry,
        connection: u64,
        request: &uniterm_proto::ControlRequest,
    ) -> bool {
        if self.defer_control_launch(reg, connection, request) {
            return true;
        }
        if let ControlCommand::OverwatchPrune {
            expected_sequence,
            expected_date,
            projects,
            confirmed,
        } = &request.command
        {
            self.request_overwatch_prune(
                connection,
                request.id,
                *expected_sequence,
                expected_date.clone(),
                projects.clone(),
                *confirmed,
            );
            return true;
        }
        if let ControlCommand::ProjectDirectory { project, root } = &request.command {
            self.start_project_directory(
                reg,
                project_directory::DirectoryRequester::Control {
                    connection,
                    id: request.id,
                },
                *project,
                root.clone(),
            );
            return true;
        }
        let operation = match &request.command {
            ControlCommand::WorktreeList => Some(uniterm_proto::WorktreeOperation::List),
            ControlCommand::WorktreeAdd {
                name,
                repository,
                path,
                base,
            } => Some(uniterm_proto::WorktreeOperation::Add {
                name: name.clone(),
                repository: repository.clone(),
                path: path.clone(),
                base: base.clone(),
            }),
            ControlCommand::WorktreeOpen { project } => {
                Some(uniterm_proto::WorktreeOperation::Open { project: *project })
            }
            ControlCommand::WorktreeRemove { project, force } => {
                Some(uniterm_proto::WorktreeOperation::Remove {
                    project: *project,
                    force: *force,
                })
            }
            ControlCommand::WorktreeCleanup { project } => {
                Some(uniterm_proto::WorktreeOperation::Cleanup { project: *project })
            }
            _ => None,
        };
        if let Some(operation) = operation {
            self.start_worktree_operation(
                reg,
                WorktreeRequester::Control {
                    connection,
                    id: request.id,
                },
                operation,
            );
            return true;
        }
        if let ControlCommand::RunFork { fork } = &request.command {
            self.start_run_fork(
                reg,
                WorktreeRequester::RunForkControl {
                    connection,
                    id: request.id,
                    parent: fork.parent,
                },
                fork.clone(),
            );
            return true;
        }

        false
    }

    /// Every accepted command either returns a reply here or transfers
    /// responsibility to the runtime or a pending paste.
    fn dispatch_control(
        &mut self,
        call: &Call<'_>,
        command: ControlCommand,
    ) -> Option<ControlResponse> {
        use ControlCommand as C;
        Some(match command {
            C::Inbox {
                project,
                identity,
                epoch,
                operation,
            } => {
                let scope = match identity {
                    Some(identity) => self.inbox_invocation_scope(project, &identity, &operation),
                    None => Some((project.unwrap_or(self.active_project), Author::Human)),
                };
                self.route_inbox(call.connection, call.id, scope, None, epoch, operation);
                return None;
            }
            C::InboxPeer {
                project,
                author,
                proof,
                epoch,
                operation,
            } => {
                // The runtime admits only registered peers on the owner socket.
                self.route_inbox(
                    call.connection,
                    call.id,
                    Some((project, author)),
                    Some(proof),
                    epoch,
                    operation,
                );
                return None;
            }
            C::AgentHookContext { pane } => self.control_agent_hook_context(call, pane),
            C::TabStack { pane, parent } => self.control_tab_stack(call, pane, parent),
            C::PaneMove { pane, project, tab } => self.control_pane_move(call, pane, project, tab),
            C::PaneLayout { pane, mode } => self.control_pane_layout(call, pane, mode),
            C::AgentHookReport {
                pane,
                foreground_pid,
                invocation,
                json,
                ..
            } => self.control_agent_hook_report(call, pane, foreground_pid, invocation, json),
            C::TimelineQuery {
                date,
                filter,
                before,
            } => return self.control_timeline_query(call, date, filter, before),
            C::TimelineResume { sequence } => return self.control_timeline_resume(call, sequence),
            C::OverwatchPrune { .. } => unreachable!("deferred above"),
            C::OverwatchContext => self.control_overwatch_context(call),
            C::OverwatchContextPage {
                offset,
                limit,
                expected_sequence,
            } => self.control_overwatch_context_page(call, offset, limit, expected_sequence),
            C::Overwatch { operation } => self.control_overwatch(call, operation),
            C::TimelineManager {
                agent,
                project,
                manage,
                background,
            } => self.control_timeline_manager(call, agent, project, manage, background),
            C::TimelinePrompt { pane, text } => self.control_timeline_prompt(call, pane, text),
            C::Switcher => self.control_switcher(call),
            C::FileSort { sort } => self.control_file_sort(call, sort),
            C::RunGraphOpen => self.control_run_graph_open(call),
            C::ServersOpen => self.control_servers_open(call),
            C::TimelineOpen => self.control_timeline_open(call),
            C::TimelineFocus { pane, invocation } => {
                self.control_timeline_focus(call, pane, invocation)
            }
            C::TimelineNote {
                project,
                pane,
                text,
            } => self.control_timeline_note(call, project, pane, text),
            C::Doctor { repair } => self.control_doctor(call, repair),
            C::Capabilities => self.control_capabilities(call),
            C::WorkspaceSnapshot => self.control_workspace_snapshot(call),
            C::ProjectCreate {
                name,
                root,
                background,
            } => self.control_project_create(call, name, root, background),
            C::ProjectRename { project, name } => self.control_project_rename(call, project, name),
            C::ProjectMove { project, direction } => {
                self.control_project_move(call, project, direction)
            }
            C::ProjectSwitch { project } => self.control_project_switch(call, project),
            C::ProjectRemove { project, confirmed }
                if !self.guard_semantic(
                    uniterm_core::GuardedCommand::ProjectRemove,
                    confirmed,
                    Some(project),
                ) =>
            {
                ControlResponse::error(
                    call.id,
                    "confirmation_required",
                    "project_remove closes every Pane the Project owns; pass \"confirmed\": true",
                )
            }
            C::ProjectRemove { project, .. } => self.control_project_remove(call, project),
            C::TabCreate {
                project,
                background,
            } => self.control_tab_create(call, project, background),
            C::TabRename { project, tab, name } => {
                self.control_tab_rename(call, project, tab, name)
            }
            C::TabMove {
                project,
                tab,
                direction,
            } => self.control_tab_move(call, project, tab, direction),
            C::TabPaste {
                project,
                tab,
                text,
                submit,
            } => return self.control_tab_paste(call, project, tab, text, submit),
            C::TabClose { project, tab } => self.control_tab_close(call, project, tab),
            C::PaneSplit {
                pane,
                axis,
                background,
            } => self.control_pane_split(call, pane, axis, background),
            C::DoctorClose {
                confirmed: false, ..
            } => ControlResponse::error(
                call.id,
                "confirmation_required",
                "Confirm the selected recovery Pane",
            ),

            // A list reply can already be stale. Check at the mutation
            // boundary, using only regular Tabs (Overwatch has no Tab).
            C::DoctorClose { pane, .. }
                if self.windows.len() == 1
                    && self.windows[0].layout == uniterm_core::LayoutNode::Leaf(pane) =>
            {
                ControlResponse::error(
                    call.id,
                    "final_pane",
                    "Closing this Pane would stop the Workspace",
                )
            }
            C::DoctorClose { pane, .. } | C::PaneClose { pane } => {
                self.control_pane_close(call, pane)
            }
            C::HierarchyFocus { project, tab, pane } => {
                self.control_hierarchy_focus(call, project, tab, pane)
            }
            C::PaneList => self.control_pane_list(call),
            C::AgentList => self.control_agent_list(call),
            C::AgentLaunch {
                agent,
                target,
                pane,
                background,
            } => self.control_agent_launch(call, agent, target, pane, background),
            C::AgentFocus { pane } => self.control_agent_focus(call, pane),
            C::AgentStop { pane } => self.control_agent_stop(call, pane),
            C::AgentStopAll { scope, confirmed }
                if !self.guard_semantic(
                    uniterm_core::GuardedCommand::AgentsStopAll,
                    confirmed,
                    match scope {
                        uniterm_proto::StopScope::Project(project) => Some(project),
                        _ => None,
                    },
                ) =>
            {
                ControlResponse::error(
                    call.id,
                    "confirmation_required",
                    "agent_stop_all closes every agent Pane in scope; pass \"confirmed\": true",
                )
            }
            C::AgentStopAll { scope, .. } => self.control_agent_stop_all(call, scope),
            C::TaskList => self.control_task_list(call),
            C::TaskPage { query } => self.control_task_page(call, query),
            C::TaskDetail {
                id,
                offset,
                revision,
            } => self.control_task_detail(call, id, offset, revision),
            C::TaskStart { launch } => self.control_task_start(call, *launch),
            C::TaskNotes { id, notes } => self.control_task_notes(call, id, notes),
            C::TaskCreate { title } => self.control_task_create(call, title),
            C::TaskSetStatus { id, status } => self.control_task_set_status(call, id, status),
            C::TaskRetitle { id, title } => self.control_task_retitle(call, id, title),
            C::TaskDelete { id } => self.control_task_delete(call, id),
            C::AutoApprove { enabled, .. } => self.control_auto_approve(call, enabled),
            C::WaitingList => self.control_waiting_list(call),
            C::WaitingAct { id, action, text } => self.control_waiting_act(call, id, action, text),

            // Arming hands an approval capability to the supervisor, so
            // it carries the human's confirmation on the wire (docs/19);
            // an unconfirmed request changes nothing.
            C::DelegationArm { pane, confirmed } => {
                self.control_delegation_arm(call, pane, confirmed)
            }
            C::DelegationDisarm { pane } => self.control_delegation_disarm(call, pane),
            C::DelegationStatus { pane } => self.control_delegation_status(call, pane),
            C::DelegationExplain { pane } => self.control_delegation_explain(call, pane),
            C::PaneRead { pane, lines } => self.control_pane_read(call, pane, lines),
            C::PanePaste { pane, text, submit } => {
                return self.control_pane_paste(call, pane, text, submit)
            }
            C::PaneSend { pane, text } => self.control_pane_send(call, pane, text),
            C::Subscribe { after_sequence } => self.control_subscribe(call, after_sequence),
            C::InstructionList => self.control_instruction_list(call),
            C::InstructionAdd { pane, text } => self.control_instruction_add(call, pane, text),
            C::InstructionReplace { id, text } => self.control_instruction_replace(call, id, text),
            C::InstructionCancel { id } => self.control_instruction_cancel(call, id),
            C::InstructionSendNow { id } => self.control_instruction_send_now(call, id),
            C::RunList {
                project,
                active_only,
            } => self.control_run_list(call, project, active_only),
            C::ArtifactList {
                project,
                run,
                include_superseded,
            } => self.control_artifact_list(call, project, run, include_superseded),
            C::OrchestrationStart { launch } => self.control_orchestration_start(call, launch),
            C::OrchestrationSubmit {
                kind,
                token,
                status,
                verdict,
                summary,
                artifacts,
            } => self.control_orchestration_submit(
                call,
                orchestration::Submission {
                    kind,
                    token,
                    status,
                    verdict,
                    summary,
                    artifacts,
                },
            ),
            C::ProjectDirectory { .. }
            | C::WorktreeList
            | C::WorktreeAdd { .. }
            | C::WorktreeOpen { .. }
            | C::WorktreeRemove { .. }
            | C::WorktreeCleanup { .. }
            | C::RunFork { .. } => {
                unreachable!("worktree requests return through the runtime")
            }
        })
    }
}
