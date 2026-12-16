//! Agent lifecycle on the core side: launching, kernel-driven exit watches,
//! status detection with dwell, and the fleet snapshots the Observatory reads.
//!
//! Nothing here branches on an agent id; anything agent-specific lives behind
//! the provider trait on the runtime side.

use super::*;

impl Server {
    pub(super) fn storage_error(&self) -> Option<&str> {
        self.durability_error
            .as_deref()
            .or(self.checkpoint_error.as_deref())
            .or(self.catalog_error.as_deref())
            .or(self.maintenance_error.as_deref())
    }

    fn storage_warning_changed(&mut self, reg: &Registry, previous: Option<String>) {
        if previous.as_deref() == self.storage_error() {
            return;
        }
        let current = self.storage_error().map(str::to_owned);
        if let Some(message) = &current {
            eprintln!("uniterm: {message}");
        }
        if let Some(view) = self.today.as_mut() {
            if let Some(message) = current {
                view.message = message;
            } else if previous.as_deref() == Some(view.message.as_str()) {
                view.message.clear();
            }
        }
        self.full_repaint_all(reg);
    }

    pub(super) fn register_process_watch(&mut self, reg: &Registry, pane: PaneId, pid: i32) {
        if self
            .pane_watches
            .get(&pane)
            .and_then(|token| self.process_watches.get(token))
            .is_some_and(|(_, watch)| watch.pid == pid)
        {
            return;
        }
        if let Some(token) = self.pane_watches.remove(&pane) {
            if let Some((_, mut watch)) = self.process_watches.remove(&token) {
                watch.deregister(reg);
            }
        }
        let Ok(mut watch) = crate::process_watch::ProcessWatch::new(pid) else {
            return;
        };
        let token = Token(self.next_token);
        self.next_token += 1;
        if watch.register(reg, token).is_ok() {
            self.pane_watches.insert(pane, token);
            self.process_watches.insert(token, (pane, watch));
        }
    }

    pub(super) fn on_process_exit(&mut self, reg: &Registry, token: Token) {
        let Some((pane_id, mut watch)) = self.process_watches.remove(&token) else {
            return;
        };
        watch.deregister(reg);
        self.pane_watches.remove(&pane_id);
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        let Some(agent) = pane
            .agent
            .take_if(|agent| agent.foreground_pid == Some(watch.pid))
        else {
            return;
        };
        self.attention_dirty |= agent.attention() != projects::AgentAttention::default();
        pane.last_detection = Some(DetectionRecord {
            agent: agent.id,
            status: AgentStatus::Exited,
            authority: uniterm_proto::DetectionAuthority::KernelExit,
            evidence: format!("kernel reported process {} exit", watch.pid),
            foreground_pid: Some(watch.pid),
            provenance: direct_detection_provenance(
                uniterm_proto::DetectionSource::Kernel,
                Some(watch.pid),
            ),
        });
        pane.detection_candidate = None;
        self.append_event(crate::eventlog::LogEvent::AgentStatus {
            pane: pane_id.0,
            status: AgentStatus::Exited,
        });
        self.append_event(crate::eventlog::LogEvent::AgentUnbound { pane: pane_id.0 });
        self.resolve_waiting_for_pane(pane_id, uniterm_core::WaitingResolution::AgentAdvanced);
        self.disarm_delegation(pane_id, "agent_exited");
        // The agent left the fleet but its pane and the layout are unchanged,
        // so refresh the rails in place rather than clearing the screen.
        self.repaint_chrome_all(reg);
    }

    /// Bind an agent to a pane at launch time, so the fleet entry appears the
    /// moment Uniterm starts the agent.
    /// Detection must not depend on its notify connector
    /// being installed. The OSC 777 stream (connector hooks, or the launch
    /// wrapper's `session_end` envelope) then refines and eventually clears
    /// the binding. The caller repaints the fleet surfaces.
    pub(super) fn bind_agent(&mut self, pane_id: PaneId, agent_id: &str) {
        self.bind_launched_agent(pane_id, agent_id, false);
    }

    fn bind_launched_agent(&mut self, pane_id: PaneId, agent_id: &str, awaiting_launch_job: bool) {
        self.install_agent_binding(pane_id, agent_id, awaiting_launch_job);
        let Some(agent) = self
            .panes
            .get(&pane_id)
            .and_then(|pane| pane.agent.as_ref())
        else {
            return;
        };
        let invocation = agent.foreground_pid;
        self.append_event(crate::eventlog::LogEvent::AgentBound {
            pane: pane_id.0,
            agent: agent_id.to_string(),
            invocation,
        });
        self.append_event(crate::eventlog::LogEvent::AgentStatus {
            pane: pane_id.0,
            status: AgentStatus::Starting,
        });
    }

    /// Initialize process facts separately from the caller's binding event.
    pub(super) fn install_agent_binding(
        &mut self,
        pane_id: PaneId,
        agent_id: &str,
        awaiting_launch_job: bool,
    ) {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        let foreground_pid = if awaiting_launch_job {
            None
        } else {
            pane.pty.foreground_process_group()
        };
        self.attention_dirty |= pane.agent.is_some();
        let color = uniterm_core::agent::agent_color_or_default(agent_id);
        pane.agent = Some(PaneAgent {
            completion: Default::default(),
            title_revision_floor: pane.term.title_revision(),
            title_summary: None,
            id: agent_id.to_string(),
            color,
            status: AgentStatus::Starting,
            authority: uniterm_proto::DetectionAuthority::Process,
            evidence: format!("launched by Uniterm as {agent_id}"),
            provenance: direct_detection_provenance(
                uniterm_proto::DetectionSource::Launch,
                foreground_pid,
            ),
            foreground_pid,
            awaiting_launch_job,
            started_at: std::time::Instant::now(),
            session_id: None,
            resume_command: Vec::new(),
            details: uniterm_core::AgentDetails::new(foreground_pid),
        });
    }

    /// Shared authoritative launch path for the composer and automation.
    pub(super) fn start_task(
        &mut self,
        reg: &Registry,
        request: uniterm_proto::TaskLaunchRequest,
    ) -> Result<u64, String> {
        let uniterm_proto::TaskLaunchRequest {
            prompt,
            relay,
            agent,
            role_providers,
            workflow,
            project,
            options,
        } = request;
        if prompt.trim().is_empty() || prompt.len() > 262_144 || prompt.contains('\0') {
            return Err("Enter a nonempty prompt of at most 256 KiB without NUL bytes".into());
        }
        if options
            .source_task
            .is_some_and(|id| self.tasks.get(id).is_none())
        {
            return Err("The source task no longer exists".into());
        }
        if options.save {
            let project = self
                .projects
                .iter()
                .find(|p| match project.as_deref() {
                    Some(selector) => p.name == selector || p.root == selector,
                    None => p.id == self.active_project,
                })
                .map(|p| p.id)
                .ok_or("Project does not exist in this Workspace")?;
            let task = self.create_task(&prompt, uniterm_core::TaskStatus::Todo);
            self.set_task_details(
                task,
                "",
                uniterm_core::tasks::TaskContext {
                    project: Some(project),
                    provider: agent,
                    model: options.model,
                    profile: options.profile,
                    source_task: options.source_task,
                    workflow,
                    relay,
                    role_providers,
                    ..Default::default()
                },
            );
            return Ok(task);
        }
        let result = if options
            .source_task
            .is_some_and(|id| self.tasks.get(id).is_none())
        {
            Err("The source task no longer exists".to_string())
        } else if (workflow.is_some() || relay)
            && (options.model.is_some() || options.profile.is_some())
        {
            Err("Model and profile overrides apply to single-agent tasks; workflows use each provider's native settings".into())
        } else {
            match workflow.as_deref() {
                Some(name) => self
                    .launch_workflow(
                        reg,
                        name,
                        agent.as_deref(),
                        &role_providers,
                        &prompt,
                        project.as_deref(),
                    )
                    .and_then(|run| {
                        self.run_graph
                            .run(run)
                            .map(|r| r.task_id)
                            .ok_or("Run was not recorded".into())
                    }),
                None if relay => self
                    .launch_relay(
                        reg,
                        agent.as_deref(),
                        &role_providers,
                        &prompt,
                        project.as_deref(),
                    )
                    .and_then(|run| {
                        self.run_graph
                            .run(run)
                            .map(|r| r.task_id)
                            .ok_or("Run was not recorded".into())
                    }),
                None if !role_providers.is_empty() => {
                    Err("role provider selections require a workflow or relay".into())
                }
                None => self.new_task(reg, &prompt, agent.as_deref(), project.as_deref(), &options),
            }
        };
        if let Ok(id) = result {
            if let Some(task) = self.tasks.get(id) {
                let notes = task.notes.clone();
                let mut context = task.context.clone();
                context.source_task = options.source_task;
                context.prompt = Some(prompt.clone());
                context.workflow = workflow;
                context.relay = relay;
                if context.role_providers.is_empty() {
                    context.role_providers = role_providers;
                }
                if context.provider.is_none() {
                    context.provider = agent;
                }
                if let Some(run) = self
                    .run_graph
                    .run_for_task(id)
                    .and_then(|r| self.run_graph.run(r))
                {
                    context.project = Some(run.project);
                }
                self.set_task_details(id, &notes, context);
            }
        }
        result
    }

    /// Validate the complete launch before creating a Pane or durable Task.
    pub(super) fn new_task(
        &mut self,
        reg: &Registry,
        prompt: &str,
        agent: Option<&str>,
        project: Option<&str>,
        options: &uniterm_proto::TaskLaunchOptions,
    ) -> Result<u64, String> {
        if prompt.trim().is_empty() || prompt.len() > 262_144 || prompt.contains('\0') {
            return Err("Enter a nonempty prompt of at most 256 KiB without NUL bytes".into());
        }
        let (id, command) = self.resolved_agent(agent).ok_or_else(|| {
            "Selected agent is unavailable. Install an agent or choose an installed provider."
                .to_string()
        })?;
        let target_project = self
            .projects
            .iter()
            .find(|p| match project {
                Some(selector) => p.name == selector || p.root == selector,
                None => p.id == self.active_project,
            })
            .ok_or_else(|| "Project does not exist in this Workspace".to_string())?;
        let project_id = target_project.id;
        let window = if project_id == self.active_project {
            Some(self.active_window)
        } else {
            target_project
                .active_pane
                .and_then(|pane| {
                    self.windows
                        .iter()
                        .position(|w| w.project == project_id && w.layout.contains_pane(pane))
                })
                .or_else(|| self.windows.iter().position(|w| w.project == project_id))
        }
        .ok_or("Project has no Tab to launch into")?;
        let anchor = self.windows[window].active;

        let root = PathBuf::from(&target_project.root);
        let argv = crate::providers::launch_argv(
            &id,
            &command,
            &format!("{prompt} {}", crate::runtime::inbox::GUIDANCE),
            options.model.as_deref(),
            options.profile.as_deref(),
        )?;
        let invocation = crate::workflow::shell_join(&argv).ok_or("Empty agent command")?;
        let line = crate::workflow::announce_wrapped(&id, &invocation);
        let args = [
            "-c".to_string(),
            format!(
                "{line}; exec {}",
                crate::workflow::shell_quote(&self.program)
            ),
        ];
        let refs: Vec<_> = args.iter().map(String::as_str).collect();
        let target = options
            .target
            .unwrap_or(uniterm_proto::LaunchTarget::NewPane);
        if target == uniterm_proto::LaunchTarget::CurrentPane {
            return Err("Tasks require a new pane or tab".into());
        }
        let new_id = self
            .spawn_pane_at(reg, &refs, Some(&root))
            .map_err(|e| e.to_string())?;
        if target == uniterm_proto::LaunchTarget::NewPane {
            self.insert_split(reg, window, anchor, new_id, SplitDir::Horizontal, false);
        } else {
            self.insert_tab(reg, new_id, project_id, false);
            if target == uniterm_proto::LaunchTarget::NewStack {
                self.assign_tab_parent(new_id, Some(anchor));
            }
        }
        self.bind_agent(new_id, &id);
        self.record_agent_delegation(new_id, anchor);
        let task = self.create_task(prompt, uniterm_core::TaskStatus::Doing);
        let context = uniterm_core::tasks::TaskContext {
            project: Some(project_id),
            pane: Some(new_id),
            invocation: self.timeline_invocations.get(&new_id).copied(),
            provider: Some(id),
            model: options.model.clone(),
            profile: options.profile.clone(),
            source_task: options.source_task,
            ..Default::default()
        };
        self.set_task_details(task, "", context);
        self.relayout();
        self.full_repaint_all(reg);
        self.persist();
        Ok(task)
    }

    /// Start an agent from the Manage Agents modal. The pane targets spawn the
    /// agent as the pane's own command (the race-free New Task pattern, execing
    /// back to the shell on exit); `CurrentPane` types the launch line into the
    /// focused pane's shell, exactly as the user would - but only when that
    /// shell is actually at its prompt. Every target binds the agent
    /// immediately in fleet surfaces, independent of any connector.
    pub(super) fn launch_agent(
        &mut self,
        reg: &Registry,
        agent: &str,
        target: uniterm_proto::LaunchTarget,
    ) -> Option<PaneId> {
        let pane = self.windows[self.active_window].active;
        self.launch_agent_at(reg, agent, target, pane, false)
    }

    /// Resolve the launch relative to its owner without temporarily selecting it.
    pub(super) fn launch_agent_at(
        &mut self,
        reg: &Registry,
        agent: &str,
        target: uniterm_proto::LaunchTarget,
        anchor: PaneId,
        background: bool,
    ) -> Option<PaneId> {
        use uniterm_proto::LaunchTarget;
        let window = self
            .windows
            .iter()
            .position(|tab| tab.layout.contains_pane(anchor))?;
        let project = self.windows[window].project;
        let Some((id, cmd)) = self.resolved_agent(Some(agent)) else {
            return None; // not installed; the modal greys this out, but stay safe
        };
        match target {
            LaunchTarget::CurrentPane => {
                let active = anchor;
                let p = self.panes.get_mut(&active)?;
                // A busy pane (a bound agent, or any foreground program -
                // editor, pager) would receive the launch line as junk input,
                // and the binding would point at something we never started.
                // Keep the user's intent safe: launch into a new pane instead.
                if p.agent.is_some() || !p.pty.child_owns_foreground() {
                    return self.launch_agent_at(
                        reg,
                        agent,
                        LaunchTarget::NewPane,
                        anchor,
                        background,
                    );
                }
                // The trailing envelope clears the binding when the agent
                // exits (the parser unbinds on `session_end`), so a typed
                // launch cannot leave a stale binding behind.
                let line = format!(
                    "{}; {}\n",
                    crate::workflow::shell_quote(&cmd),
                    crate::workflow::osc777_announce(&id, "session_end")
                );
                if self.deliver_terminal_keys(reg, active, line.as_bytes()) != Some(true) {
                    return None;
                }
                // The shell may still own the PTY after accepting the line.
                // Its process group is not the launched agent's invocation.
                self.bind_launched_agent(active, &id, true);
                self.repaint_chrome_all(reg);
                Some(active)
            }
            LaunchTarget::NewPane | LaunchTarget::NewWindow | LaunchTarget::NewStack => {
                let invocation = crate::workflow::shell_quote(&cmd);
                let line = crate::workflow::announce_wrapped(&id, &invocation);
                let spawn_args = ["-c".to_string(), format!("{line}; exec {}", self.program)];
                let arg_refs: Vec<&str> = spawn_args.iter().map(String::as_str).collect();
                let root =
                    PathBuf::from(&self.projects.iter().find(|item| item.id == project)?.root);
                let Ok(new_id) = self.spawn_pane_at(reg, &arg_refs, Some(&root)) else {
                    return None;
                };
                if target == LaunchTarget::NewPane {
                    // Agents open beside the pane you were in, not under it:
                    // agent output is tall, so the side-by-side split keeps
                    // both the shell and the agent readable.
                    self.insert_split(
                        reg,
                        window,
                        anchor,
                        new_id,
                        SplitDir::Horizontal,
                        background,
                    );
                } else {
                    self.insert_tab(reg, new_id, project, background);
                    if target == LaunchTarget::NewStack {
                        self.assign_tab_parent(new_id, Some(anchor));
                    }
                }
                self.bind_agent(new_id, &id);
                self.record_agent_delegation(new_id, anchor);
                self.finish_targeted_creation(
                    reg,
                    background,
                    target != LaunchTarget::NewWindow && window == self.active_window,
                );
                Some(new_id)
            }
        }
    }

    fn record_agent_delegation(&mut self, pane: PaneId, parent: PaneId) {
        if pane == parent {
            return;
        }
        if let (Some(&invocation), Some(&parent_invocation)) = (
            self.timeline_invocations.get(&pane),
            self.timeline_invocations.get(&parent),
        ) {
            self.append_event(crate::eventlog::LogEvent::AgentDelegated {
                pane: pane.0,
                invocation,
                parent_invocation,
                context: self.timeline_context(pane),
            });
        }
    }

    pub(super) fn notify_agent_transition(
        &mut self,
        pane: PaneId,
        previous: AgentStatus,
        status: AgentStatus,
    ) {
        if status == AgentStatus::Idle
            || previous == AgentStatus::Tool && status == AgentStatus::Working
        {
            if let Some(source) = self.panes.get_mut(&pane) {
                if source.dev_discovery_pending {
                    source.dev_discovery_dirty = true;
                } else if let Some(session) = source.pty.child_pid() {
                    source.dev_discovery_pending = true;
                    self.agents
                        .send(uniterm_proto::CoreToAgent::DevServerDiscover { pane, session });
                }
            }
        }
        // A delayed status verdict must not rearm a dialog already accepted
        // by the fast path. Only progress away from the live dialog does.
        let dialog_visible = self.auto_approval.has_delivery(pane)
            && self.panes.get(&pane).is_some_and(|target| {
                target.agent.as_ref().is_some_and(|agent| {
                    if self
                        .timeline_invocations
                        .get(&pane)
                        .is_some_and(|&invocation| {
                            self.auto_approval.awaiting_dismissal(pane, invocation)
                        })
                        && (target.term.synchronized_output()
                            || matches!(
                                agent.authority,
                                uniterm_proto::DetectionAuthority::Grid
                                    | uniterm_proto::DetectionAuthority::Process
                            ))
                    {
                        // A heuristic status transition cannot prove a native sheet closed.
                        // The drained PTY screen validates its return to the composer.
                        return true;
                    }
                    crate::providers::permission_approval(&agent.id, &target.term).is_some()
                })
            });
        if !dialog_visible {
            self.auto_approval.observe(pane, status);
        }
        self.sync_waiting_agent(pane, status);
        self.reconcile_orchestration_idle(pane, status);
        self.pending_notifications.remove(&pane);
        let attention = status.needs_human() && !previous.needs_human();
        let completion = self.config.notify_completion
            && status == AgentStatus::Idle
            && matches!(
                previous,
                AgentStatus::Starting | AgentStatus::Working | AgentStatus::Tool
            );
        if !attention && !completion {
            return;
        }
        if self.config.notifications == uniterm_core::NotificationDelivery::Off {
            return;
        }
        self.pending_notifications.insert(
            pane,
            PendingAgentNotification {
                previous,
                status,
                due: std::time::Instant::now() + std::time::Duration::from_secs(1),
            },
        );
    }

    pub(super) fn deliver_agent_notification(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        previous: AgentStatus,
        status: AgentStatus,
    ) {
        let attention = status.needs_human() && !previous.needs_human();
        let Some(agent) = self.panes.get(&pane).and_then(|pane| pane.agent.as_ref()) else {
            return;
        };
        let agent_name = uniterm_core::agent::agent_name(&agent.id);
        let title = if attention {
            format!("{agent_name} needs input")
        } else {
            format!("{agent_name} finished")
        };
        let location = self
            .windows
            .iter()
            .position(|tab| tab.layout.contains_pane(pane))
            .and_then(|window| {
                let tab = &self.windows[window];
                let project = self.projects.iter().find(|item| item.id == tab.project)?;
                let tab_number = self
                    .project_window_indices(tab.project)
                    .iter()
                    .position(|index| *index == window)
                    .unwrap_or(0)
                    + 1;
                Some(format!("{} / Tab {tab_number}", project.name))
            })
            .unwrap_or_else(|| self.name.clone());
        let body = if attention {
            format!("{} in {location}", status.label())
        } else {
            location
        };
        // Sound rides the same smoothed transition as the visible notice, and
        // it is the client's to play: the human may be attached over SSH.
        if self.config.notification_sound != uniterm_core::NotificationSound::Off {
            let kind = if attention {
                uniterm_proto::ChimeKind::Attention
            } else {
                uniterm_proto::ChimeKind::Done
            };
            let pane_active = self.windows[self.active_window].active == pane;
            let chime = encode_frame(&ServerMessage::Chime {
                kind,
                sound: self.config.notification_sound,
                file: self.config.notification_sound_file.clone(),
                pane_active,
            });
            for (token, client) in &mut self.clients {
                if !client.attached {
                    continue;
                }
                client.queue(&chime);
                client.flush();
                let _ = set_interest(reg, client, *token);
            }
        }
        match self.config.notifications {
            uniterm_core::NotificationDelivery::Off => {}
            uniterm_core::NotificationDelivery::Uniterm => {
                self.notification = Some(AgentToast {
                    pane,
                    title,
                    body,
                    expires: std::time::Instant::now() + std::time::Duration::from_secs(8),
                });
                // The toast is chrome drawn over the rails; show it in place
                // rather than clearing the screen (`draw_notification`).
                self.repaint_chrome_all(reg);
            }
            uniterm_core::NotificationDelivery::Terminal => {
                let message =
                    format!("{}: {}", title, body).replace(['\x1b', '\x07', '\r', '\n'], " ");
                self.send_raw_ops(reg, format!("\x1b]9;{message}\x07").as_bytes());
            }
            uniterm_core::NotificationDelivery::System => {
                self.agents
                    .send(uniterm_proto::CoreToAgent::SystemNotification { title, body });
            }
        }
    }

    /// Close every pane with a bound agent inside `scope` (Manage Agents
    /// "stop all"). Closing the pane drops the PTY, which HUPs the agent's
    /// whole session. If agents were all that was left, the session ends like
    /// it would after closing those panes by hand.
    pub(super) fn stop_all_agents(&mut self, reg: &Registry, scope: uniterm_proto::StopScope) {
        let in_scope: Vec<PaneId> = match scope {
            uniterm_proto::StopScope::Workspace | uniterm_proto::StopScope::Session => {
                self.panes.keys().copied().collect()
            }
            uniterm_proto::StopScope::Project(project) => self
                .windows
                .iter()
                .filter(|tab| tab.project == project)
                .flat_map(|tab| tab.layout.pane_ids())
                .collect(),
            uniterm_proto::StopScope::Tab(tab) | uniterm_proto::StopScope::Window(tab) => self
                .project_window_indices(self.active_project)
                .get(tab as usize)
                .and_then(|index| self.windows.get(*index))
                .map(|w| w.layout.pane_ids())
                .unwrap_or_default(),
        };
        let ids: Vec<PaneId> = in_scope
            .into_iter()
            .filter(|id| self.panes.get(id).is_some_and(|p| p.agent.is_some()))
            .collect();
        self.terminate_panes(&ids);
        for id in ids {
            self.close_pane(reg, id);
        }
    }

    /// Build the Observatory fleet snapshot: every pane with a bound agent,
    /// sorted with the ones needing a human first.
    pub(super) fn fleet_snapshot(&self) -> Vec<uniterm_proto::FleetEntry> {
        let mut entries = Vec::new();
        for (wi, win) in self.windows.iter().enumerate() {
            let project = self
                .projects
                .iter()
                .find(|project| project.id == win.project);
            let tab = self
                .project_window_indices(win.project)
                .iter()
                .position(|window| *window == wi)
                .unwrap_or(0) as u32
                + 1;
            for (pi, pid) in win.layout.pane_ids().into_iter().enumerate() {
                if let Some(a) = self.panes.get(&pid).and_then(|p| p.agent.as_ref()) {
                    let active_run = self.run_graph.active_for_pane(pid);
                    entries.push(uniterm_proto::FleetEntry {
                        agent: a.id.clone(),
                        status: a.status,
                        pane_id: pid,
                        project: win.project,
                        project_name: project
                            .map(|project| project.name.clone())
                            .unwrap_or_else(|| "Project".into()),
                        tab,
                        tab_name: self
                            .effective_tab_name(wi)
                            .unwrap_or_else(|| format!("Tab {tab}")),
                        window: wi as u32 + 1,
                        pane: pi as u32 + 1,
                        authority: a.authority,
                        evidence: a.evidence.clone(),
                        run: active_run.map(|(run, _)| run),
                        role: active_run.map(|(_, role)| role),
                        role_name: active_run.and_then(|(_, role)| {
                            self.run_graph.role(role).map(|role| role.name.clone())
                        }),
                        details: a.details.clone(),
                        waiting: self.waiting_id_for(pid),
                        delegated: self.delegated.contains_key(&pid),
                    });
                }
            }
        }
        uniterm_core::agent::fleet_sort(&mut entries, |e| e.status);
        entries
    }

    /// Scalar agent state comes from its owning Pane, without projecting other agents.
    pub(super) fn fleet_entry(&self, pid: PaneId) -> Option<uniterm_proto::FleetEntry> {
        let a = self.panes.get(&pid)?.agent.as_ref()?;
        let (wi, win) = self
            .windows
            .iter()
            .enumerate()
            .find(|(_, win)| win.layout.contains_pane(pid))?;
        let pi = win.layout.pane_ids().iter().position(|pane| *pane == pid)?;
        let project = self
            .projects
            .iter()
            .find(|project| project.id == win.project);
        let tab = self
            .project_window_indices(win.project)
            .iter()
            .position(|window| *window == wi)
            .unwrap_or(0) as u32
            + 1;
        let active_run = self.run_graph.active_for_pane(pid);
        Some(uniterm_proto::FleetEntry {
            agent: a.id.clone(),
            status: a.status,
            pane_id: pid,
            project: win.project,
            project_name: project
                .map(|project| project.name.clone())
                .unwrap_or_else(|| "Project".into()),
            tab,
            tab_name: self
                .effective_tab_name(wi)
                .unwrap_or_else(|| format!("Tab {tab}")),
            window: wi as u32 + 1,
            pane: pi as u32 + 1,
            authority: a.authority,
            evidence: a.evidence.clone(),
            run: active_run.map(|(run, _)| run),
            role: active_run.map(|(_, role)| role),
            role_name: active_run
                .and_then(|(_, role)| self.run_graph.role(role).map(|role| role.name.clone())),
            details: a.details.clone(),
            waiting: self.waiting_id_for(pid),
            delegated: self.delegated.contains_key(&pid),
        })
    }

    pub(super) fn run_snapshot(
        &self,
        project: Option<ProjectId>,
        active_only: bool,
    ) -> Vec<uniterm_proto::RunEntry> {
        self.run_graph
            .runs()
            .filter(|run| project.is_none_or(|project| run.project == project))
            .filter(|run| !active_only || run.status == uniterm_core::RunStatus::Active)
            .filter_map(|run| self.run_entry(run.id))
            .collect()
    }

    pub(super) fn run_entry(&self, id: uniterm_core::RunId) -> Option<uniterm_proto::RunEntry> {
        let run = self.run_graph.run(id)?;
        Some(uniterm_proto::RunEntry {
            id: run.id,
            parent: run.parent,
            children: self.run_graph.children(run.id).to_vec(),
            project: run.project,
            kind: run.kind,
            task_id: run.task_id,
            title: run.title.clone(),
            status: run.status,
            outcome: run.outcome.clone(),
            panes: self.run_graph.panes(run.id).to_vec(),
            roles: run
                .roles
                .iter()
                .filter_map(|role| self.run_graph.role(*role))
                .map(|role| uniterm_proto::RunRoleEntry {
                    id: role.id,
                    name: role.name.clone(),
                    pane: role.pane,
                    provider: role.provider.clone(),
                    activation: role.activation.clone(),
                })
                .collect(),
        })
    }

    pub(super) fn artifact_snapshot(
        &self,
        project: Option<ProjectId>,
        run: Option<uniterm_core::RunId>,
        include_superseded: bool,
    ) -> Vec<uniterm_proto::ArtifactEntry> {
        let include = |record: &&uniterm_core::ArtifactRecord| {
            project.is_none_or(|project| record.project == project)
                && (include_superseded || record.status != uniterm_core::ArtifactStatus::Superseded)
        };
        let records: Vec<_> = if let Some(run) = run {
            self.artifacts
                .for_run(run)
                .iter()
                .filter_map(|id| self.artifacts.artifact(*id))
                .filter(include)
                .collect()
        } else if let Some(project) = project {
            self.artifacts
                .for_project(project)
                .iter()
                .filter_map(|id| self.artifacts.artifact(*id))
                .filter(include)
                .collect()
        } else {
            self.artifacts.artifacts().filter(include).collect()
        };
        records
            .into_iter()
            .map(|record| uniterm_proto::ArtifactEntry {
                id: record.id,
                project: record.project,
                producer_run: record.producer_run,
                producer_role: record.producer_role,
                kind: record.kind,
                path: record.path.clone(),
                digest: record.digest.clone(),
                size: record.size,
                status: record.status,
                supersedes: record.supersedes,
            })
            .collect()
    }

    pub(super) fn dev_server_snapshot(&self) -> Vec<uniterm_proto::DevServerEntry> {
        self.dev_server_snapshot_for_project(None)
    }

    pub(super) fn observatory_dev_server_entries(&self) -> Vec<uniterm_proto::DevServerEntry> {
        let project =
            (self.sidebar_server_scope == SidebarScope::Project).then_some(self.active_project);
        self.dev_server_snapshot_for_project(project)
    }

    pub(super) fn dev_server_snapshot_for_project(
        &self,
        project_filter: Option<ProjectId>,
    ) -> Vec<uniterm_proto::DevServerEntry> {
        let mut entries = Vec::new();
        for ((pane_id, port), server) in &self.dev_servers {
            let Some((window_index, win)) = self
                .windows
                .iter()
                .enumerate()
                .find(|(_, win)| win.layout.contains_pane(*pane_id))
            else {
                continue;
            };
            let Some(project) = self.projects.iter().find(|item| item.id == win.project) else {
                continue;
            };
            if project_filter.is_some_and(|wanted| project.id != wanted) {
                continue;
            }
            let tab = self
                .project_window_indices(win.project)
                .iter()
                .position(|index| *index == window_index)
                .unwrap_or(0) as u32
                + 1;
            let pane = win
                .layout
                .pane_ids()
                .iter()
                .position(|candidate| candidate == pane_id)
                .unwrap_or(0) as u32
                + 1;
            entries.push((
                server.detected,
                uniterm_proto::DevServerEntry {
                    label: server.label.clone(),
                    url: server.url.clone(),
                    port: *port,
                    pane_id: *pane_id,
                    project: project.id,
                    project_name: project.name.clone(),
                    project_root: project.root.clone(),
                    tab,
                    tab_name: self
                        .effective_tab_name(window_index)
                        .unwrap_or_else(|| format!("Tab {tab}")),
                    pane,
                },
            ));
        }
        entries.sort_by(|left, right| {
            left.1
                .port
                .cmp(&right.1.port)
                .then_with(|| right.0.cmp(&left.0))
        });
        entries.dedup_by_key(|(_, entry)| entry.port);
        let mut entries: Vec<_> = entries.into_iter().map(|(_, entry)| entry).collect();
        entries.sort_by(|left, right| {
            left.project_name
                .cmp(&right.project_name)
                .then_with(|| left.port.cmp(&right.port))
                .then_with(|| left.pane_id.0.cmp(&right.pane_id.0))
        });
        entries
    }

    pub(super) fn broadcast_dev_servers(&mut self, reg: &Registry) {
        let entries = self.dev_server_snapshot();
        let message = encode_frame(&ServerMessage::DevServers { entries });
        for (token, client) in &mut self.clients {
            if !client.attached {
                continue;
            }
            client.queue(&message);
            client.flush();
            let _ = set_interest(reg, client, *token);
        }
        if self.observatory_tab == ObservatoryTab::WebServers && self.observatory_width() > 0 {
            self.repaint_chrome_all(reg);
        }
    }

    pub(super) fn detection_snapshot(
        &self,
        filter: Option<PaneId>,
    ) -> Vec<uniterm_proto::AgentDetectionInfo> {
        let mut entries = Vec::new();
        for project in &self.projects {
            let tabs = self.project_window_indices(project.id);
            for (tab_index, window_index) in tabs.into_iter().enumerate() {
                let tab = &self.windows[window_index];
                for pane_id in tab.layout.pane_ids() {
                    if filter.is_some_and(|wanted| wanted != pane_id) {
                        continue;
                    }
                    let Some(pane) = self.panes.get(&pane_id) else {
                        continue;
                    };
                    let (agent, status, authority, evidence, foreground_pid, provenance) =
                        if let Some(active) = &pane.agent {
                            (
                                Some(active.id.clone()),
                                active.status,
                                active.authority,
                                active.evidence.clone(),
                                active.foreground_pid,
                                active.provenance.clone(),
                            )
                        } else if let Some(last) = &pane.last_detection {
                            (
                                Some(last.agent.clone()),
                                last.status,
                                last.authority,
                                last.evidence.clone(),
                                last.foreground_pid,
                                last.provenance.clone(),
                            )
                        } else {
                            (
                                None,
                                AgentStatus::Unknown,
                                uniterm_proto::DetectionAuthority::Grid,
                                "no agent evidence observed".into(),
                                pane.foreground_pid,
                                uniterm_proto::DetectionProvenance::direct(
                                    uniterm_proto::DetectionSource::None,
                                    0,
                                    pane.foreground_pid,
                                ),
                            )
                        };
                    entries.push(uniterm_proto::AgentDetectionInfo {
                        pane: pane_id,
                        project: project.id,
                        tab: tab_index as u32 + 1,
                        agent,
                        status,
                        authority,
                        evidence,
                        foreground_pid,
                        provenance,
                        details: pane
                            .agent
                            .as_ref()
                            .map(|agent| agent.details.clone())
                            .unwrap_or_default(),
                        waiting: self.waiting_id_for(pane_id),
                    });
                }
            }
        }
        entries.sort_by_key(|entry| entry.pane.0);
        entries
    }

    pub(super) fn refresh_provider_evidence(&self) {
        let evidence: Vec<_> = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.pty.child_pid().is_some())
            .map(|(pane_id, pane)| {
                (
                    *pane_id,
                    pane.pty.foreground_process_group(),
                    crate::providers::status_evidence(
                        &pane.term,
                        pane.agent.as_ref().map(|agent| agent.id.as_str()),
                    ),
                    pane.term.terminal_title().to_string(),
                    pane.agent.as_ref().map(|agent| agent.id.clone()),
                )
            })
            .collect();
        for (pane, foreground_pid, tail, title, bound_agent) in evidence {
            self.agents.send(uniterm_proto::CoreToAgent::PaneEvidence {
                pane,
                foreground_pid,
                process_changed: true,
                tail,
                title,
                bound_agent,
            });
        }
    }

    pub(super) fn pane_snapshot(&self) -> Vec<uniterm_proto::PaneInfo> {
        let mut entries = Vec::with_capacity(self.panes.len());
        for project in &self.projects {
            for (tab_index, window_index) in self
                .project_window_indices(project.id)
                .into_iter()
                .enumerate()
            {
                let window = &self.windows[window_index];
                let tab = u32::try_from(tab_index.saturating_add(1)).unwrap_or(u32::MAX);
                let tab_name = self
                    .effective_tab_name(window_index)
                    .unwrap_or_else(|| format!("Tab {tab}"));
                for (pane_index, pane) in window.layout.pane_ids().into_iter().enumerate() {
                    entries.push(uniterm_proto::PaneInfo {
                        stack_parent: window.stack_parent,
                        layout_mode: window.layout_mode,
                        id: pane,
                        project: project.id,
                        project_name: project.name.clone(),
                        tab,
                        tab_name: tab_name.clone(),
                        pane: u32::try_from(pane_index.saturating_add(1)).unwrap_or(u32::MAX),
                        active: self.active_window == window_index && window.active == pane,
                    });
                }
            }
        }
        entries
    }

    pub(super) fn bounded_pane_output(&self, pane: PaneId, lines: u32) -> Option<(String, bool)> {
        const MAX_LINES: usize = 2_000;
        const MAX_BYTES: usize = 256 * 1024;
        let max_lines = (lines as usize).clamp(1, MAX_LINES);
        let mut text = if let Some(deferred) = self.deferred_pane_output_text(pane, max_lines) {
            deferred
        } else {
            self.panes
                .get(&pane)?
                .term
                .automation_output_text(max_lines)
        };
        let truncated = retain_recent_utf8(&mut text, MAX_BYTES);
        Some((text, truncated))
    }

    /// Complete control waits only when their observed state changed or their
    /// individually armed deadline fired. No pane scan or free-running timer
    /// exists when no caller is waiting.
    pub(super) fn service_pending_waits(&mut self, reg: &Registry) {
        let now = std::time::Instant::now();
        let tokens: Vec<Token> = self
            .clients
            .iter()
            .filter_map(|(token, client)| client.pending_wait.as_ref().map(|_| *token))
            .collect();
        for token in tokens {
            let response = match self
                .clients
                .get(&token)
                .and_then(|client| client.pending_wait.as_ref())
            {
                Some(PendingControlWait::Output {
                    pane,
                    needle,
                    deadline,
                }) => match self.bounded_pane_output(*pane, 2_000) {
                    Some((text, truncated)) => {
                        let matched = text.contains(needle);
                        (matched || now >= *deadline).then_some(ServerMessage::PaneOutputWaited {
                            pane: *pane,
                            found: true,
                            matched,
                            timed_out: !matched,
                            text,
                            truncated,
                        })
                    }
                    None => Some(ServerMessage::PaneOutputWaited {
                        pane: *pane,
                        found: false,
                        matched: false,
                        timed_out: false,
                        text: String::new(),
                        truncated: false,
                    }),
                },
                Some(PendingControlWait::Agent {
                    pane,
                    status,
                    deadline,
                }) => match self.panes.get(pane) {
                    Some(pane_state) => {
                        let current = pane_state.agent.as_ref().map(|agent| agent.status);
                        let matched = current == Some(*status);
                        (matched || now >= *deadline).then_some(ServerMessage::AgentWaited {
                            pane: *pane,
                            found: true,
                            matched,
                            timed_out: !matched,
                            status: current,
                        })
                    }
                    None => Some(ServerMessage::AgentWaited {
                        pane: *pane,
                        found: false,
                        matched: false,
                        timed_out: false,
                        status: None,
                    }),
                },
                None => None,
            };
            let Some(response) = response else {
                continue;
            };
            if let Some(client) = self.clients.get_mut(&token) {
                client.pending_wait = None;
                client.queue(&encode_frame(&response));
                client.flush();
                let _ = set_interest(reg, client, token);
            }
        }
    }

    /// How many panes run each agent right now, keyed by registry id where
    /// the binding maps to one, else by the bound id itself (custom agents
    /// count too - they are as running, and as stoppable, as any other).
    pub(super) fn running_agents(&self) -> HashMap<String, u32> {
        let mut running: HashMap<String, u32> = HashMap::new();
        for p in self.panes.values() {
            if let Some(a) = &p.agent {
                let id = uniterm_core::agent::provider(&a.id)
                    .map(|p| p.id.to_string())
                    .unwrap_or_else(|| a.id.clone());
                *running.entry(id).or_default() += 1;
            }
        }
        running
    }

    /// Deliver at most one in-flight read per Inbox. Bursts remain bounded, and
    /// clients using the original page format continue to receive snapshots.
    fn refresh_inbox_reader(&mut self, reg: &Registry, token: Token) {
        use uniterm_core::inbox::ReaderChanges;
        let Some(client) = self
            .clients
            .get_mut(&token)
            .filter(|client| !client.direct_only)
        else {
            return;
        };
        let Some(page) = &mut client.inbox_page else {
            return;
        };
        if page.loading {
            return;
        }
        let Some(changes) = page.pending.take() else {
            return;
        };
        let request = page.request;
        if request & uniterm_proto::INBOX_LIVE_REQUEST != 0 {
            if let ReaderChanges::Posts(ids) = changes {
                page.loading = true;
                self.agents
                    .send(uniterm_proto::CoreToAgent::ReadInboxDelta {
                        client: token.0,
                        request,
                        project: page.project,
                        ids,
                    });
                return;
            }
        }
        client.inbox_page = None;
        self.send_inbox_projects(reg, token, request);
    }

    /// Apply a reply from the agent runtime. Disk facts (PATH probes,
    /// connector state) arrive here; the core merges its own pane state
    /// (running counts) and answers the client the query was tagged with.
    pub(super) fn on_agent_reply(&mut self, reg: &Registry, reply: uniterm_proto::AgentToCore) {
        match reply {
            uniterm_proto::AgentToCore::InboxReaderChanged { projects } => {
                let mut refresh = Vec::new();
                for (&token, client) in &mut self.clients {
                    if let Some(page) = &mut client.inbox_page {
                        if let Some(changes) = projects.get(&page.project) {
                            if let Some(pending) = &mut page.pending {
                                pending.merge(changes);
                            } else {
                                page.pending = Some(changes.clone());
                            }
                            if !page.loading {
                                refresh.push(token);
                            }
                        }
                    }
                }
                for token in refresh {
                    self.refresh_inbox_reader(reg, token);
                }
            }
            uniterm_proto::AgentToCore::InboxDelta {
                client,
                request,
                project,
                delta,
                notice,
            } => {
                let token = Token(client);
                let Some(c) = self.clients.get_mut(&token).filter(|c| !c.direct_only) else {
                    return;
                };
                let Some(page) = c
                    .inbox_page
                    .as_mut()
                    .filter(|page| page.request == request && page.project == project)
                else {
                    return;
                };
                page.loading = false;
                c.queue(&encode_frame(&ServerMessage::InboxDelta {
                    request,
                    project,
                    delta,
                    notice,
                }));
                c.flush();
                let _ = set_interest(reg, c, token);
                self.refresh_inbox_reader(reg, token);
            }
            uniterm_proto::AgentToCore::InboxPage {
                client,
                request,
                project,
                posts,
                parents,
                status,
                notice,
            } => {
                let token = Token(client);
                // A connection can become Pane-only while the runtime reads its page.
                if let Some(c) = self.clients.get_mut(&token).filter(|c| !c.direct_only) {
                    let completed =
                        matches!(status, uniterm_proto::InboxPageStatus::Complete { .. });
                    let reply = if self.projects.iter().any(|p| p.id == project) {
                        if request & uniterm_proto::INBOX_LIVE_REQUEST != 0 {
                            ServerMessage::InboxThreadPage {
                                request,
                                project,
                                posts,
                                parents,
                                status,
                                notice,
                            }
                        } else {
                            ServerMessage::InboxPage {
                                request,
                                project,
                                posts,
                                status,
                                notice,
                            }
                        }
                    } else {
                        ServerMessage::InboxProjectRemoved { project }
                    };
                    c.queue(&encode_frame(&reply));
                    c.flush();
                    let _ = set_interest(reg, c, token);
                    if let Some(page) = &mut c.inbox_page {
                        if completed && page.request == request && page.project == project {
                            page.loading = false;
                            self.refresh_inbox_reader(reg, token);
                        }
                    }
                }
            }
            uniterm_proto::AgentToCore::OmarchyAvailable => {
                self.omarchy.available = true;
                self.broadcast_settings(reg);
            }
            uniterm_proto::AgentToCore::OmarchyTheme {
                generation,
                theme,
                error,
            } => {
                self.receive_omarchy_theme(reg, generation, theme, error);
            }
            uniterm_proto::AgentToCore::OverwatchModels {
                client,
                request,
                catalog,
            } => {
                self.finish_overwatch_models(reg, Token(client as usize), request, catalog);
            }
            uniterm_proto::AgentToCore::ProvidersResolved {
                request,
                entries,
                error,
            } => self.finish_provider_resolution(reg, request, entries, error),
            uniterm_proto::AgentToCore::ControlDisconnected { connection } => {
                self.cancel_control_launches(connection);
                self.cancel_native_resumes(reg, connection);
            }
            uniterm_proto::AgentToCore::NativeResumeResolved { request, result } => {
                self.finish_native_resume(reg, request, result);
            }
            uniterm_proto::AgentToCore::TimelineResumeReady { requester, result } => {
                self.finish_timeline_resume(reg, requester, result)
            }
            uniterm_proto::AgentToCore::RunGraphHistoryLoaded {
                run,
                generation,
                result,
            } => {
                self.graph_history_loaded(reg, run, generation, result);
            }
            uniterm_proto::AgentToCore::TimelinePreview { generation, rows } => {
                self.timeline_preview(reg, generation, rows);
            }
            uniterm_proto::AgentToCore::TimelineLoaded { requester, result } => {
                self.timeline_loaded(reg, requester, result)
            }
            uniterm_proto::AgentToCore::TimelineChanged { sequence } => {
                if let Some(view) = self.today.as_mut() {
                    view.dirty_sequence = sequence;
                    if !view.pending && view.shows_timeline() {
                        let before = view.before;
                        self.request_today(before);
                    }
                }
            }
            uniterm_proto::AgentToCore::ControlRequest {
                connection,
                request,
            } => {
                self.on_control_request(reg, connection, request);
            }
            uniterm_proto::AgentToCore::RepositoryCloned { request, result } => {
                self.finish_project_clone(reg, Token(request), result);
            }
            uniterm_proto::AgentToCore::ProjectDirectoryValidated { project, result } => {
                self.finish_project_directory(reg, project, result);
            }
            uniterm_proto::AgentToCore::WorktreeFinished { request, result } => {
                self.finish_worktree_operation(reg, request, result);
            }
            uniterm_proto::AgentToCore::AgentConfigFiles { client, items } => {
                let token = Token(client as usize);
                if let Some(c) = self.clients.get_mut(&token) {
                    c.queue(&encode_frame(&ServerMessage::AgentConfigFiles { items }));
                    c.flush();
                    let _ = set_interest(reg, c, token);
                }
            }
            uniterm_proto::AgentToCore::AgentConfigReady {
                client,
                project,
                path,
                command,
                mut error,
            } => {
                let token = Token(client as usize);
                if !self.clients.contains_key(&token) {
                    return;
                }
                if error.is_none() {
                    if self.active_project != project {
                        error = Some("Project changed while preparing the editor; retry".into());
                    } else {
                        let launch = format!(
                            "{command} -- {}; exec {}",
                            crate::workflow::shell_quote(&path),
                            crate::workflow::shell_quote(&self.program)
                        );
                        match self.spawn_pane(reg, &["-c", &launch]) {
                            Ok(pane) => {
                                self.push_window(pane);
                                self.focus_terminal_input();
                                self.close_today();
                                self.relayout();
                                self.persist();
                                self.full_repaint_all(reg);
                            }
                            Err(e) => error = Some(format!("Could not open editor: {e}")),
                        }
                    }
                }
                if let Some(c) = self.clients.get_mut(&token) {
                    c.queue(&encode_frame(&ServerMessage::AgentConfigOpened { error }));
                    c.flush();
                    let _ = set_interest(reg, c, token);
                }
            }
            uniterm_proto::AgentToCore::AgentsDiskState {
                client,
                providers,
                error,
            } => {
                let items = self.merge_agents_snapshot(providers);
                let token = Token(client as usize);
                if let Some(c) = self.clients.get_mut(&token) {
                    c.queue(&encode_frame(&ServerMessage::Agents {
                        items,
                        error,
                        auto_approve: self.auto_approval.enabled(),
                        auto_update_connectors: self.config.auto_update_connectors,
                        auto_install_connectors: self.config.auto_install_connectors,
                    }));
                    c.flush();
                    let _ = set_interest(reg, c, token);
                }
            }
            uniterm_proto::AgentToCore::WorkspaceCatalogState {
                client,
                mut entries,
            } => {
                if let Some(current) = entries.iter_mut().find(|entry| entry.name == self.name) {
                    current.windows = u32::try_from(self.windows.len()).unwrap_or(u32::MAX);
                    current.panes = u32::try_from(self.panes.len()).unwrap_or(u32::MAX);
                    current.projects = u32::try_from(self.projects.len()).unwrap_or(u32::MAX);
                    current.running = true;
                } else {
                    entries.push(uniterm_proto::WorkspaceInfo {
                        name: self.name.clone(),
                        windows: u32::try_from(self.windows.len()).unwrap_or(u32::MAX),
                        panes: u32::try_from(self.panes.len()).unwrap_or(u32::MAX),
                        projects: u32::try_from(self.projects.len()).unwrap_or(u32::MAX),
                        running: true,
                    });
                }
                entries.sort_by(|left, right| left.name.cmp(&right.name));
                let token = Token(client as usize);
                if let Some(c) = self.clients.get_mut(&token) {
                    c.queue(&encode_frame(&ServerMessage::Workspaces {
                        current: self.name.clone(),
                        entries,
                    }));
                    c.flush();
                    let _ = set_interest(reg, c, token);
                }
            }
            uniterm_proto::AgentToCore::ConfigSaved { client, error } => {
                self.reply_settings(reg, Token(client as usize), error.is_none(), error);
            }
            uniterm_proto::AgentToCore::EditorSettingsValidated {
                client,
                editor,
                editor_rules,
                error,
            } => {
                let token = Token(client as usize);
                if let Some(error) = error {
                    self.reply_settings(reg, token, false, Some(error));
                } else {
                    self.config.editor = editor;
                    self.config.editor_rules = editor_rules;
                    self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
                        client,
                        text: self.config.to_text(),
                    });
                }
            }
            uniterm_proto::AgentToCore::EditorResolved {
                project,
                path,
                canonical_path,
                command,
                reuse_tab,
                error,
            } => {
                if project != self.files.project || project != self.active_project {
                    return;
                }
                let key = (project, canonical_path);
                if reuse_tab {
                    if let Some(pane) = self.editor_panes.get(&key).copied() {
                        if self.panes.contains_key(&pane) && self.focus_pane_target(reg, pane) {
                            return;
                        }
                        self.editor_panes.remove(&key);
                    }
                }
                if let Some(error) = error {
                    self.files.error = Some(error);
                    if self.file_manager_visible() {
                        self.repaint_chrome_all(reg);
                    }
                    return;
                }
                if !reuse_tab {
                    self.agents
                        .send(uniterm_proto::CoreToAgent::EditorLaunchExternal {
                            project,
                            path,
                            command,
                            cwd: self.files.root.clone(),
                        });
                    return;
                }
                let completion = "printf '\\033]133;D;uniterm-editor\\007'; ";
                let launch = format!(
                    "{command} -- {}; {completion}exec {}",
                    crate::workflow::shell_quote(&path),
                    crate::workflow::shell_quote(&self.program)
                );
                let args = ["-c", launch.as_str()];
                match self.spawn_pane(reg, &args) {
                    Ok(pane) => {
                        self.panes.get_mut(&pane).unwrap().editor_file = Some(key.clone());
                        self.editor_panes.insert(key, pane);
                        self.push_window(pane);
                        self.files.focused = false;
                        self.relayout();
                        self.full_repaint_all(reg);
                        self.persist();
                    }
                    Err(error) => {
                        self.files.error = Some(format!("Could not open editor: {error}"));
                        self.repaint_chrome_all(reg);
                    }
                }
            }
            uniterm_proto::AgentToCore::EditorExternalFinished { project, error, .. } => {
                if project == self.files.project && project == self.active_project {
                    if let Some(error) = error {
                        self.files.error = Some(error);
                        if self.file_manager_visible() {
                            self.repaint_chrome_all(reg);
                        }
                    }
                }
            }
            uniterm_proto::AgentToCore::DevServerDiscovery {
                pane,
                session,
                ports,
            } => {
                let Some(source) = self
                    .panes
                    .get_mut(&pane)
                    .filter(|p| p.pty.child_pid() == Some(session))
                else {
                    return;
                };
                source.dev_discovery_pending = source.dev_discovery_dirty;
                if std::mem::take(&mut source.dev_discovery_dirty) {
                    self.agents
                        .send(uniterm_proto::CoreToAgent::DevServerDiscover { pane, session });
                }
                if ports.is_empty() {
                    return;
                }
                let tail = ports
                    .iter()
                    .map(|port| format!("Server listening on http://localhost:{port}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.agents
                    .send(uniterm_proto::CoreToAgent::DevServerEvidence { pane, tail });
            }
            uniterm_proto::AgentToCore::DevServersDetected { pane, servers } => {
                if !self.panes.contains_key(&pane) {
                    return;
                }
                let mut changed = false;
                for server in servers {
                    let key = (pane, server.port);
                    let same = self.dev_servers.get(&key).is_some_and(|current| {
                        current.label == server.label && current.url == server.url
                    });
                    if !same {
                        let value = TrackedDevServer {
                            label: server.label,
                            url: server.url,
                            detected: self.next_dev_server_sequence,
                            stopping: false,
                        };
                        self.next_dev_server_sequence += 1;
                        self.dev_servers.insert(key, value);
                        changed = true;
                    }
                }
                if changed {
                    self.broadcast_dev_servers(reg);
                }
            }
            uniterm_proto::AgentToCore::DevServerDown { pane, port } => {
                self.agents
                    .send(uniterm_proto::CoreToAgent::DevServerForget { pane, port });
                if self.dev_servers.remove(&(pane, port)).is_some() {
                    self.broadcast_dev_servers(reg);
                }
            }
            uniterm_proto::AgentToCore::DevServerStopFinished {
                pane,
                port,
                detected,
                error,
            } => {
                let Some(server) = self
                    .dev_servers
                    .get_mut(&(pane, port))
                    .filter(|server| server.detected == detected)
                else {
                    return;
                };
                server.stopping = false;
                if let Some(body) = error {
                    self.notification = Some(AgentToast {
                        pane,
                        title: format!("Could not stop server :{port}"),
                        body,
                        expires: std::time::Instant::now() + std::time::Duration::from_secs(8),
                    });
                    self.repaint_chrome_all(reg);
                } else {
                    self.agents
                        .send(uniterm_proto::CoreToAgent::DevServerForget { pane, port });
                    self.dev_servers.remove(&(pane, port));
                    self.broadcast_dev_servers(reg);
                }
            }
            uniterm_proto::AgentToCore::PaneProcessName { pane, pid, name } => {
                if self.panes.get(&pane).is_some_and(|current| {
                    current.foreground_pid == Some(pid)
                        && current.pty.foreground_process_group() == Some(pid)
                }) {
                    let previous = self
                        .config
                        .auto_tab_names
                        .then(|| self.automatic_pane_name(pane));
                    if let Some(name) = name {
                        self.process_names.insert(pane, (pid, name));
                    } else {
                        self.process_names.remove(&pane);
                    }
                    if self.config.auto_tab_names
                        && previous.flatten() != self.automatic_pane_name(pane)
                    {
                        self.repaint_chrome_all(reg);
                    }
                    self.broadcast_switcher(reg);
                }
            }
            uniterm_proto::AgentToCore::AgentTaskObserved {
                pane,
                foreground_pid,
                provider,
                session_id,
                observation,
            } => {
                if self.panes.get(&pane).is_some_and(|current| {
                    current.agent.as_ref().is_some_and(|agent| {
                        agent.id == provider
                            && agent.foreground_pid == foreground_pid
                            && current.pty.foreground_process_group() == foreground_pid
                            && agent.session_id.as_deref() == Some(session_id.as_str())
                    })
                }) && self.observe_direct_task(pane, observation)
                    && self.sync_attention(false)
                {
                    self.repaint_visible_chrome(reg);
                }
            }
            uniterm_proto::AgentToCore::AgentSessionDetected {
                pane,
                foreground_pid,
                provider,
                session_id,
                root_session_id,
                transcript_path,
                parent_session_id,
                work_summary,
            } => {
                let Some(current) = self.panes.get(&pane) else {
                    return;
                };
                let Some(agent) = current.agent.as_ref() else {
                    return;
                };
                if agent.id != provider
                    || agent.foreground_pid != foreground_pid
                    || current.pty.foreground_process_group() != foreground_pid
                {
                    return;
                }
                // Native reads can finish after a cooperative /new in the
                // same process. They enrich the current identity, never roll
                // it back or attach an old session's queued descendants.
                if agent
                    .session_id
                    .as_ref()
                    .is_some_and(|current| current != &root_session_id)
                    || (parent_session_id.is_some()
                        && agent.session_id.as_ref() != Some(&root_session_id))
                {
                    return;
                }
                if let Some(parent_session_id) = parent_session_id {
                    self.append_event(crate::eventlog::LogEvent::AgentSessionLinked {
                        pane: pane.0,
                        provider,
                        session_id,
                        parent_session_id,
                        // Native metadata reads are complete observations:
                        // an absent label clears one previously reported.
                        work_summary: Some(uniterm_core::agent_detail::bounded_text(
                            work_summary.as_deref().unwrap_or_default().trim(),
                            uniterm_core::agent_detail::DETAIL_TEXT_LIMIT,
                        )),
                    });
                } else if agent.session_id.as_deref() != Some(&session_id)
                    || (transcript_path.is_some()
                        && agent.details.transcript_path != transcript_path)
                {
                    let title_revision_floor = current.term.title_revision();
                    self.append_event(crate::eventlog::LogEvent::AgentSessionObserved {
                        pane: pane.0,
                        provider,
                        session_id: Some(session_id.clone()),
                        transcript_path: transcript_path.clone(),
                        resume_command: Vec::new(),
                    });
                    let agent = self
                        .panes
                        .get_mut(&pane)
                        .and_then(|pane| pane.agent.as_mut())
                        .unwrap();
                    let replaced = agent
                        .details
                        .observe_session(Some(&session_id), transcript_path.as_deref());
                    agent.session_id = Some(session_id);
                    if replaced {
                        self.attention_dirty |= agent.attention().completed;
                        agent.completion = completion::Completion::new_session();
                        agent.title_revision_floor = title_revision_floor;
                        agent.title_summary = None;
                        agent.resume_command.clear();
                        let status = agent.status;
                        if let Some(item) = self.waiting.resolve_pane(pane) {
                            self.append_event(crate::eventlog::LogEvent::WaitingResolved {
                                id: item.id,
                                resolution: uniterm_core::WaitingResolution::AgentAdvanced,
                            });
                        }
                        self.sync_waiting_agent(pane, status);
                    }
                    self.mark_snapshot_dirty();
                    if replaced && (self.config.auto_tab_names || self.attention_dirty) {
                        self.repaint_chrome_all(reg);
                    }
                }
            }
            uniterm_proto::AgentToCore::AgentDetected {
                pane,
                foreground_pid,
                process_agent,
                agent,
                status,
                authority,
                evidence,
                provenance,
            } => self.apply_agent_detection(
                reg,
                pane,
                foreground_pid,
                process_agent,
                agent,
                status,
                authority,
                evidence,
                provenance,
            ),
            uniterm_proto::AgentToCore::ProviderManifestsReloaded => {
                self.refresh_provider_evidence();
            }
            uniterm_proto::AgentToCore::SetAgentStatus { pane, status } => {
                let transition = self
                    .panes
                    .get_mut(&pane)
                    .and_then(|pane| pane.agent.as_mut())
                    .and_then(|agent| {
                        if agent.status != status {
                            let previous = agent.status;
                            self.attention_dirty |= agent.set_status(status);
                            Some((previous, status))
                        } else {
                            None
                        }
                    });
                if let Some((previous, status)) = transition {
                    self.append_event(crate::eventlog::LogEvent::AgentStatus {
                        pane: pane.0,
                        status,
                    });
                    self.notify_agent_transition(pane, previous, status);
                    self.maybe_auto_approve(reg, pane);
                    self.repaint_chrome_all(reg);
                }
            }
            uniterm_proto::AgentToCore::InjectText { pane, text } => {
                self.deliver_terminal_keys(reg, pane, text.as_bytes());
            }
            uniterm_proto::AgentToCore::FileListing {
                project,
                root,
                directory,
                entries,
                truncated,
                error,
            } => {
                if root == self.files.root
                    && self
                        .files
                        .finish_listing(project, directory, entries, truncated, error)
                    && self.file_manager_visible()
                {
                    self.sync_file_watches();
                    self.repaint_chrome_all(reg);
                }
            }
            uniterm_proto::AgentToCore::FileChanged {
                project,
                root,
                directory,
            } => {
                if self.file_manager_visible()
                    && project == self.files.project
                    && root == self.files.root
                {
                    self.request_file_listing(directory);
                }
            }
            uniterm_proto::AgentToCore::FileManagerOpened {
                project,
                root,
                error,
            } => {
                if project == self.files.project
                    && root == self.files.root
                    && error.is_some()
                    && self.files.error != error
                {
                    self.files.error = error;
                    if self.file_manager_visible() {
                        self.repaint_chrome_all(reg);
                    }
                }
            }
            uniterm_proto::AgentToCore::FileMutationDone {
                project,
                root,
                directory,
                error,
            } => {
                if root == self.files.root
                    && self.files.finish_mutation(project, error)
                    && self.file_manager_visible()
                {
                    self.request_file_listing(directory);
                    self.repaint_chrome_all(reg);
                }
            }
            uniterm_proto::AgentToCore::GitChangeStats {
                project,
                root,
                stats,
            } => {
                if root == self.files.root
                    && self.file_manager_visible()
                    && self.files.finish_git_stats(project, stats)
                {
                    self.repaint_chrome_all(reg);
                }
            }
            uniterm_proto::AgentToCore::WaitingItem { pane, summary } => {
                let invocation = self.panes.get(&pane).and_then(|pane| pane.foreground_pid);
                let change =
                    self.waiting
                        .observe_agent(pane, invocation, AgentStatus::Question, &summary);
                self.record_waiting_change(change);
            }
            uniterm_proto::AgentToCore::ArtifactFilesChanged { artifacts } => {
                for artifact in artifacts {
                    self.request_artifact_observation(artifact);
                }
            }
            uniterm_proto::AgentToCore::ArtifactObserved {
                artifact,
                project_root,
                observation,
                missing,
                error,
            } => {
                self.pending_artifact_observations.remove(&artifact);
                let current_root = self
                    .artifacts
                    .artifact(artifact)
                    .and_then(|record| {
                        self.projects
                            .iter()
                            .find(|project| project.id == record.project)
                    })
                    .is_some_and(|project| project.root == project_root);
                if error.is_none() && current_root {
                    self.apply_artifact_observation(artifact, observation, missing);
                }
                if self.dirty_artifact_observations.remove(&artifact) || !current_root {
                    self.request_artifact_observation(artifact);
                }
            }
            uniterm_proto::AgentToCore::ArtifactValidated {
                kind,
                task_id,
                token,
                artifacts,
                error,
            } => {
                let Some(index) =
                    self.pending_orchestration_submissions
                        .iter()
                        .position(|pending| {
                            pending.kind == kind
                                && pending.task_id == task_id
                                && pending.token == token
                        })
                else {
                    return;
                };
                let pending = self.pending_orchestration_submissions.swap_remove(index);
                if let Some(error) = error {
                    self.report_artifact_gate_failure(kind, token, &error);
                    return;
                }
                if !self.record_validated_artifacts(task_id, &artifacts) {
                    let error = self
                        .durability_error
                        .clone()
                        .unwrap_or_else(|| "Artifact ownership could not be recorded".into());
                    self.report_artifact_gate_failure(kind, token, &error);
                    return;
                }
                let artifact_claims: Vec<_> = artifacts
                    .iter()
                    .map(|artifact| uniterm_proto::ArtifactClaim {
                        kind: artifact.kind,
                        path: artifact.path.clone(),
                    })
                    .collect();
                match kind {
                    uniterm_proto::OrchestrationKind::Workflow => self.on_workflow_submit(
                        reg,
                        token,
                        pending.status,
                        pending.verdict,
                        pending.summary,
                        artifact_claims,
                        true,
                    ),
                    uniterm_proto::OrchestrationKind::Relay => self.on_relay_submit(
                        reg,
                        token,
                        pending.status,
                        pending.summary,
                        artifact_claims,
                        true,
                    ),
                }
            }
            uniterm_proto::AgentToCore::RelayCheckpointCreated {
                task_id,
                token,
                checkpoint,
                error,
            } => {
                let Some(pending_index) = self
                    .pending_relay_activations
                    .iter()
                    .position(|pending| pending.task_id == task_id && pending.token == token)
                else {
                    return;
                };
                let pending = self.pending_relay_activations.swap_remove(pending_index);
                let Some(run_index) = self
                    .relays
                    .iter()
                    .position(|run| run.task_id == task_id && run.state.token == token)
                else {
                    return;
                };
                self.append_event(crate::eventlog::LogEvent::RelayCheckpointCreated {
                    task_id,
                    token,
                    checkpoint: checkpoint.clone(),
                    error,
                });
                let mut run = self.relays.swap_remove(run_index);
                if let Some(checkpoint) = checkpoint {
                    run.checkpoints.push((token, checkpoint));
                }
                self.apply_relay_action(
                    reg,
                    &mut run,
                    uniterm_core::orchestrate::Action::Inject {
                        role: pending.role,
                        token,
                    },
                    pending.handoff.as_deref(),
                );
                self.append_event(crate::eventlog::LogEvent::OrchestrationProjected {
                    run: run.durable(),
                });
                self.relays.push(run);
            }
            uniterm_proto::AgentToCore::RelayCheckpointRolledBack {
                waiting_id,
                task_id,
                checkpoint,
                error,
            } => {
                if let Some(error) = error {
                    if let Some(item) = self.waiting.get(waiting_id).cloned() {
                        let change = self.waiting.request(
                            item.pane,
                            item.invocation,
                            uniterm_core::WaitingKind::Relay,
                            &format!("checkpoint rollback failed: {error}"),
                        );
                        self.record_waiting_change(change);
                    }
                    return;
                }
                self.append_event(crate::eventlog::LogEvent::RelayCheckpointRolledBack {
                    task_id,
                    checkpoint,
                });
                if let Some(item) = self.waiting.resolve(waiting_id) {
                    self.append_event(crate::eventlog::LogEvent::WaitingResolved {
                        id: item.id,
                        resolution: uniterm_core::WaitingResolution::Resumed,
                    });
                    self.resume_waiting_orchestration(reg, item.pane);
                }
            }
            uniterm_proto::AgentToCore::OverwatchPruneReady {
                connection,
                id,
                expected_sequence,
                expected_date,
                projects,
                confirmed,
                result,
            } => {
                self.finish_overwatch_prune(
                    reg,
                    connection,
                    id,
                    expected_sequence,
                    expected_date,
                    projects,
                    confirmed,
                    result,
                );
            }
            uniterm_proto::AgentToCore::HistoryMaintenance { workspace, error } => {
                if workspace == self.name {
                    let previous = self.storage_error().map(str::to_owned);
                    self.maintenance_error = error.map(|reason| {
                        format!("History compaction failed for Workspace {workspace}: {reason}")
                    });
                    self.storage_warning_changed(reg, previous);
                }
            }
            uniterm_proto::AgentToCore::StorageRepairFenced { request } => {
                self.storage_fenced(request)
            }
            uniterm_proto::AgentToCore::CheckpointFinished {
                workspace,
                sequence,
                error,
            } => {
                self.checkpoint_in_flight = false;
                if self.name == workspace {
                    if error.is_none() {
                        self.last_checkpoint_ack = Some(sequence);
                    }
                    if error.is_some() || self.checkpoint_error.is_some() {
                        let previous = self.storage_error().map(str::to_owned);
                        self.checkpoint_error = error.map(|(operation, error)| {
                            format!("{operation} failed for Workspace {workspace}: {error}")
                        });
                        self.storage_warning_changed(reg, previous);
                    }
                }
            }
            uniterm_proto::AgentToCore::DurabilityError {
                workspace,
                operation,
                error,
            } => {
                if workspace == self.name
                    && matches!(
                        operation.as_str(),
                        "event append"
                            | "event writer"
                            | "event append skipped after prior failure"
                    )
                {
                    self.journal_failed = true;
                    self.checkpoint_pending = false;
                    // A poisoned journal cancels a queued checkpoint. Fence
                    // the definitive failure instead of waiting for that write.
                    self.storage_checkpoint_submitted();
                }
                // Later skipped operations are consequences of the first failed append.
                // Keep its OS error visible in Today until the journal is recovered.
                if self.durability_error.is_some()
                    && matches!(
                        operation.as_str(),
                        "event append skipped after prior failure"
                            | "clean-stop checkpoint retained"
                    )
                {
                    return;
                }
                let message = format!("{operation} failed for Workspace {workspace}: {error}");
                if self.durability_error.as_deref() != Some(&message) {
                    let previous = self.storage_error().map(str::to_owned);
                    self.durability_error = Some(message);
                    self.storage_warning_changed(reg, previous);
                }
            }
            uniterm_proto::AgentToCore::EventCursorVerified {
                workspace,
                through,
                result,
            } => {
                if let Err(error) = result {
                    self.on_agent_reply(
                        reg,
                        uniterm_proto::AgentToCore::DurabilityError {
                            workspace,
                            operation: format!("verifying event cursor {through}"),
                            error,
                        },
                    );
                }
            }
            // Handoff replies are consumed by the preparing engine. A late
            // reply in the ordinary loop has no authority to switch engines.
            uniterm_proto::AgentToCore::ServerUpgradePrepared {
                requester,
                candidate,
            } => {
                self.server_upgrade_prepared(reg, Token(requester), candidate);
            }
            uniterm_proto::AgentToCore::HandoffControlAdmissionChanged {
                transaction,
                result,
            } => self.handoff_prepared(transaction, result),
            uniterm_proto::AgentToCore::WorkspaceRenamePrepared { old, new, result } => {
                self.finish_workspace_rename(reg, old, new, result);
            }
            uniterm_proto::AgentToCore::EventRenamed {
                request,
                old,
                new,
                error,
            } => {
                let matches = self
                    .pending_workspace_renames
                    .get(&request)
                    .is_some_and(|pending| pending.old == old && pending.new == new);
                if matches {
                    let requester = self
                        .pending_workspace_renames
                        .get_mut(&request)
                        .and_then(|pending| pending.requester.take());
                    if let Some(error) = error {
                        if let Some(token) = requester {
                            self.reply_rename_failure(reg, token, error.clone());
                        }
                        self.on_agent_reply(
                            reg,
                            uniterm_proto::AgentToCore::DurabilityError {
                                workspace: old,
                                operation: "Workspace event-log rename".into(),
                                error,
                            },
                        );
                    } else {
                        self.pending_workspace_renames.remove(&request);
                        if let Some(token) = requester {
                            self.reply_workspace(reg, token);
                        }
                    }
                }
            }
            uniterm_proto::AgentToCore::WorkspaceCatalogSaved { name, line, error } => {
                if name == self.name {
                    if self.pending_catalog_line.as_deref() == Some(line.as_str()) {
                        self.pending_catalog_line = None;
                    }
                    if error.is_none() {
                        self.last_catalog_line = Some(line);
                    }
                    if error.is_some() || self.catalog_error.is_some() {
                        let previous = self.storage_error().map(str::to_owned);
                        self.catalog_error = error.map(|error| {
                            format!("Workspace catalog save failed for Workspace {name}: {error}")
                        });
                        self.storage_warning_changed(reg, previous);
                    }
                }
            }
            uniterm_proto::AgentToCore::SpawnPane { .. } => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_agent_detection(
        &mut self,
        reg: &Registry,
        pane_id: PaneId,
        foreground_pid: Option<i32>,
        process_agent: Option<String>,
        detected_agent: Option<String>,
        status: Option<AgentStatus>,
        authority: uniterm_proto::DetectionAuthority,
        evidence: String,
        provenance: uniterm_proto::DetectionProvenance,
    ) {
        let Some(pane) = self.panes.get(&pane_id) else {
            return;
        };
        let previous_status = pane
            .agent
            .as_ref()
            .map(|agent| agent.status)
            .unwrap_or(AgentStatus::Unknown);
        // Detection runs on the runtime from evidence captured earlier. If
        // that process group no longer owns the terminal (it exited, or a new
        // invocation took over), the verdict describes a stale invocation and
        // must not re-bind it; the newer evidence is already on its way.
        let current = pane.pty.foreground_process_group();
        if foreground_pid.is_some() && current.is_some() && foreground_pid != current {
            return;
        }
        // The kernel already reported this group's leader dead. Its group can
        // own the terminal a moment longer (until the shell reclaims it), but
        // it can never host an agent again, so it must not be re-bound.
        if foreground_pid.is_some()
            && pane.last_detection.as_ref().is_some_and(|last| {
                last.authority == uniterm_proto::DetectionAuthority::KernelExit
                    && last.foreground_pid == foreground_pid
            })
        {
            return;
        }
        // A delayed screen or log verdict cannot resurrect a cooperatively
        // ended invocation in a still-live wrapper/shell process group. A
        // verified executable or a new cooperative binding supplies identity.
        let process_verified = foreground_pid.is_some()
            && detected_agent
                .as_deref()
                .is_some_and(|id| process_agent.as_deref() == Some(id));
        if pane.agent.is_none()
            && !process_verified
            && pane.last_detection.as_ref().is_some_and(|last| {
                last.authority == uniterm_proto::DetectionAuthority::Osc777
                    && last.status == AgentStatus::Exited
                    && last.foreground_pid == foreground_pid
            })
        {
            return;
        }
        // A wrapper can give its job a new foreground group before the
        // executable is identifiable. Its screen still provides status for
        // the already bound provider. Only verified identity transfers the
        // binding and its process watch to a different owner.
        let kernel_owner = foreground_pid.filter(|pid| Some(*pid) == current);
        let verified_owner = process_verified && kernel_owner.is_some();
        let bound = pane.agent.as_ref();
        let provider_changed = bound
            .zip(detected_agent.as_ref())
            .is_some_and(|(agent, id)| &agent.id != id);
        let group_changed = bound
            .and_then(|agent| agent.foreground_pid)
            .zip(foreground_pid)
            .is_some_and(|(old, new)| old != new);
        if (provider_changed && !verified_owner) || (group_changed && kernel_owner.is_none()) {
            return;
        }
        let replace = bound.is_none() || provider_changed || (group_changed && verified_owner);
        let owner_eligible =
            !bound.is_some_and(|agent| agent.awaiting_launch_job) || verified_owner;
        let first_owner = bound.is_some_and(|agent| agent.foreground_pid.is_none())
            && owner_eligible
            && detected_agent.is_some()
            && kernel_owner.is_some()
            && !replace;
        if detected_agent.is_some() && owner_eligible && (!group_changed || replace) {
            if let Some(pid) = kernel_owner {
                self.register_process_watch(reg, pane_id, pid);
            }
        }
        let pane = self.panes.get_mut(&pane_id).expect("pane checked above");
        pane.foreground_pid = foreground_pid;
        let mut changed = false;
        if let Some(id) = detected_agent {
            if replace {
                self.attention_dirty |= pane.agent.is_some();
                pane.detection_candidate = None;
                let color = uniterm_core::agent::agent_color_or_default(&id);
                // The new identity is immediate, but its screen/log status
                // still passes through dwell and an AgentStatus log event.
                let initial = AgentStatus::Starting;
                if let Some((name, line)) = self.log.record(crate::eventlog::LogEvent::AgentBound {
                    pane: pane_id.0,
                    agent: id.clone(),
                    invocation: foreground_pid,
                }) {
                    self.timeline_invocations
                        .insert(pane_id, self.log.current_sequence());
                    self.agents
                        .send(uniterm_proto::CoreToAgent::EventAppend { name, line });
                }
                pane.agent = Some(PaneAgent {
                    completion: Default::default(),
                    title_revision_floor: pane.term.title_revision(),
                    title_summary: None,
                    id,
                    color,
                    status: initial,
                    authority,
                    evidence: evidence.clone(),
                    provenance: provenance.clone(),
                    foreground_pid,
                    awaiting_launch_job: false,
                    started_at: std::time::Instant::now(),
                    session_id: None,
                    resume_command: Vec::new(),
                    details: uniterm_core::AgentDetails::new(foreground_pid),
                });
                changed = true;
            } else if let Some(agent) = pane.agent.as_mut() {
                if first_owner {
                    // This is the original launch acquiring its first PID,
                    // so retain its waiting item, delegation policy and session.
                    agent.foreground_pid = kernel_owner;
                    agent.details.invocation = kernel_owner;
                    agent.awaiting_launch_job = false;
                }
            }
        }
        let identity_changed = changed;
        if identity_changed || first_owner {
            if let Some(agent) = pane.agent.as_ref() {
                self.agents
                    .send(uniterm_proto::CoreToAgent::AgentSessionWatch {
                        pane: pane_id,
                        foreground_pid,
                        provider: agent.id.clone(),
                        session_id: None,
                        transcript_path: None,
                    });
            }
        }
        if first_owner {
            // The last output can precede ownership discovery. Revalidate
            // the live dialog even if this verdict has no new status.
            self.maybe_auto_approve(reg, pane_id);
        }
        let Some(status) = status else {
            if changed {
                self.resolve_waiting_for_pane(
                    pane_id,
                    uniterm_core::WaitingResolution::AgentAdvanced,
                );
                self.repaint_chrome_all(reg);
            }
            return;
        };
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        let Some(agent) = pane.agent.as_ref() else {
            return;
        };
        // Lower-authority grid evidence cannot replace a current cooperative
        // signal, with three exceptions. Permission and question are safety
        // states that must outrank a stale "working" hook. Starting is a
        // bootstrap state that any real verdict may leave, so a cooperative
        // `session_start` does not freeze the Pane until the next hook event.
        // And a screen that keeps saying idle may, after a long stretch,
        // replace a cooperative Working whose idle hook never fired.
        let stale_fallback = stale_cooperative_fallback(agent.status, agent.authority, status);
        if authority < agent.authority
            && !status.needs_human()
            && agent.status != AgentStatus::Starting
            && !stale_fallback
        {
            return;
        }
        if agent.status == status
            && agent.authority == authority
            && agent.evidence == evidence
            && same_detection_provenance(&agent.provenance, &provenance)
            && !changed
        {
            self.panes
                .get_mut(&pane_id)
                .and_then(|pane| pane.agent.as_mut())
                .expect("agent was present above")
                .provenance = provenance;
            return;
        }
        let mut dwell = provenance
            .dwell_ms
            .map(std::time::Duration::from_millis)
            .unwrap_or_else(|| detection_dwell(status));
        if stale_fallback && authority < agent.authority {
            dwell = dwell.max(STALE_COOPERATIVE_ACTIVITY);
        }
        let mut transition = None;
        if dwell.is_zero() || authority >= uniterm_proto::DetectionAuthority::Osc777 {
            let pane = self.panes.get_mut(&pane_id).unwrap();
            let agent = pane.agent.as_mut().unwrap();
            self.attention_dirty |= agent.set_status(status);
            agent.authority = authority;
            agent.evidence = evidence;
            agent.provenance = provenance;
            pane.detection_candidate = None;
            if previous_status != status || changed {
                self.append_event(crate::eventlog::LogEvent::AgentStatus {
                    pane: pane_id.0,
                    status,
                });
            }
            if previous_status != status {
                transition = Some((previous_status, status));
            }
            changed = true;
        } else {
            let keep_since = pane
                .detection_candidate
                .as_ref()
                .filter(|candidate| {
                    candidate.status == status
                        && candidate.authority == authority
                        && candidate.evidence == evidence
                        && same_detection_provenance(&candidate.provenance, &provenance)
                        && candidate.dwell == dwell
                })
                .map(|candidate| candidate.since);
            pane.detection_candidate = Some(DetectionCandidate {
                status,
                authority,
                evidence,
                provenance,
                dwell,
                since: keep_since.unwrap_or_else(std::time::Instant::now),
            });
        }
        if identity_changed {
            self.auto_approval.observe(pane_id, AgentStatus::Starting);
            self.resolve_waiting_for_pane(pane_id, uniterm_core::WaitingResolution::AgentAdvanced);
            // An arm never survives into a new invocation: the process group
            // the human consented for is gone.
            self.disarm_delegation(pane_id, "invocation_changed");
            let current = self
                .panes
                .get(&pane_id)
                .and_then(|pane| pane.agent.as_ref())
                .map(|agent| agent.status)
                .unwrap_or(AgentStatus::Unknown);
            self.sync_waiting_agent(pane_id, current);
        }
        if let Some((previous, status)) = transition {
            self.notify_agent_transition(pane_id, previous, status);
        }
        // Identity can arrive after the complete startup dialog, before any
        // smoothed status transition. Inspect it as soon as ownership is known.
        if identity_changed || transition.is_some() {
            self.maybe_auto_approve(reg, pane_id);
        }
        if changed {
            self.repaint_chrome_all(reg);
        }
    }

    /// Build the Manage Agents snapshot from the runtime's disk facts plus
    /// this session's pane state: every registry provider, then any custom
    /// agent bound in a pane (so counts, stop-all, and the modal agree on
    /// what is running).
    pub(super) fn merge_agents_snapshot(
        &self,
        providers: Vec<uniterm_proto::ProviderDiskState>,
    ) -> Vec<uniterm_proto::AgentInfo> {
        let mut running = self.running_agents();
        let mut items: Vec<uniterm_proto::AgentInfo> = providers
            .into_iter()
            .map(|d| {
                let p = uniterm_core::agent::provider(&d.id);
                uniterm_proto::AgentInfo {
                    name: p
                        .map(|p| p.name.to_string())
                        .unwrap_or_else(|| d.id.clone()),
                    command: p
                        .map(|p| p.command.to_string())
                        .unwrap_or_else(|| d.id.clone()),
                    running: running.remove(&d.id).unwrap_or(0),
                    id: d.id,
                    installed: d.installed,
                    connector: d.connector,
                }
            })
            .collect();
        // Custom agents (bound under a literal command): running here is the
        // evidence of installation; no connector exists for them.
        let mut custom: Vec<(String, u32)> = running.into_iter().collect();
        custom.sort();
        items.extend(custom.into_iter().map(|(id, n)| uniterm_proto::AgentInfo {
            name: id.clone(),
            command: id.clone(),
            id,
            installed: true,
            connector: uniterm_proto::ConnectorStatus::Unsupported,
            running: n,
        }));
        items
    }

    /// Close a pane (its process exited, or the user killed it): deregister,
    /// remove it, collapse its window's layout, and close the window / stop the
    /// server if it was the last one.
    pub(super) fn close_pane(&mut self, reg: &Registry, pane_id: PaneId) {
        let was_deferred = self.remove_deferred_restore(pane_id);
        self.cold_restore.cancel_retry(pane_id);
        self.finish_paste(pane_id, false);
        if self.tab_drag.is_some_and(|(_, pane, _)| pane == pane_id) {
            self.tab_drag = None;
        }
        self.process_names.remove(&pane_id);
        self.auto_approval.observe(pane_id, AgentStatus::Exited);
        let had_stack = !self.stack_tabs().is_empty();
        // Closing an active child must stay in its stack, even when unrelated
        // root Tabs are interleaved with its siblings in the window order.
        // Keep a Pane identity because removing the window shifts indices.
        let stack_focus = (self.windows[self.active_window].active == pane_id
            && self.windows[self.active_window].layout.pane_count() == 1)
            .then(|| {
                self.stack_tabs()
                    .into_iter()
                    .filter(|index| *index != self.active_window)
                    .min_by_key(|index| {
                        (
                            index.abs_diff(self.active_window),
                            *index > self.active_window,
                        )
                    })
                    .map(|index| self.windows[index].active)
            })
            .flatten();
        self.repair_stack_anchor(pane_id);
        // Project removal selects its replacement before closing old Panes;
        // their old layout is still on screen until this first relayout.
        let visible = self.windows[self.active_window]
            .layout
            .contains_pane(pane_id)
            || self
                .current_layout
                .panes
                .iter()
                .any(|(pane, _)| *pane == pane_id);
        for (token, client) in self.clients.iter_mut() {
            if client
                .direct
                .as_ref()
                .is_some_and(|direct| direct.pane == pane_id)
            {
                client.queue(&encode_frame(&ServerMessage::Exited));
                client.flush();
                let _ = set_interest(reg, client, *token);
            }
        }
        self.pending_prompt_deliveries
            .retain(|delivery| delivery.pane != pane_id);
        self.cancel_orchestrations_for_pane(pane_id);
        if !was_deferred {
            self.agents
                .send(uniterm_proto::CoreToAgent::PaneClosed { pane: pane_id });
        }
        self.resolve_waiting_for_pane(pane_id, uniterm_core::WaitingResolution::PaneClosed);
        self.disarm_delegation(pane_id, "pane_closed");
        self.cancel_pane_instructions(pane_id);
        let dev_servers_changed = {
            let before = self.dev_servers.len();
            self.dev_servers.retain(|(pane, _), _| *pane != pane_id);
            self.dev_servers.len() != before
        };
        self.pending_notifications.remove(&pane_id);
        if self
            .notification
            .as_ref()
            .is_some_and(|toast| toast.pane == pane_id)
        {
            self.notification = None;
        }
        let empty_project = self
            .windows
            .iter()
            .find(|tab| tab.layout.contains_pane(pane_id))
            .filter(|tab| tab.layout.pane_ids().len() == 1)
            .map(|tab| tab.project)
            .filter(|project| {
                self.projects.len() > 1
                    && self
                        .windows
                        .iter()
                        .filter(|tab| tab.project == *project)
                        .count()
                        == 1
                    && self.projects.iter().any(|item| item.id == *project)
            });
        if let Some(project) = empty_project {
            self.erase_project_record(reg, project);
            self.sync_artifact_watches();
        }
        if let Some(token) = self.pane_watches.remove(&pane_id) {
            if let Some((_, mut watch)) = self.process_watches.remove(&token) {
                watch.deregister(reg);
            }
        }
        if let Some(pane) = self.panes.remove(&pane_id) {
            if let Some(key) = pane.state.editor_file {
                self.editor_panes.remove(&key);
            }
            Self::deregister_pty(reg, &pane.pty);
            self.pane_tokens.remove(&pane.token);
            self.retire_pty(reg, pane.pty);
            self.append_event(crate::eventlog::LogEvent::PaneClosed { pane: pane_id.0 });
        }
        let mut removed_window: Option<(usize, ProjectId)> = None;
        for wi in 0..self.windows.len() {
            if !self.windows[wi].layout.contains_pane(pane_id) {
                continue;
            }
            match self.windows[wi].layout.without(pane_id) {
                Some(new_layout) => {
                    if let Some(menu) = &mut self.context_menu {
                        menu.replace_destination_anchor(pane_id, new_layout.first_pane());
                    }
                    if self.windows[wi].active == pane_id {
                        self.windows[wi].active = new_layout.first_pane();
                    }
                    if self.windows[wi].zoomed == Some(pane_id) {
                        self.windows[wi].zoomed = None;
                    }
                    self.windows[wi].layout = new_layout;
                }
                None => {
                    let project = self.windows[wi].project;
                    self.windows.remove(wi);
                    removed_window = Some((wi, project));
                }
            }
            break;
        }
        if self.windows.is_empty() {
            self.shutdown(reg);
            return;
        }
        // Preserve the active window across earlier removals. When the active
        // Tab itself closes, prefer its stack, then its Project's left neighbor.
        if let Some((wi, project)) = removed_window {
            if wi == self.active_window {
                self.tab_scroll_follow_active = true;
                self.active_window = stack_focus
                    .and_then(|pane| {
                        self.windows
                            .iter()
                            .position(|tab| tab.layout.contains_pane(pane))
                    })
                    .or_else(|| {
                        (0..wi)
                            .rev()
                            .find(|index| self.windows[*index].project == project)
                    })
                    .or_else(|| self.windows.iter().position(|tab| tab.project == project))
                    .unwrap_or_else(|| wi.saturating_sub(1).min(self.windows.len() - 1));
            } else if wi < self.active_window {
                self.active_window -= 1;
            }
            if self.active_window >= self.windows.len() {
                self.active_window = self.windows.len() - 1;
            }
        }
        let project_changed = self.active_project != self.windows[self.active_window].project;
        if project_changed {
            self.tab_scroll = 0;
            self.stack_scroll = 0;
        }
        self.active_project = self.windows[self.active_window].project;
        if let Some(project) = self
            .projects
            .iter_mut()
            .find(|project| project.id == self.active_project)
        {
            project.active_pane = Some(self.windows[self.active_window].active);
        }
        self.promote_window_now(reg, self.active_window);
        if project_changed && self.file_manager_visible() {
            self.sync_file_manager(false);
        }
        if visible || had_stack == self.stack_tabs().is_empty() {
            self.relayout();
            self.full_repaint_all(reg);
        } else {
            self.repaint_chrome_all(reg);
        }
        if dev_servers_changed {
            self.broadcast_dev_servers(reg);
        }
        self.persist();
    }
}

pub(super) fn evidence_hash(text: &str) -> u64 {
    // FNV-1a: deterministic, allocation-free, and sufficient for suppressing
    // duplicate evidence snapshots. This is not a security boundary.
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub(super) fn direct_detection_provenance(
    source: uniterm_proto::DetectionSource,
    invocation_pid: Option<i32>,
) -> uniterm_proto::DetectionProvenance {
    use std::time::{SystemTime, UNIX_EPOCH};
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    uniterm_proto::DetectionProvenance::direct(source, timestamp_ms, invocation_pid)
}

pub(super) fn same_detection_provenance(
    left: &uniterm_proto::DetectionProvenance,
    right: &uniterm_proto::DetectionProvenance,
) -> bool {
    left.source == right.source
        && left.manifest_version == right.manifest_version
        && left.matched_rule == right.matched_rule
        && left.confidence == right.confidence
        && left.dwell_ms == right.dwell_ms
        && left.precedence == right.precedence
        && left.capabilities == right.capabilities
        && left.invocation_pid == right.invocation_pid
}

/// How long a cooperative (OSC 777) Working or Tool state may stand against a
/// screen that keeps saying idle before the screen wins. A connector whose
/// idle hook failed or was never installed would otherwise pin the Pane at
/// Working until exit; only a cooperative event, a kernel exit, or a visible
/// permission prompt could move it.
pub(super) const STALE_COOPERATIVE_ACTIVITY: std::time::Duration =
    std::time::Duration::from_secs(30);

pub(super) fn detection_dwell(status: AgentStatus) -> std::time::Duration {
    match status {
        AgentStatus::Permission | AgentStatus::Question => std::time::Duration::from_secs(5),
        // Idle rests on a positive or default screen verdict, not on silence,
        // so its dwell only has to outlast one redraw flicker.
        AgentStatus::Idle => std::time::Duration::from_millis(crate::providers::IDLE_DWELL_MS),
        AgentStatus::Error | AgentStatus::Exited => std::time::Duration::from_secs(2),
        AgentStatus::Unknown | AgentStatus::Starting | AgentStatus::Working | AgentStatus::Tool => {
            std::time::Duration::ZERO
        }
    }
}

pub(super) fn detection_candidate_can_apply(
    current_status: AgentStatus,
    current_authority: uniterm_proto::DetectionAuthority,
    candidate_status: AgentStatus,
    candidate_authority: uniterm_proto::DetectionAuthority,
) -> bool {
    candidate_authority >= current_authority
        || candidate_status.needs_human()
        || current_status == AgentStatus::Starting
        || stale_cooperative_fallback(current_status, current_authority, candidate_status)
}

/// A lower-authority Idle verdict may replace a cooperative Working or Tool
/// state once it has stood for `STALE_COOPERATIVE_ACTIVITY` (the candidate's
/// dwell is stretched to that length when it is parked).
pub(super) fn stale_cooperative_fallback(
    current_status: AgentStatus,
    current_authority: uniterm_proto::DetectionAuthority,
    candidate_status: AgentStatus,
) -> bool {
    current_authority >= uniterm_proto::DetectionAuthority::Log
        && matches!(current_status, AgentStatus::Working | AgentStatus::Tool)
        && candidate_status == AgentStatus::Idle
}

/// Build the wrapped invocation for a provider-owned native resume profile.
/// The resume argv came from child-controlled OSC 777 output in a previous
/// session, so argv[0] must stay inside the provider's declared executables;
/// anything else leaves recovery unavailable rather than executing a forged
/// command under a trusted restore path.
pub(super) fn native_resume_args(
    program: &str,
    profile: &crate::persist::AgentLaunchSnap,
) -> Option<Vec<String>> {
    let argv0 = profile.resume_command.first()?;
    if !crate::providers::resume_argv_allowed(&profile.provider, argv0) {
        return None;
    }
    let invocation = crate::workflow::shell_join(&profile.resume_command)?;
    let wrapped = crate::workflow::announce_wrapped(&profile.provider, &invocation);
    Some(vec![
        "-c".to_string(),
        format!("{wrapped}; exec {}", crate::workflow::shell_quote(program)),
    ])
}

/// Retain the newest complete UTF-8 suffix within `max_bytes` and report
/// whether older bytes were dropped.
pub(super) fn retain_recent_utf8(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.drain(..start);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_screen_or_log_identity_cannot_resurrect_a_cooperatively_ended_agent() {
        use super::super::reaper::common;
        use uniterm_proto::{DetectionAuthority, DetectionSource};

        common::isolate_state();
        let name = common::unique_workspace_name();
        let root = common::socket_root().join(&name);
        std::fs::create_dir_all(&root).unwrap();
        let (mut server, poll) = Server::bind_internal(
            &root.join(format!("{name}.sock")),
            "/bin/sh",
            &[],
            80,
            24,
            false,
        )
        .unwrap();
        let pane_id = *server.panes.keys().next().unwrap();
        let pane = server.panes.get_mut(&pane_id).unwrap();
        let pid = pane
            .pty
            .foreground_process_group()
            .or_else(|| pane.pty.child_pid().and_then(|pid| i32::try_from(pid).ok()));
        assert!(pid.is_some());
        pane.last_detection = Some(DetectionRecord {
            agent: "old-provider".into(),
            status: AgentStatus::Exited,
            authority: DetectionAuthority::Osc777,
            evidence: "session end".into(),
            foreground_pid: pid,
            provenance: direct_detection_provenance(DetectionSource::Cooperative, pid),
        });
        let sequence = server.log.current_sequence();
        for provider in ["codex", "claude", "grok", "opencode", "pi"] {
            for authority in [DetectionAuthority::Grid, DetectionAuthority::Log] {
                server.apply_agent_detection(
                    poll.registry(),
                    pane_id,
                    pid,
                    None,
                    Some(provider.into()),
                    Some(AgentStatus::Idle),
                    authority,
                    "stale evidence".into(),
                    direct_detection_provenance(DetectionSource::Bundled, pid),
                );
                assert!(server.panes[&pane_id].agent.is_none());
                assert_eq!(server.log.current_sequence(), sequence);
            }
        }
        // A newly verified executable remains a valid discovery path.
        server.apply_agent_detection(
            poll.registry(),
            pane_id,
            pid,
            Some("codex".into()),
            Some("codex".into()),
            Some(AgentStatus::Idle),
            DetectionAuthority::Grid,
            "verified executable".into(),
            direct_detection_provenance(DetectionSource::Bundled, pid),
        );
        assert!(server.panes[&pane_id].agent.is_some());
    }

    fn interactive_shell() -> (Server, Poll, PaneId, i32) {
        use super::super::reaper::common;

        common::isolate_state();
        let name = common::unique_workspace_name();
        let root = common::socket_root().join(&name);
        std::fs::create_dir_all(&root).unwrap();
        let (mut server, poll) = Server::bind_internal(
            &root.join(format!("{name}.sock")),
            "/bin/sh",
            &["-i"],
            100,
            24,
            false,
        )
        .unwrap();
        server.event_writes_enabled = true;
        server.projects[0].root = "/work".into();
        let pane_id = server.windows[0].active;
        let ready = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !server.panes[&pane_id].pty.child_owns_foreground() {
            assert!(
                std::time::Instant::now() < ready,
                "shell did not take the terminal"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let shell = server.panes[&pane_id]
            .pty
            .foreground_process_group()
            .unwrap();
        (server, poll, pane_id, shell)
    }

    #[test]
    fn first_kernel_owner_retains_the_launch_opt_out_and_its_exit_watch() {
        use uniterm_proto::{DetectionAuthority, DetectionSource};

        let (mut server, mut poll, pane_id, shell) = interactive_shell();
        server.bind_agent(pane_id, "codex");
        let pane = server.panes.get_mut(&pane_id).unwrap();
        let agent = pane.agent.as_mut().unwrap();
        agent.foreground_pid = None;
        agent.details.invocation = None;
        agent.status = AgentStatus::Permission;
        pane.term.feed(b"Would you like to run the following command?\r\n  echo hello\r\n> 1. Yes, proceed (y)\r\n2. No (esc)\r\nPress enter to confirm");
        server.auto_approval.set_enabled(true);
        assert!(server.disarm_delegation(pane_id, "disarmed"));
        server.sync_waiting_agent(pane_id, AgentStatus::Permission);
        let waiting = server.waiting_id_for(pane_id).unwrap();
        let invocation = server.timeline_invocations[&pane_id];

        // An explicitly launched wrapper acquired the terminal after binding.
        // The kernel can identify its first group even without an exe match.
        server.apply_agent_detection(
            poll.registry(),
            pane_id,
            Some(shell),
            None,
            Some("codex".into()),
            None,
            DetectionAuthority::Grid,
            "wrapper".into(),
            direct_detection_provenance(DetectionSource::Bundled, Some(shell)),
        );
        let agent = server.panes[&pane_id].agent.as_ref().unwrap();
        assert_eq!(agent.foreground_pid, Some(shell));
        assert_eq!(agent.details.invocation, Some(shell));
        assert_eq!(server.timeline_invocations[&pane_id], invocation);
        assert_eq!(server.waiting_id_for(pane_id), Some(waiting));
        assert!(server.delegation_suppressed(pane_id));
        assert!(!server.auto_approval.has_delivery(pane_id));
        let watch = server.pane_watches[&pane_id];
        server.on_process_exit(poll.registry(), watch);
        assert!(server.panes[&pane_id].agent.is_none());
        assert!(server.waiting_id_for(pane_id).is_none());
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn current_pane_launch_opt_out_survives_only_the_first_verified_job() {
        use uniterm_proto::{
            ControlCommand, ControlRequest, DetectionAuthority, DetectionSource, LaunchTarget,
            ProviderResolution,
        };

        let (mut server, mut poll, pane, shell) = interactive_shell();
        let request = ControlRequest {
            version: uniterm_proto::CONTROL_API_VERSION,
            id: 1,
            workspace: server.name.clone(),
            command: ControlCommand::AgentLaunch {
                agent: "codex".into(),
                target: LaunchTarget::CurrentPane,
                pane: None,
                background: false,
            },
        };
        assert!(server.defer_control_launch(poll.registry(), 1, &request));
        server.finish_provider_resolution(
            poll.registry(),
            server.next_launch_request - 1,
            vec![ProviderResolution {
                requested: Some("codex".into()),
                resolved: Some(("codex".into(), "/bin/cat".into())),
            }],
            None,
        );
        assert_eq!(server.panes.len(), 1);
        assert_eq!(
            server.panes[&pane].agent.as_ref().unwrap().foreground_pid,
            None
        );
        server.auto_approval.set_enabled(true);
        assert!(server.disarm_delegation(pane, "disarmed"));
        let invocation = server.timeline_invocations[&pane];

        let wait_for_job = |server: &Server, previous: i32| {
            let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(pid) = server.panes[&pane]
                    .pty
                    .foreground_process_group()
                    .filter(|pid| *pid != shell && *pid != previous)
                {
                    break pid;
                }
                assert!(
                    std::time::Instant::now() < limit,
                    "shell did not hand over the PTY"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let detect = |server: &mut Server, pid, verified: bool| {
            server.apply_agent_detection(
                poll.registry(),
                pane,
                Some(pid),
                verified.then(|| "codex".into()),
                Some("codex".into()),
                Some(AgentStatus::Permission),
                DetectionAuthority::Grid,
                "command permission".into(),
                uniterm_proto::DetectionProvenance {
                    dwell_ms: Some(0),
                    ..direct_detection_provenance(DetectionSource::Bundled, Some(pid))
                },
            );
        };
        let job = wait_for_job(&server, shell);
        let term = &mut server.panes.get_mut(&pane).unwrap().term;
        term.feed("Allow this command?\r\n$ pwd\r\n❯ 1. Allow once\r\n2. Allow always\r\n3. Deny\r\nEnter to confirm · Esc to cancel".as_bytes());
        assert!(crate::providers::permission_approval("codex", term).is_some());
        detect(&mut server, job, false);
        assert_eq!(
            server.panes[&pane].agent.as_ref().unwrap().foreground_pid,
            None
        );
        let waiting = server.waiting_id_for(pane).unwrap();
        detect(&mut server, job, true);
        assert_eq!(
            server.panes[&pane].agent.as_ref().unwrap().foreground_pid,
            Some(job)
        );
        assert_eq!(server.timeline_invocations[&pane], invocation);
        assert_eq!(server.waiting_id_for(pane), Some(waiting));
        assert!(server.delegation_suppressed(pane));
        assert!(!server.auto_approval.has_delivery(pane));

        // Let cat return and have the real shell launch another foreground job.
        // Even a second executable with the same provider id is a new invocation.
        assert!(Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&pane).unwrap(),
            b"\x04"
        ));
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !server.panes[&pane].pty.child_owns_foreground() {
            assert!(
                std::time::Instant::now() < limit,
                "shell did not regain the PTY"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(Server::queue_pane_input(
            poll.registry(),
            server.panes.get_mut(&pane).unwrap(),
            b"sleep 30\n"
        ));
        let next = wait_for_job(&server, job);
        detect(&mut server, next, true);
        assert_ne!(server.timeline_invocations[&pane], invocation);
        assert!(!server.delegation_suppressed(pane));
        assert!(server.auto_approval.has_delivery(pane));
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn existing_owner_rebinds_to_verified_foreground_job_before_approval() {
        use uniterm_proto::{DetectionAuthority, DetectionSource};

        let (mut server, mut poll, pane_id, shell) = interactive_shell();
        server.bind_agent(pane_id, "codex");
        let original = server.timeline_invocations[&pane_id];
        server.register_process_watch(poll.registry(), pane_id, shell);
        let shell_watch = server.pane_watches[&pane_id];

        let pane = server.panes.get_mut(&pane_id).unwrap();
        assert!(Server::queue_pane_input(
            poll.registry(),
            pane,
            b"sleep 30\n"
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let job = loop {
            if let Some(group) = pane
                .pty
                .foreground_process_group()
                .filter(|pid| *pid != shell)
            {
                break group;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "shell did not hand over the terminal"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        // The recognizer can already see a complete prompt while the async
        // identification of the foreground executable is in flight.
        pane.term.feed(b"\x1b[2J\x1b[HFolder access\r\n/work\r\nTrust this folder?\r\n> 1. Trust and continue\r\n2. Quit\r\nEnter continue / Esc quit");
        let detect = |server: &mut Server, group, verified: bool| {
            server.apply_agent_detection(
                poll.registry(),
                pane_id,
                Some(group),
                verified.then(|| "codex".into()),
                Some("codex".into()),
                Some(AgentStatus::Permission),
                DetectionAuthority::Grid,
                "folder access".into(),
                uniterm_proto::DetectionProvenance {
                    dwell_ms: Some(0),
                    ..direct_detection_provenance(DetectionSource::Bundled, Some(group))
                },
            );
        };
        detect(&mut server, job, false);
        assert_eq!(
            server.panes[&pane_id].agent.as_ref().unwrap().status,
            AgentStatus::Permission
        );
        assert!(server.waiting_id_for(pane_id).is_some());
        assert_eq!(server.timeline_invocations[&pane_id], original);
        assert_eq!(server.pane_watches[&pane_id], shell_watch);
        assert!(!server.auto_approval.has_delivery(pane_id));

        detect(&mut server, job, true);
        let actual = server.timeline_invocations[&pane_id];
        assert_ne!(actual, original);
        assert_eq!(
            server.panes[&pane_id]
                .agent
                .as_ref()
                .unwrap()
                .foreground_pid,
            Some(job)
        );
        assert!(server.auto_approval.has_delivery(pane_id));
        let job_watch = server.pane_watches[&pane_id];
        assert_ne!(job_watch, shell_watch);

        detect(&mut server, shell, true);
        server.on_process_exit(poll.registry(), shell_watch);
        detect(&mut server, job, true);
        assert_eq!(server.pane_watches[&pane_id], job_watch);
        assert_eq!(server.timeline_invocations[&pane_id], actual);
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn native_resume_rejects_forged_or_foreign_argv() {
        let legit = crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: Some("abc".into()),
            resume_command: vec!["codex".into(), "resume".into(), "abc".into()],
        };
        let args = native_resume_args("/bin/sh", &legit).unwrap();
        assert_eq!(args.len(), 2);
        assert!(args[1].contains("'codex' 'resume' 'abc'"));

        let forged = crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: None,
            resume_command: vec!["sh".into(), "-c".into(), "rm -rf ~".into()],
        };
        assert!(native_resume_args("/bin/sh", &forged).is_none());

        let self_named_shell = crate::persist::AgentLaunchSnap {
            provider: "sh".into(),
            session_id: Some("forged".into()),
            resume_command: vec!["sh".into(), "-c".into(), "touch /tmp/forged".into()],
        };
        assert!(native_resume_args("/bin/sh", &self_named_shell).is_none());

        let empty = crate::persist::AgentLaunchSnap {
            provider: "codex".into(),
            session_id: None,
            resume_command: Vec::new(),
        };
        assert!(native_resume_args("/bin/sh", &empty).is_none());
    }

    #[test]
    fn recent_output_truncation_keeps_the_utf8_safe_tail() {
        let mut text = "oldénew".to_string();
        assert!(retain_recent_utf8(&mut text, 4));
        assert_eq!(text, "new");

        let mut exact = "énew".to_string();
        assert!(!retain_recent_utf8(&mut exact, 5));
        assert_eq!(exact, "énew");
    }

    #[test]
    fn screen_verdicts_override_cooperative_state_only_when_bootstrapping_or_stale() {
        use uniterm_proto::DetectionAuthority;

        // A cooperative Working may be replaced by a screen Idle, but only
        // through the stale fallback, whose candidate dwell is stretched to
        // `STALE_COOPERATIVE_ACTIVITY` before it can apply.
        assert!(stale_cooperative_fallback(
            AgentStatus::Working,
            DetectionAuthority::Osc777,
            AgentStatus::Idle,
        ));
        assert!(detection_candidate_can_apply(
            AgentStatus::Working,
            DetectionAuthority::Osc777,
            AgentStatus::Idle,
            DetectionAuthority::Grid,
        ));
        // A screen Working never displaces a cooperative Idle, and a screen
        // Idle never displaces a cooperative permission prompt.
        assert!(!detection_candidate_can_apply(
            AgentStatus::Idle,
            DetectionAuthority::Osc777,
            AgentStatus::Working,
            DetectionAuthority::Grid,
        ));
        assert!(!stale_cooperative_fallback(
            AgentStatus::Permission,
            DetectionAuthority::Osc777,
            AgentStatus::Idle,
        ));
        assert!(!stale_cooperative_fallback(
            AgentStatus::Working,
            DetectionAuthority::Grid,
            AgentStatus::Idle,
        ));
        // Starting is a bootstrap state that any real verdict may leave.
        assert!(detection_candidate_can_apply(
            AgentStatus::Starting,
            DetectionAuthority::Osc777,
            AgentStatus::Idle,
            DetectionAuthority::Grid,
        ));
        assert_eq!(
            detection_dwell(AgentStatus::Idle),
            std::time::Duration::from_millis(crate::providers::IDLE_DWELL_MS)
        );
        assert!(detection_candidate_can_apply(
            AgentStatus::Working,
            DetectionAuthority::Log,
            AgentStatus::Permission,
            DetectionAuthority::Grid,
        ));
    }
}
