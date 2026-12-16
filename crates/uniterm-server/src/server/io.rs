//! Readiness-driven socket and PTY I/O for the core loop.
//!
//! Accepting clients, draining PTY and client reads within their budgets,
//! queueing pane input, and tearing panes and clients down all live here; the
//! loop itself stays in `server.rs`.

use super::*;

/// What one output batch leaves for the runtime's provider rules to read:
/// the live bottom rows and window title, plus who owns the foreground.
struct ScreenEvidence {
    foreground_pid: Option<i32>,
    process_changed: bool,
    tail: String,
    title: String,
    bound_agent: Option<String>,
}

pub(super) struct PendingPaste {
    pid: i32,
    started: std::time::Instant,
    expected: String,
    lines: usize,
    footer: String,
    pub(super) deadline: std::time::Instant,
    pub(super) reply: Option<(u64, u64, bool)>,
}

impl Server {
    /// Preserve an edge-triggered readable notification until runtime work
    /// drains. Writable sockets and the renderer continue making progress.
    fn runtime_read_ready(&mut self, token: Token, readable: bool) -> bool {
        if readable && self.agents.backpressured() {
            if !self.pending_reads.contains(&token) {
                self.pending_reads.push(token);
            }
            false
        } else {
            readable
        }
    }
    /// Only intentional, nonempty delivery to a real PTY enters the input
    /// history. Terminal replies, pointer motion and restore retries bypass it.
    pub(super) fn deliver_terminal_input(
        &mut self,
        id: PaneId,
        meaningful: bool,
        deliver: impl FnOnce(&mut Pane) -> bool,
    ) -> Option<bool> {
        let pane = self.panes.get_mut(&id)?;
        // Coalesce repeated Enter within one input batch. Only recovery
        // placeholders need a queue entry, even for rejected mixed input.
        let queued = pane.recovery.as_ref().is_some_and(|r| r.retry);
        let accepted = deliver(pane);
        if !queued && pane.recovery.as_ref().is_some_and(|r| r.retry) {
            self.cold_restore.request_retry(id);
        }
        if accepted
            && meaningful
            && self.event_writes_enabled
            && !self.journal_failed
            && pane.pty.registered_fd().is_some()
            && pane.recovery.is_none()
        {
            if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            {
                let minute = elapsed.as_secs() / 60;
                if pane.last_input_minute != Some(minute) {
                    pane.last_input_minute = Some(minute);
                    self.append_event(crate::eventlog::LogEvent::PaneMetadataSet {
                        pane: id.0,
                        // Older readers see deletion of an empty (invalid) metadata key.
                        key: String::new(),
                        value: String::new(),
                        observation: Some(crate::eventlog::PaneObservation::TerminalInput {
                            unix_minute: minute,
                        }),
                    });
                }
            }
        }
        Some(accepted)
    }

    pub(super) fn deliver_terminal_keys(
        &mut self,
        reg: &Registry,
        id: PaneId,
        bytes: &[u8],
    ) -> Option<bool> {
        self.deliver_terminal_input(id, !bytes.is_empty(), |pane| {
            Self::queue_pane_input(reg, pane, bytes)
        })
    }

    pub(super) fn queue_pane_paste(
        reg: &Registry,
        pane: &mut Pane,
        text: &str,
        submit: bool,
    ) -> bool {
        if pane.pending_paste.is_some() {
            return false;
        }
        let Some(agent) = pane.agent.as_ref().filter(|agent| {
            submit && !text.is_empty() && crate::providers::waits_for_pasted_draft(&agent.id)
        }) else {
            let bytes = paste_input(text, pane.term.bracketed_paste(), submit);
            return Self::queue_pane_input(reg, pane, &bytes);
        };
        let Some(pid) = agent.foreground_pid else {
            return false;
        };
        if agent.awaiting_launch_job || pane.pty.foreground_process_group() != Some(pid) {
            return false;
        }
        let started = agent.started_at;
        let Some(footer) = crate::providers::empty_draft_footer(&agent.id, &pane.term) else {
            return false;
        };
        let expected: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let lines = text.split('\n').count();
        if expected.is_empty() {
            return false;
        }
        let bytes = paste_input(text, pane.term.bracketed_paste(), false);
        if !Self::queue_pane_input(reg, pane, &bytes) {
            return false;
        }
        pane.pending_paste = Some(PendingPaste {
            pid,
            started,
            expected,
            footer,
            lines,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(3),
            reply: None,
        });
        true
    }

    pub(super) fn submit_visible_paste(&mut self, reg: &Registry, id: PaneId) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let Some(pending) = &pane.pending_paste else {
            return;
        };
        if std::time::Instant::now() >= pending.deadline
            || !pane.agent.as_ref().is_some_and(|a| {
                a.started_at == pending.started
                    && a.foreground_pid == Some(pending.pid)
                    && !a.awaiting_launch_job
            })
            || pane.pty.foreground_process_group() != Some(pending.pid)
        {
            self.finish_paste(id, false);
            return;
        }
        if pane.input_offset == pane.input.len()
            && !pane.term.synchronized_output()
            && pane.agent.as_ref().is_some_and(|a| {
                crate::providers::pasted_draft_visible(
                    &a.id,
                    &pane.term,
                    &pending.expected,
                    pending.lines,
                    &pending.footer,
                )
            })
        {
            let accepted = self
                .panes
                .get_mut(&id)
                .is_some_and(|pane| Self::write_pane_input(reg, pane, b"\r"));
            self.finish_paste(id, accepted);
        }
    }

    pub(super) fn finish_paste(&mut self, id: PaneId, accepted: bool) {
        let pending = self.panes.get_mut(&id).and_then(|p| p.pending_paste.take());
        if let Some((connection, request, tab)) = pending.and_then(|p| p.reply) {
            let result = if tab {
                uniterm_proto::ControlResult::Mutation {
                    resource: "pane".into(),
                    id: Some(id.0),
                    found: true,
                    accepted,
                }
            } else {
                uniterm_proto::ControlResult::PaneSent {
                    pane: id,
                    found: true,
                    accepted,
                }
            };
            let response = if accepted {
                uniterm_proto::ControlResponse::ok(request, result)
            } else {
                uniterm_proto::ControlResponse::error(request, "prompt_not_submitted", "Enter was canceled before submission. Inspect the current draft before retrying.")
            };
            self.agents
                .send(uniterm_proto::CoreToAgent::ControlResponse {
                    connection,
                    response,
                });
        }
    }

    /// Queue bytes for a pane's PTY, flushing immediately when the fd is
    /// writable. Returns false when the pane's pending-input queue is full:
    /// dropping input silently would corrupt any send-then-wait script, so
    /// the caller must surface the rejection instead of acknowledging it.
    pub(super) fn queue_pane_input(reg: &Registry, pane: &mut Pane, bytes: &[u8]) -> bool {
        let accepted = Self::write_pane_input(reg, pane, bytes);
        if accepted && !bytes.is_empty() {
            // Human typing or a competing raw send supersedes a pending Return.
            if let Some(pending) = &mut pane.pending_paste {
                pending.deadline = std::time::Instant::now();
            }
        }
        accepted
    }

    fn write_pane_input(reg: &Registry, pane: &mut Pane, bytes: &[u8]) -> bool {
        if let Some(recovery) = pane.recovery.as_mut() {
            // Human Enter, CLI submit, and control input share this path. Do
            // not forward any bytes to the childless recovery terminal.
            let retry = matches!(bytes.last(), Some(b'\r' | b'\n'));
            recovery.retry |= retry;
            // A keyboard batch can request a retry while also containing text
            // that no process received. A control sender must see that rejection.
            return retry && bytes.iter().all(|byte| matches!(byte, b'\r' | b'\n'));
        }
        let pending = pane.input.len().saturating_sub(pane.input_offset);
        if !pane_input_has_capacity(pending, bytes.len()) {
            return false;
        }
        if !bytes.is_empty() {
            // Echo or an application's response to input must not wait behind
            // the cadence of an earlier output burst. Keep an existing tail
            // deadline in case the application produces no response at all.
            pane.output_render.prioritize_input();
        }
        if pane.input_offset != 0 {
            pane.state.input.drain(..pane.state.input_offset);
            pane.input_offset = 0;
        }
        if pane.auto_name_enabled
            && pane.agent.is_none()
            && bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n'))
        {
            pane.process_name_probe =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(30));
        }
        pane.input.extend_from_slice(bytes);
        Self::flush_pane_input(reg, pane);
        true
    }

    pub(super) fn flush_pane_input(reg: &Registry, pane: &mut Pane) {
        let Some(fd) = pane.pty.registered_fd() else {
            return;
        };
        while pane.input_offset < pane.input.len() {
            match pane
                .pty
                .write_some(&pane.state.input[pane.state.input_offset..])
            {
                Ok(0) => break,
                Ok(n) => {
                    pane.input_offset += n;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    pane.input.clear();
                    pane.input_offset = 0;
                    break;
                }
            }
        }
        if pane.input_offset == pane.input.len() {
            pane.input.clear();
            pane.input_offset = 0;
        }
        let interest = if pane.input.is_empty() {
            Interest::READABLE
        } else {
            Interest::READABLE | Interest::WRITABLE
        };
        let _ = reg.reregister(&mut SourceFd(&fd), pane.token, interest);
    }

    /// Accept one bounded batch. Returning true keeps the event loop active
    /// until a possibly edge-triggered listener backlog has been fully drained.
    pub(super) fn on_accept(&mut self, reg: &Registry) -> bool {
        self.accept_blocked_at = None;
        self.accept_after_storage = self.storage_repair.is_some();
        if self.accept_after_storage {
            // The kernel retains the backlog. The storage acknowledgement
            // resumes this readiness edge after protecting upgrade slots.
            return false;
        }
        let mut accepted = 0;
        let mut retried_full_table = false;
        let mut borrowed_reserve = false;
        while accepted < MAX_ACCEPTS_PER_EVENT {
            let incoming = crate::admission::accept(&self.listener, || self.listener.accept());
            match incoming {
                Ok((stream, _)) => {
                    accepted += 1;
                    if self.clients.len() >= MAX_CLIENTS {
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    let first_request_deadline = std::mem::take(&mut borrowed_reserve).then(|| {
                        std::time::Instant::now() + crate::admission::FIRST_REQUEST_TIMEOUT
                    });
                    let _ = self.register_client(
                        reg,
                        stream,
                        ClientSession {
                            first_request_deadline,
                            ..ClientSession::default()
                        },
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    self.replenish_accept_reserve();
                    return false;
                }
                // An explicit update may be the connection that needs room.
                // Grow on the kernel's refusal and retry this edge once.
                Err(e) if e.raw_os_error() == Some(libc::EMFILE) => {
                    if !retried_full_table {
                        retried_full_table = true;
                        if self.grow_descriptor_limit() {
                            continue;
                        }
                        if self.accept_reserve.take().is_some() {
                            borrowed_reserve = true;
                            continue;
                        }
                    }
                    self.accept_blocked_at = Some(self.descriptor_usage());
                    return false;
                }
                Err(_) => return false,
            }
        }
        true
    }

    fn replenish_accept_reserve(&mut self) {
        use std::os::fd::AsFd as _;
        if self.accept_reserve.is_none() {
            self.accept_reserve = self.listener.as_fd().try_clone_to_owned().ok();
        }
    }

    pub(super) fn register_client(
        &mut self,
        reg: &Registry,
        mut stream: UnixStream,
        mut session: ClientSession,
    ) -> std::io::Result<Token> {
        session.validate()?;
        if let Some(direct) = &session.direct {
            if !self.panes.contains_key(&direct.pane)
                || direct.role.can_control()
                    && self.clients.values().any(|client| {
                        client.direct.as_ref().is_some_and(|owner| {
                            owner.pane == direct.pane && owner.role.can_control()
                        })
                    })
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unknown Pane or duplicate input controller in handoff",
                ));
            }
        }
        let token = Token(self.next_token);
        session.write_interest = session.out_offset < session.outbuf.len();
        if session.attached
            && session.write_interest
            && session.viewport_delivery == ViewportDelivery::Ready
        {
            session.viewport_delivery =
                ViewportDelivery::Waiting(std::time::Instant::now() + VIEWPORT_WRITE_TIMEOUT);
        }
        let interest = if session.write_interest {
            Interest::READABLE | Interest::WRITABLE
        } else {
            Interest::READABLE
        };
        reg.register(&mut stream, token, interest)?;
        self.next_token += 1;
        self.clients.insert(token, Client { stream, session });
        Ok(token)
    }

    /// Re-read every source whose budget ran out last iteration, in arrival
    /// order, before blocking again. A source may re-queue itself, but the
    /// other ready sources and rendering always get a turn in between, and
    /// the loop still blocks with no timeout once every queue is empty.
    pub(super) fn service_pending_reads(&mut self, reg: &Registry) {
        if self.agents.backpressured() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_reads);
        for token in pending {
            if self.pane_tokens.contains_key(&token) {
                self.on_pty(reg, token, true, false);
            } else if self.clients.contains_key(&token) {
                self.on_client(reg, token, true, false);
            }
        }
    }

    pub(super) fn on_pty(&mut self, reg: &Registry, token: Token, readable: bool, writable: bool) {
        let readable = self.runtime_read_ready(token, readable);
        let Some(&pane_id) = self.pane_tokens.get(&token) else {
            return;
        };
        let previous_name = self
            .config
            .auto_tab_names
            .then(|| self.automatic_pane_name(pane_id));
        let mut buf = [0u8; 65536];
        let mut got_output = false;
        let mut scrolled = false;
        let mut cwd_changed = false;
        let mut graph_title_changed = false;
        let mut eof = false;
        let mut read_budget_spent = false;
        let mut agent_changed = false;
        let mut agent_transitions = Vec::new();
        let mut cooperative_ready = false;
        let mut invocation_ended = false;
        let mut session_replaced = false;
        let mut invocation_changed = None;
        let mut refresh_waiting = false;
        let mut log_events: Vec<crate::eventlog::LogEvent> = Vec::new();
        let mut task_observations = Vec::new();
        let mut task_summaries = Vec::new();
        let mut clipboard_ops = Vec::new();
        let mut nested_input_changed = false;
        let mut evidence: Option<ScreenEvidence> = None;
        let mut dev_server_evidence: Option<String> = None;
        let mut discover_servers = None;
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            // The pending scroll count saturates at the viewport height.
            // Track the top line's identity to recognize new scrolling while
            // older damage is deferred, and let unrelated edits paint now.
            let scroll_origin = pane.term.grid().line_id(pane.term.grid().scrollback_len());
            let previous_title_revision = pane.term.title_revision();
            if writable {
                Self::flush_pane_input(reg, pane);
            }
            if readable {
                let mut read = 0usize;
                loop {
                    if read >= PTY_IO_BUDGET {
                        read_budget_spent = true;
                        break;
                    }
                    match pane.pty.read(&mut buf) {
                        Ok(0) => {
                            pane.pty.trace_read_end(None);
                            eof = true;
                            break;
                        }
                        Ok(n) => {
                            read += n;
                            pane.term.feed(&buf[..n]);
                            if let Some(copy) = pane.state.copy.as_mut() {
                                copy.sync_history(pane.term.grid());
                            }
                            got_output = true;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            pane.pty.trace_read_end(Some(&error));
                            eof = true;
                            break;
                        }
                    }
                }
            }
            scrolled = pane.term.grid().pending_scroll_up() != 0
                && scroll_origin != pane.term.grid().line_id(pane.term.grid().scrollback_len());
            // Answer any terminal queries the child emitted (DA/DSR/colour) by
            // writing the replies back to its PTY - otherwise querying shells
            // block until they time out.
            let responses = pane.term.take_responses();
            if !responses.is_empty() {
                Self::write_pane_input(reg, pane, &responses);
            }
            for payload in pane.term.take_clipboard_requests() {
                let mut osc = b"\x1b]52;".to_vec();
                osc.extend_from_slice(&payload);
                osc.push(0x07);
                clipboard_ops.push(osc);
            }
            // The file opener emits this boundary before returning to a shell.
            // Clear only the live invocation, without polling editor processes.
            for mark in pane.term.take_prompt_marks() {
                if mark == "D;uniterm-editor" {
                    if let Some(key) = pane.editor_file.take() {
                        self.editor_panes.remove(&key);
                    }
                }
            }
            // Apply OSC 777 agent events: bind the agent (id + colour) on first
            // sight, then track its reconciled status and invocation details.
            for ev in pane.term.take_agent_events() {
                let foreground = pane.pty.foreground_process_group();
                // Compatibility hooks may name another provider. They cannot
                // mutate or end the owning invocation; executable evidence on
                // the runtime corrects a provisional first hook binding.
                if pane.agent.as_ref().is_some_and(|agent| {
                    foreground == agent.foreground_pid
                        && ev.agent.as_deref().is_some_and(|id| id != agent.id)
                }) {
                    continue;
                }
                if ev.tool_completed || ev.cooperative_ready {
                    if pane.dev_discovery_pending {
                        pane.dev_discovery_dirty = true;
                    } else {
                        discover_servers = pane.pty.child_pid();
                        pane.dev_discovery_pending = discover_servers.is_some();
                    }
                }
                if let Some(parent_session_id) = ev.parent_session_id.as_ref() {
                    // Child hooks share the PTY. Their exit/idle events must
                    // never end or replace the owning agent's invocation.
                    let work_summary = ev.details.iter().find_map(|detail| match detail {
                        uniterm_core::AgentDetail::Summary { text } => Some(text.clone()),
                        _ => None,
                    });
                    if ev.status == Some(AgentStatus::Starting) || work_summary.is_some() {
                        if let (Some(provider), Some(session_id)) = (&ev.agent, &ev.session_id) {
                            if session_id != parent_session_id {
                                log_events.push(crate::eventlog::LogEvent::AgentSessionLinked {
                                    pane: pane_id.0,
                                    provider: provider.clone(),
                                    session_id: session_id.clone(),
                                    parent_session_id: parent_session_id.clone(),
                                    work_summary,
                                });
                            }
                        }
                    }
                    continue;
                }
                cooperative_ready |= ev.cooperative_ready;
                // A terminal status ends the binding: the agent closed and the
                // pane is back at a plain shell, so the fleet entry must leave.
                if ev.status == Some(AgentStatus::Exited) {
                    invocation_ended = true;
                    if let Some(agent) = pane.agent.take() {
                        self.attention_dirty |=
                            agent.attention() != projects::AgentAttention::default();
                        pane.last_detection = Some(DetectionRecord {
                            agent: agent.id,
                            status: AgentStatus::Exited,
                            authority: uniterm_proto::DetectionAuthority::Osc777,
                            evidence: "cooperative OSC 777 session end".into(),
                            foreground_pid: agent.foreground_pid,
                            provenance: direct_detection_provenance(
                                uniterm_proto::DetectionSource::Cooperative,
                                agent.foreground_pid,
                            ),
                        });
                        log_events
                            .push(crate::eventlog::LogEvent::AgentUnbound { pane: pane_id.0 });
                        agent_changed = true;
                    }
                    if !pane.launch_args.is_empty() {
                        log_events.push(crate::eventlog::LogEvent::PaneLaunchProfileCleared {
                            pane: pane_id.0,
                        });
                        pane.launch_args.clear();
                    }
                    continue;
                }
                let previous = pane
                    .agent
                    .as_ref()
                    .map(|agent| agent.status)
                    .unwrap_or(AgentStatus::Unknown);
                // A known invocation is never relabelled: an envelope seen
                // while another process group owns the terminal either starts
                // a new invocation (it reports a status) or is dropped.
                let other_group = pane.agent.as_ref().is_some_and(|agent| {
                    foreground.is_some()
                        && agent.foreground_pid.is_some()
                        && foreground != agent.foreground_pid
                });
                if let Some(id) = ev.agent.as_deref() {
                    // A new invocation is a first binding, another agent, or
                    // a status from a different process group.
                    let fresh = match pane.agent.as_ref() {
                        None => true,
                        Some(agent) => agent.id != id || other_group,
                    };
                    if fresh {
                        // A detail-only envelope (notification, loop) never
                        // creates a binding or a default status.
                        let Some(status) = ev.status else {
                            continue;
                        };
                        if pane.agent.is_some() {
                            // The earlier invocation's prompt can no longer be
                            // answered; retire it before the new one speaks,
                            // and reconcile the new invocation's own item even
                            // when its status equals the old one. Transitions
                            // queued earlier in this batch belong to the old
                            // invocation and must not create its items.
                            refresh_waiting = true;
                            agent_transitions.clear();
                            if let Some(item) = self.waiting.resolve_pane(pane_id) {
                                log_events.push(crate::eventlog::LogEvent::WaitingResolved {
                                    id: item.id,
                                    resolution: uniterm_core::WaitingResolution::AgentAdvanced,
                                });
                            }
                        }
                        log_events.push(crate::eventlog::LogEvent::AgentBound {
                            pane: pane_id.0,
                            agent: id.to_string(),
                            invocation: foreground,
                        });
                        self.attention_dirty |= pane.agent.is_some() || status.needs_human();
                        pane.agent = Some(PaneAgent {
                            completion: Default::default(),
                            title_revision_floor: pane.term.title_revision(),
                            title_summary: None,
                            id: id.to_string(),
                            color: uniterm_core::agent::agent_color_or_default(id),
                            status,
                            authority: uniterm_proto::DetectionAuthority::Osc777,
                            evidence: "cooperative OSC 777 event".into(),
                            provenance: direct_detection_provenance(
                                uniterm_proto::DetectionSource::Cooperative,
                                foreground,
                            ),
                            foreground_pid: foreground,
                            awaiting_launch_job: false,
                            // A new invocation is a new run in the rail.
                            started_at: std::time::Instant::now(),
                            session_id: None,
                            resume_command: Vec::new(),
                            details: uniterm_core::AgentDetails::new(foreground),
                        });
                    }
                }
                let Some(pa) = pane.state.agent.as_mut() else {
                    continue;
                };
                if ev.agent.as_deref().is_some_and(|id| id != pa.id) {
                    continue;
                }
                if ev.agent.is_none() && other_group {
                    continue;
                }
                if pa.foreground_pid.is_none()
                    && foreground.is_some()
                    && (!pa.awaiting_launch_job
                        || (ev.agent.as_deref() == Some(pa.id.as_str()) && ev.status.is_some()))
                {
                    // Anonymous details cannot identify the first job of an
                    // explicit launch into a shell that still owns the PTY.
                    pa.foreground_pid = foreground;
                    pa.details.invocation = foreground;
                    pa.awaiting_launch_job = false;
                }
                let provider = pa.id.clone();
                if ev.session_id.is_some()
                    || ev.transcript_path.is_some()
                    || !ev.resume_command.is_empty()
                {
                    log_events.push(crate::eventlog::LogEvent::AgentSessionObserved {
                        pane: pane_id.0,
                        provider: provider.clone(),
                        session_id: ev.session_id.clone(),
                        resume_command: ev.resume_command.clone(),
                        transcript_path: ev.transcript_path.clone(),
                    });
                    let replaced = pa
                        .details
                        .observe_session(ev.session_id.as_deref(), ev.transcript_path.as_deref());
                    if replaced {
                        session_replaced = true;

                        self.attention_dirty |= pa.attention().completed;
                        pa.completion = completion::Completion::new_session();
                        pa.title_revision_floor = pane.term.title_revision();
                        pa.title_summary = None;
                        // Same process, new native session: the old session's
                        // prompt is gone, so its waiting id must stop being
                        // answerable before any input could reach the Pane.
                        pa.resume_command.clear();
                        // Transitions queued earlier in this batch belong to
                        // the old session; the new one reconciles its own.
                        agent_transitions.clear();
                        refresh_waiting = true;
                        if let Some(item) = self.waiting.resolve_pane(pane_id) {
                            log_events.push(crate::eventlog::LogEvent::WaitingResolved {
                                id: item.id,
                                resolution: uniterm_core::WaitingResolution::AgentAdvanced,
                            });
                        }
                    }
                    pa.session_id.clone_from(&pa.details.session_id);
                    if !ev.resume_command.is_empty() {
                        pa.resume_command = ev.resume_command;
                    }
                }
                if let Some(s) = ev.status {
                    // An interrupted or stale turn can report idle too.
                    // A first turn id arriving at completion is not stale.
                    use uniterm_core::tasks::TaskObservation;
                    let suppress_completion = match &ev.task {
                        Some(TaskObservation::Interrupted { .. }) => true,
                        Some(TaskObservation::Finished { id: Some(id) })
                            if self.config.auto_track_tasks =>
                        {
                            self.task_owners
                                .get(&pane_id)
                                .and_then(|key| self.tasks.get(*key))
                                .filter(|task| {
                                    task.context.invocation
                                        == self.timeline_invocations.get(&pane_id).copied()
                                })
                                .and_then(|task| task.context.observed.as_ref())
                                .is_some_and(|old| {
                                    old.session_id == pa.session_id
                                        && old.prompt_id.as_ref() != Some(id)
                                        && (old.prompt_id.is_some() || old.prompt_ids.contains(id))
                                })
                        }
                        _ => false,
                    };
                    if s == AgentStatus::Idle && suppress_completion {
                        self.attention_dirty |= pa.status.needs_human();
                        pa.status = s;
                    } else {
                        self.attention_dirty |= pa.set_status(s);
                    }
                    pa.authority = uniterm_proto::DetectionAuthority::Osc777;
                    pa.evidence = "cooperative OSC 777 event".into();
                    pa.provenance = direct_detection_provenance(
                        uniterm_proto::DetectionSource::Cooperative,
                        pa.foreground_pid,
                    );
                    pa.details.observe_status(s);
                    log_events.push(crate::eventlog::LogEvent::AgentStatus {
                        pane: pane_id.0,
                        status: s,
                    });
                    if previous != s {
                        agent_transitions.push((previous, s));
                    }
                }
                if let Some(observation) = ev.task {
                    task_observations.push((
                        log_events.len(),
                        pa.details.invocation,
                        pa.session_id.clone(),
                        observation,
                    ));
                }
                let at_ms = wall_clock_ms();
                for detail in ev.details {
                    if matches!(detail, uniterm_core::AgentDetail::PermissionAsked { .. }) {
                        refresh_waiting = true;
                    }
                    if let uniterm_core::AgentDetail::Summary { text } = &detail {
                        task_summaries.push((
                            pa.details.invocation,
                            pa.session_id.clone(),
                            text.clone(),
                        ));
                    }
                    pa.details.apply(&detail, at_ms);
                    log_events.push(crate::eventlog::LogEvent::AgentDetail {
                        pane: pane_id.0,
                        invocation: pa.details.invocation,
                        detail,
                    });
                }
                agent_changed = true;
            }
            if got_output {
                graph_title_changed =
                    pane.agent.is_some() && pane.term.title_revision() != previous_title_revision;
                // Preserve observed work through transient activity titles for
                // Graph and navigation, independently of automatic Tab naming.
                if pane.term.title_revision() != previous_title_revision {
                    if let Some(agent) = pane
                        .state
                        .agent
                        .as_mut()
                        .filter(|agent| pane.term.title_revision() > agent.title_revision_floor)
                    {
                        let cwd = pane
                            .state
                            .cwd
                            .as_deref()
                            .and_then(Path::to_str)
                            .unwrap_or("");
                        if let Some(summary) = crate::providers::task_summary(
                            &agent.id,
                            pane.term.terminal_title(),
                            cwd,
                        ) {
                            agent.title_summary = Some(summary);
                        }
                    }
                }
                cwd_changed |=
                    update_working_directory(&mut pane.state.cwd, pane.term.reported_cwd());
                // Output volume is deliberately not state evidence. Keyboard
                // echo, a repainting footer, and a resize are all output, so
                // treating bytes as "working" marked idle agents busy while
                // the user typed. Output only decides when the screen and
                // title below are worth re-reading; the provider rules decide
                // the state, and no match means idle.
                let foreground = pane.pty.foreground_process_group();
                let process_changed = foreground != pane.foreground_pid;
                if process_changed
                    && pane.foreground_pid.is_some()
                    && pane.pty.child_owns_foreground()
                {
                    // Recover only after observing a foreground job return
                    // to the pane child. The first observation is not a
                    // return: that child may itself be an editor or pager,
                    // whose alternate screen and input modes must survive.
                    if pane.term.is_alt_screen() {
                        pane.term.recover_shell_screen();
                    } else {
                        pane.term.end_synchronized_output();
                    }
                }
                let tail = crate::providers::status_evidence(
                    &pane.term,
                    pane.agent.as_ref().map(|agent| agent.id.as_str()),
                );
                let title = pane.term.terminal_title().to_string();
                let hash = evidence_hash(&tail) ^ evidence_hash(&title).rotate_left(1);
                if process_changed || hash != pane.last_evidence_hash || agent_changed {
                    pane.foreground_pid = foreground;
                    if process_changed {
                        invocation_changed = Some(foreground);
                    }
                    pane.last_evidence_hash = hash;
                    evidence = Some(ScreenEvidence {
                        foreground_pid: foreground,
                        process_changed,
                        tail: tail.clone(),
                        title,
                        bound_agent: pane.agent.as_ref().map(|agent| agent.id.clone()),
                    });
                }
                let dev_tail = pane.term.recent_output_text(12);
                let dev_hash = evidence_hash(&dev_tail);
                if dev_hash != pane.last_dev_server_evidence_hash {
                    pane.last_dev_server_evidence_hash = dev_hash;
                    dev_server_evidence = Some(dev_tail);
                }
            }
            nested_input_changed = !pane.term.take_nested_input_changes().is_empty();
        }
        let mut task_observations = task_observations.into_iter().peekable();
        for (index, e) in log_events.into_iter().enumerate() {
            if let crate::eventlog::LogEvent::AgentSessionObserved {
                provider,
                session_id,
                transcript_path,
                ..
            } = &e
            {
                self.agents
                    .send(uniterm_proto::CoreToAgent::AgentSessionWatch {
                        pane: pane_id,
                        foreground_pid: self
                            .panes
                            .get(&pane_id)
                            .and_then(|pane| pane.agent.as_ref())
                            .and_then(|agent| agent.foreground_pid),
                        provider: provider.clone(),
                        session_id: session_id.clone(),
                        transcript_path: transcript_path.clone(),
                    });
            }
            self.append_event(e);
            while task_observations
                .peek()
                .is_some_and(|(at, ..)| *at <= index + 1)
            {
                let (_, process, session, observation) = task_observations.next().unwrap();
                if self
                    .panes
                    .get(&pane_id)
                    .and_then(|pane| pane.agent.as_ref())
                    .is_some_and(|agent| {
                        agent.details.invocation == process && agent.session_id == session
                    })
                {
                    self.observe_direct_task(pane_id, observation);
                }
            }
        }
        for (_, process, session, observation) in task_observations {
            if self
                .panes
                .get(&pane_id)
                .and_then(|pane| pane.agent.as_ref())
                .is_some_and(|agent| {
                    agent.details.invocation == process && agent.session_id == session
                })
            {
                self.observe_direct_task(pane_id, observation);
            }
        }
        for (process, session, summary) in task_summaries {
            if self
                .panes
                .get(&pane_id)
                .and_then(|pane| pane.agent.as_ref())
                .is_some_and(|agent| {
                    agent.details.invocation == process && agent.session_id == session
                })
            {
                self.observe_task_summary(pane_id, &summary);
            }
        }
        if graph_title_changed {
            if let Some(summary) = self
                .panes
                .get(&pane_id)
                .and_then(|pane| pane.agent.as_ref())
                .and_then(|agent| agent.title_summary.clone())
            {
                self.observe_task_summary(pane_id, &summary);
            }
            if let Some(view) = self.today.as_mut() {
                view.graph_agent_changed(pane_id);
            }
        }
        if cwd_changed {
            // OSC 7 is emitted only when the shell changes directory. Capture
            // that semantic change immediately instead of adding a timer or
            // filesystem polling to the keystroke-to-pixel path.
            self.persist();
        } else if got_output {
            self.mark_snapshot_dirty();
        }
        if session_replaced {
            self.disarm_delegation(pane_id, "session_changed");
        }
        if invocation_ended {
            self.cancel_stale_instructions(pane_id, None);
            self.disarm_delegation(pane_id, "agent_unbound");
        } else if let Some(invocation) = invocation_changed {
            self.disarm_delegation(pane_id, "foreground_changed");
            self.cancel_stale_instructions(pane_id, invocation);
        }
        let transitioned = !agent_transitions.is_empty();
        for (previous, status) in agent_transitions {
            self.notify_agent_transition(pane_id, previous, status);
        }
        if refresh_waiting && !transitioned {
            // A permission payload that lands while the prompt is already
            // shown refreshes the existing item in place: same id, no churn.
            // A new invocation that is already blocked gets its own item.
            self.refresh_waiting_for_pane(pane_id);
        }
        // A deferred readable event can drain straight to WouldBlock when the
        // previous batch ended exactly at its budget. Its completed screen
        // still needs recognition even though this pass read no new bytes.
        if !eof && !read_budget_spent && (readable || refresh_waiting || transitioned) {
            self.submit_visible_paste(reg, pane_id);
            self.maybe_auto_approve(reg, pane_id);
        }
        if cooperative_ready && !invocation_ended {
            self.deliver_cooperative_instruction(reg, pane_id);
        }
        for osc in clipboard_ops {
            self.send_raw_ops(reg, &osc);
        }
        if let Some(evidence) = evidence {
            if evidence.process_changed
                && (self.config.auto_tab_names || self.config.switcher_enabled)
            {
                self.process_names.remove(&pane_id);
                if let Some(pid) = evidence.foreground_pid {
                    self.agents
                        .send(uniterm_proto::CoreToAgent::PaneProcessName { pane: pane_id, pid });
                }
            }
            self.agents.send(uniterm_proto::CoreToAgent::PaneEvidence {
                pane: pane_id,
                foreground_pid: evidence.foreground_pid,
                process_changed: evidence.process_changed,
                tail: evidence.tail,
                title: evidence.title,
                bound_agent: evidence.bound_agent,
            });
        }
        if let Some(session) = discover_servers {
            self.agents
                .send(uniterm_proto::CoreToAgent::DevServerDiscover {
                    pane: pane_id,
                    session,
                });
        }
        if let Some(tail) = dev_server_evidence {
            self.agents
                .send(uniterm_proto::CoreToAgent::DevServerEvidence {
                    pane: pane_id,
                    tail,
                });
        }
        if read_budget_spent && !eof {
            self.pending_reads.push(token);
        }
        if got_output {
            // OSC 0/2 can change only the outer title and leave the grid clean.
            // The broadcast is deduplicated so unchanged titles cost nothing.
            self.sync_window_titles(reg);
            self.broadcast_switcher(reg);
        }
        if got_output || agent_changed {
            self.service_pending_waits(reg);
        }
        if nested_input_changed
            && self
                .windows
                .get(self.active_window)
                .is_some_and(|window| window.active == pane_id)
        {
            self.broadcast_nested_input(reg);
        }
        if eof {
            // A PTY commonly returns its final bytes and HUP in one readiness
            // batch. Paint those bytes before removing the pane, otherwise an
            // application's exit-time erase/restore sequences are lost and its
            // last UI remains stranded on attached clients.
            // EOF can follow a previously deferred batch without returning
            // any new bytes. Its tail must still precede pane removal.
            self.broadcast_pane_damage(reg, pane_id);
            self.stash_final_frames();
            self.close_pane(reg, pane_id);
        } else {
            // Pane output and an agent change can land in the same read batch
            // (output that also flips the agent's status, or an in-band OSC 777
            // bind). Deliver the pane's damaged cells first, then refresh the
            // fleet chrome in place. The chrome repaint no longer re-renders
            // panes, so the pane damage must be broadcast on its own or the new
            // output would be stranded until the next batch. Layout is
            // unchanged, so the rails and status bar update without a screen
            // clear instead of blanking the whole frame.
            if got_output {
                self.schedule_pane_damage(reg, pane_id, scrolled, std::time::Instant::now());
            }
            if agent_changed
                || (self.config.auto_tab_names
                    && previous_name.flatten() != self.automatic_pane_name(pane_id))
            {
                self.repaint_chrome_all(reg);
            }
        }
    }

    pub(super) fn on_client(
        &mut self,
        reg: &Registry,
        token: Token,
        readable: bool,
        writable: bool,
    ) {
        let readable = self.runtime_read_ready(token, readable);
        let mut remove = self.clients.get(&token).is_some_and(|client| {
            client.dead
                || client
                    .first_request_deadline
                    .is_some_and(|due| due <= std::time::Instant::now())
        });
        let mut msgs = Vec::new();

        let mut read_budget_spent = false;
        if readable {
            if let Some(client) = self.clients.get_mut(&token) {
                let mut buf = [0u8; 8192];
                let mut read = 0usize;
                loop {
                    if read >= PTY_IO_BUDGET {
                        read_budget_spent = true;
                        break;
                    }
                    match client.stream.read(&mut buf) {
                        Ok(0) => {
                            remove = true;
                            break;
                        }
                        Ok(n) => {
                            read += n;
                            client.decoder.push(&buf[..n]);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            remove = true;
                            break;
                        }
                    }
                }
                loop {
                    if msgs.len() >= MAX_CLIENT_MESSAGES_PER_EVENT {
                        remove = true;
                        break;
                    }
                    match client.decoder.decode_client() {
                        Ok(Some(m)) => msgs.push(m),
                        Ok(None) => break,
                        Err(_) => {
                            remove = true;
                            break;
                        }
                    }
                }
                if client.first_request_deadline.is_some() && !msgs.is_empty() {
                    client.first_request_deadline = None;
                }
            }
        }
        if read_budget_spent && !remove {
            self.pending_reads.push(token);
        }

        coalesce_resizes(&mut msgs);
        for m in msgs {
            self.handle_msg(reg, token, m, &mut remove);
        }

        let mut repaint_after_drain = false;
        let mut resumed_viewport = false;
        if writable {
            let Server { clients, .. } = self;
            if let Some(client) = clients.get_mut(&token) {
                let stalled = client.viewport_delivery == ViewportDelivery::Stalled;
                client.flush_ready();
                resumed_viewport = stalled && client.viewport_delivery != ViewportDelivery::Stalled;
                let _ = set_interest(reg, client, token);
                if !client.dead && !client.wants_write() {
                    if let Some(frame) = client.final_frame.take() {
                        // Show the closed pane's last output before the
                        // repaint that reflects its absence.
                        client.renderer.invalidate();
                        client.queue_render(&frame);
                        client.flush_ready();
                        let _ = set_interest(reg, client, token);
                    }
                }
                // The stashed frame can drain synchronously and disarm
                // WRITABLE. There may never be another callback to repaint.
                remove |= client.dead;
                if !client.dead && !client.wants_write() && client.repaint_pending {
                    client.repaint_pending = false;
                    repaint_after_drain = true;
                }
            }
        }

        if remove {
            self.remove_client(reg, token);
        } else if resumed_viewport && self.recompute_client_geometry() {
            self.relayout();
            self.full_repaint_all(reg);
        } else if repaint_after_drain {
            self.recover_client(reg, token);
        }
    }

    /// Send pre-encoded escape bytes to every attached client (e.g. an OSC 52
    /// clipboard write), outside the normal pane render path.
    pub(super) fn send_raw_ops(&mut self, reg: &Registry, raw: &[u8]) {
        let frame = encode_frame(&ServerMessage::RenderOps(raw.to_vec()));
        let Server { clients, .. } = self;
        for (tok, c) in clients.iter_mut() {
            if !c.attached {
                continue;
            }
            c.queue(&frame);
            c.flush();
            let _ = set_interest(reg, c, *tok);
        }
    }

    /// Kill every pane's child process (used by `KillServer`).
    /// Keep the current full frame for every client whose queue could not
    /// take the damage just broadcast. Called right before a pane closes: a
    /// collapsed repaint is regenerated later from state, and by then the
    /// pane and its final output are gone, so the client would never see
    /// them. A client that took the damage needs nothing.
    pub(super) fn stash_final_frames(&mut self) {
        let owed = |client: &Client| {
            client.attached && client.direct.is_none() && !client.dead && client.repaint_pending
        };
        if !self.clients.values().any(owed) {
            return;
        }
        let frames = self.workspace_frames(None, Self::build_workspace_frame);
        for (token, client) in &mut self.clients {
            if owed(client) {
                client.final_frame = Some(frames.for_client(*token, client.remote).to_vec());
            }
        }
    }

    pub(super) fn kill_all_panes(&mut self) {
        let panes: Vec<PaneId> = self.panes.keys().copied().collect();
        self.terminate_panes(&panes);
    }

    pub(super) fn terminate_panes(&mut self, panes: &[PaneId]) {
        for pane in panes {
            if let Some(pane) = self.panes.get_mut(pane) {
                let _ = pane.pty.begin_terminate();
            }
        }
    }

    pub(super) fn remove_client(&mut self, reg: &Registry, token: Token) {
        self.finish_sidebar_drag(token);
        if self.tab_drag.is_some_and(|(owner, _, _)| owner == token) {
            self.tab_drag = None;
        }
        let was_visible = self.file_manager_visible();
        let had_clients = self
            .clients
            .values()
            .any(|client| client.attached && !client.dead);
        self.close_inbox_reader(token);
        if let Some(mut c) = self.clients.remove(&token) {
            let _ = reg.deregister(&mut c.stream);
            drop(c);
            self.replenish_accept_reserve();
            self.reserve_upgrade_capacity();
        }
        let geometry_changed = self.recompute_client_geometry();
        self.reconcile_file_manager_runtime(was_visible, had_clients);
        if geometry_changed {
            self.relayout();
            self.full_repaint_all(reg);
        }
    }
}

/// Keep only the last `Resize` of one client's decoded batch.
///
/// Every distinct size relayouts the window, reflows each pane's scrollback,
/// and repaints every client, so intermediate sizes a client managed to send
/// before the server read the socket are pure waste: only the newest one
/// describes the terminal. Other messages keep their order.
pub(super) fn coalesce_resizes(msgs: &mut Vec<ClientMessage>) {
    let is_resize = |m: &ClientMessage| matches!(m, ClientMessage::Resize { .. });
    if msgs.iter().filter(|m| is_resize(m)).count() < 2 {
        return;
    }
    let last = msgs.iter().rposition(is_resize).unwrap_or(0);
    let mut index = 0;
    msgs.retain(|m| {
        let keep = index == last || !is_resize(m);
        index += 1;
        keep
    });
}

pub(super) fn set_interest(
    reg: &Registry,
    client: &mut Client,
    token: Token,
) -> std::io::Result<()> {
    let want_write = client.wants_write();
    if want_write == client.write_interest {
        return Ok(());
    }
    let interest = if want_write {
        Interest::READABLE | Interest::WRITABLE
    } else {
        Interest::READABLE
    };
    reg.reregister(&mut client.stream, token, interest)?;
    client.write_interest = want_write;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_keeps_only_its_last_resize_and_preserves_other_order() {
        let mut msgs = vec![
            ClientMessage::Resize { cols: 10, rows: 5 },
            ClientMessage::Input(b"a".to_vec()),
            ClientMessage::Resize { cols: 20, rows: 6 },
            ClientMessage::Input(b"b".to_vec()),
            ClientMessage::Resize { cols: 30, rows: 7 },
        ];
        coalesce_resizes(&mut msgs);
        assert!(matches!(msgs[0], ClientMessage::Input(ref b) if b == b"a"));
        assert!(matches!(msgs[1], ClientMessage::Input(ref b) if b == b"b"));
        assert!(matches!(
            msgs[2],
            ClientMessage::Resize { cols: 30, rows: 7 }
        ));
        assert_eq!(msgs.len(), 3);
    }

    #[test]
    fn a_lone_resize_and_a_resize_free_batch_are_untouched() {
        let mut lone = vec![
            ClientMessage::Input(b"a".to_vec()),
            ClientMessage::Resize { cols: 10, rows: 5 },
        ];
        coalesce_resizes(&mut lone);
        assert_eq!(lone.len(), 2);
        assert!(matches!(
            lone[1],
            ClientMessage::Resize { cols: 10, rows: 5 }
        ));
        let mut none = vec![ClientMessage::Input(b"a".to_vec())];
        coalesce_resizes(&mut none);
        assert_eq!(none.len(), 1);
        let mut empty: Vec<ClientMessage> = Vec::new();
        coalesce_resizes(&mut empty);
        assert!(empty.is_empty());
    }

    #[test]
    fn terminal_input_records_only_accepted_input_per_pane_and_minute() {
        use crate::server::reaper::common;
        common::isolate_state();
        let name = common::unique_workspace_name();
        let path = common::temp_dir("input-history").join(format!("{name}.sock"));
        let (mut server, poll) = Server::bind(&path, "/bin/sh", &[], 80, 24).unwrap();
        let registry = poll.registry();
        let first = server.input_pane();
        let second = server.spawn_pane(registry, &[]).unwrap();
        let requests = server.agents.capture_requests();
        let start = server.log.current_sequence();
        assert_eq!(
            server.deliver_terminal_keys(registry, first, b""),
            Some(true)
        );
        assert_eq!(
            server.send_pane_paste(registry, first, "", false),
            Some(true)
        );
        server.handle_msg(
            registry,
            Token(9000),
            ClientMessage::FocusGained,
            &mut false,
        );
        let pane = server.panes.get_mut(&first).unwrap();
        pane.term.feed(b"background output\x1b[6n");
        let reply = pane.term.take_responses();
        assert!(!reply.is_empty());
        assert!(Server::write_pane_input(registry, pane, &reply));
        assert_eq!(server.log.current_sequence(), start);
        let rejected = vec![b'x'; MAX_PENDING_INPUT + 1];
        assert_eq!(
            server.send_pane_input(registry, first, &rejected),
            Some(false)
        );
        assert_eq!(server.log.current_sequence(), start);

        server.handle_msg(
            registry,
            Token(9000),
            ClientMessage::Input(b"private_input".to_vec()),
            &mut false,
        );
        let first_minute = server.panes[&first].last_input_minute.unwrap();
        assert_eq!(server.log.current_sequence(), start + 1);
        assert_eq!(
            server.send_pane_paste(registry, first, "another_private_input", false),
            Some(true)
        );
        let next_minute = server.panes[&first].last_input_minute.unwrap();
        let expected = start + 1 + u64::from(next_minute != first_minute);
        assert_eq!(server.log.current_sequence(), expected);
        assert_eq!(
            server.send_pane_input(registry, second, b"private_input"),
            Some(true)
        );
        assert_eq!(server.log.current_sequence(), expected + 1);
        let state = serde_json::to_value(&server.panes[&second].state).unwrap();
        let transferred: PaneState = serde_json::from_value(state.clone()).unwrap();
        assert_eq!(
            transferred.last_input_minute,
            server.panes[&second].last_input_minute
        );
        let mut old = state;
        old.as_object_mut().unwrap().remove("last_input_minute");
        assert!(serde_json::from_value::<PaneState>(old)
            .unwrap()
            .last_input_minute
            .is_none());
        server.panes.get_mut(&first).unwrap().last_input_minute = first_minute.checked_sub(1);
        assert_eq!(
            server.send_pane_input(registry, first, b"private_input"),
            Some(true)
        );
        assert_eq!(server.log.current_sequence(), expected + 2);

        let old = server.panes.remove(&first).unwrap();
        Server::deregister_pty(registry, &old.pty);
        server.pane_tokens.remove(&old.token);
        drop(old);
        server
            .spawn_pane_with_id_at_size_quiet(
                registry,
                first,
                &[],
                None,
                Rect {
                    x: 0,
                    y: 0,
                    w: 80,
                    h: 24,
                },
            )
            .unwrap();
        assert!(server.panes[&first].last_input_minute.is_none());
        assert_eq!(
            server.send_pane_input(registry, first, b"private_input"),
            Some(true)
        );
        assert_eq!(server.log.current_sequence(), expected + 3);
        assert!(server.panes[&first].metadata.is_empty());

        for request in requests.try_iter() {
            if let uniterm_proto::CoreToAgent::EventAppend { line, .. } = request {
                assert!(!line.contains("private_input"));
                let record: crate::eventlog::EventEnvelope = serde_json::from_str(&line).unwrap();
                assert!(matches!(
                    record.event,
                    crate::eventlog::LogEvent::PaneMetadataSet {
                        observation: Some(crate::eventlog::PaneObservation::TerminalInput { .. }),
                        ..
                    }
                ));
                #[derive(serde::Deserialize)]
                enum LegacyEvent {
                    PaneMetadataSet {
                        pane: u64,
                        key: String,
                        value: String,
                    },
                }
                let json: serde_json::Value = serde_json::from_str(&line).unwrap();
                let LegacyEvent::PaneMetadataSet { pane, key, value } =
                    serde_json::from_value(json["event"].clone()).unwrap();
                assert!(pane == first.0 || pane == second.0);
                assert!(key.is_empty());
                assert!(value.is_empty());
            }
        }
    }

    #[test]
    fn unchanged_client_interest_does_not_reregister_the_stream() {
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut client = Client {
            stream: UnixStream::from_std(stream),
            session: ClientSession {
                attached: true,
                cols: 80,
                rows: 24,
                ..Default::default()
            },
        };
        let poll = Poll::new().unwrap();

        set_interest(poll.registry(), &mut client, Token(99)).unwrap();
        client.queue(b"pending");
        assert!(set_interest(poll.registry(), &mut client, Token(99)).is_err());
        assert!(!client.write_interest);
    }
}

/// Keep the destination's submit key outside the paste delimiters even if
/// the application consumes both in the same PTY read.
pub(super) fn paste_input(text: &str, bracketed: bool, submit: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len().saturating_add(13));
    if bracketed && !text.is_empty() {
        bytes.extend_from_slice(b"\x1b[200~");
    }
    bytes.extend_from_slice(text.as_bytes());
    if bracketed && !text.is_empty() {
        bytes.extend_from_slice(b"\x1b[201~");
    }
    if submit {
        bytes.push(b'\r');
    }
    bytes
}

#[cfg(test)]
mod paste_tests {
    use super::paste_input;

    #[test]
    fn enter_is_outside_multiline_paste_and_empty_submit_is_only_enter() {
        assert_eq!(
            paste_input("first\nsecond", true, true),
            b"\x1b[200~first\nsecond\x1b[201~\r"
        );
        assert_eq!(paste_input("hello", false, true), b"hello\r");
        assert_eq!(
            paste_input("hello", true, false),
            b"\x1b[200~hello\x1b[201~"
        );
        assert_eq!(paste_input("", true, true), b"\r");
        assert!(paste_input("", false, false).is_empty());
    }
}

/// Wall-clock milliseconds for display-only detail timestamps.
fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}
