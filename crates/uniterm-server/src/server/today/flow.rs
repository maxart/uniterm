//! A bounded launch forest drawn directly into Today's damage-tracked grid.
use super::*;
use std::time::{Duration, Instant};

// Pulse frames touch only visible, single-cell routes. A geometry or theme
// change composes new routes before another animation frame can be sent.
pub(super) struct Route {
    rect: Rect,
    from: Color,
    to: Option<Color>,
    highlight: Color,
}

impl Route {
    fn paint(&self, grid: &mut Grid, phase: u8) {
        let head = phase
            .checked_sub(1)
            .map(|p| u16::from(p) * (self.rect.w - 1) / 7);
        for x in 0..self.rect.w {
            let (glyph, fg) = match head.and_then(|h| h.checked_sub(x)) {
                Some(d @ 0..=2) => (
                    ['◆', '━', '─'][d as usize],
                    blend(self.highlight, self.from, d.into(), 2),
                ),
                _ => match self.to {
                    Some(to) => (
                        if x + 1 == self.rect.w { '▶' } else { '─' },
                        blend(self.from, to, x.into(), self.rect.w.into()),
                    ),
                    None => ('─', self.from),
                },
            };
            grid.set(
                self.rect.x + x,
                self.rect.y,
                Cell {
                    ch: glyph,
                    fg,
                    ..Default::default()
                },
            );
        }
    }
}

impl Today {
    pub(super) fn compose_flow(
        &mut self,
        grid: &mut Grid,
        area: Rect,
        theme: &uniterm_core::Theme,
    ) {
        use uniterm_core::agent::{agent_color_or_default, agent_name};
        if area.w < 12 || area.h < 5 {
            self.animation_due = None;
            self.pulse = 0;
            return;
        }
        let wide = area.w >= 76;
        let height = if area.h >= 18 { 5 } else { 4 };
        let capacity = usize::from((area.h - 1) / height);
        let visible = self.visible_rows(capacity);
        let title = if self.rows.is_empty() {
            "Agent flow · no agents on this page".into()
        } else {
            format!(
                "Agent flow   {}-{} of {}",
                visible.start + 1,
                visible.end,
                self.rows.len()
            )
        };
        row_text(
            grid,
            Rect::new(area.x, area.y, area.w, 1),
            &title,
            theme.muted,
            Color::Default,
        );
        if wide {
            let length = (area.w / 5).clamp(10, 36);
            row_text(
                grid,
                Rect::new(area.x + 34, area.y, length, 1),
                &crate::chrome::tab_strip_label("Day activity", length.into()),
                theme.muted,
                Color::Default,
            );
            row_text(
                grid,
                Rect::new(area.x + 34 + length, area.y, area.w - 34 - length, 1),
                "  Work / location",
                theme.muted,
                Color::Default,
            );
        }
        let path = self.selected_family();
        let mut moving = false;
        for (offset, index) in visible.enumerate() {
            let node = &self.trace.agent_nodes[index];
            let entry = &node.span.last;
            let live = self.trace.live_agent(node);
            let color = agent_color_or_default(&entry.provider);
            let selected = self.selected == index;
            let bg = if selected {
                theme.surface
            } else {
                Color::Default
            };
            let rail = self.rail(
                index,
                usize::from(area.w.saturating_sub(28) / 6).clamp(1, 6),
            );
            let depth = rail.width() as u16;
            let rect = Rect::new(
                area.x + depth,
                area.y + 1 + offset as u16 * height,
                area.w - depth,
                height,
            );
            let edge = if path.contains(&index) {
                theme.accent
            } else {
                theme.border
            };
            let leads = rail.replace("├─", "│ ").replace("└─", "│ ");
            let tails = rail.replace("├─", "│ ").replace("└─", "  ");
            for y in 0..height {
                let line = match y {
                    0 => &leads,
                    1 => &rail,
                    _ => &tails,
                };
                put(grid, area.x, rect.y + y, line, edge, Color::Default);
            }
            let active = self.pulse > 0 && self.updated_sequences.contains(&entry.sequence);
            moving |= active;
            let left = if wide { 34 - depth } else { rect.w };
            let source = Rect::new(rect.x, rect.y, left, height);
            panel(grid, source, "", color);
            if depth > 0 {
                put(grid, rect.x, rect.y + 1, "┤", edge, Color::Default);
            }
            let (project, root) = self.location(entry, live.is_some());
            let name = agent_name(&entry.provider);
            let state = if live.is_some() {
                format!(" {}", self.trace.agent_liveness(node))
            } else if node.identity.invocation.is_none() {
                " Child · liveness unknown".into()
            } else {
                format!(" Last seen · {}", self.time_label(entry))
            };
            let work = self.trace.agent_work(node);
            let tab = if entry.context.tab.is_empty() {
                String::new()
            } else {
                format!(" › {}", entry.context.tab)
            };
            let heading = format!(
                "{} {name}{}",
                if selected {
                    "▸"
                } else if node.parent_missing {
                    "?"
                } else {
                    "●"
                },
                activity::agent_id(node)
            );
            let place = format!(" {project}{tab}");
            if !wide || height == 4 {
                let label = live.map_or(
                    if node.identity.invocation.is_none() {
                        "unknown"
                    } else {
                        "history"
                    },
                    |l| l.status.label(),
                );
                let w = (label.width() as u16 + 2).min(source.w - 2);
                row_text(
                    grid,
                    Rect::new(source.right() - w - 1, source.bottom() - 1, w, 1),
                    &format!(" {label} "),
                    color,
                    Color::Default,
                );
            }
            let text = |r: Rect, n| Rect::new(r.x + 1, r.y + n, r.w - 2, 1);
            row_text(grid, text(source, 1), &heading, color, bg);
            row_text(
                grid,
                text(source, 2),
                if wide { &place } else { work },
                theme.foreground,
                bg,
            );
            if height == 5 {
                row_text(
                    grid,
                    text(source, 3),
                    if wide { &state } else { &place },
                    theme.muted,
                    bg,
                );
            }
            if let Some(child) = self
                .trace
                .agent_nodes
                .get(index + 1)
                .filter(|n| n.parent == Some(index))
            {
                if child.depth <= 6 {
                    put(grid, rect.x, rect.bottom() - 1, "├", edge, Color::Default);
                }
            }
            let pulse = if wide {
                let length = (area.w / 5).clamp(10, 36);
                let dest = Rect::new(
                    source.right() + length,
                    rect.y,
                    rect.w - left - length,
                    height,
                );
                let (_, status) = graph::presentation::agent_state(
                    live.map_or(AgentStatus::Unknown, |l| l.status),
                    theme,
                );
                panel(
                    grid,
                    dest,
                    "",
                    if selected { theme.accent } else { theme.border },
                );
                row_text(
                    grid,
                    text(dest, 1),
                    &format!(" {work}"),
                    theme.foreground,
                    bg,
                );
                row_text(grid, text(dest, 2), &format!(" {root}"), theme.muted, bg);
                if height == 5 {
                    let time = self.time_label(entry);
                    let n = node.span.observations;
                    let count = if n == 1 {
                        "1 observation".into()
                    } else {
                        format!("{n} observations")
                    };
                    let note = if node.parent_missing {
                        "? unresolved parent"
                    } else {
                        &entry.context.branch
                    };
                    row_text(
                        grid,
                        text(dest, 3),
                        &format!(" {time} · {count}  {note}"),
                        theme.muted,
                        bg,
                    );
                }
                let lane = Rect::new(source.right(), rect.y + 2, length, 1);
                put(grid, lane.x - 1, lane.y, "├", color, bg);
                put(grid, dest.x, lane.y, "┤", status, bg);
                // Height encodes evidence density over the same local day as Timeline.
                let mut bins = [0u8; 36];
                let duration = self.day.end_ms.saturating_sub(self.day.start_ms).max(1);
                for event in &node.evidence {
                    if event.timestamp_ms < self.day.start_ms {
                        continue;
                    }
                    let bin = (u128::from(event.timestamp_ms - self.day.start_ms)
                        * u128::from(length)
                        / u128::from(duration))
                    .min(u128::from(length - 1)) as usize;
                    bins[bin] = bins[bin].saturating_add(1);
                }
                for x in 0..length {
                    let ink = blend(color, status, x.into(), length.into());
                    let glyph = match bins[usize::from(x)] {
                        0 => " ",
                        1 => "▂",
                        2 => "▄",
                        3..=5 => "▆",
                        _ => "█",
                    };
                    put(grid, lane.x + x, lane.y - 1, glyph, ink, Color::Default);
                }
                Route {
                    rect: lane,
                    from: color,
                    to: Some(status),
                    highlight: theme.foreground,
                }
            } else {
                Route {
                    rect: Rect::new(rect.x + 1, rect.y, rect.w - 2, 1),
                    from: color,
                    to: None,
                    highlight: theme.foreground,
                }
            };
            pulse.paint(grid, if active { self.pulse } else { 0 });
            if active {
                self.routes.push(pulse);
            }
            self.hits.push((rect, TodayHit::Row(index)));
        }
        if !moving {
            self.animation_due = None;
            self.pulse = 0;
        }
    }

    fn advance_flow(&mut self, now: Instant) -> bool {
        if self.animation_due.is_none_or(|due| due > now) {
            return false;
        }
        if self.mode != TodayMode::Flow || self.expanded {
            self.animation_due = None;
            self.pulse = 0;
            return false;
        }
        self.pulse = if self.pulse >= 8 { 0 } else { self.pulse + 1 };
        for route in &self.routes {
            route.paint(&mut self.grid, self.pulse);
        }
        self.animation_due = (self.pulse > 0).then_some(now + Duration::from_millis(60));
        true
    }
}

fn blend(from: Color, to: Color, offset: usize, length: usize) -> Color {
    match (from, to) {
        (Color::Rgb(r, g, b), Color::Rgb(rr, gg, bb)) => {
            let mix = |a: u8, b: u8| {
                ((usize::from(a) * (length - offset) + usize::from(b) * offset) / length) as u8
            };
            Color::Rgb(mix(r, rr), mix(g, gg), mix(b, bb))
        }
        _ if offset * 2 < length => from,
        _ => to,
    }
}

impl Server {
    pub(in crate::server) fn today_animation_deadline(&self) -> Option<Instant> {
        let view = self.today.as_ref()?;
        let deadline = view.animation_due?;
        if view.mode != TodayMode::Flow
            || view.expanded
            || self.context_menu.is_some()
            || !self
                .clients
                .values()
                .any(|c| c.attached && !c.overlay && c.direct.is_none())
        {
            return None;
        }
        Some(deadline)
    }

    pub(in crate::server) fn flush_today_animation(&mut self, reg: &Registry) {
        if self.today_animation_deadline().is_none() {
            if let Some(view) = self.today.as_mut() {
                view.animation_due = None;
                view.pulse = 0;
            }
            return;
        }
        if self
            .today
            .as_mut()
            .is_some_and(|view| view.advance_flow(Instant::now()))
        {
            self.send_today_damage(reg, self.chrome_area().0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniterm_core::timeline::{TimelineEntry, TimelineKind};

    #[test]
    fn flow_cards_use_provider_colors_shared_hits_and_bounded_animation() {
        for theme in [uniterm_core::Theme::dark(), uniterm_core::Theme::light()] {
            let mut view = Today::new(Rect::new(0, 0, 140, 44));
            view.mode = TodayMode::Flow;
            for (index, provider) in uniterm_core::agent::PROVIDERS.iter().enumerate() {
                Arc::make_mut(&mut view.day).entries.push(TimelineEntry {
                    work_summary: None,
                    sequence: index as u64 + 1,
                    timestamp_ms: index as u64,
                    context: TimelineContext {
                        pane: Some(PaneId(index as u64 + 1)),
                        project_name: "日本語\x1b[2J".into(),
                        ..Default::default()
                    },
                    invocation: Some(index as u64 + 1),
                    provider: provider.id.into(),
                    session_id: None,
                    parent_session_id: None,
                    parent_invocation: (index > 0).then_some(1),
                    kind: TimelineKind::Agent,
                    summary: "Working 👩‍💻".into(),
                });
            }
            view.rebuild_rows();
            view.compose(&theme);
            for (rect, hit) in &view.hits {
                if let TodayHit::Row(index) = hit {
                    assert_eq!(
                        view.grid.get(rect.x, rect.y).fg,
                        uniterm_core::agent::PROVIDERS[*index].color
                    );
                    assert_eq!(view.grid.get(rect.x, rect.y).ch, '╭');
                    assert_eq!(view.grid.get(rect.right() - 1, rect.bottom() - 1).ch, '╯');
                }
            }
            let start = Instant::now();
            view.pulse = 1;
            view.animation_due = Some(start);
            view.compose(&theme);
            let mut frames = 0;
            for tick in 0..12 {
                view.grid.clear_damage();
                if view.advance_flow(start + Duration::from_millis(tick * 60)) {
                    assert!(view.grid.is_dirty());
                    view.grid.clear_damage();
                    view.compose(&theme);
                    assert!(
                        !view.grid.is_dirty(),
                        "incremental pulse must match complete composition"
                    );
                    frames += 1;
                }
            }
            assert_eq!(frames, 8);
            assert_eq!(view.animation_due, None);
            assert_eq!(view.pulse, 0);
            view.grid.clear_damage();
            let start = Instant::now();
            for _ in 0..100 {
                view.compose(&theme);
                assert!(!view.grid.is_dirty());
            }
            eprintln!("Flow 140x44 compose average: {:?}", start.elapsed() / 100);
            let mut output = Vec::new();
            Renderer::new().render_pane_damage(&view.grid, 0, 0, &mut output);
            assert!(output.is_empty());
            view.selected = view.rows.len() - 1;
            for (width, height) in [(1, 1), (20, 5), (40, 12), (80, 24)] {
                view.grid = Grid::new(width, height);
                view.compose(&theme);
                assert!(view
                    .hits
                    .iter()
                    .all(|(rect, _)| rect.right() <= width && rect.bottom() <= height));
                view.grid.clear_damage();
                view.compose(&theme);
                assert!(!view.grid.is_dirty());
            }
        }
    }
}
