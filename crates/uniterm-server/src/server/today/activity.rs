//! One day scale for recorded events and explicit launch families.
use super::*;
use graph::{
    native::ancestry_rail,
    presentation::{self, Inspector},
};
use uniterm_core::{
    agent::{agent_color_or_default, agent_name},
    timeline::AgentGraphNode,
    Theme,
};

impl Today {
    pub(super) fn visible_rows(&mut self, count: usize) -> std::ops::Range<usize> {
        self.scroll = self
            .scroll
            .min(self.rows.len().saturating_sub(count))
            .min(self.selected)
            .max((self.selected + 1).saturating_sub(count));
        self.scroll..(self.scroll + count).min(self.rows.len())
    }

    pub(super) fn location<'a>(
        &'a self,
        entry: &'a TimelineEntry,
        live: bool,
    ) -> (&'a str, &'a str) {
        let context = &entry.context;
        let (name, path) = context
            .project
            .filter(|_| live)
            .and_then(|id| self.trace.projects.get(&id))
            .map_or(
                (context.project_name.as_str(), context.root.as_str()),
                |(name, path)| (name.as_str(), path.as_str()),
            );
        (
            if name.is_empty() { "Workspace" } else { name },
            if path.is_empty() {
                "Path not recorded"
            } else {
                path
            },
        )
    }

    pub(super) fn time_label(&self, entry: &TimelineEntry) -> String {
        if entry.timestamp_ms < self.day.start_ms {
            return "carried over".into();
        }
        self.trace
            .agent_times
            .get(&entry.sequence)
            .cloned()
            .unwrap_or_else(|| {
                format!(
                    "{:02}:{:02} UTC",
                    (entry.timestamp_ms / 3_600_000) % 24,
                    (entry.timestamp_ms / 60_000) % 60
                )
            })
    }

    pub(super) fn rail(&self, index: usize, limit: usize) -> String {
        let nodes = &self.trace.agent_nodes;
        ancestry_rail(
            nodes[index].depth,
            nodes[index + 1..].iter().map(|n| n.depth),
            limit,
        )
    }

    pub(super) fn selected_family(&self) -> Vec<usize> {
        let mut path = Vec::new();
        if let Some(&DayRow::Agent(index)) = self.rows.get(self.selected) {
            let mut current = Some(index);
            while let Some(id) = current {
                path.push(id);
                current = self.trace.agent_nodes[id].parent;
            }
        }
        path
    }

    fn axis(&self, grid: &mut Grid, rect: Rect, theme: &Theme) {
        if rect.w < 12 {
            return;
        }
        let step = if rect.w >= 34 {
            1
        } else if rect.w >= 19 {
            2
        } else {
            4
        };
        for index in (0..=4).step_by(step) {
            let label = self
                .day
                .axis
                .get(index)
                .map(String::as_str)
                .unwrap_or(["00:00", "06:00", "12:00", "18:00", "00:00"][index]);
            let x = (index as u16 * (rect.w - 1) / 4)
                .saturating_sub(2)
                .min(rect.w - 5);
            row_text(
                grid,
                Rect::new(rect.x + x, rect.y, 5, 1),
                label,
                theme.muted,
                Color::Default,
            );
        }
    }

    // Plot individual evidence buckets. Blank gaps never imply that an
    // agent worked continuously between two recorded state changes.
    fn plot(&self, grid: &mut Grid, rect: Rect, row: DayRow, ink: (Color, Color), theme: &Theme) {
        if rect.w == 0 {
            return;
        }
        let (fg, bg) = ink;
        let duration = self.day.end_ms.saturating_sub(self.day.start_ms).max(1);
        let position = |ms: u64| {
            rect.x
                + ((u128::from(ms.saturating_sub(self.day.start_ms).min(duration))
                    * u128::from(rect.w - 1))
                    / u128::from(duration)) as u16
        };
        for x in rect.x..rect.right() {
            put(
                grid,
                x,
                rect.y,
                if (1..4).any(|i| x - rect.x == i * (rect.w - 1) / 4) {
                    "┊"
                } else {
                    "┄"
                },
                theme.border,
                bg,
            );
        }
        let events = match row {
            DayRow::Agent(i) => self.trace.agent_nodes[i].evidence.as_slice(),
            DayRow::Event(i) => std::slice::from_ref(&self.day.entries[i]),
        };
        for event in events {
            let x = position(event.timestamp_ms);
            let glyph = if event.timestamp_ms < self.day.start_ms {
                "‹"
            } else if matches!(grid.get(x, rect.y).ch, '●' | '━') {
                "━"
            } else {
                "●"
            };
            put(grid, x, rect.y, glyph, fg, bg);
        }
    }

    pub(super) fn compose_activity(&mut self, grid: &mut Grid, area: Rect, theme: &Theme) {
        if area.w < 4 || area.h < 3 {
            return;
        }
        let (trace, dock) = presentation::regions(area);
        let rail_w = if area.w >= 44 {
            area.w.min(200) * 2 / 5
        } else {
            0
        };
        let split = area.right() - rail_w;
        row_text(
            grid,
            Rect::new(area.x, area.y, area.w - rail_w, 1),
            if area.w - rail_w < 32 {
                "  AGENT / PANE"
            } else {
                "  AGENT / PANE    PROJECT › TAB"
            },
            theme.muted,
            Color::Default,
        );
        self.axis(grid, Rect::new(split, area.y, rail_w, 1), theme);
        if self.rows.is_empty() {
            row_text(
                grid,
                Rect::new(area.x, area.y + 1, area.w, 1),
                "  No activity for this day or filter.",
                theme.muted,
                Color::Default,
            );
            return;
        }
        let path = self.selected_family();
        let visible = self.visible_rows(usize::from((trace.h - 1) / 2));
        for (offset, index) in visible.enumerate() {
            let row = self.rows[index];
            let e = self.entry(row);
            let node = match row {
                DayRow::Agent(i) => Some(&self.trace.agent_nodes[i]),
                _ => None,
            };
            let selected = index == self.selected;
            let bg = if selected {
                theme.surface
            } else {
                Color::Default
            };
            let live = node.and_then(|n| self.trace.live_agent(n));
            let (project, _) = self.location(e, live.is_some());
            let (label, fg) = match e.kind {
                TimelineKind::Agent => {
                    (agent_name(&e.provider), agent_color_or_default(&e.provider))
                }
                TimelineKind::Note => ("Note", theme.accent),
                TimelineKind::Visit => ("Visit", theme.muted),
                TimelineKind::Prompt => ("Prompt", theme.foreground),
                TimelineKind::Boundary => ("History boundary", theme.warning),
            };
            let rect = Rect::new(area.x, area.y + 1 + offset as u16 * 2, area.w, 2);
            let rail = match row {
                DayRow::Agent(i) => self.rail(
                    i,
                    usize::from((area.w - rail_w).saturating_sub(20) / 2).clamp(1, 6),
                ),
                _ => String::new(),
            };
            let marker = if selected { "▸ " } else { "  " };
            let id = node.map_or(String::new(), agent_id);
            let tab = if e.context.tab.is_empty() {
                String::new()
            } else {
                format!(" › {}", e.context.tab)
            };
            let title = format!("{marker}{rail}{label}{id}  {project}{tab}");
            row_text(
                grid,
                Rect::new(rect.x, rect.y, area.w - rail_w, 1),
                &presentation::compact_text(&title, usize::from(area.w - rail_w - 1)),
                fg,
                bg,
            );
            self.plot(
                grid,
                Rect::new(split, rect.y, rail_w, 1),
                row,
                (fg, bg),
                theme,
            );
            let time = self.time_label(e);
            let status = match node {
                Some(n) if n.parent_missing => "? parent".into(),
                Some(n) if n.identity.invocation.is_none() => "unknown".into(),
                Some(_) => live.map_or_else(|| "history".into(), |l| l.status.label().to_string()),
                _ => String::new(),
            };
            let work = node.map_or(e.summary.as_str(), |n| self.trace.agent_work(n));
            let session = e.session_id.as_deref().unwrap_or_default();
            let tail = format!(" {status}  {time}");
            let tail_w = tail.width().min(usize::from(area.w.saturating_sub(14))) as u16;
            let indent = 2 + rail.width() as u16;
            row_text(
                grid,
                Rect::new(rect.x, rect.y + 1, area.w - tail_w, 1),
                &presentation::compact_text(
                    &format!("{}{work}  {session}", " ".repeat(indent as usize + 2)),
                    usize::from(area.w - tail_w),
                ),
                theme.foreground,
                bg,
            );
            let (_, color) =
                presentation::agent_state(live.map_or(AgentStatus::Unknown, |l| l.status), theme);
            row_text(
                grid,
                Rect::new(rect.right() - tail_w, rect.y + 1, tail_w, 1),
                &tail,
                color,
                bg,
            );
            if let DayRow::Agent(i) = row {
                let color = if path.contains(&i) {
                    theme.accent
                } else {
                    theme.border
                };
                let continuation = rail.replace("├─", "│ ").replace("└─", "  ");
                let next = self
                    .trace
                    .agent_nodes
                    .get(i + 1)
                    .is_some_and(|n| n.parent == Some(i));
                if indent < area.w - tail_w {
                    put(grid, rect.x + 2, rect.y, &rail, color, bg);
                    put(grid, rect.x + 2, rect.y + 1, &continuation, color, bg);
                    if next {
                        put(grid, rect.x + indent, rect.y + 1, "│", color, bg);
                    }
                }
            }
            self.hits.push((rect, TodayHit::Row(index)));
        }
        if dock.h == 0 {
            return;
        }
        let row = self.rows[self.selected];
        let entry = self.entry(row);
        let (identity, status, work, facts, color, live) = if let DayRow::Agent(i) = row {
            let node = &self.trace.agent_nodes[i];
            let parent = node
                .parent
                .map(|id| {
                    let n = &self.trace.agent_nodes[id];
                    format!(
                        " · from {}{}",
                        agent_name(&n.identity.provider),
                        agent_id(n)
                    )
                })
                .unwrap_or_else(|| {
                    if node.parent_missing {
                        " · ? parent unresolved".into()
                    } else {
                        String::new()
                    }
                });
            (
                format!("{}{}", agent_name(&entry.provider), agent_id(node)),
                self.trace.agent_liveness(node),
                self.trace.agent_work(node),
                format!(
                    "{} observation{}{}",
                    node.span.observations,
                    if node.span.observations == 1 { "" } else { "s" },
                    parent
                ),
                agent_color_or_default(&entry.provider),
                self.trace.live_agent(node).is_some(),
            )
        } else {
            (
                format!("{:?}", entry.kind),
                self.time_label(entry),
                entry.summary.as_str(),
                format!("Event #{}", entry.sequence),
                theme.accent,
                false,
            )
        };
        let (project, root) = self.location(entry, live);
        let tab = if entry.context.tab.is_empty() {
            String::new()
        } else {
            format!(" › {}", entry.context.tab)
        };
        let branch = if entry.context.branch.is_empty() {
            String::new()
        } else {
            format!(" · {}", entry.context.branch)
        };
        presentation::inspector(
            grid,
            dock,
            Inspector {
                identity: &identity,
                status: &status,
                lines: &[
                    work.into(),
                    format!("{project}{tab}{branch}"),
                    root.into(),
                    entry.session_id.clone().unwrap_or_default(),
                ],
                footer: &facts,
                color,
            },
            theme,
        );
    }
}

pub(super) fn agent_id(node: &AgentGraphNode) -> String {
    if node.identity.invocation.is_none() {
        " ◇ child".into()
    } else if let Some(pane) = node.identity.pane {
        format!(" · Pane {}", pane.0)
    } else {
        String::new()
    }
}
