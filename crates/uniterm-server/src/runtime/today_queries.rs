//! At most one index reader and one replaceable pending request per Today surface.
use super::*;
use std::sync::Mutex;

pub(super) struct Query {
    pub name: String,
    pub date: String,
    pub filter: String,
    pub before: Option<u64>,
    pub through: u64,
    pub generation: u64,
}

#[derive(Default)]
struct Pending {
    latest: Option<Query>,
    running: bool,
}

impl Pending {
    fn replace(&mut self, query: Query) -> bool {
        self.latest = Some(query);
        !std::mem::replace(&mut self.running, true)
    }

    fn next(&mut self) -> Option<Query> {
        let query = self.latest.take();
        self.running = query.is_some();
        query
    }
}

#[derive(Default)]
pub(super) struct ViewQueries(Arc<Mutex<Pending>>);

impl ViewQueries {
    pub(super) fn clear(&self) {
        self.0.lock().unwrap().latest = None;
    }

    pub(super) fn submit(
        &self,
        query: Query,
        timeline: &Arc<Mutex<crate::timeline::Index>>,
        jobs: &RuntimeJobs,
        tx: &Sender<AgentToCore>,
        waker: &Arc<Waker>,
    ) {
        if !self.0.lock().unwrap().replace(query) {
            return;
        }
        let pending = self.0.clone();
        let timeline = timeline.clone();
        let tx = tx.clone();
        let waker = waker.clone();
        let lease = jobs.lease();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            loop {
                // Take the newest selection only once our turn at the shared index arrives.
                let index = timeline.lock();
                let Some(query) = pending.lock().unwrap().next() else {
                    break;
                };
                let result = index
                    .map_err(|_| "Timeline index worker failed".to_owned())
                    .and_then(|mut index| {
                        index
                            .query_view(
                                &query.name,
                                &query.date,
                                &query.filter,
                                query.before,
                                query.through,
                            )
                            .map_err(|e| e.to_string())
                    });
                let requester = uniterm_proto::TimelineRequester::View {
                    generation: query.generation,
                };
                if tx
                    .send(AgentToCore::TimelineLoaded { requester, result })
                    .is_ok()
                {
                    let _ = waker.wake();
                }
            }
        });
    }
}

pub(super) async fn serve_previews(
    mut requests: tokio::sync::mpsc::Receiver<uniterm_proto::TimelinePreviewRequest>,
    index: Arc<Mutex<crate::timeline::Index>>,
    tx: Sender<AgentToCore>,
    waker: Arc<Waker>,
) {
    while let Some(mut request) = requests.recv().await {
        while let Ok(newest) = requests.try_recv() {
            request = newest;
        }
        let index = index.clone();
        let tx = tx.clone();
        let waker = waker.clone();
        // Await only this independent, best-effort reader. No disk access,
        // waiting, or extra thread is needed on the mio input path.
        let _ = tokio::task::spawn_blocking(move || {
            let slow = index
                .try_lock()
                .map(|mut index| index.slow_update(&request.name, request.through))
                .unwrap_or(true);
            if slow {
                send_preview(&request, &tx, &waker);
            }
        })
        .await;
    }
}

fn send_preview(
    query: &uniterm_proto::TimelinePreviewRequest,
    tx: &Sender<AgentToCore>,
    waker: &Waker,
) {
    if let Ok(rows) = recent_observations(&query.name, query.through) {
        if !rows.is_empty()
            && tx
                .try_send(AgentToCore::TimelinePreview {
                    generation: query.generation,
                    rows,
                })
                .is_ok()
        {
            let _ = waker.wake();
        }
    }
}

/// Only self-contained evidence from complete records in the active journal.
/// Older archives, inherited agent identities and privilege-sensitive prompts
/// are left to the authoritative index. A preview has no action targets.
fn recent_observations(
    name: &str,
    through: u64,
) -> std::io::Result<Vec<(uniterm_core::timeline::TimelineKind, String)>> {
    use crate::eventlog::{EventEnvelope, EventLog, LogEvent};
    use std::io::{Read, Seek, SeekFrom};
    use uniterm_core::timeline::TimelineKind;
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    const CHUNK: u64 = 128 * 1024;
    const MAX_LINE: u64 = 32 * 1024;
    let day = crate::timeline::local_day("today")?;
    let mut file = std::fs::File::open(EventLog::path(name))?;
    let mut end = file.metadata()?.len();
    let floor = end.saturating_sub(MAX_BYTES);
    let mut bytes = Vec::new();
    let mut rows = Vec::new();
    let mut agents = HashSet::new();
    let mut other = 0;
    while end > floor {
        let start = end.saturating_sub(CHUNK).max(floor);
        // A small overlap completes records crossing the block boundary. Only
        // consume newlines in this block so each record is considered once.
        let offset = start.saturating_sub(MAX_LINE).max(floor);
        file.seek(SeekFrom::Start(offset))?;
        bytes.resize((end - offset) as usize, 0);
        file.read_exact(&mut bytes)?;
        let mut boundary = bytes.len();
        while let Some(i) = bytes[..boundary].iter().rposition(|&byte| byte == b'\n') {
            if i < (start - offset) as usize {
                break;
            }
            let previous = bytes[..i].iter().rposition(|&byte| byte == b'\n');
            let line = &bytes[previous.map_or(0, |j| j + 1)..i];
            boundary = i;
            if (previous.is_none() && offset != 0) || line.len() > MAX_LINE as usize {
                continue;
            }
            let Ok(line) = std::str::from_utf8(line) else {
                continue;
            };
            let decoded = crate::privacy::decode_line(line)?;
            let Ok(record) = serde_json::from_str::<EventEnvelope>(&decoded) else {
                continue;
            };
            if record.workspace != name
                || record.sequence > through
                || record.version > crate::eventlog::EVENT_VERSION
                || !(day.start_ms..day.end_ms).contains(&record.timestamp_ms)
            {
                continue;
            }
            let (kind, text) = match record.event {
                LogEvent::AgentBound { pane, agent, .. }
                    if agents.len() < 8 && agents.insert(pane) =>
                {
                    (
                        TimelineKind::Agent,
                        format!(
                            "Observed Pane {pane} · {} bound",
                            uniterm_core::agent::agent_name(&agent)
                        ),
                    )
                }
                LogEvent::AgentStatus { pane, status }
                    if agents.len() < 8 && agents.insert(pane) =>
                {
                    (
                        TimelineKind::Agent,
                        format!("Observed Pane {pane} · {}", status.label()),
                    )
                }
                LogEvent::TimelineNote { text, .. } if other < 8 => {
                    (TimelineKind::Note, format!("Note · {text}"))
                }
                LogEvent::ProjectSelected { project } if other < 8 => {
                    (TimelineKind::Visit, format!("Visited Project {project}"))
                }
                _ => continue,
            };
            if kind != TimelineKind::Agent {
                other += 1;
            }
            rows.push((kind, uniterm_core::agent_detail::bounded_text(&text, 160)));
            if agents.len() == 8 && other == 8 {
                return Ok(rows);
            }
        }
        // A first batch of real observations is more valuable than filling all
        // slots. Older blocks are needed only when large checkpoints hid them.
        if !rows.is_empty() {
            break;
        }
        end = start;
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_preview_arrives_while_the_index_is_busy() {
        use crate::eventlog::{EventEnvelope, EventLog, LogEvent, EVENT_VERSION};
        let name = format!("busy-preview-{}", std::process::id());
        let path = EventLog::path(&name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let event = EventEnvelope {
            version: EVENT_VERSION,
            workspace: name.clone(),
            sequence: 3,
            timestamp_ms: crate::timeline::local_day("today").unwrap().start_ms,
            event: LogEvent::TimelineNote {
                context: Default::default(),
                text: "prior note".into(),
            },
        };
        std::fs::write(path, serde_json::to_string(&event).unwrap() + "\n").unwrap();
        let index = Arc::new(Mutex::new(crate::timeline::Index::default()));
        let busy = index.lock().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let poll = mio::Poll::new().unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), Token(0)).unwrap());
        let (requests, input) = tokio::sync::mpsc::channel(1);
        let (tx, rx) = bounded(1);
        let worker = runtime.spawn(serve_previews(input, index.clone(), tx, waker));
        requests
            .try_send(uniterm_proto::TimelinePreviewRequest {
                name,
                through: 3,
                generation: 9,
            })
            .unwrap();
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentToCore::TimelinePreview {generation: 9, rows} if rows[0].1 == "Note · prior note")
        );
        drop(busy);
        drop(requests);
        runtime.block_on(worker).unwrap();
    }

    #[test]
    fn failed_journal_read_reports_the_generation_and_allows_retry() {
        use crate::eventlog::{EventEnvelope, EventLog, LogEvent, EVENT_VERSION};
        let name = format!("today-io-{}", std::process::id());
        let path = EventLog::path(&name);
        // Library tests resolve state_dir once under temp_dir, independently
        // of the process-wide XDG settings used by integration binaries.
        let state = crate::persist::state_dir();
        assert_eq!(state.parent(), Some(std::env::temp_dir().as_path()));
        assert_eq!(path.parent(), Some(state.as_path()));
        // A directory fails as a journal even when the test runs as root.
        std::fs::create_dir_all(&path).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let poll = mio::Poll::new().unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), Token(0)).unwrap());
        let (tx, rx) = bounded(1);
        let queries = ViewQueries::default();
        let jobs = RuntimeJobs::default();
        let index = Arc::new(Mutex::new(crate::timeline::Index::default()));
        let day = crate::timeline::local_day("2026-09-22").unwrap();
        let read = |generation| {
            queries.submit(
                Query {
                    name: name.clone(),
                    date: day.date.clone(),
                    filter: String::new(),
                    before: None,
                    through: 1,
                    generation,
                },
                &index,
                &jobs,
                &tx,
                &waker,
            );
            let AgentToCore::TimelineLoaded {
                requester:
                    uniterm_proto::TimelineRequester::View {
                        generation: received,
                    },
                result,
            } = rx.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("missing view response");
            };
            assert_eq!(received, generation);
            result
        };
        assert!(!read(1).unwrap_err().is_empty());
        std::fs::remove_dir(&path).unwrap();
        let event = EventEnvelope {
            version: EVENT_VERSION,
            workspace: name.clone(),
            sequence: 1,
            timestamp_ms: day.start_ms,
            event: LogEvent::TimelineNote {
                context: Default::default(),
                text: "recovered".into(),
            },
        };
        std::fs::write(&path, serde_json::to_string(&event).unwrap() + "\n").unwrap();
        let page = read(2).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].summary, "recovered");
        std::fs::remove_dir_all(path.with_extension("timeline")).unwrap();
        crate::eventlog::delete(&name).unwrap();
    }

    #[test]
    fn preview_excludes_prompts_other_days_uncommitted_and_foreign_records() {
        use crate::eventlog::{EventEnvelope, EventLog, LogEvent, EVENT_VERSION};
        use std::io::Write;
        let name = format!("today-preview-{}", std::process::id());
        let path = EventLog::path(&name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        let today = crate::timeline::local_day("today").unwrap().start_ms;
        for (index, (owner, timestamp, event)) in [
            (
                &name[..],
                today - 1,
                LogEvent::ProjectSelected { project: 1 },
            ),
            (
                &name[..],
                today,
                LogEvent::TimelinePrompt {
                    context: Default::default(),
                    text: "private".into(),
                },
            ),
            ("another", today, LogEvent::ProjectSelected { project: 9 }),
            (
                &name[..],
                today,
                LogEvent::TimelineNote {
                    context: Default::default(),
                    text: "saved".into(),
                },
            ),
            (&name[..], today, LogEvent::ProjectSelected { project: 99 }),
        ]
        .into_iter()
        .enumerate()
        {
            serde_json::to_writer(
                &mut file,
                &EventEnvelope {
                    version: EVENT_VERSION,
                    sequence: index as u64 + 1,
                    workspace: owner.into(),
                    timestamp_ms: timestamp,
                    event,
                },
            )
            .unwrap();
            writeln!(file).unwrap();
        }
        // A large structural record at the end is common in a fleet. Its
        // presence must not hide the preceding self-contained evidence.
        writeln!(file, "{}", "x".repeat(600_000)).unwrap();
        write!(file, "torn record").unwrap();
        drop(file);
        let rows = recent_observations(&name, 4).unwrap();
        assert_eq!(
            rows,
            vec![(
                uniterm_core::timeline::TimelineKind::Note,
                "Note · saved".into()
            )]
        );
    }

    #[test]
    fn rapid_navigation_retains_only_the_newest_selection_and_rearms_after_close() {
        let mut pending = Pending::default();
        let query = |generation| Query {
            name: "fixture".into(),
            date: "today".into(),
            filter: String::new(),
            before: None,
            through: 10,
            generation,
        };
        assert!(pending.replace(query(1)));
        assert_eq!(pending.next().unwrap().generation, 1);
        for generation in 2..1000 {
            assert!(!pending.replace(query(generation)));
        }
        assert_eq!(pending.next().unwrap().generation, 999);
        assert!(!pending.replace(query(1000)));
        pending.latest = None;
        assert!(pending.next().is_none());
        assert!(pending.replace(query(1001)));
    }
}
