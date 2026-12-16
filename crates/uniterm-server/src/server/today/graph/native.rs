//! Ordinary Pane invocations and observed native children share Graph's rails,
//! tabs, inspector and final terminal sanitization with durable run evidence.
use super::*;
use uniterm_core::timeline::{agent_graph_iter, AgentGraphNode};

pub(in crate::server::today) type LiveAgents = BTreeMap<PaneId, LiveAgent>;

#[derive(PartialEq, Eq)]
pub(in crate::server::today) struct LiveAgent {
    invocation: u64,
    session: Option<String>,
    pub(in crate::server::today) status: AgentStatus,
    work: Option<String>,
}

#[derive(Default)]
pub(in crate::server::today) struct Trace {
    pub(in crate::server::today) agent_nodes: Vec<AgentGraphNode>,
    pub(in crate::server::today) agent_times: BTreeMap<u64, String>,
    pub(in crate::server::today) live_agents: LiveAgents,
    pub(in crate::server::today) dirty_panes: HashSet<PaneId>,
    pub(in crate::server::today) projects: BTreeMap<ProjectId, (String, String)>,
    pub(in crate::server::today) context_dirty: bool,
}

impl Trace {
    pub(super) fn project_event(&mut self, event: &crate::eventlog::LogEvent) {
        self.context_dirty |= update_projects(&mut self.projects, event);
    }

    pub(in crate::server::today) fn accept_agents(&mut self, day: &TimelineDay) {
        self.agent_nodes = agent_graph_iter(day.active_agents.iter().chain(&day.entries));
        self.agent_times = day
            .entries
            .iter()
            .zip(&day.times)
            .map(|(entry, time)| (entry.sequence, time.clone()))
            .collect();
    }

    pub(in crate::server::today) fn live_agent(&self, node: &AgentGraphNode) -> Option<&LiveAgent> {
        self.live_agents.get(&node.identity.pane?).filter(|live| {
            Some(live.invocation) == node.identity.invocation
                && live.status != AgentStatus::Exited
                && node
                    .identity
                    .session
                    .as_ref()
                    .is_none_or(|id| live.session.as_ref() == Some(id))
        })
    }

    pub(in crate::server::today) fn agent_target(
        &self,
        index: usize,
    ) -> Option<(PaneId, u64, Option<String>)> {
        let node = self.agent_nodes.get(index)?;
        self.live_agent(node)?;
        Some((
            node.identity.pane?,
            node.identity.invocation?,
            node.identity.session.clone(),
        ))
    }

    pub(in crate::server::today) fn agent_work<'a>(&'a self, node: &'a AgentGraphNode) -> &'a str {
        self.live_agent(node)
            .and_then(|live| live.work.as_deref())
            .or(node.span.last.work_summary.as_deref())
            .unwrap_or(&node.span.last.summary)
    }

    pub(in crate::server::today) fn agent_liveness(&self, node: &AgentGraphNode) -> String {
        if node.identity.invocation.is_none() {
            return "child session · liveness unknown".into();
        }
        if let Some(live) = self.live_agent(node) {
            return format!("live Pane · {:?}", live.status);
        }
        node.status.as_ref().map_or_else(
            || "historical".into(),
            |status| format!("historical · {status}"),
        )
    }

    pub(in crate::server::today) fn agent_detail(&self, node: &AgentGraphNode) -> String {
        let entry = &node.span.last;
        let mut detail = format!(
            "{} · {}\nProject: {}\nPath: {}\nBranch: {} · Tab: {}\nInvocation: {} · Pane: {}\nSession: {}\nParent invocation: {}\nParent session: {}{}\n\nRecorded activity:\n",
            entry.provider, self.agent_liveness(node), entry.context.project_name,
            entry.context.root, entry.context.branch, entry.context.tab,
            entry.invocation.map_or_else(|| "none (native child)".into(), |id| format!("#{id}")),
            entry.context.pane.map_or_else(|| "unavailable".into(), |id| format!("#{}", id.0)),
            entry.session_id.as_deref().unwrap_or("not reported"),
            entry.parent_invocation.map_or_else(|| "not reported".into(), |id| format!("#{id}")),
            entry.parent_session_id.as_deref().unwrap_or("not reported"),
            if node.parent_missing { " · unresolved in this page (missing or ambiguous parent / cycle)" } else { "" },
        );
        detail.push_str(&format!("Work: {}\n", self.agent_work(node)));
        let mut work = None;
        for event in &node.evidence {
            detail.push_str(&format!(
                "Event #{} · {} · {}\n",
                event.sequence,
                self.agent_times
                    .get(&event.sequence)
                    .cloned()
                    .unwrap_or_else(|| format!("{} ms UTC", event.timestamp_ms)),
                event.summary
            ));
            if event.work_summary.as_deref() != work {
                work = event.work_summary.as_deref();
                detail.push_str(&format!(
                    "  Observed work: {}\n",
                    work.unwrap_or("not reported")
                ));
            }
        }
        detail.push_str("\nEdges record ancestry only. Idle, exit and silence do not establish task completion. Native child liveness is unknown without its own live invocation.");
        detail
    }
}

/// Preserve continuous ancestry and the local branch when deep rails are clipped.
pub(in crate::server::today) fn ancestry_rail(
    depth: usize,
    following: impl Iterator<Item = usize> + Clone,
    max_depth: usize,
) -> String {
    let shown = depth.min(max_depth);
    let mut rail = String::new();
    if depth > shown {
        rail.push('…');
    }
    for level in depth - shown..depth {
        let continues = following
            .clone()
            .take_while(|next| *next > level)
            .any(|next| next == level + 1);
        rail.push_str(if level + 1 == depth {
            if continues {
                "├─"
            } else {
                "└─"
            }
        } else if continues {
            "│ "
        } else {
            "  "
        });
    }
    rail
}

impl Server {
    pub(super) fn graph_live_agent(&self, pane: PaneId) -> Option<LiveAgent> {
        let invocation = *self.timeline_invocations.get(&pane)?;
        let agent = self.panes.get(&pane)?.agent.as_ref()?;
        Some(LiveAgent {
            invocation,
            session: agent.session_id.clone(),
            status: agent.status,
            work: self.automatic_pane_name(pane),
        })
    }

    pub(in crate::server::today) fn graph_live_agents(&self) -> LiveAgents {
        self.timeline_invocations
            .keys()
            .filter_map(|pane| self.graph_live_agent(*pane).map(|live| (*pane, live)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniterm_core::timeline::{TimelineContext, TimelineEntry, TimelineKind};

    fn observation(sequence: u64, invocation: Option<u64>, session: &str) -> TimelineEntry {
        TimelineEntry {
            sequence,
            timestamp_ms: 1000 * sequence,
            invocation,
            context: TimelineContext {
                project: Some(ProjectId(1)),
                project_name: "工程 fixture".into(),
                root: "/tmp/graph-fixture".into(),
                pane: Some(PaneId(7)),
                ..TimelineContext::default()
            },
            provider: "custom-provider".into(),
            session_id: Some(session.into()),
            parent_invocation: None,
            parent_session_id: None,
            kind: TimelineKind::Agent,
            work_summary: Some("Validate input handling".into()),
            summary: "Idle".into(),
        }
    }

    fn live(invocation: u64, session: &str, status: AgentStatus) -> LiveAgent {
        LiveAgent {
            invocation,
            session: Some(session.into()),
            status,
            work: None,
        }
    }

    #[test]
    fn ordinary_graph_focus_requires_exact_invocation_and_session_and_never_targets_children() {
        let root = observation(10, Some(10), "root");
        let mut child = observation(11, None, "child");
        child.parent_session_id = Some("root".into());
        let mut graph = Trace::default();
        graph.accept_agents(&TimelineDay {
            entries: vec![root.clone(), child],
            ..TimelineDay::default()
        });
        graph.live_agents = BTreeMap::from([(PaneId(7), live(10, "root", AgentStatus::Idle))]);
        assert_eq!(
            graph.agent_target(0),
            Some((PaneId(7), 10, Some("root".into())))
        );
        assert_eq!(graph.agent_nodes[1].parent, Some(0));
        assert_eq!(graph.agent_target(1), None);
        assert!(graph
            .agent_detail(&graph.agent_nodes[1])
            .contains("liveness unknown"));

        graph
            .live_agents
            .insert(PaneId(7), live(12, "root", AgentStatus::Idle));
        assert_eq!(
            graph.agent_target(0),
            None,
            "same Pane/session but a resumed invocation"
        );
        graph
            .live_agents
            .insert(PaneId(7), live(10, "new-session", AgentStatus::Idle));
        assert_eq!(
            graph.agent_target(0),
            None,
            "native session replaced inside invocation"
        );
        graph
            .live_agents
            .insert(PaneId(7), live(10, "root", AgentStatus::Exited));
        assert_eq!(
            graph.agent_target(0),
            None,
            "exited agent is not a live focus target"
        );
        assert!(!graph
            .agent_detail(&graph.agent_nodes[0])
            .contains("completed"));
    }

    #[test]
    fn session_discovery_preserves_selection_when_earlier_rows_arrive() {
        let mut unknown = observation(10, Some(10), "session");
        unknown.session_id = None;
        let mut view = Today::new(Rect::new(0, 0, 80, 24));
        Arc::make_mut(&mut view.day).entries = vec![unknown.clone()];
        view.rebuild_rows();
        Arc::make_mut(&mut view.day).entries = vec![
            observation(5, Some(5), "earlier"),
            unknown,
            observation(11, Some(10), "session"),
        ];
        view.rebuild_rows();
        assert_eq!(view.selected, 1);
        assert_eq!(view.selected_entry().unwrap().invocation, Some(10));
    }

    #[test]
    fn small_native_graph_has_compact_continuous_rails_and_docked_context() {
        let mut root = observation(10, Some(10), "root-session");
        root.provider = "codex".into();
        root.summary = "Working".into();
        root.work_summary = Some("Validate request handling".into());
        let mut child = observation(11, None, "review-session");
        child.provider = "codex".into();
        child.parent_session_id = root.session_id.clone();
        child.summary = "Child session observed".into();
        child.work_summary = Some("Review error cases".into());
        let mut sibling = child.clone();
        sibling.sequence = 12;
        sibling.session_id = Some("checks-session".into());
        sibling.work_summary = Some("Check Unicode input".into());
        let mut historical = observation(13, Some(5), "earlier-session");
        historical.provider = "claude".into();
        historical.summary = "Ended".into();
        historical.work_summary = Some("Inspect validation boundaries".into());
        let day = TimelineDay {
            date: "2026-11-10".into(),
            entries: vec![root, child, sibling, historical],
            times: vec![
                "09:40:00".into(),
                "09:41:00".into(),
                "09:42:00".into(),
                "09:43:00".into(),
            ],
            ..TimelineDay::default()
        };
        let mut view = Today::new(Rect::new(0, 0, 140, 30));
        view.day = Arc::new(day);
        view.trace.live_agents =
            BTreeMap::from([(PaneId(7), live(10, "root-session", AgentStatus::Working))]);
        view.rebuild_rows();
        view.graph_enabled = true;
        view.message.clear();
        let theme = uniterm_core::Theme::dark();
        for (width, height) in [(140, 40), (80, 24), (52, 48)] {
            view.grid = Grid::new(width, height);
            view.compose(&theme);
            let hits: Vec<_> = view
                .hits
                .iter()
                .filter_map(|(rect, hit)| matches!(hit, TodayHit::Row(_)).then_some(*rect))
                .collect();
            assert_eq!(hits.len(), 4, "all four nodes fit at {width}x{height}");
            let text = fixture_text(&view.grid);
            assert!(text.contains("1 observation"));
            assert!(!text.contains("1 observations"));
            let child = hits[1];
            assert_eq!(view.grid.get(child.x + 2, child.y).ch, '├');
            assert_eq!(hits[2].y, child.bottom());
            assert_eq!(view.grid.get(child.x + 2, hits[2].y).ch, '└');
            assert!(text.contains("/tmp/graph-fixture"));
            export_fixture(
                &format!("today-native-graph-small-{width}x{height}"),
                &view.grid,
                &theme,
            );
            view.grid.clear_damage();
            view.compose(&theme);
            assert!(!view.grid.is_dirty());
        }
    }

    #[test]
    fn ordinary_graph_selection_survives_updates_and_pages_report_limits() {
        let root = observation(10, Some(10), "root");
        let mut child = observation(11, None, "child");
        child.parent_session_id = Some("root".into());
        let mut view = Today::new(Rect::new(0, 0, 120, 40));
        Arc::make_mut(&mut view.day).entries = vec![root.clone(), child.clone()];
        view.rebuild_rows();
        view.selected = 1;
        let mut newer = root.clone();
        newer.sequence = 15;
        newer.summary = "Working".into();
        view.day = Arc::new(TimelineDay {
            entries: vec![newer, root],
            active_agents: vec![child],
            ..Default::default()
        });
        view.rebuild_rows();
        assert_eq!(
            view.selected_entry().unwrap().session_id.as_deref(),
            Some("child")
        );
        let graph = &view.trace;
        assert_eq!(graph.agent_nodes[0].status.as_deref(), Some("Working"));
        assert_eq!(graph.agent_nodes[0].evidence.len(), 2);
        assert!(graph
            .agent_detail(&graph.agent_nodes[0])
            .contains("Event #15"));
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use uniterm_core::timeline::{TimelineContext, TimelineEntry, TimelineKind};

    #[test]
    fn dense_native_graph_projection_composition_budget_and_export() {
        let entries: Vec<_> = (1..=512)
            .map(|id| TimelineEntry {
                sequence: id,
                timestamp_ms: id * 1000,
                invocation: Some(id),
                context: TimelineContext {
                    project: Some(ProjectId(1)),
                    project_name: "Validation fixture".into(),
                    root: "/tmp/native-graph-fixture".into(),
                    pane: Some(PaneId(id)),
                    ..TimelineContext::default()
                },
                provider: if id % 2 == 0 { "codex" } else { "claude" }.into(),
                session_id: Some(format!("session-{id}")),
                parent_invocation: (id > 1).then_some(id / 2),
                parent_session_id: None,
                kind: TimelineKind::Agent,
                summary: "Idle".into(),
                work_summary: Some(format!("Validate request handling {id}")),
            })
            .collect();
        let children: Vec<_> = (513..=1024)
            .map(|id| TimelineEntry {
                sequence: id,
                timestamp_ms: id * 1000,
                invocation: None,
                context: entries[0].context.clone(),
                provider: "claude".into(),
                session_id: Some(format!("child-{id}")),
                parent_invocation: None,
                parent_session_id: Some("session-1".into()),
                kind: TimelineKind::Agent,
                summary: "Child session observed".into(),
                work_summary: None,
            })
            .collect();
        let day = TimelineDay {
            date: "2026-11-10".into(),
            current_sequence: 1024,
            entries,
            active_agents: children,
            next_before: Some(1),
            active_agents_truncated: true,
            ..TimelineDay::default()
        };
        let mut view = Today::new(Rect::new(0, 0, 140, 40));
        let started = std::time::Instant::now();
        let live = (1..=512)
            .map(|id| {
                (
                    PaneId(id),
                    LiveAgent {
                        invocation: id,
                        session: Some(format!("session-{id}")),
                        status: match id % 6 {
                            0 => AgentStatus::Working,
                            1 => AgentStatus::Permission,
                            2 => AgentStatus::Idle,
                            3 => AgentStatus::Tool,
                            4 => AgentStatus::Question,
                            _ => AgentStatus::Error,
                        },
                        work: None,
                    },
                )
            })
            .collect();
        view.day = Arc::new(day);
        view.trace.live_agents = live;
        view.rebuild_rows();
        let projection = started.elapsed();
        assert_eq!(view.trace.agent_nodes.len(), 1024);
        view.graph_enabled = true;
        view.message.clear();
        let theme = uniterm_core::Theme::dark();
        for (width, height) in [(140, 40), (80, 24), (52, 48)] {
            view.grid = Grid::new(width, height);
            view.selected = 15;
            view.scroll = 0;
            view.compose(&theme);
            export_fixture(
                &format!("today-native-graph-{width}x{height}"),
                &view.grid,
                &theme,
            );
        }
        view.grid = Grid::new(140, 40);
        view.compose(&theme);
        view.grid.clear_damage();
        let start = std::time::Instant::now();
        for _ in 0..100 {
            view.compose(&theme);
        }
        let mean = start.elapsed() / 100;
        eprintln!("native graph 512-day + 512-carryover projection: {projection:?}; 140x40 composition mean: {mean:?}");
        assert!(
            projection < std::time::Duration::from_millis(500),
            "bounded debug projection budget"
        );
        assert!(
            mean < std::time::Duration::from_millis(50),
            "input-to-pixel composition budget"
        );
        assert!(!view.grid.is_dirty());
        let mut bytes = Vec::new();
        Renderer::new().render_pane_damage(&view.grid, 0, 0, &mut bytes);
        assert!(
            bytes.is_empty(),
            "unchanged dense graph emits no terminal bytes"
        );
        // Export the same Grid rendered for the inspector, with actual history.
        view.expanded = true;
        view.compose(&theme);
        export_fixture("today-native-graph-history-140x40", &view.grid, &theme);
    }
}
