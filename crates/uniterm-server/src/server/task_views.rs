//! Task mutations, paginated projections and detail delivery to attached clients.

use super::*;

impl Server {
    /// Create a task, append it to the event log, and keep the projection.
    pub(super) fn create_task(&mut self, title: &str, status: uniterm_core::TaskStatus) -> u64 {
        let id = self.tasks.next_id();
        self.append_event(crate::eventlog::LogEvent::TaskCreated {
            id,
            title: title.to_string(),
            status,
        });
        self.tasks.insert(id, title, status);
        self.tasks.touch(id, self.log.current_sequence());
        id
    }

    pub(super) fn set_task_details(
        &mut self,
        id: u64,
        notes: &str,
        context: uniterm_core::tasks::TaskContext,
    ) {
        if self
            .tasks
            .get(id)
            .is_none_or(|task| task.notes == notes && task.context == context)
        {
            return;
        }
        self.append_event(crate::eventlog::LogEvent::TaskDetailsUpdated {
            id,
            notes: notes.to_string(),
            context: context.clone(),
        });
        self.tasks.set_details(id, notes, context);
        self.index_task_owner(id);
        self.tasks.touch(id, self.log.current_sequence());
    }

    /// Materialize only one selected task, never lifetime history.
    pub(super) fn task_detail(&self, id: u64) -> Option<uniterm_proto::TaskEntry> {
        let t = self.tasks.get(id)?;
        let run = self
            .run_graph
            .run_for_task(id)
            .and_then(|id| self.run_entry(id));
        let project = run.as_ref().map(|r| r.project).or(t.context.project);
        let panes = run
            .as_ref()
            .map(|r| r.panes.clone())
            .unwrap_or_else(|| t.context.pane.into_iter().collect());
        let agents: Vec<_> = panes
            .into_iter()
            .filter_map(|pane| self.fleet_entry(pane))
            .filter(|agent| {
                run.as_ref().is_some_and(|run| agent.run == Some(run.id))
                    || (t.context.pane == Some(agent.pane_id)
                        && t.context.invocation.is_some()
                        && self.timeline_invocations.get(&agent.pane_id).copied()
                            == t.context.invocation)
            })
            .collect();
        let waiting = self
            .waiting_snapshot()
            .into_iter()
            .filter(|item| {
                agents.iter().any(|a| a.waiting == Some(item.id))
                    || run
                        .as_ref()
                        .is_some_and(|r| !r.status.terminal() && r.panes.contains(&item.pane))
            })
            .collect();
        Some(uniterm_proto::TaskEntry {
            id: t.id,
            title: t.title.clone(),
            status: t.status,
            notes: t.notes.clone(),
            context: t.context.clone(),
            updated: t.updated,
            project_name: self
                .projects
                .iter()
                .find(|p| Some(p.id) == project)
                .map(|p| p.name.clone()),
            active_project: project == Some(self.active_project),
            artifacts: run
                .as_ref()
                .map(|r| self.artifact_snapshot(None, Some(r.id), false))
                .unwrap_or_default(),
            run,
            agents,
            waiting,
        })
    }

    pub(super) fn task_project(&self, task: &uniterm_core::Task) -> Option<ProjectId> {
        self.run_graph
            .run_for_task(task.id)
            .and_then(|id| self.run_graph.run(id))
            .map(|run| run.project)
            .or(task.context.project)
    }

    /// Filtering reads durable text by reference; only bounded summaries are cloned.
    pub(super) fn task_page(
        &self,
        query: &uniterm_proto::TaskQuery,
    ) -> (
        Vec<uniterm_proto::TaskEntry>,
        usize,
        uniterm_proto::TaskQuery,
    ) {
        let search = query.search.to_lowercase();
        let mut tasks: Vec<_> = self
            .tasks
            .ordered()
            .into_iter()
            .filter(|t| {
                (!query.project_only || self.task_project(t) == Some(self.active_project))
                    && match query.filter {
                        1 => matches!(
                            t.status,
                            uniterm_core::TaskStatus::Doing | uniterm_core::TaskStatus::Blocked
                        ),
                        2 => t.status == uniterm_core::TaskStatus::Todo,
                        3 => t.status == uniterm_core::TaskStatus::Done,
                        _ => true,
                    }
                    && (search.is_empty()
                        || [
                            &t.title,
                            &t.notes,
                            t.context.prompt.as_deref().unwrap_or(""),
                            t.context.provider.as_deref().unwrap_or(""),
                        ]
                        .iter()
                        .any(|text| text.to_lowercase().contains(&search))
                        || t.context
                            .role_providers
                            .iter()
                            .any(|role| role.provider.to_lowercase().contains(&search))
                        || self
                            .run_graph
                            .run_for_task(t.id)
                            .and_then(|id| self.run_graph.run(id))
                            .is_some_and(|run| {
                                run.roles.iter().any(|id| {
                                    self.run_graph.role(*id).is_some_and(|role| {
                                        role.provider.to_lowercase().contains(&search)
                                    })
                                })
                            }))
            })
            .collect();
        if query.recent {
            tasks.sort_by_key(|t| std::cmp::Reverse((t.updated, t.id)));
        }
        let total = tasks.len();
        let mut query = query.clone();
        if let Some(index) = query
            .selected
            .and_then(|id| tasks.iter().position(|t| t.id == id))
        {
            query.offset = index / uniterm_proto::TASK_PAGE_SIZE * uniterm_proto::TASK_PAGE_SIZE;
        }
        query.offset = query.offset.min(
            total.saturating_sub(1) / uniterm_proto::TASK_PAGE_SIZE * uniterm_proto::TASK_PAGE_SIZE,
        );
        let short = |text: &str| text.chars().take(256).collect::<String>();
        let items = tasks
            .into_iter()
            .skip(query.offset)
            .take(uniterm_proto::TASK_PAGE_SIZE)
            .map(|t| {
                let project = self.task_project(t);
                uniterm_proto::TaskEntry {
                    id: t.id,
                    title: short(&t.title),
                    status: t.status,
                    notes: short(&t.notes),
                    context: uniterm_core::tasks::TaskContext {
                        project,
                        pane: t.context.pane,
                        invocation: t.context.invocation,
                        source_task: t.context.source_task,
                        provider: t.context.provider.as_deref().map(short),
                        ..Default::default()
                    },
                    updated: t.updated,
                    project_name: self
                        .projects
                        .iter()
                        .find(|p| Some(p.id) == project)
                        .map(|p| short(&p.name)),
                    active_project: project == Some(self.active_project),
                    run: None,
                    agents: Vec::new(),
                    artifacts: Vec::new(),
                    waiting: Vec::new(),
                }
            })
            .collect();
        (items, total, query)
    }

    pub(super) fn encoded_task_detail(&mut self, id: u64) -> Option<(u64, std::sync::Arc<[u8]>)> {
        let revision = self.log.current_sequence();
        if let Some((task, cached_revision, bytes)) = &self.task_detail_cache {
            if *task == id && *cached_revision == revision {
                return Some((revision, bytes.clone()));
            }
        }
        let task = self.task_detail(id)?;
        let bytes: std::sync::Arc<[u8]> =
            serde_json::to_vec(&task).expect("task serializes").into();
        self.task_detail_cache = Some((id, revision, bytes.clone()));
        Some((revision, bytes))
    }

    /// One immutable detail snapshot per client allows arbitrary old text without
    /// filling the output queue. The next chunk is sent only when requested.
    pub(super) fn reply_task_detail(
        &mut self,
        reg: &Registry,
        token: Token,
        id: u64,
        offset: usize,
        compose: bool,
    ) {
        if offset == 0 {
            let Some((revision, bytes)) = self.encoded_task_detail(id) else {
                self.reply_task_detail_error(reg, token, id, "Task no longer exists");
                return;
            };
            if let Some(client) = self.clients.get_mut(&token) {
                client.task_detail = Some((id, revision, compose, bytes));
                if !compose {
                    client.task_query.selected = Some(id);
                }
            }
        }
        if self.clients.get(&token).is_some_and(|client| {
            client
                .task_detail
                .as_ref()
                .is_none_or(|(task, _, _, bytes)| *task != id || offset > bytes.len())
        }) {
            self.reply_task_detail_error(
                reg,
                token,
                id,
                "Task detail transfer expired; select the task again",
            );
            return;
        }
        if let Some(client) = self.clients.get_mut(&token) {
            if let Some((_, revision, compose, bytes)) = &client.task_detail {
                let end = offset
                    .saturating_add(uniterm_proto::TASK_DETAIL_CHUNK_SIZE)
                    .min(bytes.len());
                let complete = end == bytes.len();
                let chunk = uniterm_proto::TaskDetailChunk {
                    id,
                    offset,
                    total: bytes.len(),
                    revision: *revision,
                    bytes: bytes[offset..end].to_vec(),
                    compose: *compose,
                };
                if complete {
                    client.task_detail = None;
                }
                client.queue(&encode_frame(&ServerMessage::TaskDetail { chunk }));
                client.flush();
                let _ = set_interest(reg, client, token);
            }
        }
    }

    pub(super) fn reply_task_detail_error(
        &mut self,
        reg: &Registry,
        token: Token,
        id: u64,
        error: &str,
    ) {
        if let Some(client) = self.clients.get_mut(&token) {
            client.task_detail = None;
            client.queue(&encode_frame(&ServerMessage::TaskDetailError {
                id,
                error: error.into(),
            }));
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    /// Opening Tasks subscribes to one bounded page until the modal closes.
    pub(super) fn reply_tasks(&mut self, reg: &Registry, token: Token) {
        let Some(query) = self.clients.get(&token).map(|c| c.task_query.clone()) else {
            return;
        };
        let (items, total, query) = self.task_page(&query);
        let bytes = encode_frame(&ServerMessage::Tasks {
            items,
            total,
            query: query.clone(),
            revision: self.log.current_sequence(),
        });
        if let Some(c) = self.clients.get_mut(&token) {
            c.task_query = query;
            c.last_tasks.clone_from(&bytes);
            c.queue(&bytes);
            c.flush();
            let _ = set_interest(reg, c, token);
        }
    }

    pub(super) fn flush_task_updates(&mut self, reg: &Registry) {
        if !std::mem::take(&mut self.tasks_dirty) {
            return;
        }
        // Identical subscriptions share one projection and one serialization.
        let queries: std::collections::HashSet<_> = self
            .clients
            .values()
            .filter(|c| c.tasks_subscribed)
            .map(|c| c.task_query.clone())
            .collect();
        for query in queries {
            let (items, total, actual) = self.task_page(&query);
            let bytes = encode_frame(&ServerMessage::Tasks {
                items,
                total,
                query: actual.clone(),
                revision: self.log.current_sequence(),
            });
            for (token, client) in &mut self.clients {
                if client.tasks_subscribed
                    && client.task_query == query
                    && client.last_tasks != bytes
                {
                    client.task_query = actual.clone();
                    client.last_tasks.clone_from(&bytes);
                    client.queue(&bytes);
                    client.flush();
                    let _ = set_interest(reg, client, *token);
                }
            }
        }
    }
}
