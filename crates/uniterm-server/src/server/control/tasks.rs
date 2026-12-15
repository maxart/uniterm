//! Tasks commands on the owning Workspace loop.

use super::*;

impl Server {
    pub(super) fn control_task_list(&mut self, call: &Call<'_>) -> ControlResponse {
        let mut items = Vec::new();
        let mut bytes = 0usize;
        for task in self.tasks.ordered() {
            let entry = self.task_detail(task.id).expect("indexed task exists");
            bytes =
                bytes.saturating_add(serde_json::to_vec(&entry).expect("task serializes").len());
            if bytes > 256 * 1024 {
                break;
            }
            items.push(entry);
        }
        if bytes > 256 * 1024 {
            ControlResponse::error(
                call.id,
                "result_too_large",
                "Use task_page for summaries and task_detail for exact selected data",
            )
        } else {
            ControlResponse::ok(
                call.id,
                ControlResult::Tasks {
                    total: items.len(),
                    items,
                    query: Default::default(),
                    revision: self.log.current_sequence(),
                },
            )
        }
    }

    pub(super) fn control_task_page(
        &mut self,
        call: &Call<'_>,
        query: uniterm_proto::TaskQuery,
    ) -> ControlResponse {
        let (items, total, query) = self.task_page(&query);
        ControlResponse::ok(
            call.id,
            ControlResult::Tasks {
                items,
                total,
                query,
                revision: self.log.current_sequence(),
            },
        )
    }

    pub(super) fn control_task_detail(
        &mut self,
        call: &Call<'_>,
        id: u64,
        offset: usize,
        revision: Option<u64>,
    ) -> ControlResponse {
        if revision.is_some_and(|r| r != self.log.current_sequence()) {
            ControlResponse::error(
                call.id,
                "stale_revision",
                "Task state changed; restart detail at offset zero",
            )
        } else if let Some((revision, bytes)) = self.encoded_task_detail(id) {
            if offset > bytes.len() {
                ControlResponse::error(
                    call.id,
                    "invalid_offset",
                    "detail offset exceeds its length",
                )
            } else {
                let end = offset
                    .saturating_add(uniterm_proto::TASK_DETAIL_CHUNK_SIZE)
                    .min(bytes.len());
                ControlResponse::ok(
                    call.id,
                    ControlResult::TaskDetail {
                        chunk: uniterm_proto::TaskDetailChunk {
                            id,
                            offset,
                            total: bytes.len(),
                            revision,
                            bytes: bytes[offset..end].to_vec(),
                            compose: false,
                        },
                    },
                )
            }
        } else {
            ControlResponse::error(call.id, "not_found", "Task does not exist")
        }
    }

    pub(super) fn control_task_start(
        &mut self,
        call: &Call<'_>,
        launch: uniterm_proto::TaskLaunchRequest,
    ) -> ControlResponse {
        match self.start_task(call.reg, launch) {
            Ok(id) => mutation(call.id, "task", Some(id), true, true),
            Err(error) => ControlResponse::error(call.id, "launch_refused", error),
        }
    }

    pub(super) fn control_task_notes(
        &mut self,
        call: &Call<'_>,
        id: u64,
        notes: String,
    ) -> ControlResponse {
        let found = self.tasks.get(id).is_some();
        if let Some(task) = self.tasks.get(id) {
            let context = task.context.clone();
            self.set_task_details(id, &notes, context);
        }
        mutation(call.id, "task", Some(id), found, found)
    }

    pub(super) fn control_task_create(
        &mut self,
        call: &Call<'_>,
        title: String,
    ) -> ControlResponse {
        let title = title.trim();
        let id =
            (!title.is_empty()).then(|| self.create_task(title, uniterm_core::TaskStatus::Todo));
        ControlResponse::ok(
            call.id,
            ControlResult::Mutation {
                resource: "task".into(),
                id,
                found: true,
                accepted: id.is_some(),
            },
        )
    }

    pub(super) fn control_task_set_status(
        &mut self,
        call: &Call<'_>,
        id: u64,
        status: uniterm_core::TaskStatus,
    ) -> ControlResponse {
        let found = self.tasks.get(id).is_some();
        let accepted = found;
        if self.tasks.get(id).is_some_and(|t| {
            t.status != status
                || t.context
                    .observed
                    .as_ref()
                    .is_some_and(|o| !o.manual_status)
        }) {
            self.append_event(crate::eventlog::LogEvent::TaskStatusChanged { id, status });
            self.tasks.set_status(id, status);
        }
        mutation(call.id, "task", Some(id), found, accepted)
    }

    pub(super) fn control_task_retitle(
        &mut self,
        call: &Call<'_>,
        id: u64,
        title: String,
    ) -> ControlResponse {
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
        mutation(call.id, "task", Some(id), found, accepted)
    }

    pub(super) fn control_task_delete(&mut self, call: &Call<'_>, id: u64) -> ControlResponse {
        let found = self.tasks.get(id).is_some();
        let accepted = found;
        if accepted {
            self.append_event(crate::eventlog::LogEvent::TaskDeleted { id });
            self.tasks.remove(id);
        }
        mutation(call.id, "task", Some(id), found, accepted)
    }

    pub(super) fn control_instruction_list(&mut self, call: &Call<'_>) -> ControlResponse {
        ControlResponse::ok(
            call.id,
            ControlResult::Instructions {
                workspace: self.name.clone(),
                items: self.instruction_snapshot(),
            },
        )
    }

    pub(super) fn control_instruction_add(
        &mut self,
        call: &Call<'_>,
        pane: PaneId,
        text: String,
    ) -> ControlResponse {
        let result = self.instruction_command(
            call.reg,
            crate::server::instruction::InstructionCommand::Add {
                pane,
                author: uniterm_core::InstructionAuthor::ControlApi,
                text,
            },
        );
        ControlResponse::ok(
            call.id,
            ControlResult::InstructionChanged {
                id: result.id,
                found: result.found,
                accepted: result.accepted,
                items: self.instruction_snapshot(),
            },
        )
    }

    pub(super) fn control_instruction_replace(
        &mut self,
        call: &Call<'_>,
        id: u64,
        text: String,
    ) -> ControlResponse {
        let result = self.instruction_command(
            call.reg,
            crate::server::instruction::InstructionCommand::Replace {
                id,
                author: uniterm_core::InstructionAuthor::ControlApi,
                text,
            },
        );
        ControlResponse::ok(
            call.id,
            ControlResult::InstructionChanged {
                id: result.id,
                found: result.found,
                accepted: result.accepted,
                items: self.instruction_snapshot(),
            },
        )
    }

    pub(super) fn control_instruction_cancel(
        &mut self,
        call: &Call<'_>,
        id: u64,
    ) -> ControlResponse {
        let result = self.instruction_command(
            call.reg,
            crate::server::instruction::InstructionCommand::Cancel { id },
        );
        ControlResponse::ok(
            call.id,
            ControlResult::InstructionChanged {
                id: result.id,
                found: result.found,
                accepted: result.accepted,
                items: self.instruction_snapshot(),
            },
        )
    }

    pub(super) fn control_instruction_send_now(
        &mut self,
        call: &Call<'_>,
        id: u64,
    ) -> ControlResponse {
        let result = self.instruction_command(
            call.reg,
            crate::server::instruction::InstructionCommand::SendNow { id },
        );
        ControlResponse::ok(
            call.id,
            ControlResult::InstructionChanged {
                id: result.id,
                found: result.found,
                accepted: result.accepted,
                items: self.instruction_snapshot(),
            },
        )
    }
}
