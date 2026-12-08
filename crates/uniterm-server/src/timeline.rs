//! Runtime-owned, rebuildable day index over the authoritative event log.
//! Index I/O never enters the renderer; only a bounded day crosses the seam.

use crate::eventlog::{EventEnvelope, LogEvent};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, Seek, Write};
use std::path::PathBuf;
use uniterm_core::{
    timeline::{TimelineContext, TimelineDay, TimelineEntry, TimelineKind},
    PaneId, ProjectId,
};

const DAY_MS: u64 = 86_400_000;
const PAGE_SIZE: usize = 128;
const INDEX_VERSION: u32 = 6;

/// Lightweight search/summary metadata lets paging leave retained content on disk.
#[derive(Serialize, Deserialize)]
struct RowPointer {
    sequence: u64,
    timestamp_ms: u64,
    context: TimelineContext,
    provider: String,
    session_id: Option<String>,
    offset: u64,
    bytes: u64,
}

struct BucketWriter {
    encoder: crate::privacy::LineEncoder,
    rows: std::io::BufWriter<std::fs::File>,
    pointers: std::io::BufWriter<std::fs::File>,
    offset: u64,
}

impl BucketWriter {
    fn open(name: &str, root: &std::path::Path, bucket: u64) -> std::io::Result<Self> {
        let encoder = crate::privacy::LineEncoder::for_workspace(name)?;
        let rows = crate::persist::open_private_append(&root.join(format!("{bucket}.jsonl")))?;
        let offset = rows.metadata()?.len();
        let pointers = crate::persist::open_private_append(&root.join(format!("{bucket}.rows")))?;
        Ok(Self {
            encoder,
            rows: std::io::BufWriter::new(rows),
            pointers: std::io::BufWriter::new(pointers),
            offset,
        })
    }

    fn append(&mut self, entry: TimelineEntry) -> std::io::Result<()> {
        let record = serde_json::to_string(&entry).map_err(std::io::Error::other)? + "\n";
        let record = self.encoder.encode(&record)?;
        let pointer = RowPointer {
            sequence: entry.sequence,
            timestamp_ms: entry.timestamp_ms,
            context: entry.context,
            provider: entry.provider,
            session_id: entry.session_id,
            offset: self.offset,
            bytes: record.len() as u64,
        };
        self.rows.write_all(record.as_bytes())?;
        let metadata = serde_json::to_string(&pointer).map_err(std::io::Error::other)? + "\n";
        self.pointers
            .write_all(self.encoder.encode(&metadata)?.as_bytes())?;
        self.offset += pointer.bytes;
        Ok(())
    }

    fn sync(&mut self) -> std::io::Result<()> {
        self.rows.flush()?;
        self.pointers.flush()?;
        self.rows.get_ref().sync_all()?;
        self.pointers.get_ref().sync_all()
    }
}

/// Cumulative reads and decodes of one index, so a regression that returns to
/// rereading lifetime history shows up as a number rather than as a wait.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Work {
    /// Times the derived files were discarded and rebuilt from the origin.
    rebuilds: u64,
    /// Times a replaced stream was rejoined at the last indexed record.
    resyncs: u64,
    /// Source bytes and records read from the journal and its archives.
    source_bytes: u64,
    source_events: u64,
    /// Records fully deserialized because the day projection observes them.
    decoded_events: u64,
    /// Structural projections deserialized; superseded ones are skipped.
    structures: u64,
    /// Pointer bytes and rows read from day buckets to answer queries.
    pointer_bytes: u64,
    pointer_rows: u64,
}

/// The request cursor is ahead of the durable journal. The cache is intact,
/// so this must not discard it the way a corrupt derived file does.
#[derive(Debug)]
struct SourceBehind;

impl std::fmt::Display for SourceBehind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Timeline source has not reached its committed cursor")
    }
}

impl std::error::Error for SourceBehind {}

/// What the index needs to know about a record before paying to build it.
/// Most journal bytes are structural projections and events the day view
/// never shows; those are tokenized once and never allocated.
enum EventClass {
    /// A whole-Workspace structure. Only the newest one before an observed
    /// event matters, because each replaces the previous completely.
    Structure,
    /// An event `Projection::observe` reads.
    Observed,
    /// Everything else changes neither the projection nor a day.
    Ignored,
}

impl EventClass {
    fn of(variant: &str) -> Self {
        match variant {
            "WorkspaceProjected" => Self::Structure,
            "ProjectSelected"
            | "AgentBound"
            | "AgentResumed"
            | "AgentDelegated"
            | "AgentStatus"
            | "AgentSessionObserved"
            | "AgentDetail"
            | "TaskObserved"
            | "AgentSessionLinked"
            | "AgentUnbound"
            | "PaneClosed"
            | "TimelineNote"
            | "TimelinePrompt"
            | "TimelineResumed"
            | "TimelineBoundary" => Self::Observed,
            _ => Self::Ignored,
        }
    }
}

impl<'de> Deserialize<'de> for EventClass {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Tag;
        impl<'de> serde::de::Visitor<'de> for Tag {
            type Value = EventClass;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("one event variant")
            }

            fn visit_str<E: serde::de::Error>(self, variant: &str) -> Result<EventClass, E> {
                Ok(EventClass::of(variant))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<EventClass, A::Error> {
                let Some(variant) = map.next_key::<String>()? else {
                    return Err(serde::de::Error::custom("empty event"));
                };
                map.next_value::<serde::de::IgnoredAny>()?;
                if map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(serde::de::Error::custom("ambiguous event"));
                }
                Ok(EventClass::of(&variant))
            }
        }
        deserializer.deserialize_any(Tag)
    }
}

/// The envelope fields that order and classify a record.
#[derive(Deserialize)]
struct Peek {
    version: u32,
    sequence: u64,
    event: EventClass,
}

/// Identity of one source record that survives compaction, rename and
/// encryption: a hash of its decoded line.
fn line_digest(line: &str) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let plain = crate::privacy::decode_line(line.trim_end_matches(['\r', '\n']))?;
    Ok(format!(
        "{:x}",
        Sha256::digest(plain.trim_end_matches(['\r', '\n']).as_bytes())
    ))
}

/// The filter text of one pointer, shared by the streaming and cached scans.
fn haystack(context: &TimelineContext, provider: &str, session: Option<&str>) -> String {
    format!(
        "{} {} {} {} {}",
        context.project_name,
        context.root,
        context.branch,
        provider,
        session.unwrap_or("")
    )
    .to_lowercase()
}

/// Rows kept in memory across all cached buckets. Larger days stream.
const CACHED_ROWS: usize = 262_144;
/// Distinct context, provider and session combinations kept per bucket.
const CACHED_LABELS: usize = 16_384;
/// A local day touches at most three UTC buckets; keep one day and a spare.
const CACHED_BUCKETS: usize = 4;

/// One pointer without its repeated strings.
#[derive(Clone, Copy)]
struct CachedRow {
    sequence: u64,
    timestamp_ms: u64,
    offset: u64,
    bytes: u64,
    label: u32,
}

/// Pointer rows of one day bucket, parsed once. Bucket files only grow, so a
/// later query reads the bytes appended since and nothing else.
struct BucketCache {
    bucket: u64,
    /// Bytes of the pointer file already parsed into `rows`.
    consumed: u64,
    /// The bucket exceeded the memory bound and is streamed on every query.
    overflow: bool,
    rows: Vec<CachedRow>,
    labels: Vec<(TimelineContext, String)>,
    interned: HashMap<String, u32>,
    label_bytes: usize,
    summary: ProjectSummary,
}

/// Independent of paging and filtering. Advance across new pointers once, while
/// retaining the first-seen Project order and its latest context at this cursor.
#[derive(Default)]
struct ProjectSummary {
    bounds: (u64, u64),
    end: usize,
    order: Vec<u64>,
    labels: HashMap<u64, u32>,
}

impl BucketCache {
    fn extend(
        &mut self,
        file: std::fs::File,
        budget: usize,
        work: &mut Work,
    ) -> std::io::Result<bool> {
        let mut reader = std::io::BufReader::new(file);
        reader.seek(std::io::SeekFrom::Start(self.consumed))?;
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                return Ok(true);
            }
            if !line.ends_with('\n') {
                return Err(std::io::Error::other("Truncated timeline row index"));
            }
            let pointer: RowPointer = serde_json::from_str(&crate::privacy::decode_line(&line)?)
                .map_err(std::io::Error::other)?;
            work.pointer_bytes += read as u64;
            work.pointer_rows += 1;
            let key = format!(
                "{}\u{0}{}\u{0}{}",
                serde_json::to_string(&pointer.context).map_err(std::io::Error::other)?,
                pointer.provider,
                pointer.session_id.as_deref().unwrap_or("")
            );
            let label = match self.interned.get(&key) {
                Some(label) => *label,
                None => {
                    if self.labels.len() >= CACHED_LABELS {
                        return Ok(false);
                    }
                    let label = self.labels.len() as u32;
                    let text = haystack(
                        &pointer.context,
                        &pointer.provider,
                        pointer.session_id.as_deref(),
                    );
                    // Context, the search string and the intern key all own data.
                    // Bound their size as well as their count for long paths.
                    self.label_bytes += key.len() * 2 + text.len();
                    if self.label_bytes > 1024 * 1024 {
                        return Ok(false);
                    }
                    self.labels.push((pointer.context, text));
                    self.interned.insert(key, label);
                    label
                }
            };
            if self.rows.len() >= budget {
                return Ok(false);
            }
            if self
                .rows
                .last()
                .is_some_and(|row| row.sequence >= pointer.sequence)
            {
                return Err(std::io::Error::other("Timeline row index out of order"));
            }
            self.rows.push(CachedRow {
                sequence: pointer.sequence,
                timestamp_ms: pointer.timestamp_ms,
                offset: pointer.offset,
                bytes: pointer.bytes,
                label,
            });
            self.consumed += read as u64;
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Invocation {
    sequence: u64,
    provider: String,
    session: Option<String>,
    #[serde(default)]
    last: Option<TimelineEntry>,
    #[serde(default)]
    exited: bool,
    #[serde(default)]
    parent_invocation: Option<u64>,
    #[serde(default)]
    process_group: Option<i32>,
    #[serde(default)]
    work_summary: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Projection {
    projects: HashMap<u64, TimelineContext>,
    panes: HashMap<u64, TimelineContext>,
    agents: HashMap<u64, Invocation>,
    #[serde(default)]
    children: HashMap<u64, HashMap<String, TimelineEntry>>,
    #[serde(default)]
    read_only_managers: HashSet<u64>,
}

/// Rebuild the invocation context as it stood at an older cursor. This reads
/// lifetime history, so callers use it only when a page actually depends on
/// that context, and every byte is charged to `work` like an index build.
fn projection_through(name: &str, through: u64, work: &mut Work) -> std::io::Result<Projection> {
    let mut projection = Projection::default();
    if through == 0 {
        return Ok(projection);
    }
    let file = std::fs::File::open(crate::eventlog::EventLog::path(name))?;
    let mut reader = crate::history::Reader::new(name, file, 0)?;
    let mut line = String::new();
    // Same economy as the index build: records the projection ignores are
    // only tokenized, and of consecutive structures only the last is built.
    let mut structure: Option<String> = None;
    fn structural(
        projection: &mut Projection,
        pending: Option<String>,
        work: &mut Work,
    ) -> std::io::Result<()> {
        if let Some(pending) = pending {
            let envelope: EventEnvelope =
                serde_json::from_str(&pending).map_err(std::io::Error::other)?;
            work.structures += 1;
            projection.observe(&envelope);
        }
        Ok(())
    }
    let mut sequence = 0;
    while sequence < through {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 || !line.ends_with('\n') {
            break;
        }
        let decoded = crate::privacy::decode_line(&line)?;
        match serde_json::from_str::<Peek>(&decoded) {
            Ok(peek) => {
                if peek.sequence > through {
                    break;
                }
                match peek.event {
                    EventClass::Ignored => {}
                    EventClass::Structure => structure = Some(decoded.into_owned()),
                    EventClass::Observed => {
                        structural(&mut projection, structure.take(), work)?;
                        let envelope: EventEnvelope =
                            serde_json::from_str(&decoded).map_err(std::io::Error::other)?;
                        work.decoded_events += 1;
                        projection.observe(&envelope);
                    }
                }
                sequence = peek.sequence;
            }
            Err(_) => {
                // Legacy records carry no envelope. Number them the way the
                // index build does, so the same cursor names the same record.
                structural(&mut projection, structure.take(), work)?;
                let event: LogEvent =
                    serde_json::from_str(&decoded).map_err(std::io::Error::other)?;
                sequence += 1;
                work.decoded_events += 1;
                projection.observe(&EventEnvelope {
                    version: 1,
                    sequence,
                    timestamp_ms: 0,
                    workspace: name.into(),
                    event,
                });
            }
        }
        work.source_bytes += read as u64;
        work.source_events += 1;
    }
    structural(&mut projection, structure.take(), work)?;
    Ok(projection)
}

impl Projection {
    fn project_structure(&mut self, state: &crate::eventlog::StructuralProjection) {
        self.projects = state
            .projects
            .iter()
            .map(|p| {
                (
                    p.id.0,
                    TimelineContext {
                        project: Some(p.id),
                        project_name: p.name.clone(),
                        root: p.root.clone(),
                        branch: p
                            .metadata
                            .iter()
                            .find(|(key, _)| key == "uniterm.worktree.branch")
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        self.panes.clear();
        self.read_only_managers.clear();
        for window in &state.windows {
            for pane in &window.panes {
                if pane
                    .metadata
                    .iter()
                    .any(|(key, value)| key == "uniterm.manager.scope" && value == "read_only")
                {
                    self.read_only_managers.insert(pane.id.0);
                }
                let mut context = self
                    .projects
                    .get(&window.project.0)
                    .cloned()
                    .unwrap_or_default();
                context.pane = Some(pane.id);
                context.tab = window.name.clone().unwrap_or_default();
                self.panes.insert(pane.id.0, context);
            }
        }
        if let Some(pane) = &state.overwatch_pane {
            if pane
                .metadata
                .iter()
                .any(|(key, value)| key == "uniterm.manager.scope" && value == "read_only")
            {
                self.read_only_managers.insert(pane.id.0);
            }
            self.panes.insert(
                pane.id.0,
                TimelineContext {
                    pane: Some(pane.id),
                    root: pane.cwd.clone().unwrap_or_default(),
                    tab: "Overwatch".into(),
                    ..Default::default()
                },
            );
        }
    }

    fn observe(&mut self, envelope: &EventEnvelope) -> Option<TimelineEntry> {
        if let LogEvent::AgentResumed {
            structure: Some(state),
            ..
        } = &envelope.event
        {
            self.project_structure(state);
        }
        let mut entry = TimelineEntry {
            work_summary: None,
            sequence: envelope.sequence,
            timestamp_ms: envelope.timestamp_ms,
            context: TimelineContext::default(),
            invocation: None,
            provider: String::new(),
            session_id: None,
            parent_session_id: None,
            parent_invocation: None,
            kind: TimelineKind::Agent,
            summary: String::new(),
        };
        let pane = match &envelope.event {
            LogEvent::WorkspaceProjected { state } => {
                self.project_structure(state);
                return None;
            }
            LogEvent::ProjectSelected { project } => {
                entry.context =
                    self.projects
                        .get(project)
                        .cloned()
                        .unwrap_or_else(|| TimelineContext {
                            project: Some(ProjectId(*project)),
                            project_name: format!("Project {project}"),
                            ..Default::default()
                        });
                entry.kind = TimelineKind::Visit;
                entry.summary = "Visited Project".into();
                None
            }
            LogEvent::AgentBound {
                pane,
                agent,
                invocation,
            } => {
                self.children.remove(pane);
                self.agents.insert(
                    *pane,
                    Invocation {
                        sequence: envelope.sequence,
                        provider: agent.clone(),
                        process_group: *invocation,
                        work_summary: None,
                        session: None,
                        last: None,
                        exited: false,
                        parent_invocation: None,
                    },
                );
                entry.summary = "Started".into();
                Some(*pane)
            }
            LogEvent::AgentResumed {
                pane,
                provider,
                session_id,
                predecessor,
                invocation,
                ..
            } => {
                self.children.remove(pane);
                self.agents.insert(
                    *pane,
                    Invocation {
                        sequence: envelope.sequence,
                        provider: provider.clone(),
                        process_group: *invocation,
                        work_summary: None,
                        session: session_id.clone(),
                        last: None,
                        exited: false,
                        parent_invocation: None,
                    },
                );
                entry.summary = predecessor.map_or_else(
                    || "Resumed saved session".into(),
                    |sequence| format!("Resumed from event #{sequence}"),
                );
                Some(*pane)
            }
            LogEvent::AgentDelegated {
                pane,
                invocation,
                parent_invocation,
                context,
            } => {
                let agent = self.agents.get_mut(pane)?;
                if agent.sequence != *invocation || invocation == parent_invocation {
                    return None;
                }
                agent.parent_invocation = Some(*parent_invocation);
                entry.context = context.clone();
                entry.summary = "Launched from agent Pane".into();
                Some(*pane)
            }
            LogEvent::AgentStatus { pane, status } => {
                if let Some(agent) = self.agents.get_mut(pane) {
                    agent.exited = *status == uniterm_core::AgentStatus::Exited;
                }
                entry.summary = format!("{status:?}");
                Some(*pane)
            }
            LogEvent::AgentSessionObserved {
                pane,
                provider,
                session_id,
                ..
            } => {
                let agent = self.agents.entry(*pane).or_insert_with(|| Invocation {
                    sequence: envelope.sequence,
                    provider: provider.clone(),
                    process_group: None,
                    work_summary: None,
                    session: None,
                    last: None,
                    exited: false,
                    parent_invocation: None,
                });
                if matches!((&agent.session, session_id), (Some(old), Some(new)) if old != new) {
                    self.children.remove(pane);
                    agent.work_summary = None;
                }
                if session_id.is_some() {
                    agent.session = session_id.clone();
                }
                entry.summary = "Session identified".into();
                Some(*pane)
            }
            LogEvent::AgentDetail {
                pane,
                invocation,
                detail: uniterm_core::AgentDetail::Summary { text },
            } => {
                let agent = self.agents.get_mut(pane)?;
                // Details are logged only after the live foreground/provider
                // checks accept them. A binding may predate PID discovery, so
                // its first accepted detail can refine that unknown identity
                // without changing the invocation's event sequence.
                if !agent.exited && agent.process_group.is_none() {
                    agent.process_group = *invocation;
                }
                if agent.exited || agent.process_group != *invocation {
                    return None;
                }
                let text = uniterm_core::agent_detail::bounded_text(
                    text.trim(),
                    uniterm_core::agent_detail::DETAIL_TEXT_LIMIT,
                );
                let summary = (!text.is_empty()).then_some(text);
                if summary == agent.work_summary {
                    return None;
                }
                agent.work_summary = summary;
                entry.summary = "Task summary updated".into();
                Some(*pane)
            }
            LogEvent::TaskObserved { task } => {
                let pane = task.context.pane?.0;
                let agent = self.agents.get_mut(&pane)?;
                if task.context.invocation != Some(agent.sequence)
                    || agent.exited
                    || task.context.observed.as_ref().is_some_and(|old| {
                        old.session_id.is_some() && old.session_id != agent.session
                    })
                {
                    return None;
                }
                agent.work_summary = Some(task.title.clone());
                entry.summary = format!("Task #{}: {}", task.id, task.status.display());
                Some(pane)
            }
            LogEvent::AgentSessionLinked {
                pane,
                provider,
                session_id,
                parent_session_id,
                work_summary,
            } => {
                entry.context = self.panes.get(pane).cloned().unwrap_or_default();
                // A harness child may share its parent's PTY. It is not the
                // Pane's root invocation and cannot inherit its resume target.
                entry.context.pane = Some(PaneId(*pane));
                entry.provider = provider.clone();
                entry.session_id = Some(session_id.clone());
                entry.parent_session_id = Some(parent_session_id.clone());
                entry.work_summary = match work_summary {
                    Some(text) => {
                        let text = uniterm_core::agent_detail::bounded_text(
                            text.trim(),
                            uniterm_core::agent_detail::DETAIL_TEXT_LIMIT,
                        );
                        (!text.is_empty()).then_some(text)
                    }
                    None => self
                        .children
                        .get(pane)
                        .and_then(|children| children.get(session_id))
                        .and_then(|previous| previous.work_summary.clone()),
                };
                entry.summary = "Child session observed".into();
                None
            }
            LogEvent::AgentUnbound { pane } | LogEvent::PaneClosed { pane } => {
                self.children.remove(pane);
                let agent = self.agents.remove(pane)?;
                entry.work_summary.clone_from(&agent.work_summary);
                entry.invocation = Some(agent.sequence);
                entry.context = agent
                    .last
                    .as_ref()
                    .map(|last| last.context.clone())
                    .unwrap_or_default();
                entry.parent_invocation = agent.parent_invocation;
                entry.provider = agent.provider;
                entry.session_id = agent.session;
                entry.summary = "Ended".into();
                Some(*pane)
            }
            LogEvent::TimelineNote { context, text } => {
                entry.context = context.clone();
                entry.kind = TimelineKind::Note;
                entry.summary = text.clone();
                None
            }
            LogEvent::TimelinePrompt { context, text } => {
                entry.context = context.clone();
                entry.kind = TimelineKind::Prompt;
                entry.summary = text.clone();
                None
            }
            LogEvent::TimelineResumed { predecessor, pane } => {
                entry.summary = format!("Resumed from event #{predecessor}");
                Some(*pane)
            }
            LogEvent::TimelineBoundary { reason } => {
                self.agents.clear();
                self.children.clear();
                entry.kind = TimelineKind::Boundary;
                entry.summary = reason.clone();
                None
            }
            _ => return None,
        };
        if let Some(pane) = pane {
            if !matches!(&envelope.event, LogEvent::AgentDelegated { .. }) {
                if let Some(context) = self.panes.get(&pane) {
                    entry.context = context.clone();
                } else if let Some(context) = self
                    .agents
                    .get(&pane)
                    .and_then(|agent| agent.last.as_ref())
                    .map(|last| &last.context)
                {
                    entry.context = context.clone();
                }
            }
            entry.context.pane = Some(PaneId(pane));
            if let Some(agent) = self.agents.get(&pane) {
                entry.invocation = Some(agent.sequence);
                entry.parent_invocation = agent.parent_invocation;
                entry.provider = agent.provider.clone();
                entry.session_id = agent.session.clone();
                entry.work_summary.clone_from(&agent.work_summary);
            }
        }
        // Wire frames and index pages stay bounded even when child-supplied
        // session metadata or historical labels are unusually large.
        fn limit(text: &mut String, max: usize) {
            if text.len() > max {
                let mut end = max;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
        }
        limit(&mut entry.context.project_name, 128);
        limit(&mut entry.context.root, 1024);
        limit(&mut entry.context.branch, 128);
        limit(&mut entry.context.tab, 128);
        limit(&mut entry.provider, 64);
        if let Some(session) = &mut entry.session_id {
            limit(session, 512);
        }
        if let Some(session) = &mut entry.parent_session_id {
            limit(session, 512);
        }
        limit(&mut entry.summary, 4096);
        if let LogEvent::AgentSessionLinked { pane, .. } = &envelope.event {
            let children = self.children.entry(*pane).or_default();
            if let Some(session) = &entry.session_id {
                if children.len() < PAGE_SIZE || children.contains_key(session) {
                    children.insert(session.clone(), entry.clone());
                }
            }
        }
        if let Some(pane) = pane {
            if let Some(agent) = self.agents.get_mut(&pane) {
                agent.last = Some(entry.clone());
            }
        }
        Some(entry)
    }
}

/// Cache metadata is discarded after an interrupted update or a replaced log.
/// It holds only live context and byte positions, never lifetime observations.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Index {
    #[serde(default)]
    version: u32,
    #[serde(skip)]
    loaded: Option<String>,
    offset: u64,
    sequence: u64,
    inode: u64,
    projection: Projection,
    /// Digest of the record at `sequence`. Compaction replaces the journal
    /// inode; this proves the new stream continues the indexed one, so the
    /// index is extended instead of rebuilt from the origin.
    #[serde(default)]
    anchor: Option<String>,
    /// Encoded length of the anchor record when it ends exactly at `offset`,
    /// so a reopened index can prove its position with one short read. Zero
    /// means the record lies elsewhere and the stream is rejoined instead.
    #[serde(default)]
    anchor_bytes: u64,
    /// The cursor was read from disk and not yet checked against the journal.
    #[serde(skip)]
    unverified: bool,
    /// Test-only override of `CACHED_ROWS`.
    #[serde(skip)]
    row_cap: Option<usize>,
    #[serde(skip)]
    work: Work,
    #[serde(skip)]
    days: Vec<BucketCache>,
}

impl Index {
    fn root(name: &str) -> PathBuf {
        crate::persist::snapshot_path(name).with_extension("timeline")
    }

    /// Read and decode counters since this index value was created.
    #[cfg(test)]
    pub(crate) fn work(&self) -> Work {
        self.work
    }

    /// Adopt the saved index of `name` once. Anything unreadable is an empty
    /// index, which the next update rebuilds.
    fn load(&mut self, name: &str, root: &std::path::Path) {
        if self.loaded.as_deref() == Some(name) {
            return;
        }
        let (work, row_cap) = (self.work, self.row_cap);
        *self = std::fs::read(root.join("index.json"))
            .ok()
            .and_then(|bytes| {
                crate::privacy::decode(&bytes)
                    .ok()
                    .and_then(|plain| serde_json::from_slice(&plain).ok())
            })
            .unwrap_or_default();
        self.loaded = Some(name.to_owned());
        self.unverified = true;
        self.work = work;
        self.row_cap = row_cap;
    }

    /// Whether the record just before the saved offset is still the indexed
    /// one. A positioned read leaves the shared descriptor where it was.
    fn anchor_at_offset(&self, file: &std::fs::File) -> bool {
        use std::os::unix::fs::FileExt;
        let Some(start) = self
            .offset
            .checked_sub(self.anchor_bytes)
            .filter(|_| (1..=1024 * 1024).contains(&self.anchor_bytes))
        else {
            return false;
        };
        let mut bytes = vec![0; self.anchor_bytes as usize];
        file.read_exact_at(&mut bytes, start).is_ok()
            && std::str::from_utf8(&bytes).is_ok_and(|line| {
                line.ends_with('\n')
                    && line_digest(line).is_ok_and(|digest| Some(digest) == self.anchor)
            })
    }

    /// Whether answering at `through` will take long enough that a caller
    /// should show provisional content first: a rebuild, a rejoin of a
    /// replaced journal, or a large unindexed suffix. Reads only metadata and
    /// the saved index, and never changes derived files.
    pub(crate) fn slow_update(&mut self, name: &str, through: u64) -> bool {
        use std::os::unix::fs::MetadataExt;
        let root = Self::root(name);
        let path = crate::persist::snapshot_path(name).with_extension("log");
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        self.load(name, &root);
        if root.join("dirty").exists() || self.version != INDEX_VERSION || self.sequence == 0 {
            // A rebuild costs lifetime history, which is small on a young
            // Workspace: one short active journal and no archives.
            return meta.len() >= 1024 * 1024 || crate::history::archive_dir(name).exists();
        }
        if self.inode != meta.ino()
            || self.offset > meta.len()
            || (self.unverified
                && self.anchor.is_some()
                && !(1..=1024 * 1024).contains(&self.anchor_bytes))
        {
            return true;
        }
        // Bytes are the cost; a count of small records is not.
        self.sequence < through && meta.len() - self.offset >= 1024 * 1024
    }

    /// Position a reader just after the last indexed record of a stream whose
    /// inode changed. Only the segment holding that record is read. `None`
    /// means the stream is not provably the indexed one and must be rebuilt.
    fn resync(
        &mut self,
        name: &str,
        file: std::fs::File,
    ) -> std::io::Result<Option<crate::history::Reader>> {
        let Some(anchor) = self.anchor.clone().filter(|_| self.sequence != 0) else {
            return Ok(None);
        };
        // An unreadable archive fails the rebuild too, with its real error.
        let Ok(mut reader) = crate::history::Reader::new(name, file, self.sequence - 1) else {
            return Ok(None);
        };
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 || !line.ends_with('\n') {
                return Ok(None);
            }
            self.work.source_bytes += read as u64;
            self.work.source_events += 1;
            let sequence = {
                let decoded = crate::privacy::decode_line(&line)?;
                match serde_json::from_str::<Peek>(&decoded) {
                    Ok(peek) => peek.sequence,
                    Err(_) => return Ok(None),
                }
            };
            if sequence < self.sequence {
                continue;
            }
            let same = sequence == self.sequence && line_digest(&line)? == anchor;
            return Ok(same.then_some(reader));
        }
    }

    fn apply_structure(&mut self, decoded: &str) -> std::io::Result<()> {
        let envelope: EventEnvelope =
            serde_json::from_str(decoded).map_err(std::io::Error::other)?;
        self.work.structures += 1;
        self.projection.observe(&envelope);
        Ok(())
    }

    fn index_event(
        &mut self,
        name: &str,
        root: &std::path::Path,
        buckets: &mut HashMap<u64, BucketWriter>,
        envelope: &EventEnvelope,
    ) -> std::io::Result<()> {
        self.work.decoded_events += 1;
        let Some(entry) = self
            .projection
            .observe(envelope)
            .filter(|entry| entry.timestamp_ms != 0)
        else {
            return Ok(());
        };
        let bucket = entry.timestamp_ms / DAY_MS;
        if !buckets.contains_key(&bucket) && buckets.len() >= 8 {
            for writer in buckets.values_mut() {
                writer.sync()?;
            }
            buckets.clear();
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = buckets.entry(bucket) {
            slot.insert(BucketWriter::open(name, root, bucket)?);
        }
        buckets
            .get_mut(&bucket)
            .expect("opened bucket")
            .append(entry)
    }

    fn update(&mut self, name: &str, through: u64) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let root = Self::root(name);
        crate::persist::ensure_private_dir(&root)?;
        let path = crate::persist::snapshot_path(name).with_extension("log");
        let mut file = std::fs::File::open(&path)?;
        let meta = file.metadata()?;
        self.load(name, &root);
        let before = self.work;
        let replaced = self.inode != meta.ino();
        let mut reset = root.join("dirty").exists()
            || self.version != INDEX_VERSION
            || (!replaced && self.offset > meta.len());
        // A compaction, repair or rename gives the journal a new inode. That
        // alone says nothing about its content, so rejoin the stream at the
        // last indexed record and rebuild only when that record is not there.
        let mut resumed = None;
        // The saved index is always synced; journal appends need not be. After
        // a power loss the same inode can lose its tail, grow back past the
        // saved offset and reuse sequence numbers. Trust a cursor read from
        // disk only once the journal still holds the record it names.
        if !reset && !replaced && std::mem::take(&mut self.unverified) && self.sequence != 0 {
            if self.anchor.is_none() {
                // Written before anchors existed: keep the original guard.
                reset = self.sequence > through;
            } else if !self.anchor_at_offset(&file) {
                resumed = self.resync(name, file.try_clone()?)?;
                reset = resumed.is_none();
            }
        }
        if !reset && replaced {
            self.unverified = false;
            resumed = self.resync(name, file.try_clone()?)?;
            if resumed.is_some() {
                self.inode = meta.ino();
                self.work.resyncs += 1;
            } else {
                reset = true;
            }
        }
        if reset {
            for item in std::fs::read_dir(&root)? {
                let path = item?.path();
                if path.is_file() {
                    std::fs::remove_file(path)?;
                }
            }
            let work = self.work;
            *self = Self {
                version: INDEX_VERSION,
                loaded: Some(name.into()),
                inode: meta.ino(),
                work,
                row_cap: self.row_cap,
                ..Default::default()
            };
            self.work.rebuilds += 1;
            // A failed rejoin read through the shared descriptor position.
            file.rewind()?;
        }
        // An index already past the request needs no work: every row carries
        // its sequence, and a historical reader reconstructs its own context.
        if self.sequence >= through && resumed.is_none() {
            return Ok(());
        }
        crate::persist::open_private_append(&root.join("dirty"))?.sync_all()?;
        crate::persist::sync_parent_directory(&root.join("dirty"))?;
        let rejoined = resumed.is_some();
        let mut reader = match resumed {
            Some(reader) => reader,
            None => crate::history::Reader::from_offset(name, file, self.offset)?,
        };
        let mut line = String::new();
        // The newest complete source line, kept to anchor the next rejoin.
        let mut last = String::new();
        // The newest structural projection not yet applied. Consecutive ones
        // supersede each other, so only the one an observed event needs is
        // ever deserialized.
        let mut structure = String::new();
        let mut structure_pending = false;
        let mut buckets: HashMap<u64, BucketWriter> = HashMap::new();
        // Bytes of an unterminated final record, which are not yet committed.
        let mut behind = None;
        while self.sequence < through {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 || !line.ends_with('\n') {
                behind = Some(read as u64);
                break;
            }
            self.work.source_bytes += read as u64;
            self.work.source_events += 1;
            let sequence = {
                let decoded = crate::privacy::decode_line(&line)?;
                match serde_json::from_str::<Peek>(&decoded) {
                    Ok(peek) => {
                        if peek.version > crate::eventlog::EVENT_VERSION
                            || (self.sequence != 0 && peek.sequence != self.sequence + 1)
                        {
                            return Err(std::io::Error::other(
                                "Timeline source sequence or schema mismatch",
                            ));
                        }
                        match peek.event {
                            EventClass::Ignored => {}
                            EventClass::Structure => {
                                structure.clear();
                                structure.push_str(&decoded);
                                structure_pending = true;
                            }
                            EventClass::Observed => {
                                if std::mem::take(&mut structure_pending) {
                                    self.apply_structure(&structure)?;
                                }
                                let envelope: EventEnvelope = serde_json::from_str(&decoded)
                                    .map_err(std::io::Error::other)?;
                                self.index_event(name, &root, &mut buckets, &envelope)?;
                            }
                        }
                        peek.sequence
                    }
                    Err(_) => {
                        // Legacy records have no reliable wall-clock time. They
                        // seed context but do not invent activity at the Unix epoch.
                        if std::mem::take(&mut structure_pending) {
                            self.apply_structure(&structure)?;
                        }
                        let event: LogEvent =
                            serde_json::from_str(&decoded).map_err(std::io::Error::other)?;
                        let envelope = EventEnvelope {
                            version: 1,
                            sequence: self.sequence + 1,
                            timestamp_ms: 0,
                            workspace: name.into(),
                            event,
                        };
                        self.index_event(name, &root, &mut buckets, &envelope)?;
                        envelope.sequence
                    }
                }
            };
            self.sequence = sequence;
            std::mem::swap(&mut line, &mut last);
        }
        // The saved projection must reflect every record up to `sequence`.
        if structure_pending {
            self.apply_structure(&structure)?;
        }
        if !last.is_empty() {
            self.anchor = Some(line_digest(&last)?);
            self.anchor_bytes = last.len() as u64;
        } else if rejoined {
            // The offset below is re-derived and no longer follows the anchor.
            self.anchor_bytes = 0;
        }
        if let Some(offset) = reader.active_offset()? {
            // An unterminated record is read again once it is complete.
            self.offset = offset.saturating_sub(behind.unwrap_or(0));
        } else {
            // A request whose cursor precedes the active checkpoint ended
            // inside an archive. No byte offset of the active inode is known,
            // so the next update rejoins the stream at the anchor instead.
            self.inode = 0;
            self.offset = 0;
        }
        for writer in buckets.values_mut() {
            writer.sync()?;
        }
        let tmp = root.join("index.tmp");
        let mut file = crate::persist::open_private_append(&tmp)?;
        file.set_len(0)?;
        let bytes = serde_json::to_vec(&self).map_err(std::io::Error::other)?;
        file.write_all(&crate::privacy::encode(name, &bytes)?)?;
        file.sync_all()?;
        std::fs::rename(tmp, root.join("index.json"))?;
        std::fs::remove_file(root.join("dirty"))?;
        crate::persist::sync_parent_directory(&root.join("index.json"))?;
        // Leave evidence when one request had to read a large part of history,
        // so a slow Today can be told apart from a slow renderer afterwards.
        let read = self.work.source_bytes - before.source_bytes;
        if read >= 8 * 1024 * 1024 {
            eprintln!(
                "uniterm: Today index for Workspace {name} read {read} journal bytes in {} records ({} observed, {} structures; rebuilds {}, rejoins {}; {} pointer rows in {} bytes so far)",
                self.work.source_events - before.source_events,
                self.work.decoded_events - before.decoded_events,
                self.work.structures - before.structures,
                self.work.rebuilds,
                self.work.resyncs,
                self.work.pointer_rows,
                self.work.pointer_bytes,
            );
        }
        if behind.is_some() {
            // Everything durable is indexed and saved. Only the request is
            // ahead, so the caller reports it without discarding the cache.
            return Err(std::io::Error::other(SourceBehind));
        }
        Ok(())
    }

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
        local_day(date)?;
        match self.query_once(name, date, filter, before, through) {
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
                // Derived files are disposable. One rebuild handles a corrupt
                // cache; source errors still propagate without repairing it here.
                let root = Self::root(name);
                if root.exists() {
                    std::fs::remove_dir_all(root)?;
                }
                let (work, row_cap) = (self.work, self.row_cap);
                *self = Self::default();
                self.work = work;
                self.row_cap = row_cap;
                self.query_once(name, date, filter, before, through)
            }
        }
    }

    /// Bring the in-memory pointer rows of one bucket up to the file's end,
    /// reading only bytes appended since the last query. `None` means the
    /// bucket is too large to keep and the caller streams it instead.
    fn cached_bucket(
        &mut self,
        bucket: u64,
        file: std::fs::File,
    ) -> std::io::Result<Option<usize>> {
        let length = file.metadata()?.len();
        let fresh = || BucketCache {
            bucket,
            consumed: 0,
            overflow: false,
            rows: Vec::new(),
            labels: Vec::new(),
            interned: HashMap::new(),
            label_bytes: 0,
            summary: ProjectSummary::default(),
        };
        let mut cache = match self.days.iter().position(|cache| cache.bucket == bucket) {
            Some(index) => self.days.remove(index),
            None => fresh(),
        };
        if cache.consumed > length {
            cache = fresh();
        }
        if !cache.overflow && cache.consumed < length {
            let cap = self.row_cap.unwrap_or(CACHED_ROWS);
            let held: usize = self.days.iter().map(|other| other.rows.len()).sum();
            let mut kept =
                cache.extend(file.try_clone()?, cap.saturating_sub(held), &mut self.work)?;
            if !kept && held != 0 {
                // The day being viewed outranks days viewed earlier. Release
                // those before deciding that this one cannot be kept.
                self.days.clear();
                cache = fresh();
                kept = cache.extend(file, cap, &mut self.work)?;
            }
            if !kept {
                // Only a bucket that exceeds the bound alone is streamed from
                // now on. Remember the verdict without the rows, so a dense
                // day is not parsed twice on every later query.
                cache = fresh();
                cache.overflow = true;
            }
        }
        if self.days.len() >= CACHED_BUCKETS {
            self.days.remove(0);
        }
        let usable = !cache.overflow;
        self.days.push(cache);
        Ok(usable.then(|| self.days.len() - 1))
    }

    fn query_once(
        &mut self,
        name: &str,
        date: &str,
        filter: &str,
        before: Option<u64>,
        through: u64,
    ) -> std::io::Result<TimelineDay> {
        let mut day = local_day(date)?;
        self.update(name, through)?;
        let mut rows: BTreeMap<u64, CachedRow> = BTreeMap::new();
        let mut more = false;
        let filter = filter.to_lowercase();
        let mut projects = BTreeMap::new();
        let (start_ms, end_ms) = (day.start_ms, day.end_ms);
        let mut projects_truncated = false;
        let mut record_project = |context: &TimelineContext| {
            if let Some(project) = context.project {
                if projects.len() < 256 || projects.contains_key(&project.0) {
                    projects.insert(project.0, context.clone());
                } else {
                    projects_truncated = true;
                }
            }
        };
        let mut record_row = |row: CachedRow| {
            rows.insert(row.sequence, row);
            if rows.len() > PAGE_SIZE {
                rows.pop_first();
                more = true;
            }
        };
        for bucket in start_ms / DAY_MS..=end_ms.saturating_sub(1) / DAY_MS {
            let path = Self::root(name).join(format!("{bucket}.rows"));
            let file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && !Self::root(name).join(format!("{bucket}.jsonl")).exists() =>
                {
                    continue
                }
                Err(e) => return Err(e),
            };
            if let Some(index) = self.cached_bucket(bucket, file)? {
                let cache = &mut self.days[index];
                let end = cache.rows.partition_point(|row| row.sequence <= through);
                if cache.summary.bounds != (start_ms, end_ms) || cache.summary.end > end {
                    cache.summary = ProjectSummary {
                        bounds: (start_ms, end_ms),
                        ..Default::default()
                    };
                }
                for row in &cache.rows[cache.summary.end..end] {
                    if (start_ms..end_ms).contains(&row.timestamp_ms) {
                        if let Some(project) = cache.labels[row.label as usize].0.project {
                            if cache.summary.labels.insert(project.0, row.label).is_none() {
                                cache.summary.order.push(project.0);
                            }
                        }
                    }
                }
                cache.summary.end = end;
                for project in &cache.summary.order {
                    record_project(&cache.labels[cache.summary.labels[project] as usize].0);
                }
                let end = before.map_or(end, |b| {
                    cache.rows[..end].partition_point(|row| row.sequence < b)
                });
                for row in cache.rows[..end]
                    .iter()
                    .rev()
                    .filter(|r| {
                        (start_ms..end_ms).contains(&r.timestamp_ms)
                            && cache.labels[r.label as usize].1.contains(&filter)
                    })
                    .take(PAGE_SIZE + 1)
                {
                    record_row(*row);
                }
                continue;
            }
            // A day too dense to keep in memory is streamed, as before.
            for line in std::io::BufReader::new(std::fs::File::open(&path)?).lines() {
                let line = line?;
                let pointer: RowPointer =
                    serde_json::from_str(&crate::privacy::decode_line(&line)?)
                        .map_err(std::io::Error::other)?;
                self.work.pointer_bytes += line.len() as u64 + 1;
                self.work.pointer_rows += 1;
                let text = haystack(
                    &pointer.context,
                    &pointer.provider,
                    pointer.session_id.as_deref(),
                );
                if !(start_ms..end_ms).contains(&pointer.timestamp_ms) || pointer.sequence > through
                {
                    continue;
                }
                record_project(&pointer.context);
                if before.is_none_or(|b| pointer.sequence < b) && text.contains(&filter) {
                    record_row(CachedRow {
                        sequence: pointer.sequence,
                        timestamp_ms: pointer.timestamp_ms,
                        offset: pointer.offset,
                        bytes: pointer.bytes,
                        label: 0,
                    });
                }
            }
        }
        day.projects_truncated = projects_truncated;
        // Clock rollback can move sequence order across UTC buckets.
        let mut entries = Vec::with_capacity(rows.len());
        let mut files = HashMap::new();
        for pointer in rows.into_values() {
            use std::io::Read;
            let bucket = pointer.timestamp_ms / DAY_MS;
            if let std::collections::hash_map::Entry::Vacant(slot) = files.entry(bucket) {
                slot.insert(std::fs::File::open(
                    Self::root(name).join(format!("{bucket}.jsonl")),
                )?);
            }
            let file = files.get_mut(&bucket).expect("opened bucket");
            file.seek(std::io::SeekFrom::Start(pointer.offset))?;
            if pointer.bytes > 128 * 1024 {
                return Err(std::io::Error::other("Oversized timeline row"));
            }
            let mut bytes = vec![0; pointer.bytes as usize];
            file.read_exact(&mut bytes)?;
            let record = std::str::from_utf8(&bytes).map_err(std::io::Error::other)?;
            let entry: TimelineEntry = serde_json::from_str(&crate::privacy::decode_line(record)?)
                .map_err(std::io::Error::other)?;
            if entry.sequence != pointer.sequence || entry.timestamp_ms != pointer.timestamp_ms {
                return Err(std::io::Error::other("Timeline row index mismatch"));
            }
            entries.push(entry);
        }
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
        day.next_before = more.then(|| entries[0].sequence);
        day.projects = projects.into_values().collect();
        day.times = entries.iter().map(|e| local_time(e.timestamp_ms)).collect();
        day.axis = (0..=4)
            .map(|i| local_time(day.start_ms + (day.end_ms - day.start_ms) * i / 4))
            .collect();
        day.entries = entries;
        // Open agents and their descendants remain visible when overnight
        // silence or a busy page hides their observations. Preserve the real
        // timestamp and cursor rather than manufacturing new activity.
        if before.is_none() && day.date == local_day("today")?.date {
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
                    let mut entry = entry.clone();
                    if entry.context.project.is_none() {
                        if let Some(context) = entry
                            .context
                            .pane
                            .and_then(|pane| projection.panes.get(&pane.0))
                        {
                            entry.context = context.clone();
                        }
                    }
                    entry
                })
                .filter(|entry| {
                    format!(
                        "{} {} {} {} {}",
                        entry.context.project_name,
                        entry.context.root,
                        entry.context.branch,
                        entry.provider,
                        entry.session_id.as_deref().unwrap_or("")
                    )
                    .to_lowercase()
                    .contains(&filter)
                })
                .collect();
            active.sort_by_key(|entry| entry.sequence);
            day.active_agents_truncated = active.len() > PAGE_SIZE;
            active.truncate(PAGE_SIZE);
            day.active_agents = active;
        }
        day.current_sequence = through;
        day.partial_history = true;
        // JSON escaping can make a legal 4096-byte prompt much larger on the
        // wire. Page by bytes as well as count so dense days remain readable.
        let mut wire_bytes = serde_json::to_vec(&day)
            .map_err(std::io::Error::other)?
            .len();
        let budget = uniterm_proto::CONTROL_MAX_FRAME_BYTES as usize - 8192;
        while wire_bytes > budget {
            if !day.active_agents.is_empty() {
                let entry = day.active_agents.pop().expect("length checked");
                day.active_agents_truncated = true;
                wire_bytes = wire_bytes.saturating_sub(
                    serde_json::to_vec(&entry)
                        .map_err(std::io::Error::other)?
                        .len()
                        + 1,
                );
            } else if day.entries.len() > 1 {
                let entry = day.entries.remove(0);
                let time = day.times.remove(0);
                wire_bytes = wire_bytes.saturating_sub(
                    serde_json::to_vec(&entry)
                        .map_err(std::io::Error::other)?
                        .len()
                        + serde_json::to_vec(&time)
                            .map_err(std::io::Error::other)?
                            .len()
                        + 2,
                );
                day.next_before = day.entries.first().map(|entry| entry.sequence);
            } else if day.projects.len() > 1 {
                let project = day.projects.pop().expect("length checked");
                wire_bytes = wire_bytes.saturating_sub(
                    serde_json::to_vec(&project)
                        .map_err(std::io::Error::other)?
                        .len()
                        + 1,
                );
                day.projects_truncated = true;
            } else {
                return Err(std::io::Error::other(
                    "Timeline observation exceeds the control frame budget",
                ));
            }
        }
        Ok(day)
    }
}

/// Replay a bounded live set of provider profiles, never execute history text.
pub(crate) fn resume(
    name: &str,
    sequence: u64,
) -> std::io::Result<uniterm_proto::TimelineResumeData> {
    let mut projection = Projection::default();
    let mut profiles = HashMap::new();
    let mut result = None;
    crate::eventlog::visit_through(name, 0, sequence, |envelope| {
        match &envelope.event {
            LogEvent::AgentBound { pane, .. } => {
                profiles.remove(pane);
            }
            LogEvent::AgentResumed {
                pane,
                provider,
                session_id,
                resume_command,
                ..
            } => {
                profiles.insert(
                    *pane,
                    (provider.clone(), session_id.clone(), resume_command.clone()),
                );
            }
            LogEvent::AgentSessionObserved {
                pane,
                provider,
                session_id,
                resume_command,
                ..
            } => {
                if profiles.get(pane).is_some_and(|(previous_provider, previous, _)| {
                    previous_provider != provider
                        || matches!((previous, session_id), (Some(old), Some(new)) if old != new)
                }) {
                    profiles.remove(pane);
                }
                // Session-only hooks must not replace explicit launch options.
                // Synthesize a provider default only without a usable profile
                // for this provider/session in the current invocation.
                let resume_command = if resume_command.is_empty() {
                    profiles
                        .get(pane)
                        .filter(|(_, _, argv)| !argv.is_empty())
                        .map(|(_, _, argv)| argv.clone())
                        .or_else(|| {
                            session_id.as_deref().and_then(|session| {
                                crate::providers::resume_argv(provider, session)
                            })
                        })
                        .unwrap_or_default()
                } else {
                    resume_command.clone()
                };
                if !resume_command.is_empty() {
                    let session_id = session_id.clone().or_else(|| {
                        profiles
                            .get(pane)
                            .and_then(|(_, previous, _)| previous.clone())
                    });
                    profiles.insert(*pane, (provider.clone(), session_id, resume_command));
                }
            }
            LogEvent::TimelineBoundary { .. } => profiles.clear(),
            _ => {}
        }
        if let Some(entry) = projection.observe(&envelope).filter(|entry| {
            entry.sequence == sequence
                && entry.kind == TimelineKind::Agent
                && entry.parent_session_id.is_none()
                && entry.invocation.is_some()
        }) {
            if let Some((provider, session_id, argv)) =
                entry.context.pane.and_then(|p| profiles.get(&p.0))
            {
                result = Some(uniterm_proto::TimelineResumeData {
                    manager_read_only: entry
                        .context
                        .pane
                        .is_some_and(|p| projection.read_only_managers.contains(&p.0)),
                    context: entry.context,
                    predecessor: sequence,
                    provider: provider.clone(),
                    session_id: session_id.clone(),
                    argv: argv.clone(),
                });
            }
        }
        if let LogEvent::AgentUnbound { pane } | LogEvent::PaneClosed { pane } = envelope.event {
            profiles.remove(&pane);
        }
        Ok(())
    })?;
    let result = result.ok_or_else(|| std::io::Error::other("No provider resume profile was recorded for this observation; copy its session ID instead"))?;
    if !std::path::Path::new(&result.context.root).is_dir() {
        return Err(std::io::Error::other(
            "The recorded worktree is unavailable; restore it explicitly before resuming",
        ));
    }
    Ok(result)
}

fn local_time(timestamp_ms: u64) -> String {
    let time = (timestamp_ms / 1000) as libc::time_t;
    // SAFETY: initialized tm storage and a valid pointer to time_t.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return "??:??".into();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// Local civil dates are converted on the runtime side with the OS timezone.
/// `tm_isdst = -1` lets the OS resolve 23/25-hour days instead of adding 24h.
pub(crate) fn local_day(date: &str) -> std::io::Result<TimelineDay> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    // SAFETY: libc receives initialized, writable tm storage and a valid time_t.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        return Err(std::io::Error::other("local timezone unavailable"));
    }
    if !date.is_empty() && date != "today" {
        let parts: Vec<_> = date
            .split('-')
            .filter_map(|p| p.parse::<i32>().ok())
            .collect();
        if date.len() != 10
            || date.as_bytes().get(4) != Some(&b'-')
            || date.as_bytes().get(7) != Some(&b'-')
            || parts.len() != 3
            || !(1970..=9999).contains(&parts[0])
            || !(1..=12).contains(&parts[1])
            || !(1..=31).contains(&parts[2])
        {
            return Err(std::io::Error::other("date must be today or YYYY-MM-DD"));
        }
        tm.tm_year = parts[0] - 1900;
        tm.tm_mon = parts[1] - 1;
        tm.tm_mday = parts[2];
    }
    tm.tm_hour = 0;
    tm.tm_min = 0;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    let requested = (tm.tm_year, tm.tm_mon, tm.tm_mday);
    // SAFETY: mktime normalizes a valid writable tm in the process timezone.
    let start = unsafe { libc::mktime(&mut tm) };
    if start < 0 || requested != (tm.tm_year, tm.tm_mon, tm.tm_mday) {
        return Err(std::io::Error::other("invalid calendar date"));
    }
    let format = |tm: &libc::tm| {
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    };
    let date = format(&tm);
    let timezone = format!(
        "UTC{}{:02}:{:02}",
        if tm.tm_gmtoff < 0 { "-" } else { "+" },
        tm.tm_gmtoff.unsigned_abs() / 3600,
        (tm.tm_gmtoff.unsigned_abs() / 60) % 60
    );
    let mut previous = tm;
    previous.tm_mday -= 1;
    previous.tm_isdst = -1;
    unsafe {
        libc::mktime(&mut previous);
    }
    tm.tm_mday += 1;
    tm.tm_isdst = -1;
    let end = unsafe { libc::mktime(&mut tm) };
    Ok(TimelineDay {
        date,
        previous: format(&previous),
        next: format(&tm),
        timezone,
        start_ms: start as u64 * 1000,
        end_ms: end as u64 * 1000,
        ..Default::default()
    })
}

/// Only meaningful evidence refreshes an open Today view.
pub(crate) fn changes_day(event: &LogEvent) -> bool {
    matches!(
        event,
        LogEvent::ProjectSelected { .. }
            | LogEvent::AgentBound { .. }
            | LogEvent::AgentResumed { .. }
            | LogEvent::AgentStatus { .. }
            | LogEvent::AgentSessionObserved { .. }
            | LogEvent::AgentSessionLinked { .. }
            | LogEvent::AgentDetail {
                detail: uniterm_core::AgentDetail::Summary { .. },
                ..
            }
            | LogEvent::AgentUnbound { .. }
            | LogEvent::PaneClosed { .. }
            | LogEvent::TimelineNote { .. }
            | LogEvent::TimelinePrompt { .. }
            | LogEvent::TimelineResumed { .. }
            | LogEvent::TimelineBoundary { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(name: &str, sequence: u64, timestamp_ms: u64, event: LogEvent) {
        let mut line = serde_json::to_string(&EventEnvelope {
            version: crate::eventlog::EVENT_VERSION,
            sequence,
            timestamp_ms,
            workspace: name.into(),
            event,
        })
        .unwrap();
        line.push('\n');
        crate::eventlog::append_line(name, &line).unwrap();
    }

    fn resume_fixture(name: &str) {
        use crate::eventlog::{
            StructuralPane, StructuralProject, StructuralProjection, StructuralWindow,
        };
        crate::eventlog::delete(name).unwrap();
        append(
            name,
            1,
            1,
            LogEvent::WorkspaceProjected {
                state: StructuralProjection {
                    overwatch_pane: None,
                    active_window: 0,
                    next_pane_id: 8,
                    active_project: ProjectId(1),
                    next_project_id: 2,
                    projects: vec![StructuralProject {
                        id: ProjectId(1),
                        name: "resume-test".into(),
                        root: std::env::temp_dir().to_string_lossy().into_owned(),
                        active_pane: Some(PaneId(7)),
                        metadata: vec![],
                    }],
                    windows: vec![StructuralWindow {
                        stack_expanded: false,
                        stack_parent: None,
                        layout_mode: Default::default(),
                        project: ProjectId(1),
                        layout: uniterm_core::LayoutNode::Leaf(PaneId(7)),
                        active: PaneId(7),
                        zoomed: None,
                        name: None,
                        panes: vec![StructuralPane {
                            id: PaneId(7),
                            cwd: None,
                            metadata: vec![],
                            launch_args: vec![],
                            agent_launch: None,
                        }],
                    }],
                },
            },
        );
    }

    fn session_observation(provider: &str, session: Option<&str>, argv: Vec<String>) -> LogEvent {
        LogEvent::AgentSessionObserved {
            pane: 7,
            provider: provider.into(),
            session_id: session.map(str::to_owned),
            resume_command: argv,
            transcript_path: None,
        }
    }

    #[test]
    fn resume_preserves_explicit_options_across_session_only_observations() {
        for provider in ["codex", "claude", "pi"] {
            for resumed in [false, true] {
                let name = format!(
                    "timeline-options-{provider}-{resumed}-{}",
                    std::process::id()
                );
                resume_fixture(&name);
                let mut argv = crate::providers::resume_argv(provider, "session-a").unwrap();
                argv.extend(["--model".into(), "explicit-model".into()]);
                let initial = if resumed {
                    LogEvent::AgentResumed {
                        pane: 7,
                        provider: provider.into(),
                        session_id: Some("session-a".into()),
                        resume_command: argv.clone(),
                        previous_invocation: None,
                        invocation: Some(42),
                        predecessor: None,
                        structure: None,
                    }
                } else {
                    session_observation(provider, Some("session-a"), argv.clone())
                };
                append(&name, 2, 2, initial);
                for (sequence, event) in [
                    (3, session_observation(provider, Some("session-a"), vec![])),
                    (4, session_observation(provider, None, vec![])),
                    (5, session_observation(provider, Some("session-a"), vec![])),
                    (
                        6,
                        LogEvent::AgentStatus {
                            pane: 7,
                            status: uniterm_core::AgentStatus::Idle,
                        },
                    ),
                ] {
                    append(&name, sequence, sequence, event);
                    let profile = resume(&name, sequence).unwrap();
                    assert_eq!(profile.argv, argv);
                    assert_eq!(profile.provider, provider);
                    assert_eq!(profile.session_id.as_deref(), Some("session-a"));
                }
                // An authoritative nonempty update still replaces old options.
                argv.extend(["--new-option".into(), "explicit-value".into()]);
                append(
                    &name,
                    7,
                    7,
                    session_observation(provider, Some("session-a"), argv.clone()),
                );
                assert_eq!(resume(&name, 7).unwrap().argv, argv);
                crate::eventlog::delete(&name).unwrap();
            }
        }
    }

    #[test]
    fn resume_fallback_clears_options_on_session_provider_and_invocation_replacement() {
        let name = format!("timeline-resume-replacement-{}", std::process::id());
        resume_fixture(&name);
        let mut explicit = crate::providers::resume_argv("codex", "session-a").unwrap();
        explicit.extend(["--profile".into(), "explicit".into()]);
        append(
            &name,
            2,
            2,
            session_observation("codex", Some("session-a"), explicit.clone()),
        );
        append(
            &name,
            3,
            3,
            session_observation("codex", Some("session-b"), vec![]),
        );
        assert_eq!(
            resume(&name, 3).unwrap().argv,
            crate::providers::resume_argv("codex", "session-b").unwrap()
        );
        // Provider replacement invalidates options even if the session id matches.
        append(
            &name,
            4,
            4,
            session_observation("codex", Some("session-a"), explicit.clone()),
        );
        append(
            &name,
            5,
            5,
            session_observation("claude", Some("session-a"), vec![]),
        );
        let profile = resume(&name, 5).unwrap();
        assert_eq!(profile.provider, "claude");
        assert_eq!(
            profile.argv,
            crate::providers::resume_argv("claude", "session-a").unwrap()
        );
        append(
            &name,
            6,
            6,
            session_observation("codex", Some("session-a"), explicit),
        );
        append(
            &name,
            7,
            7,
            LogEvent::AgentBound {
                pane: 7,
                agent: "codex".into(),
                invocation: Some(43),
            },
        );
        assert!(resume(&name, 7).is_err());
        append(
            &name,
            8,
            8,
            session_observation("codex", Some("session-a"), vec![]),
        );
        assert_eq!(
            resume(&name, 8).unwrap().argv,
            crate::providers::resume_argv("codex", "session-a").unwrap()
        );
        // An unsupported replacement must not inherit any old provider's argv.
        append(
            &name,
            9,
            9,
            session_observation("unknown-provider", Some("session-a"), vec![]),
        );
        assert!(resume(&name, 9)
            .unwrap_err()
            .to_string()
            .contains("No provider resume profile"));
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn explicit_work_metadata_survives_status_and_checkpoint_without_leaking_to_children() {
        for provider in ["codex", "claude", "grok", "opencode", "pi", "custom"] {
            let mut projection = Projection::default();
            let mut sequence = 0;
            let mut observe = |projection: &mut Projection, event| {
                sequence += 1;
                projection.observe(&EventEnvelope {
                    version: crate::eventlog::EVENT_VERSION,
                    sequence,
                    timestamp_ms: sequence,
                    workspace: "isolated-summary-projection".into(),
                    event,
                })
            };
            observe(
                &mut projection,
                LogEvent::AgentBound {
                    pane: 1,
                    agent: provider.into(),
                    invocation: Some(41),
                },
            );
            let detail = |invocation, text: &str| LogEvent::AgentDetail {
                pane: 1,
                invocation,
                detail: uniterm_core::AgentDetail::Summary { text: text.into() },
            };
            assert!(observe(&mut projection, detail(Some(40), "stale task")).is_none());
            let update =
                observe(&mut projection, detail(Some(41), "Repair auth\n界\u{001b}")).unwrap();
            assert_eq!(update.work_summary.as_deref(), Some("Repair auth 界"));
            assert_eq!(update.summary, "Task summary updated");
            assert!(
                observe(&mut projection, detail(Some(41), "Repair auth 界")).is_none(),
                "identical metadata is a no-op"
            );
            observe(
                &mut projection,
                LogEvent::AgentSessionObserved {
                    pane: 1,
                    provider: provider.into(),
                    session_id: Some("root".into()),
                    transcript_path: None,
                    resume_command: vec![],
                },
            );
            let status = observe(
                &mut projection,
                LogEvent::AgentStatus {
                    pane: 1,
                    status: uniterm_core::AgentStatus::Idle,
                },
            )
            .unwrap();
            assert_eq!(status.summary, "Idle");
            assert_eq!(status.work_summary.as_deref(), Some("Repair auth 界"));
            let encoded = serde_json::to_vec(&projection).unwrap();
            projection = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(
                projection.agents[&1].last.as_ref().unwrap().work_summary,
                status.work_summary
            );
            let child = observe(
                &mut projection,
                LogEvent::AgentSessionLinked {
                    work_summary: None,
                    pane: 1,
                    provider: provider.into(),
                    session_id: "child".into(),
                    parent_session_id: "root".into(),
                },
            )
            .unwrap();
            assert!(
                child.work_summary.is_none(),
                "the parent's task is not child task evidence"
            );
            let child_event = LogEvent::AgentSessionLinked {
                pane: 1,
                provider: provider.into(),
                session_id: "child".into(),
                parent_session_id: "root".into(),
                work_summary: Some("Review parser\n界\u{001b}".into()),
            };
            let mut legacy = serde_json::to_value(&child_event).unwrap();
            legacy["AgentSessionLinked"]
                .as_object_mut()
                .unwrap()
                .remove("work_summary");
            assert!(matches!(
                serde_json::from_value::<LogEvent>(legacy).unwrap(),
                LogEvent::AgentSessionLinked {
                    work_summary: None,
                    ..
                }
            ));
            let child_work = observe(&mut projection, child_event).unwrap();
            assert_eq!(child_work.work_summary.as_deref(), Some("Review parser 界"));
            assert_eq!(
                projection.agents[&1].work_summary.as_deref(),
                Some("Repair auth 界")
            );
            assert_eq!(
                projection.children[&1]["child"].work_summary,
                child_work.work_summary
            );
            let repeated = observe(
                &mut projection,
                LogEvent::AgentSessionLinked {
                    pane: 1,
                    provider: provider.into(),
                    session_id: "child".into(),
                    parent_session_id: "root".into(),
                    work_summary: None,
                },
            )
            .unwrap();
            assert_eq!(repeated.work_summary, child_work.work_summary);
            let cleared = observe(
                &mut projection,
                LogEvent::AgentSessionLinked {
                    pane: 1,
                    provider: provider.into(),
                    session_id: "child".into(),
                    parent_session_id: "root".into(),
                    work_summary: Some(String::new()),
                },
            )
            .unwrap();
            assert!(cleared.work_summary.is_none());
            let private = LogEvent::AgentDetail {
                pane: 1,
                invocation: Some(41),
                detail: uniterm_core::AgentDetail::PermissionAsked {
                    tool: "shell".into(),
                    preview: "private command".into(),
                },
            };
            assert!(!changes_day(&private));
            assert!(observe(&mut projection, private).is_none());
            let partial = observe(
                &mut projection,
                LogEvent::AgentSessionObserved {
                    pane: 1,
                    provider: provider.into(),
                    session_id: None,
                    transcript_path: Some("/tmp/isolated-transcript".into()),
                    resume_command: vec![],
                },
            )
            .unwrap();
            assert_eq!(partial.session_id.as_deref(), Some("root"));
            assert_eq!(partial.work_summary.as_deref(), Some("Repair auth 界"));
            assert!(projection.children[&1].contains_key("child"));
            projection = serde_json::from_slice(&serde_json::to_vec(&projection).unwrap()).unwrap();
            let reset = observe(
                &mut projection,
                LogEvent::AgentSessionObserved {
                    pane: 1,
                    provider: provider.into(),
                    session_id: Some("replacement".into()),
                    transcript_path: None,
                    resume_command: vec![],
                },
            )
            .unwrap();
            assert!(reset.work_summary.is_none());
            assert!(!projection.children.contains_key(&1));
            let long = "界".repeat(600);
            let bounded = observe(&mut projection, detail(Some(41), &long)).unwrap();
            assert_eq!(
                bounded.work_summary.unwrap().chars().count(),
                uniterm_core::agent_detail::DETAIL_TEXT_LIMIT
            );
            assert!(observe(&mut projection, detail(Some(41), ""))
                .unwrap()
                .work_summary
                .is_none());
            observe(&mut projection, detail(Some(41), "old task"));
            let rebound = observe(
                &mut projection,
                LogEvent::AgentBound {
                    pane: 1,
                    agent: provider.into(),
                    invocation: Some(42),
                },
            )
            .unwrap();
            assert!(rebound.work_summary.is_none());
            assert!(observe(&mut projection, detail(Some(41), "late old task")).is_none());
            observe(&mut projection, detail(Some(42), "Final recorded work"));
            let ended = observe(&mut projection, LogEvent::AgentUnbound { pane: 1 }).unwrap();
            assert_eq!(ended.work_summary.as_deref(), Some("Final recorded work"));
            assert!(observe(&mut projection, detail(Some(42), "after exit")).is_none());
        }
    }

    #[test]
    fn accepted_summary_refines_unknown_process_group_without_rebinding() {
        let mut projection = Projection::default();
        let observe = |projection: &mut Projection, sequence, event| {
            projection.observe(&EventEnvelope {
                version: crate::eventlog::EVENT_VERSION,
                sequence,
                timestamp_ms: sequence,
                workspace: "isolated-late-identification".into(),
                event,
            })
        };
        observe(
            &mut projection,
            1,
            LogEvent::AgentBound {
                pane: 1,
                agent: "custom".into(),
                invocation: None,
            },
        );
        let detail = |invocation, text: &str| LogEvent::AgentDetail {
            pane: 1,
            invocation,
            detail: uniterm_core::AgentDetail::Summary { text: text.into() },
        };
        let entry = observe(&mut projection, 2, detail(Some(41), "Identified work")).unwrap();
        assert_eq!(entry.work_summary.as_deref(), Some("Identified work"));
        assert_eq!(projection.agents[&1].sequence, 1);
        assert_eq!(projection.agents[&1].process_group, Some(41));
        projection = serde_json::from_slice(&serde_json::to_vec(&projection).unwrap()).unwrap();
        assert!(observe(&mut projection, 3, detail(Some(42), "Wrong process")).is_none());
        assert!(observe(&mut projection, 4, detail(None, "Unknown process")).is_none());
        assert!(observe(&mut projection, 5, detail(Some(41), ""))
            .unwrap()
            .work_summary
            .is_none());
        assert_eq!(projection.agents[&1].sequence, 1);
    }

    #[test]
    fn launch_ancestry_survives_projection_checkpoint_and_invocation_reuse() {
        let mut projection = Projection::default();
        let observe = |projection: &mut Projection, sequence, event| {
            projection.observe(&EventEnvelope {
                version: crate::eventlog::EVENT_VERSION,
                sequence,
                timestamp_ms: sequence,
                workspace: "isolated-pure-projection".into(),
                event,
            })
        };
        observe(
            &mut projection,
            1,
            LogEvent::AgentBound {
                pane: 1,
                agent: "claude".into(),
                invocation: None,
            },
        );
        observe(
            &mut projection,
            2,
            LogEvent::AgentBound {
                pane: 2,
                agent: "codex".into(),
                invocation: None,
            },
        );
        let link = observe(
            &mut projection,
            3,
            LogEvent::AgentDelegated {
                pane: 2,
                invocation: 2,
                parent_invocation: 1,
                context: TimelineContext {
                    project: Some(ProjectId(1)),
                    pane: Some(PaneId(2)),
                    ..Default::default()
                },
            },
        )
        .unwrap();
        assert_eq!(link.parent_invocation, Some(1));
        assert_eq!(
            link.context.project,
            Some(ProjectId(1)),
            "launch context precedes the structural checkpoint"
        );
        let mut projection: Projection =
            serde_json::from_slice(&serde_json::to_vec(&projection).unwrap()).unwrap();
        let status = observe(
            &mut projection,
            4,
            LogEvent::AgentStatus {
                pane: 2,
                status: uniterm_core::AgentStatus::Working,
            },
        )
        .unwrap();
        assert_eq!(status.parent_invocation, Some(1));
        assert_eq!(status.context.project, Some(ProjectId(1)));
        let ended = observe(&mut projection, 5, LogEvent::AgentUnbound { pane: 2 }).unwrap();
        assert_eq!(ended.parent_invocation, Some(1));
        assert_eq!(ended.context.project, Some(ProjectId(1)));
        let new = observe(
            &mut projection,
            6,
            LogEvent::AgentBound {
                pane: 2,
                agent: "gemini".into(),
                invocation: None,
            },
        )
        .unwrap();
        assert_eq!(new.parent_invocation, None);
        assert!(observe(
            &mut projection,
            7,
            LogEvent::AgentDelegated {
                pane: 2,
                invocation: 2,
                parent_invocation: 1,
                context: TimelineContext::default(),
            }
        )
        .is_none());
    }

    #[test]
    fn paging_reads_only_visible_payloads_and_recovers_corrupt_older_rows() {
        use std::io::Read;
        let name = format!("timeline-lazy-{}", std::process::id());
        let day = local_day("2026-09-22").unwrap();
        for sequence in 1..=2048 {
            append(
                &name,
                sequence,
                day.start_ms + sequence,
                LogEvent::TimelineNote {
                    context: TimelineContext::default(),
                    text: "x".repeat(4096),
                },
            );
        }
        let mut index = Index::default();
        let start = std::time::Instant::now();
        let page = index.query(&name, &day.date, "", None, 2048).unwrap();
        let cold = start.elapsed();
        let start = std::time::Instant::now();
        assert_eq!(index.query(&name, &day.date, "", None, 2048).unwrap(), page);
        let warm = start.elapsed();
        let path = Index::root(&name).join(format!("{}.jsonl", day.start_ms / DAY_MS));
        let start = std::time::Instant::now();
        let mut count = 0;
        for line in std::io::BufReader::new(std::fs::File::open(&path).unwrap()).lines() {
            let entry: TimelineEntry =
                serde_json::from_str(&crate::privacy::decode_line(&line.unwrap()).unwrap())
                    .unwrap();
            std::hint::black_box(entry);
            count += 1;
        }
        let eager = start.elapsed();
        assert_eq!(count, 2048);
        eprintln!("timeline 2048 x 4KiB: cold={cold:?}, warm_page={warm:?}, eager_payload_decode={eager:?}, loaded={}/2048", page.entries.len());
        // Poison an off-page payload without changing byte offsets. Paging
        // must leave it unread; requesting that old page must rebuild it.
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut first = [0];
        file.read_exact(&mut first).unwrap();
        file.seek(std::io::SeekFrom::Start(0)).unwrap();
        file.write_all(b"!").unwrap();
        assert_eq!(
            index.query_once(&name, &day.date, "", None, 2048).unwrap(),
            page
        );
        assert!(index
            .query_once(&name, &day.date, "", Some(2), 2048)
            .is_err());
        let repaired = index.query(&name, &day.date, "", Some(2), 2048).unwrap();
        assert_eq!(repaired.entries.len(), 1);
        assert_eq!(repaired.entries[0].sequence, 1);
    }

    #[test]
    fn indexed_days_page_rebuild_and_survive_restart_without_duplicate_rows() {
        let name = format!("timeline-index-{}", std::process::id());
        let day = local_day("2026-09-22").unwrap();
        for sequence in 1..=600 {
            append(
                &name,
                sequence,
                day.start_ms + sequence * 1000,
                LogEvent::TimelineNote {
                    context: TimelineContext {
                        project_name: "example".into(),
                        ..Default::default()
                    },
                    text: format!("note {sequence}"),
                },
            );
        }
        let mut index = Index::default();
        let page = index.query(&name, &day.date, "", None, 600).unwrap();
        assert_eq!(page.entries.len(), PAGE_SIZE);
        assert_eq!(page.entries.last().unwrap().sequence, 600);
        let older = index
            .query(&name, &day.date, "", page.next_before, 600)
            .unwrap();
        assert_eq!(
            older.entries.last().unwrap().sequence,
            page.entries[0].sequence - 1
        );
        assert!(index
            .query(&name, &day.previous, "", None, 600)
            .unwrap()
            .entries
            .is_empty());
        crate::history::compact(&name).unwrap();
        assert_eq!(index.query(&name, &day.date, "", None, 600).unwrap(), page);
        // At an empty active suffix, reaching the archived highwater must
        // still leave a reusable active offset. Repeated queries may not
        // silently rebuild all archived pages and replace the cache inode.
        use std::os::unix::fs::MetadataExt as _;
        assert_ne!(index.inode, 0);
        let cache_inode = std::fs::metadata(Index::root(&name).join("index.json"))
            .unwrap()
            .ino();
        assert_eq!(index.query(&name, &day.date, "", None, 600).unwrap(), page);
        assert_eq!(
            std::fs::metadata(Index::root(&name).join("index.json"))
                .unwrap()
                .ino(),
            cache_inode
        );
        let mut reopened = Index::default();
        assert_eq!(
            reopened.query(&name, &day.date, "", None, 600).unwrap(),
            page
        );
        std::fs::write(Index::root(&name).join("dirty"), b"interrupted").unwrap();
        assert_eq!(
            reopened.query(&name, &day.date, "", None, 600).unwrap(),
            page
        );
        append(
            &name,
            601,
            day.start_ms + 700_000,
            LogEvent::TimelineNote {
                context: TimelineContext::default(),
                text: "after restart".into(),
            },
        );
        let live = reopened.query(&name, &day.date, "", None, 601).unwrap();
        assert_eq!(live.entries.last().unwrap().summary, "after restart");
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn overnight_agents_are_carried_without_inventing_activity_or_reusing_panes() {
        let name = format!("timeline-overnight-{}", std::process::id());
        let today = local_day("today").unwrap();
        let yesterday = today.start_ms - 1000;
        append(
            &name,
            1,
            yesterday,
            LogEvent::AgentBound {
                pane: 7,
                agent: "test".into(),
                invocation: Some(42),
            },
        );
        append(
            &name,
            2,
            yesterday,
            LogEvent::AgentSessionObserved {
                pane: 7,
                provider: "test".into(),
                session_id: Some("parent".into()),
                resume_command: vec!["test".into(), "resume".into(), "parent".into()],
                transcript_path: None,
            },
        );
        append(
            &name,
            3,
            yesterday,
            LogEvent::AgentSessionLinked {
                work_summary: None,
                pane: 7,
                provider: "test".into(),
                session_id: "child".into(),
                parent_session_id: "parent".into(),
            },
        );
        let mut index = Index::default();
        assert!(
            resume(&name, 3)
                .unwrap_err()
                .to_string()
                .contains("No provider resume profile"),
            "a child must never resume its parent's profile"
        );
        let day = index.query(&name, "today", "", None, 3).unwrap();
        assert!(day.entries.is_empty(), "silence is not activity");
        assert_eq!(day.active_agents.len(), 2);
        assert!(day
            .active_agents
            .iter()
            .all(|entry| entry.timestamp_ms == yesterday));
        assert_eq!(day.current_sequence, 3);
        assert!(day.next_before.is_none());
        let rows = uniterm_core::timeline::agent_tree(&day.active_agents);
        assert_eq!(rows[0].span.last.session_id.as_deref(), Some("parent"));
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].span.last.invocation, None);
        assert!(index
            .query(&name, &today.previous, "", None, 3)
            .unwrap()
            .active_agents
            .is_empty());
        assert!(index
            .query(&name, "today", "unrelated", None, 3)
            .unwrap()
            .active_agents
            .is_empty());
        assert!(index
            .query(&name, "today", "", Some(3), 3)
            .unwrap()
            .active_agents
            .is_empty());
        assert_eq!(
            Index::default().query(&name, "today", "", None, 3).unwrap(),
            day
        );
        // A pre-feature cache must rebuild so its missing last-observation
        // fields cannot silently hide running agents after upgrade.
        let path = Index::root(&name).join("index.json");
        let mut cached: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cached["version"] = 0.into();
        std::fs::write(path, serde_json::to_vec(&cached).unwrap()).unwrap();
        assert_eq!(
            Index::default().query(&name, "today", "", None, 3).unwrap(),
            day
        );
        append(&name, 4, today.start_ms, LogEvent::AgentUnbound { pane: 7 });
        append(
            &name,
            5,
            today.start_ms + 1,
            LogEvent::AgentBound {
                pane: 7,
                agent: "test".into(),
                invocation: Some(43),
            },
        );
        let day = index.query(&name, "today", "", None, 5).unwrap();
        assert!(day.active_agents.is_empty());
        assert!(index.projection.children.is_empty());
        assert_eq!(day.entries.last().unwrap().invocation, Some(5));
        assert_eq!(day.entries.last().unwrap().session_id, None);
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn session_metadata_cannot_revive_an_exited_invocation() {
        let mut projection = Projection::default();
        for (sequence, event) in [
            (
                1,
                LogEvent::AgentBound {
                    pane: 7,
                    agent: "test".into(),
                    invocation: Some(42),
                },
            ),
            (
                2,
                LogEvent::AgentStatus {
                    pane: 7,
                    status: uniterm_core::AgentStatus::Exited,
                },
            ),
            (
                3,
                LogEvent::AgentSessionObserved {
                    pane: 7,
                    provider: "test".into(),
                    session_id: Some("late".into()),
                    resume_command: vec![],
                    transcript_path: None,
                },
            ),
        ] {
            projection.observe(&EventEnvelope {
                version: crate::eventlog::EVENT_VERSION,
                sequence,
                timestamp_ms: sequence,
                workspace: "test".into(),
                event,
            });
        }
        assert!(projection.agents[&7].exited);
        assert_eq!(
            projection.agents[&7]
                .last
                .as_ref()
                .unwrap()
                .session_id
                .as_deref(),
            Some("late")
        );
    }

    #[test]
    fn busy_day_paging_does_not_hide_known_agent_relationships() {
        let name = format!("timeline-busy-agents-{}", std::process::id());
        let day = local_day("today").unwrap();
        append(
            &name,
            1,
            day.start_ms,
            LogEvent::AgentBound {
                pane: 7,
                agent: "test".into(),
                invocation: Some(42),
            },
        );
        append(
            &name,
            2,
            day.start_ms + 1,
            LogEvent::AgentSessionObserved {
                pane: 7,
                provider: "test".into(),
                session_id: Some("parent".into()),
                resume_command: vec![],
                transcript_path: None,
            },
        );
        append(
            &name,
            3,
            day.start_ms + 2,
            LogEvent::AgentSessionLinked {
                work_summary: None,
                pane: 7,
                provider: "test".into(),
                session_id: "child".into(),
                parent_session_id: "parent".into(),
            },
        );
        for sequence in 4..=140 {
            append(
                &name,
                sequence,
                day.start_ms + sequence,
                LogEvent::TimelineNote {
                    context: TimelineContext::default(),
                    text: "Other activity".into(),
                },
            );
        }
        let day = Index::default()
            .query(&name, "today", "", None, 140)
            .unwrap();
        assert_eq!(day.entries.len(), PAGE_SIZE);
        assert_eq!(day.active_agents.len(), 2);
        let rows = uniterm_core::timeline::agent_tree(&day.active_agents);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].span.last.session_id.as_deref(), Some("child"));
        assert_eq!(
            day.next_before,
            Some(13),
            "carryovers cannot move the paging cursor"
        );
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn escaped_prompt_pages_fit_the_control_transport() {
        let name = format!("timeline-frame-{}", std::process::id());
        let day = local_day("2026-09-22").unwrap();
        for sequence in 1..=128 {
            append(
                &name,
                sequence,
                day.start_ms + sequence,
                LogEvent::TimelinePrompt {
                    context: TimelineContext {
                        root: "\n".repeat(1024),
                        ..Default::default()
                    },
                    text: "x".to_owned() + &"\n".repeat(4095),
                },
            );
        }
        let mut index = Index::default();
        let day = index.query(&name, &day.date, "", None, 128).unwrap();
        assert!(
            serde_json::to_vec(&day).unwrap().len()
                < uniterm_proto::CONTROL_MAX_FRAME_BYTES as usize - 4096
        );
        assert!(day.entries.len() < 128);
        assert_eq!(day.entries.last().unwrap().sequence, 128);
        assert_eq!(day.next_before, Some(day.entries[0].sequence));
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn invocation_identity_is_not_reused_and_prompts_are_not_projected() {
        let mut projection = Projection::default();
        let make = |sequence, event| EventEnvelope {
            version: 2,
            sequence,
            timestamp_ms: sequence,
            workspace: "test".into(),
            event,
        };
        let first = projection
            .observe(&make(
                1,
                LogEvent::AgentBound {
                    pane: 7,
                    agent: "provider".into(),
                    invocation: None,
                },
            ))
            .unwrap();
        let observed = projection
            .observe(&make(
                2,
                LogEvent::AgentSessionObserved {
                    pane: 7,
                    provider: "provider".into(),
                    session_id: Some("session-a".into()),
                    resume_command: vec!["secret prompt must not appear".into()],
                    transcript_path: None,
                },
            ))
            .unwrap();
        assert_eq!(observed.invocation, first.invocation);
        assert_eq!(observed.session_id.as_deref(), Some("session-a"));
        assert!(!serde_json::to_string(&observed).unwrap().contains("secret"));
        projection.observe(&make(3, LogEvent::AgentUnbound { pane: 7 }));
        let second = projection
            .observe(&make(
                4,
                LogEvent::AgentBound {
                    pane: 7,
                    agent: "provider".into(),
                    invocation: None,
                },
            ))
            .unwrap();
        assert_ne!(first.invocation, second.invocation);
        assert_eq!(second.session_id, None);
        assert!(projection
            .observe(&make(
                5,
                LogEvent::PaneLaunchProfile {
                    pane: 7,
                    args: vec!["secret".into()]
                }
            ))
            .is_none());
    }

    #[test]
    fn civil_day_timezone_cases_in_isolated_processes() {
        for timezone in ["America/Los_Angeles", "Asia/Kolkata"] {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "timeline::tests::timezone_child"])
                .env("UNITERM_TIMELINE_TZ_TEST", timezone)
                .env("TZ", timezone)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
        }
    }

    #[test]
    fn timezone_child() {
        let Ok(zone) = std::env::var("UNITERM_TIMELINE_TZ_TEST") else {
            return;
        };
        if zone == "America/Los_Angeles" {
            let spring = local_day("2026-03-08").unwrap();
            let fall = local_day("2026-11-01").unwrap();
            assert_eq!(spring.end_ms - spring.start_ms, 23 * 3_600_000);
            assert_eq!(fall.end_ms - fall.start_ms, 25 * 3_600_000);
            assert_eq!(local_time(spring.start_ms), "00:00");
            assert_eq!(local_time(spring.end_ms), "00:00");
            assert_eq!(spring.previous, "2026-03-07");
            assert_eq!(spring.next, "2026-03-09");
        } else {
            assert_eq!(local_day("2026-09-22").unwrap().timezone, "UTC+05:30");
        }
    }

    fn work_fixture(prefix: &str) -> (String, TimelineDay) {
        let name = format!("{prefix}-{}", std::process::id());
        crate::eventlog::delete(&name).unwrap();
        let _ = std::fs::remove_dir_all(Index::root(&name));
        (name, local_day("2026-09-22").unwrap())
    }

    fn work_note(name: &str, day: &TimelineDay, sequence: u64) {
        append(
            name,
            sequence,
            day.start_ms + sequence * 1000,
            LogEvent::TimelineNote {
                context: TimelineContext {
                    project_name: "example".into(),
                    ..Default::default()
                },
                text: format!("note {sequence}"),
            },
        );
    }

    #[test]
    fn compaction_rejoins_the_stream_instead_of_rebuilding_lifetime_history() {
        let (name, day) = work_fixture("timeline-rejoin");
        (1..=100).for_each(|sequence| work_note(&name, &day, sequence));
        assert!(crate::history::compact(&name).unwrap());
        (101..=200).for_each(|sequence| work_note(&name, &day, sequence));
        let mut index = Index::default();
        index.query(&name, &day.date, "", None, 200).unwrap();
        let cold = index.work();
        assert_eq!((cold.rebuilds, cold.resyncs), (1, 0));
        assert_eq!((cold.source_events, cold.decoded_events), (200, 200));

        // A second compaction replaces the journal inode. Only the newest
        // archive, which holds the last indexed record, may be read again.
        assert!(crate::history::compact(&name).unwrap());
        (201..=210).for_each(|sequence| work_note(&name, &day, sequence));
        let page = index.query(&name, &day.date, "", None, 210).unwrap();
        let warm = index.work();
        assert_eq!((warm.rebuilds, warm.resyncs), (1, 1));
        assert_eq!(warm.source_events - cold.source_events, 110);
        assert_eq!(warm.decoded_events - cold.decoded_events, 10);
        assert_eq!(page.entries.last().unwrap().sequence, 210);
        assert_eq!(page.current_sequence, 210);

        // An older cursor arriving late is answered exactly from the same
        // rows, and neither it nor a repeat touches the journal index again.
        let older = index.query(&name, &day.date, "", None, 205).unwrap();
        assert_eq!(older.entries.last().unwrap().sequence, 205);
        assert_eq!(older.current_sequence, 205);
        assert_eq!(index.query(&name, &day.date, "", None, 210).unwrap(), page);
        assert_eq!(index.work(), warm);

        // The rejoined index is byte-for-byte what a full rebuild produces.
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        let mut rebuilt = Index::default();
        assert_eq!(
            rebuilt.query(&name, &day.date, "", None, 210).unwrap(),
            page
        );
        assert_eq!(rebuilt.work().source_events, 210);
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn warm_pages_read_only_pointer_rows_appended_since_the_last_query() {
        let (name, day) = work_fixture("timeline-warm");
        (1..=600).for_each(|sequence| work_note(&name, &day, sequence));
        let mut index = Index::default();
        let page = index.query(&name, &day.date, "", None, 600).unwrap();
        let first = index.work();
        assert_eq!(first.pointer_rows, 600);
        assert_eq!(first.source_events, 600);

        // The no-op case: repeats, older pages, filters and another day read
        // no journal bytes and no pointer bytes.
        assert_eq!(index.query(&name, &day.date, "", None, 600).unwrap(), page);
        let older = index
            .query(&name, &day.date, "", page.next_before, 600)
            .unwrap();
        assert_eq!(
            older.entries.last().unwrap().sequence,
            page.entries[0].sequence - 1
        );
        assert_eq!(
            index
                .query(&name, &day.date, "EXAMPLE", None, 600)
                .unwrap()
                .entries
                .len(),
            PAGE_SIZE
        );
        assert!(index
            .query(&name, &day.date, "absent", None, 600)
            .unwrap()
            .entries
            .is_empty());
        assert!(index
            .query(&name, &day.previous, "", None, 600)
            .unwrap()
            .entries
            .is_empty());
        assert_eq!(index.work(), first);

        (601..=605).for_each(|sequence| work_note(&name, &day, sequence));
        let live = index.query(&name, &day.date, "", None, 605).unwrap();
        let second = index.work();
        assert_eq!(second.pointer_rows - first.pointer_rows, 5);
        assert_eq!(second.source_events - first.source_events, 5);
        assert_eq!((second.rebuilds, second.resyncs), (1, 0));
        assert_eq!(live.entries.len(), PAGE_SIZE);
        assert_eq!(live.entries.last().unwrap().sequence, 605);

        // The cached rows answer exactly what the files on disk answer.
        let mut reopened = Index::default();
        assert_eq!(
            reopened.query(&name, &day.date, "", None, 605).unwrap(),
            live
        );
        assert_eq!(reopened.work().source_events, 0);
        assert_eq!(reopened.work().pointer_rows, 605);
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn a_cursor_ahead_of_the_journal_fails_without_discarding_the_index() {
        let (name, day) = work_fixture("timeline-behind");
        (1..=50).for_each(|sequence| work_note(&name, &day, sequence));
        let mut index = Index::default();
        let page = index.query(&name, &day.date, "", None, 50).unwrap();
        let built = index.work();
        for _ in 0..3 {
            let error = index.query(&name, &day.date, "", None, 60).unwrap_err();
            assert!(error.to_string().contains("not reached"), "{error}");
        }
        assert_eq!(index.work().rebuilds, 1);
        assert_eq!(index.work().source_events, built.source_events);
        assert!(!Index::root(&name).join("dirty").exists());
        assert_eq!(index.query(&name, &day.date, "", None, 50).unwrap(), page);

        // Once the journal catches up, only the new records are read.
        (51..=60).for_each(|sequence| work_note(&name, &day, sequence));
        let caught_up = index.query(&name, &day.date, "", None, 60).unwrap();
        assert_eq!(caught_up.entries.len(), 60);
        assert_eq!(index.work().source_events - built.source_events, 10);
        assert_eq!(index.work().rebuilds, 1);
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn unobserved_records_and_superseded_structures_are_not_decoded() {
        use crate::eventlog::{StructuralProject, StructuralProjection};
        let (name, day) = work_fixture("timeline-skip");
        let structure = |label: &str| LogEvent::WorkspaceProjected {
            state: StructuralProjection {
                overwatch_pane: None,
                active_window: 0,
                next_pane_id: 8,
                active_project: ProjectId(1),
                next_project_id: 2,
                projects: vec![StructuralProject {
                    id: ProjectId(1),
                    name: label.into(),
                    root: "/work".into(),
                    active_pane: None,
                    metadata: vec![],
                }],
                windows: vec![],
            },
        };
        let events = [
            structure("one"),
            LogEvent::PaneSpawned { pane: 7 },
            structure("two"),
            LogEvent::ProjectSelected { project: 1 },
            structure("three"),
            structure("four"),
            LogEvent::PaneSpawned { pane: 8 },
            LogEvent::ProjectSelected { project: 1 },
            structure("five"),
        ];
        for (offset, event) in events.into_iter().enumerate() {
            let sequence = offset as u64 + 1;
            append(&name, sequence, day.start_ms + sequence, event);
        }
        let mut index = Index::default();
        let page = index.query(&name, &day.date, "", None, 9).unwrap();
        // Each visit carries the structure that was current when it happened.
        let visits: Vec<_> = page
            .entries
            .iter()
            .filter(|entry| entry.kind == TimelineKind::Visit)
            .map(|entry| (entry.sequence, entry.context.project_name.as_str()))
            .collect();
        assert_eq!(visits, [(4, "two"), (8, "four")]);
        let work = index.work();
        assert_eq!(work.source_events, 9);
        assert_eq!(work.decoded_events, 2);
        assert_eq!(work.structures, 3);
        // The saved projection reflects the final structure, and an exact
        // older cursor reconstructs the one that was current at that point.
        assert_eq!(index.projection.projects[&1].project_name, "five");
        let mut replay = Work::default();
        assert_eq!(
            projection_through(&name, 6, &mut replay).unwrap().projects[&1].project_name,
            "four"
        );
        // The replay is charged like a build: six records read, one visit
        // decoded, and of four structures only "two" and "four" built.
        assert_eq!(
            (
                replay.source_events,
                replay.decoded_events,
                replay.structures
            ),
            (6, 1, 2)
        );
        let mut reopened = Index::default();
        assert_eq!(reopened.query(&name, &day.date, "", None, 9).unwrap(), page);
        assert_eq!(reopened.work().source_events, 0);
        assert_eq!(reopened.projection.projects[&1].project_name, "five");
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn older_cursor_replay_is_legacy_compatible_counted_and_only_run_when_needed() {
        let (name, day) = work_fixture("timeline-replay");
        // One record from before envelopes existed; it is numbered 1.
        crate::eventlog::append_line(&name, "{\"PaneSpawned\":{\"pane\":7}}\n").unwrap();
        append(
            &name,
            2,
            day.start_ms + 2000,
            LogEvent::AgentBound {
                pane: 7,
                agent: "codex".into(),
                invocation: None,
            },
        );
        (3..=6).for_each(|sequence| work_note(&name, &day, sequence));
        let mut index = Index::default();
        let latest = index.query(&name, &day.date, "", None, 6).unwrap();
        assert_eq!(latest.entries.len(), 5);
        let built = index.work();
        assert_eq!((built.rebuilds, built.source_events), (1, 6));

        // A page of notes needs no invocation context: nothing is read.
        let notes = index.query(&name, &day.date, "example", None, 4).unwrap();
        assert_eq!(
            notes
                .entries
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            [3, 4]
        );
        let before_pane = index.query(&name, &day.date, "", Some(2), 4).unwrap();
        assert!(before_pane.entries.is_empty());
        assert_eq!(index.work(), built);

        // The same cursor with the Pane's entry on the page replays through
        // record 4, across the legacy record, without discarding the index.
        let older = index.query(&name, &day.date, "", None, 4).unwrap();
        assert_eq!(older.current_sequence, 4);
        assert_eq!(
            older
                .entries
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            [2, 3, 4]
        );
        let replayed = index.work();
        assert_eq!(replayed.rebuilds, 1);
        assert_eq!(replayed.source_events - built.source_events, 4);
        assert_eq!(replayed.decoded_events - built.decoded_events, 4);
        assert!(replayed.source_bytes > built.source_bytes);
        assert_eq!(index.query(&name, &day.date, "", None, 6).unwrap(), latest);
        assert_eq!(index.work(), replayed);
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn a_reopened_index_is_rebuilt_when_the_journal_rolled_back_and_reused_sequences() {
        let (name, day) = work_fixture("timeline-rollback");
        (1..=50).for_each(|sequence| work_note(&name, &day, sequence));
        let page = Index::default()
            .query(&name, &day.date, "", None, 50)
            .unwrap();

        // The no-op case: an intact journal is proven by one short read.
        let mut reopened = Index::default();
        assert_eq!(
            reopened.query_view(&name, &day.date, "", None, 50).unwrap(),
            page
        );
        assert_eq!(reopened.work().rebuilds, 0);
        assert_eq!(reopened.work().source_events, 0);

        // Power loss: the same inode loses its unsynced tail, then grows past
        // the saved offset while handing out the lost sequence numbers again.
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(crate::eventlog::EventLog::path(&name))
            .unwrap();
        for sequence in 1..=40 {
            append(
                &name,
                sequence,
                day.start_ms + sequence * 1000,
                LogEvent::TimelineNote {
                    context: TimelineContext::default(),
                    text: format!("regrown {sequence} {}", "x".repeat(400)),
                },
            );
        }
        let mut restarted = Index::default();
        let live = restarted
            .query_view(&name, &day.date, "", None, 40)
            .unwrap();
        assert_eq!(live.current_sequence, 40);
        assert_eq!(live.entries.len(), 40);
        assert!(live
            .entries
            .iter()
            .all(|entry| entry.summary.starts_with("regrown ")));
        assert_eq!(restarted.work().rebuilds, 1);
        // Sequences this process indexed keep the cheap older-cursor path.
        let older = restarted.query(&name, &day.date, "", None, 30).unwrap();
        assert_eq!(older.entries.last().unwrap().sequence, 30);
        assert_eq!(restarted.work().rebuilds, 1);
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn slow_update_reports_a_rebuild_a_replaced_journal_or_a_large_backlog_only() {
        let (name, day) = work_fixture("timeline-gate");
        (1..=20).for_each(|sequence| work_note(&name, &day, sequence));
        // A young Workspace builds instantly, and an absent one has no journal.
        assert!(!Index::default().slow_update(&name, 20));
        assert!(!Index::default().slow_update("timeline-gate-absent", 20));
        assert!(!Index::root(&name).exists());
        let mut index = Index::default();
        let page = index.query(&name, &day.date, "", None, 20).unwrap();
        assert!(!index.slow_update(&name, 20));
        // First attach after a restart: the saved index is consulted before
        // any query, so a warm index never asks for a preview.
        assert!(!Index::default().slow_update(&name, 20));

        // A replaced journal must be rejoined, which reads an archive.
        assert!(crate::history::compact(&name).unwrap());
        assert!(index.slow_update(&name, 20));
        assert!(Index::default().slow_update(&name, 20));
        assert_eq!(index.query(&name, &day.date, "", None, 20).unwrap(), page);
        assert!(!index.slow_update(&name, 20));

        // An interrupted update forces a rebuild of archived history, even
        // though the in-memory cursor is already at the request.
        let dirty = Index::root(&name).join("dirty");
        std::fs::write(&dirty, b"interrupted").unwrap();
        assert!(index.slow_update(&name, 20));
        assert!(Index::default().slow_update(&name, 20));
        assert!(dirty.exists());
        std::fs::remove_file(&dirty).unwrap();
        assert!(!index.slow_update(&name, 20));

        // A backlog is measured in bytes, and only when the request needs it.
        append(
            &name,
            21,
            day.start_ms + 21_000,
            LogEvent::PaneSpawned { pane: 9 },
        );
        assert!(!index.slow_update(&name, 21));
        crate::eventlog::append_line(
            &name,
            &format!(
                "{}\n",
                serde_json::to_string(&EventEnvelope {
                    version: crate::eventlog::EVENT_VERSION,
                    sequence: 22,
                    timestamp_ms: day.start_ms + 22_000,
                    workspace: name.clone(),
                    event: LogEvent::TimelineNote {
                        context: TimelineContext::default(),
                        text: "x".repeat(1024 * 1024),
                    },
                })
                .unwrap()
            ),
        )
        .unwrap();
        assert!(index.slow_update(&name, 22));
        assert!(!index.slow_update(&name, 20));
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn a_new_day_evicts_older_cached_days_before_it_is_declared_too_dense() {
        let (name, _) = work_fixture("timeline-evict");
        let early = local_day("2026-09-18").unwrap();
        let middle = local_day("2026-09-22").unwrap();
        let dense = local_day("2026-09-26").unwrap();
        (1..=80).for_each(|sequence| work_note(&name, &early, sequence));
        (81..=160).for_each(|sequence| work_note(&name, &middle, sequence));
        (161..=310).for_each(|sequence| work_note(&name, &dense, sequence));
        let mut index = Index {
            row_cap: Some(100),
            ..Default::default()
        };
        let mut uncapped = Index::default();
        let mut expect = |index: &mut Index, day: &TimelineDay| {
            let page = index.query(&name, &day.date, "", None, 310).unwrap();
            assert_eq!(
                uncapped.query(&name, &day.date, "", None, 310).unwrap(),
                page
            );
            page
        };
        assert_eq!(expect(&mut index, &early).entries.len(), 80);
        // The second day does not fit beside the first. It displaces it and
        // is then served from memory, not streamed for as long as it is hot.
        assert_eq!(expect(&mut index, &middle).entries.len(), 80);
        let hot = index.work();
        assert_eq!(expect(&mut index, &middle).entries.len(), 80);
        assert_eq!(index.work(), hot);
        // Going back works the same way in the other direction.
        assert_eq!(expect(&mut index, &early).entries.len(), 80);
        let hot = index.work();
        assert_eq!(expect(&mut index, &early).entries.len(), 80);
        assert_eq!(index.work(), hot);

        // A day that exceeds the bound alone is streamed on every query, and
        // still pages exactly.
        let page = expect(&mut index, &dense);
        assert_eq!(page.entries.len(), PAGE_SIZE);
        assert_eq!(page.next_before, Some(page.entries[0].sequence));
        for _ in 0..2 {
            let before = index.work().pointer_rows;
            assert_eq!(expect(&mut index, &dense), page);
            assert_eq!(index.work().pointer_rows - before, 150);
        }
        // The verdict belongs to that day only.
        assert_eq!(expect(&mut index, &middle).entries.len(), 80);
        let hot = index.work();
        assert_eq!(expect(&mut index, &middle).entries.len(), 80);
        assert_eq!(index.work(), hot);
        std::fs::remove_dir_all(Index::root(&name)).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn invalid_dates_do_not_roll_into_another_month() {
        assert!(local_day("2026-02-30").is_err());
        assert!(local_day("2026-13-01").is_err());
        let leap = local_day("2024-02-29").unwrap();
        assert_eq!(leap.previous, "2024-02-28");
        assert_eq!(leap.next, "2024-03-01");
        assert!(leap.end_ms > leap.start_ms);
    }
}
