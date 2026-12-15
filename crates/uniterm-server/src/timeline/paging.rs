//! Exact cursor paging and wire limits for Today and control readers.
use super::cache::haystack;
use super::*;

impl Index {
    /// A live view may show a newer committed revision. Keep exact historical
    /// cursors for control requests and avoid lifetime replay when a concurrent
    /// reader already advanced the same Workspace's index.
    pub(crate) fn query_view(
        &mut self,
        name: &str,
        date: &str,
        filter: &str,
        before: Option<u64>,
        through: u64,
    ) -> std::io::Result<TimelineDay> {
        // A cursor merely read from disk is not yet known to match the journal.
        let through = if self.loaded.as_deref() == Some(name) && !self.unverified {
            through.max(self.sequence)
        } else {
            through
        };
        self.query(name, date, filter, before, through)
    }

    /// Read at most one page. `before` is exclusive and stable across appends.
    pub(crate) fn query(
        &mut self,
        name: &str,
        date: &str,
        filter: &str,
        before: Option<u64>,
        through: u64,
    ) -> std::io::Result<TimelineDay> {
        let day = local_day(date)?;
        match self.query_once(name, day, filter, before, through) {
            Ok(day) => Ok(day),
            // The cache is sound and already holds everything durable. A
            // rebuild would read lifetime history only to fail the same way.
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<SourceBehind>()) =>
            {
                Err(error)
            }
            Err(_) => {
                // Invalidate memory before fallible cleanup or retry. Never
                // let a partial advance raise the next view's cursor.
                self.loaded = None;
                let root = Self::root(name);
                if root.try_exists()? {
                    std::fs::remove_dir_all(root)?;
                }
                self.query_once(name, local_day(date)?, filter, before, through)
                    .inspect_err(|_| self.loaded = None)
            }
        }
    }

    pub(super) fn query_once(
        &mut self,
        name: &str,
        mut day: TimelineDay,
        filter: &str,
        before: Option<u64>,
        through: u64,
    ) -> std::io::Result<TimelineDay> {
        self.update(name, through)?;
        let filter = filter.to_lowercase();
        let mut entries = self.read_page(&Self::root(name), &mut day, &filter, before, through)?;
        // An exact older cursor can be requested by another reader racing this
        // one. Keep the durable index and reproject only its invocation context.
        // That replay reads lifetime history, so pay for it only when this
        // page depends on the context: an entry awaiting its Project, or the
        // agents carried into today. Every other older page is exact as is.
        let carried = before.is_none() && day.date == local_day("today")?.date;
        let contextual = entries
            .iter()
            .any(|entry| entry.context.project.is_none() && entry.context.pane.is_some());
        let previous;
        let projection = if through < self.sequence && (carried || contextual) {
            previous = projection_through(name, through, &mut self.work)?;
            &previous
        } else {
            &self.projection
        };
        for entry in &mut entries {
            if entry.context.project.is_none() {
                if let Some(pane) = entry.context.pane {
                    if projection
                        .agents
                        .get(&pane.0)
                        .is_some_and(|agent| Some(agent.sequence) == entry.invocation)
                    {
                        if let Some(context) = projection.panes.get(&pane.0) {
                            entry.context = context.clone();
                        }
                    }
                }
            }
        }
        day.times = entries.iter().map(|e| local_time(e.timestamp_ms)).collect();
        day.axis = (0..=4)
            .map(|i| local_time(day.start_ms + (day.end_ms - day.start_ms) * i / 4))
            .collect();
        day.entries = entries;
        // Open agents and their descendants remain visible when overnight
        // silence or a busy page hides their observations. Preserve the real
        // timestamp and cursor rather than manufacturing new activity.
        if carried {
            let visible: HashSet<_> = day.entries.iter().map(|entry| entry.sequence).collect();
            let mut active: Vec<_> = projection
                .agents
                .values()
                .filter(|agent| !agent.exited)
                .filter_map(|agent| agent.last.as_ref())
                .chain(
                    projection
                        .children
                        .iter()
                        .filter(|(pane, _)| {
                            projection
                                .agents
                                .get(pane)
                                .is_some_and(|agent| !agent.exited)
                        })
                        .flat_map(|(_, children)| children.values()),
                )
                .filter(|entry| !visible.contains(&entry.sequence))
                .map(|entry| {
                    let context = if entry.context.project.is_none() {
                        entry
                            .context
                            .pane
                            .and_then(|pane| projection.panes.get(&pane.0))
                    } else {
                        None
                    };
                    (entry, context)
                })
                .filter(|(entry, context)| {
                    filter.is_empty()
                        || haystack(
                            context.unwrap_or(&entry.context),
                            &entry.provider,
                            entry.session_id.as_deref(),
                        )
                        .contains(&filter)
                })
                .collect();
            active.sort_unstable_by_key(|(entry, _)| entry.sequence);
            day.active_agents_truncated = active.len() > PAGE_SIZE;
            day.active_agents = active
                .into_iter()
                .take(PAGE_SIZE)
                .map(|(entry, context)| {
                    let mut entry = entry.clone();
                    if let Some(context) = context {
                        entry.context = context.clone();
                    }
                    entry
                })
                .collect();
        }
        day.current_sequence = through;
        day.partial_history = true;
        fit_wire(day, uniterm_proto::CONTROL_MAX_FRAME_BYTES as usize - 8192)
    }
}

/// Count escaped JSON without allocating a second copy of the entire page.
#[derive(Default)]
struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_bytes(value: &impl Serialize) -> std::io::Result<usize> {
    let mut count = ByteCount::default();
    serde_json::to_writer(&mut count, value).map_err(std::io::Error::other)?;
    Ok(count.0)
}

/// Reserve the newest observation, then fit the Project summary, older
/// observations and finally carried agents. Stop measuring each array at
/// its first rejected item. Removing an observation also removes its time.
fn fit_wire(mut day: TimelineDay, budget: usize) -> std::io::Result<TimelineDay> {
    let mut entries = std::mem::take(&mut day.entries);
    let mut times = std::mem::take(&mut day.times);
    let mut projects = std::mem::take(&mut day.projects);
    let mut active = std::mem::take(&mut day.active_agents);
    // The cursor may grow from null to a 20-digit sequence. Truncation
    // flags can only shrink from false to true. Empty arrays include brackets.
    let cursor = day.next_before;
    day.next_before = Some(u64::MAX);
    let mut bytes = json_bytes(&day)?;
    day.next_before = cursor;
    let mut pairs = entries.iter().zip(&times).rev();
    if let Some((entry, time)) = pairs.next() {
        bytes += json_bytes(entry)? + json_bytes(time)?;
    }
    let mut full = false;
    for (i, project) in projects.iter().enumerate() {
        let size = json_bytes(project)? + usize::from(i != 0);
        if i > 0 && bytes + size > budget {
            projects.truncate(i);
            day.projects_truncated = true;
            full = true;
            break;
        }
        bytes += size;
    }
    if bytes > budget {
        return Err(std::io::Error::other(
            "Timeline observation exceeds the control frame budget",
        ));
    }
    for (i, (entry, time)) in pairs.enumerate() {
        bytes += json_bytes(entry)? + json_bytes(time)? + 2;
        if full || bytes > budget {
            let remove = entries.len() - (i + 1);
            entries.drain(..remove);
            times.drain(..remove);
            day.next_before = entries.first().map(|entry| entry.sequence);
            full = true;
            break;
        }
    }
    for (i, entry) in active.iter().enumerate() {
        bytes += json_bytes(entry)? + usize::from(i != 0);
        if full || bytes > budget {
            active.truncate(i);
            day.active_agents_truncated = true;
            break;
        }
    }
    day.projects = projects;
    day.entries = entries;
    day.times = times;
    day.active_agents = active;
    Ok(day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_budget_keeps_newest_observation_then_projects_before_carryovers() {
        let context = TimelineContext {
            project: Some(ProjectId(1)),
            root: "日本語\n".repeat(32),
            ..Default::default()
        };
        let entry = |sequence| TimelineEntry {
            sequence,
            timestamp_ms: 1,
            context: context.clone(),
            invocation: None,
            provider: "example".into(),
            session_id: None,
            parent_session_id: None,
            parent_invocation: None,
            kind: TimelineKind::Agent,
            summary: "\t".repeat(256),
            work_summary: None,
        };
        let newest = u64::MAX;
        let mut page = TimelineDay {
            entries: vec![entry(newest)],
            times: vec!["09:00".into()],
            next_before: Some(newest),
            projects: vec![context.clone()],
            ..Default::default()
        };
        let minimum = serde_json::to_vec(&page).unwrap().len();
        assert!(fit_wire(page.clone(), minimum - 1).is_err());
        page.next_before = None;
        page.entries.insert(0, entry(newest - 1));
        page.times.insert(0, "08:59".into());
        page.projects.push(TimelineContext {
            project: Some(ProjectId(2)),
            ..context.clone()
        });
        page.active_agents.push(entry(1));
        let full = serde_json::to_vec(&page).unwrap().len();
        assert_eq!(json_bytes(&page).unwrap(), full);
        assert_eq!(fit_wire(page.clone(), full + 16).unwrap(), page);
        let without_agent = fit_wire(page.clone(), full - 1).unwrap();
        assert_eq!(without_agent.entries, page.entries);
        assert_eq!(without_agent.projects, page.projects);
        assert!(without_agent.active_agents_truncated);
        assert!(without_agent.active_agents.is_empty());

        let small = fit_wire(page, minimum).unwrap();
        assert_eq!(small.entries, [entry(newest)]);
        assert_eq!(small.times, ["09:00"]);
        assert_eq!(small.next_before, Some(newest));
        assert_eq!(small.projects.len(), 1);
        assert!(small.projects_truncated && small.active_agents_truncated);
        assert!(serde_json::to_vec(&small).unwrap().len() <= minimum);
    }
}
