//! Neutral control API dispatch on the mio-owned semantic command path.

use super::*;
use uniterm_core::inbox::{Author, Operation, PostDraft};
use uniterm_proto::{ControlResponse, InboxIdentity};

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
        use uniterm_proto::{ControlCommand, ControlResponse, ControlResult};

        if request.version == uniterm_proto::CONTROL_API_VERSION && request.workspace == self.name {
            if self.defer_control_launch(reg, connection, &request) {
                return;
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
                return;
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
                return;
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
                return;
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
                return;
            }
        }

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
            match request.command {
                ControlCommand::Inbox { project, identity, epoch, operation } => {
                    let scope = match identity {
                        Some(identity) => self.inbox_invocation_scope(project, &identity, &operation),
                        None => Some((project.unwrap_or(self.active_project), Author::Human)),
                    };
                    self.route_inbox(connection, request.id, scope, None, epoch, operation);
                    return;
                }
                ControlCommand::InboxPeer { project, author, proof, epoch, operation } => {
                    // The runtime admits only registered peers on the owner socket.
                    self.route_inbox(connection, request.id, Some((project, author)), Some(proof), epoch, operation);
                    return;
                }
                ControlCommand::AgentHookContext { pane } => {
                    if let Some(target) = self.panes.get(&pane) {
                        ControlResponse::ok(request.id, ControlResult::AgentHookContext {
                            pane,
                            foreground_pid: target.pty.foreground_process_group(),
                            invocation: self.timeline_invocations.get(&pane).copied(),
                        })
                    } else {
                        ControlResponse::error(request.id, "not_found", "Hook Pane is no longer live")
                    }
                }
                ControlCommand::TabStack { pane, parent } => {
                    let found = self.panes.contains_key(&pane);
                    let accepted = self.set_tab_parent(reg, pane, parent);
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "tab_stack".into(), id: Some(pane.0), found, accepted })
                }
                ControlCommand::PaneMove { pane, project, tab } => {
                    let found = self.panes.contains_key(&pane);
                    let accepted = self.windows.iter().any(|tab| tab.project == project && tab.layout.contains_pane(pane)) && match tab {
                        Some(tab) => self.tab_target(project, tab)
                            .is_some_and(|target| self.move_pane_to_window(reg, pane, target)),
                        None => self.move_pane_to_new_window(reg, pane),
                    };
                    ControlResponse::ok(request.id, ControlResult::Mutation {
                        resource: "pane".into(), id: Some(pane.0), found, accepted,
                    })
                }
                ControlCommand::PaneLayout { pane, mode } => {
                    let found = self.set_pane_layout(reg, pane, mode);
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "pane_layout".into(), id: Some(pane.0), found, accepted: found })
                }
                ControlCommand::AgentHookReport { pane, foreground_pid, invocation, json, .. } => {
                    let found = self.panes.contains_key(&pane);
                    let accepted = self.report_agent_hook(reg, pane, foreground_pid, invocation, &json);
                    ControlResponse::ok(request.id, ControlResult::Mutation {
                        resource: "agent_hook".into(), id: Some(pane.0), found, accepted,
                    })
                }
                ControlCommand::TimelineQuery { date, filter, before } => {
                    if date.len() > 32 || filter.len() > 256 {
                        ControlResponse::error(request.id, "invalid_date", "date must be today or YYYY-MM-DD")
                    } else {
                        self.agents.send(uniterm_proto::CoreToAgent::TimelineQuery {
                            name: self.name.clone(), date, filter, before, through: self.log.current_sequence(),
                            requester: uniterm_proto::TimelineRequester::Control { connection, id: request.id },
                        });
                        return;
                    }
                }
                ControlCommand::TimelineResume { sequence } => {
                    if sequence == 0 || sequence > self.log.current_sequence() {
                        ControlResponse::error(request.id, "invalid_event", "Choose an existing history event")
                    } else {
                        self.native_history_controls.insert((connection, request.id));
                        self.agents.send(uniterm_proto::CoreToAgent::TimelineResume { name: self.name.clone(), sequence, requester: uniterm_proto::TimelineRequester::Control { connection, id: request.id } });
                        return;
                    }
                }
                ControlCommand::OverwatchPrune { .. } => unreachable!("deferred above"),
                ControlCommand::OverwatchContext => {
                    ControlResponse::ok(request.id, self.overwatch_context_page(0, 64))
                }
                ControlCommand::OverwatchContextPage { offset, limit, expected_sequence } => {
                    if offset > 0 && expected_sequence.is_none() {
                        ControlResponse::error(request.id, "context_cursor_required", "Continue pages with the sequence returned by the first page")
                    } else if expected_sequence.is_some_and(|sequence| sequence != self.log.current_sequence()) {
                        ControlResponse::error(request.id, "stale_context", "Workspace changed while paging; restart from offset zero")
                    } else {
                        ControlResponse::ok(request.id, self.overwatch_context_page(offset, limit))
                    }
                }
                ControlCommand::Overwatch { operation } => {
                    match self.overwatch_operation(reg, operation) {
                        Ok(()) => ControlResponse::ok(request.id, ControlResult::Overwatch { state: self.overwatch.clone() }),
                        Err(error) => ControlResponse::error(request.id, "overwatch_unavailable", error),
                    }
                }
                ControlCommand::TimelineManager { agent, project, manage, background } => {
                    let pane = self.launch_today_manager(reg, &agent, project, manage, background);
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "manager".into(), id: pane.map(|p| p.0), found: pane.is_some(), accepted: pane.is_some() })
                }
                ControlCommand::TimelinePrompt { pane, text } => {
                    if !self.state_protected || !self.event_writes_enabled || self.storage_error().is_some() {
                        ControlResponse::error(request.id, "protected_storage_required", "Prompt retention requires unlocked protected storage and a healthy event log")
                    } else if text.is_empty() || text.len() > 4096 || text.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
                        ControlResponse::error(request.id, "invalid_prompt", "Prompt must contain 1..4096 bytes of text")
                    } else if self.panes.get(&pane).is_none_or(|p| p.agent.is_none()) {
                        ControlResponse::error(request.id, "not_found", "Choose a live agent Pane")
                    } else {
                        let context = self.timeline_context(pane);
                        let accepted = self.deliver_terminal_input(pane, true, |target| {
                            let bytes = super::io::paste_input(&text, target.term.bracketed_paste(), true);
                            Self::queue_pane_input(reg, target, &bytes)
                        }).unwrap_or(false);
                        if accepted { self.append_event(crate::eventlog::LogEvent::TimelinePrompt { context, text }); }
                        ControlResponse::ok(request.id, ControlResult::Mutation { resource: "timeline_prompt".into(), id: accepted.then(|| self.log.current_sequence()), found: true, accepted })
                    }
                }
                ControlCommand::Switcher => {
                    self.handle_command(reg, Command::Switcher);
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "switcher".into(), id: None, found: true, accepted: self.config.switcher_enabled })
                }
                ControlCommand::FileSort { sort } => {
                    self.handle_command(reg, Command::FileSort(sort));
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "file_sort".into(), id: None, found: true, accepted: true })
                }
                ControlCommand::RunGraphOpen => {
                    if !self.config.run_graph {
                        ControlResponse::error(request.id, "feature_disabled", "Enable Graph in Settings first")
                    } else {
                        self.handle_command(reg, Command::RunGraph);
                        ControlResponse::ok(request.id, ControlResult::Mutation { resource: "run_graph".into(), id: None, found: true, accepted: true })
                    }
                }
                ControlCommand::ServersOpen => {
                    self.handle_command(reg, Command::Servers);
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "servers".into(), id: None, found: true, accepted: true })
                }
                ControlCommand::TimelineOpen => {
                    self.open_today(reg);
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "timeline".into(), id: None, found: true, accepted: true })
                }
                ControlCommand::TimelineFocus { pane, invocation } => {
                    let found = self.timeline_invocations.get(&pane) == Some(&invocation);
                    let accepted = found && self.focus_pane_target(reg, pane);
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "pane".into(), id: Some(pane.0), found, accepted })
                }
                ControlCommand::TimelineNote { project, pane, text } => {
                    if !self.event_writes_enabled || self.storage_error().is_some() {
                        ControlResponse::error(request.id, "durability_unavailable", "Cannot save a note while the event log is unavailable")
                    } else if text.trim().is_empty() || text.len() > 4096 || text.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
                        ControlResponse::error(request.id, "invalid_note", "note must contain 1..4096 bytes of text")
                    } else if let Some(owner) = self.projects.iter().find(|p| p.id == project) {
                        if pane.is_some() {
                            ControlResponse::error(request.id, "invalid_note", "Project notes do not accept a mutable Pane target; use the Today inspector for session notes")
                        } else {
                            let context = uniterm_core::timeline::TimelineContext { project: Some(project), project_name: owner.name.clone(), root: owner.root.clone(), ..Default::default() };
                            self.append_event(crate::eventlog::LogEvent::TimelineNote { context, text });
                            ControlResponse::ok(request.id, ControlResult::Mutation { resource: "timeline_note".into(), id: Some(self.log.current_sequence()), found: true, accepted: true })
                        }
                    } else { ControlResponse::error(request.id, "not_found", "Project not found in this Workspace") }
                }
                ControlCommand::Doctor { repair } => match self.doctor_resources(reg, repair) {
                    Ok(result) => ControlResponse::ok(request.id, result),
                    Err(error) => ControlResponse::error(request.id, "doctor_failed", error.to_string()),
                },
                ControlCommand::Capabilities => ControlResponse::ok(
                    request.id,
                    ControlResult::Capabilities {
                    server_build: Some(uniterm_proto::WorkspaceBuild { version: uniterm_proto::BUILD_VERSION.into(), wire_protocol: uniterm_proto::WIRE_PROTOCOL_VERSION, live_handoff: super::handoff::capability() }),
                        protocol_version: uniterm_proto::CONTROL_API_VERSION,
                        capabilities: vec![
                            "overwatch".into(), "overwatch.context".into(), "timeline.query".into(), "timeline.note".into(), "timeline.focus".into(),
                            "workspace.snapshot".into(),
                            "update.tracked_listeners".into(), "workspace.doctor".into(),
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
                            "agent.hook.context".into(), "agent.hook.report".into(),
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
                ),
                ControlCommand::WorkspaceSnapshot => ControlResponse::ok(
                    request.id,
                    ControlResult::Workspace {
                        name: self.name.clone(),
                        sequence: self.log.current_sequence(),
                        active_project: self.active_project,
                        projects: self.workspace_snapshot(),
                    },
                ),
                ControlCommand::ProjectCreate { name, root, background } => {
                    let accepted = self.create_project_with_focus(reg, &name, root.trim(), background).is_ok();
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "project".into(),
                            id: accepted
                                .then(|| self.projects.last().map(|item| item.id.0))
                                .flatten(),
                            found: true,
                            accepted,
                        },
                    )
                }
                ControlCommand::ProjectRename { project, name } => {
                    let found = self.projects.iter().any(|item| item.id == project);
                    let accepted = found && !name.trim().is_empty();
                    if accepted {
                        self.rename_project(reg, project, &name);
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "project".into(),
                            id: Some(project.0),
                            found,
                            accepted,
                        },
                    )
                }
                ControlCommand::ProjectMove { project, direction } => {
                    let before: Vec<_> = self.projects.iter().map(|item| item.id).collect();
                    let found = before.contains(&project);
                    self.move_project(reg, project, direction);
                    let after: Vec<_> = self.projects.iter().map(|item| item.id).collect();
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "project".into(),
                            id: Some(project.0),
                            found,
                            accepted: found && before != after,
                        },
                    )
                }
                ControlCommand::ProjectSwitch { project } => {
                    let found = self.projects.iter().any(|item| item.id == project);
                    self.switch_project(reg, project);
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "project".into(),
                            id: Some(project.0),
                            found,
                            accepted: found && self.active_project == project,
                        },
                    )
                }
                ControlCommand::ProjectRemove { project, confirmed }
                    if !self.guard_semantic(
                        uniterm_core::GuardedCommand::ProjectRemove,
                        confirmed,
                        Some(project),
                    ) =>
                {
                    ControlResponse::error(
                        request.id,
                        "confirmation_required",
                        "project_remove closes every Pane the Project owns; pass \"confirmed\": true",
                    )
                }
                ControlCommand::ProjectRemove { project, .. } => {
                    let found = self.projects.iter().any(|item| item.id == project);
                    let worktree = self
                        .projects
                        .iter()
                        .find(|item| item.id == project)
                        .and_then(Self::worktree_registration)
                        .is_some();
                    let allowed = found && !worktree && self.projects.len() > 1;
                    if allowed {
                        self.remove_project(reg, project);
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "project".into(),
                            id: Some(project.0),
                            found,
                            accepted: allowed
                                && !self.projects.iter().any(|item| item.id == project),
                        },
                    )
                }
                ControlCommand::TabCreate { project, background } => {
                    let found = self.projects.iter().any(|item| item.id == project);
                    let before = self.project_window_indices(project).len();
                    // An unknown Project keeps its `found: false` answer; a
                    // shell that could not start reports why. A Tab created
                    // around a pending shell is accepted like any other.
                    match self.try_create_tab(reg, project, background) {
                        Err(reason) if found => {
                            ControlResponse::error(request.id, "spawn_failed", reason)
                        }
                        created => {
                            let accepted = created.is_ok();
                            ControlResponse::ok(
                                request.id,
                                ControlResult::Mutation {
                                    resource: "tab".into(),
                                    id: accepted.then_some((before + 1) as u64),
                                    found,
                                    accepted,
                                },
                            )
                        }
                    }
                }
                ControlCommand::TabRename { project, tab, name } => {
                    let target = self.tab_target(project, tab);
                    let accepted = target.is_some() && !name.trim().is_empty();
                    if let Some(window) = target.filter(|_| accepted) {
                        let trimmed = name.trim();
                        self.append_event(crate::eventlog::LogEvent::WindowRenamed {
                            window: window as u64,
                            name: trimmed.to_string(),
                        });
                        self.windows[window].name = Some(trimmed.to_string());
                        self.repaint_chrome_all(reg);
                        self.persist();
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "tab".into(),
                            id: Some(u64::from(tab)),
                            found: target.is_some(),
                            accepted,
                        },
                    )
                }
                ControlCommand::TabMove {
                    project,
                    tab,
                    direction,
                } => {
                    let target = self.tab_target(project, tab);
                    let accepted = target.is_some_and(|window| self.move_tab(window, direction));
                    if accepted {
                        self.repaint_chrome_all(reg);
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "tab".into(),
                            id: Some(u64::from(tab)),
                            found: target.is_some(),
                            accepted,
                        },
                    )
                }
                ControlCommand::TabPaste { project, tab, text, submit } => {
                    let pane = self.tab_target(project, tab).map(|window| self.windows[window].active);
                    let accepted = pane.and_then(|id| self.deliver_terminal_input(id, !text.is_empty() || submit, |target| Self::queue_pane_paste(reg, target, &text, submit))).unwrap_or(false);
                    if let Some(pending) = pane.and_then(|id| self.panes.get_mut(&id)).and_then(|p| p.pending_paste.as_mut()).filter(|_| accepted) {
                        pending.reply = Some((connection, request.id, true));
                        return;
                    }
                    ControlResponse::ok(request.id, ControlResult::Mutation {
                        resource: "pane".into(), id: pane.map(|pane| pane.0),
                        found: pane.is_some(), accepted,
                    })
                }
                ControlCommand::TabClose { project, tab } => {
                    let target = self.tab_target(project, tab);
                    if let Some(window) = target {
                        self.close_tab(reg, window);
                    }
                    ControlResponse::ok(request.id, ControlResult::Mutation {
                        resource: "tab".into(), id: Some(u64::from(tab)),
                        found: target.is_some(), accepted: target.is_some(),
                    })
                }
                ControlCommand::PaneSplit { pane, axis, background } => {
                    let found = self.panes.contains_key(&pane);
                    match self.try_split_pane(reg, pane, axis, background) {
                        Err(reason) if found => {
                            ControlResponse::error(request.id, "spawn_failed", reason)
                        }
                        created => ControlResponse::ok(request.id, ControlResult::Mutation {
                            resource: "pane".into(), id: created.as_ref().ok().map(|pane| pane.0),
                            found, accepted: created.is_ok(),
                        }),
                    }
                }
                ControlCommand::PaneClose { pane } => {
                    let found = self.panes.contains_key(&pane);
                    if found {
                        self.release_storage_capacity();
                        self.close_pane(reg, pane);
                        self.begin_storage_repair();
                    }
                    ControlResponse::ok(request.id, ControlResult::Mutation {
                        resource: "pane".into(), id: Some(pane.0), found, accepted: found,
                    })
                }
                ControlCommand::HierarchyFocus { project, tab, pane } => {
                    let focused = self.focus_hierarchy_target(reg, project, tab, pane);
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "pane".into(),
                            id: focused.map(|pane| pane.0),
                            found: focused.is_some(),
                            accepted: focused.is_some(),
                        },
                    )
                }
                ControlCommand::PaneList => ControlResponse::ok(
                    request.id,
                    ControlResult::Panes {
                        workspace: self.name.clone(),
                        panes: self.pane_snapshot(),
                    },
                ),
                ControlCommand::AgentList => ControlResponse::ok(
                    request.id,
                    ControlResult::Fleet {
                        entries: self.fleet_snapshot(),
                        // The core loop assigns sequences, so this is exactly
                        // the last event the snapshot reflects.
                        sequence: self.log.current_sequence(),
                    },
                ),
                ControlCommand::AgentLaunch { agent, target, pane, background } => {
                    let anchor = pane.unwrap_or(self.windows[self.active_window].active);
                    let pane = self.launch_agent_at(reg, &agent, target, anchor, background);
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "agent".into(),
                            id: pane.map(|pane| pane.0),
                            found: self.resolved_agent(Some(&agent))
                            .is_some(),
                            accepted: pane.is_some(),
                        },
                    )
                }
                ControlCommand::AgentFocus { pane } => {
                    let found = self
                        .panes
                        .get(&pane)
                        .is_some_and(|pane| pane.agent.is_some());
                    let accepted = found && self.focus_pane_target(reg, pane);
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "agent".into(),
                            id: Some(pane.0),
                            found,
                            accepted,
                        },
                    )
                }
                ControlCommand::AgentStop { pane } => {
                    let found = self.stop_agent_pane(reg, pane);
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "agent".into(),
                            id: Some(pane.0),
                            found,
                            accepted: found && !self.panes.contains_key(&pane),
                        },
                    )
                }
                ControlCommand::AgentStopAll { scope, confirmed }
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
                        request.id,
                        "confirmation_required",
                        "agent_stop_all closes every agent Pane in scope; pass \"confirmed\": true",
                    )
                }
                ControlCommand::AgentStopAll { scope, .. } => {
                    let before = self.fleet_snapshot().len();
                    self.stop_all_agents(reg, scope);
                    let after = self.fleet_snapshot().len();
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "agent".into(),
                            id: None,
                            found: before > 0,
                            accepted: after < before,
                        },
                    )
                }
                ControlCommand::TaskList => {
                    let mut items = Vec::new();
                    let mut bytes = 0usize;
                    for task in self.tasks.ordered() {
                        let entry = self.task_detail(task.id).expect("indexed task exists");
                        bytes = bytes.saturating_add(serde_json::to_vec(&entry).expect("task serializes").len());
                        if bytes > 256 * 1024 { break; }
                        items.push(entry);
                    }
                    if bytes > 256 * 1024 {
                        ControlResponse::error(request.id, "result_too_large", "Use task_page for summaries and task_detail for exact selected data")
                    } else {
                        ControlResponse::ok(request.id, ControlResult::Tasks { total: items.len(), items, query: Default::default(), revision: self.log.current_sequence() })
                    }
                }
                ControlCommand::TaskPage { query } => {
                    let (items, total, query) = self.task_page(&query);
                    ControlResponse::ok(request.id, ControlResult::Tasks { items, total, query, revision: self.log.current_sequence() })
                }
                ControlCommand::TaskDetail { id, offset, revision } => {
                    if revision.is_some_and(|r| r != self.log.current_sequence()) {
                        ControlResponse::error(request.id, "stale_revision", "Task state changed; restart detail at offset zero")
                    } else if let Some((revision, bytes)) = self.encoded_task_detail(id) {
                        if offset > bytes.len() {
                            ControlResponse::error(request.id, "invalid_offset", "detail offset exceeds its length")
                        } else {
                            let end = offset.saturating_add(uniterm_proto::TASK_DETAIL_CHUNK_SIZE).min(bytes.len());
                            ControlResponse::ok(request.id, ControlResult::TaskDetail { chunk: uniterm_proto::TaskDetailChunk {
                                id, offset, total: bytes.len(), revision, bytes: bytes[offset..end].to_vec(), compose: false,
                            } })
                        }
                    } else {
                        ControlResponse::error(request.id, "not_found", "Task does not exist")
                    }
                }
                ControlCommand::TaskStart { launch } => match self.start_task(reg, *launch) {
                    Ok(id) => ControlResponse::ok(request.id, ControlResult::Mutation { resource: "task".into(), id: Some(id), found: true, accepted: true }),
                    Err(error) => ControlResponse::error(request.id, "launch_refused", error),
                },
                ControlCommand::TaskNotes { id, notes } => {
                    let found = self.tasks.get(id).is_some();
                    if let Some(task) = self.tasks.get(id) {
                        let context = task.context.clone();
                        self.set_task_details(id, &notes, context);
                    }
                    ControlResponse::ok(request.id, ControlResult::Mutation { resource: "task".into(), id: Some(id), found, accepted: found })
                }
                ControlCommand::TaskCreate { title } => {
                    let title = title.trim();
                    let id = (!title.is_empty())
                        .then(|| self.create_task(title, uniterm_core::TaskStatus::Todo));
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "task".into(),
                            id,
                            found: true,
                            accepted: id.is_some(),
                        },
                    )
                }
                ControlCommand::TaskSetStatus { id, status } => {
                    let found = self.tasks.get(id).is_some();
                    let accepted = found;
                    if self.tasks.get(id).is_some_and(|t| t.status != status || t.context.observed.as_ref().is_some_and(|o| !o.manual_status)) {
                        self.append_event(crate::eventlog::LogEvent::TaskStatusChanged {
                            id,
                            status,
                        });
                        self.tasks.set_status(id, status);
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "task".into(),
                            id: Some(id),
                            found,
                            accepted,
                        },
                    )
                }
                ControlCommand::TaskRetitle { id, title } => {
                    let found = self.tasks.get(id).is_some();
                    let title = title.trim();
                    let accepted = !title.is_empty() && found;
                    if accepted && self.tasks.get(id).is_some_and(|t| t.title != title) {
                        self.append_event(crate::eventlog::LogEvent::TaskRetitled {
                            id,
                            title: title.to_string(),
                        });
                        self.tasks.set_title(id, title);
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "task".into(),
                            id: Some(id),
                            found,
                            accepted,
                        },
                    )
                }
                ControlCommand::TaskDelete { id } => {
                    let found = self.tasks.get(id).is_some();
                    let accepted = found;
                    if accepted {
                        self.append_event(crate::eventlog::LogEvent::TaskDeleted { id });
                        self.tasks.remove(id);
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "task".into(),
                            id: Some(id),
                            found,
                            accepted,
                        },
                    )
                }
                ControlCommand::AutoApprove { enabled, .. } => {
                    self.set_auto_approve(reg, enabled);
                    ControlResponse::ok(request.id, ControlResult::AutoApproval {
                        enabled: self.auto_approval.enabled(), persist: self.config.persist_auto_approve, error: None,
                    })
                }
                ControlCommand::WaitingList => ControlResponse::ok(
                    request.id,
                    ControlResult::Waiting {
                        items: self.waiting_snapshot(),
                    },
                ),
                ControlCommand::WaitingAct { id, action, text } => {
                    let (found, accepted) = self.waiting_action(reg, id, action, &text);
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "waiting".into(),
                            id: Some(id),
                            found,
                            accepted,
                        },
                    )
                }
                // Arming hands an approval capability to the supervisor, so
                // it carries the human's confirmation on the wire (docs/19);
                // an unconfirmed request changes nothing.
                ControlCommand::DelegationArm { pane, confirmed } => {
                    if !confirmed {
                        ControlResponse::error(
                            request.id,
                            "confirmation_required",
                            "Arming delegated answering needs confirmed: true",
                        )
                    } else {
                        match self.arm_delegation(reg, pane) {
                            Ok(()) => ControlResponse::ok(request.id, ControlResult::Delegation {
                                entries: self.delegation_entries(Some(pane)),
                            }),
                            Err((code, message)) => ControlResponse::error(request.id, code, message),
                        }
                    }
                }
                ControlCommand::DelegationDisarm { pane } => {
                    let found = self.disarm_delegation(pane, "disarmed");
                    ControlResponse::ok(
                        request.id,
                        ControlResult::Mutation {
                            resource: "delegation".into(),
                            id: Some(pane.0),
                            found,
                            accepted: found,
                        },
                    )
                }
                ControlCommand::DelegationStatus { pane } => ControlResponse::ok(
                    request.id,
                    ControlResult::Delegation {
                        entries: self.delegation_entries(pane),
                    },
                ),
                ControlCommand::DelegationExplain { pane } => {
                    let (found, verdict) = self.explain_delegation(pane);
                    ControlResponse::ok(
                        request.id,
                        ControlResult::DelegationExplanation { pane, found, verdict },
                    )
                }
                ControlCommand::PaneRead { pane, lines } => {
                    let (found, text, truncated) = self
                        .bounded_pane_output(pane, lines)
                        .map_or((false, String::new(), false), |(text, truncated)| {
                            (true, text, truncated)
                        });
                    ControlResponse::ok(
                        request.id,
                        ControlResult::PaneOutput {
                            pane,
                            found,
                            text,
                            truncated,
                        },
                    )
                }
                ControlCommand::PanePaste { pane, text, submit } => {
                    let (found, accepted) = match self.send_pane_paste(reg, pane, &text, submit) {
                        Some(accepted) => (true, accepted),
                        None => (false, false),
                    };
                    if let Some(pending) = self.panes.get_mut(&pane).and_then(|p| p.pending_paste.as_mut()).filter(|_| accepted) {
                        pending.reply = Some((connection, request.id, false));
                        return;
                    }
                    ControlResponse::ok(request.id, ControlResult::PaneSent { pane, found, accepted })
                }
                ControlCommand::PaneSend { pane, text } => {
                    let (found, accepted) = match self.send_pane_input(reg, pane, text.as_bytes()) {
                        Some(accepted) => (true, accepted),
                        None => (false, false),
                    };
                    ControlResponse::ok(
                        request.id,
                        ControlResult::PaneSent {
                            pane,
                            found,
                            accepted,
                        },
                    )
                }
                ControlCommand::Subscribe { after_sequence } => {
                    let current_sequence = self.log.current_sequence();
                    if after_sequence > current_sequence {
                        ControlResponse::error(
                            request.id,
                            "invalid_cursor",
                            "after_sequence is newer than the Workspace event cursor",
                        )
                    } else {
                        ControlResponse::ok(
                            request.id,
                            ControlResult::Subscribed {
                                subscription: connection,
                                current_sequence,
                            },
                        )
                    }
                }
                ControlCommand::InstructionList => ControlResponse::ok(
                    request.id,
                    ControlResult::Instructions {
                        workspace: self.name.clone(),
                        items: self.instruction_snapshot(),
                    },
                ),
                ControlCommand::InstructionAdd { pane, text } => {
                    let result = self.instruction_command(
                        reg,
                        super::instruction::InstructionCommand::Add {
                            pane,
                            author: uniterm_core::InstructionAuthor::ControlApi,
                            text,
                        },
                    );
                    ControlResponse::ok(
                        request.id,
                        ControlResult::InstructionChanged {
                            id: result.id,
                            found: result.found,
                            accepted: result.accepted,
                            items: self.instruction_snapshot(),
                        },
                    )
                }
                ControlCommand::InstructionReplace { id, text } => {
                    let result = self.instruction_command(
                        reg,
                        super::instruction::InstructionCommand::Replace {
                            id,
                            author: uniterm_core::InstructionAuthor::ControlApi,
                            text,
                        },
                    );
                    ControlResponse::ok(
                        request.id,
                        ControlResult::InstructionChanged {
                            id: result.id,
                            found: result.found,
                            accepted: result.accepted,
                            items: self.instruction_snapshot(),
                        },
                    )
                }
                ControlCommand::InstructionCancel { id } => {
                    let result = self.instruction_command(
                        reg,
                        super::instruction::InstructionCommand::Cancel { id },
                    );
                    ControlResponse::ok(
                        request.id,
                        ControlResult::InstructionChanged {
                            id: result.id,
                            found: result.found,
                            accepted: result.accepted,
                            items: self.instruction_snapshot(),
                        },
                    )
                }
                ControlCommand::InstructionSendNow { id } => {
                    let result = self.instruction_command(
                        reg,
                        super::instruction::InstructionCommand::SendNow { id },
                    );
                    ControlResponse::ok(
                        request.id,
                        ControlResult::InstructionChanged {
                            id: result.id,
                            found: result.found,
                            accepted: result.accepted,
                            items: self.instruction_snapshot(),
                        },
                    )
                }
                ControlCommand::RunList {
                    project,
                    active_only,
                } => ControlResponse::ok(
                    request.id,
                    ControlResult::Runs {
                        workspace: self.name.clone(),
                        runs: self.run_snapshot(project, active_only),
                    },
                ),
                ControlCommand::ArtifactList {
                    project,
                    run,
                    include_superseded,
                } => ControlResponse::ok(
                    request.id,
                    ControlResult::Artifacts {
                        workspace: self.name.clone(),
                        artifacts: self.artifact_snapshot(project, run, include_superseded),
                    },
                ),
                ControlCommand::OrchestrationStart { launch } => {
                    let result = match launch.kind {
                        uniterm_proto::OrchestrationKind::Workflow => {
                            match launch.template.as_deref() {
                                Some(template) => self.launch_workflow(
                                    reg,
                                    template,
                                    launch.provider.as_deref(),
                                    &launch.role_providers,
                                    &launch.goal,
                                    launch.project.as_deref(),
                                ),
                                None => Err("workflow launch requires a template".into()),
                            }
                        }
                        uniterm_proto::OrchestrationKind::Relay => {
                            if launch.template.is_some() {
                                Err("relay launch does not accept a workflow template".into())
                            } else {
                                self.launch_relay(
                                    reg,
                                    launch.provider.as_deref(),
                                    &launch.role_providers,
                                    &launch.goal,
                                    launch.project.as_deref(),
                                )
                            }
                        }
                    };
                    match result {
                        Ok(run) => ControlResponse::ok(
                            request.id,
                            ControlResult::OrchestrationStarted { run },
                        ),
                        Err(error) => ControlResponse::error(
                            request.id,
                            "invalid_orchestration_launch",
                            error,
                        ),
                    }
                }
                ControlCommand::OrchestrationSubmit {
                    kind,
                    token,
                    status,
                    verdict,
                    summary,
                    artifacts,
                } => {
                    let accepted = match kind {
                        uniterm_proto::OrchestrationKind::Workflow => {
                            self.workflows.iter().any(|run| {
                                run.state.token == token
                                    && matches!(
                                        run.state.phase,
                                        uniterm_core::orchestrate::Phase::Awaiting
                                    )
                            })
                        }
                        uniterm_proto::OrchestrationKind::Relay => self.relays.iter().any(|run| {
                            run.state.token == token
                                && matches!(
                                    run.state.phase,
                                    uniterm_core::orchestrate::Phase::Awaiting
                                )
                        }),
                    };
                    if accepted {
                        match kind {
                            uniterm_proto::OrchestrationKind::Workflow => self.on_workflow_submit(
                                reg, token, status, verdict, summary, artifacts, false,
                            ),
                            uniterm_proto::OrchestrationKind::Relay => {
                                self.on_relay_submit(reg, token, status, summary, artifacts, false)
                            }
                        }
                    }
                    ControlResponse::ok(
                        request.id,
                        ControlResult::OrchestrationSubmitted {
                            kind,
                            token,
                            accepted,
                        },
                    )
                }
                ControlCommand::ProjectDirectory { .. }
                | ControlCommand::WorktreeList
                | ControlCommand::WorktreeAdd { .. }
                | ControlCommand::WorktreeOpen { .. }
                | ControlCommand::WorktreeRemove { .. }
                | ControlCommand::WorktreeCleanup { .. }
                | ControlCommand::RunFork { .. } => {
                    unreachable!("worktree requests return through the runtime")
                }
            }
        };
        self.agents
            .send(uniterm_proto::CoreToAgent::ControlResponse {
                connection,
                response,
            });
    }
}
