//! Ordered durability operations and their acknowledged state.
//!
//! The dispatcher awaits one operation at a time: event append, sync, capture
//! expansion, checkpoint publication, and clean-stop deletion cannot overtake
//! each other. Failure state belongs here, not to unrelated runtime services.

use std::collections::{HashMap, HashSet};
use uniterm_proto::AgentToCore;

#[derive(Default)]
pub(super) struct Persistence {
    journal: JournalWriter,
    poisoned_event_logs: HashSet<String>,
    failed_catalogs: HashSet<String>,
    failed_maintenance: HashSet<String>,
    saved_catalogs: HashMap<String, String>,
    uncompacted_event_bytes: HashMap<String, u64>,
}

/// Pin the active stream so PTY pressure cannot consume the descriptor its
/// next append and sync need. A compaction or rename can replace the inode.
#[derive(Default)]
struct JournalWriter {
    active: Option<std::fs::File>,
}

impl JournalWriter {
    fn append(&mut self, name: &str, line: &str, sync: bool) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        let path = crate::eventlog::EventLog::path(name);
        let matches_path = match &self.active {
            Some(file) => match path.metadata() {
                Ok(stat) => {
                    let active = file.metadata()?;
                    stat.dev() == active.dev() && stat.ino() == active.ino()
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            },
            None => false,
        };
        if !matches_path {
            self.active = None;
            self.active = Some(crate::persist::open_private_append(&path)?);
        }
        let file = self.active.as_mut().expect("opened active journal");
        file.write_all(crate::privacy::encode_line(name, line)?.as_bytes())?;
        if sync {
            crate::persist::sync_file_for_crash(file)?;
        }
        Ok(())
    }
}

impl Persistence {
    pub(super) fn events_failed(&self, workspace: &str) -> bool {
        self.poisoned_event_logs.contains(workspace)
    }
    pub(super) async fn verify_cursor(&self, workspace: &str, through: u64) -> Result<(), String> {
        if self.events_failed(workspace) || self.failed_catalogs.contains(workspace) {
            Err("Workspace has uncommitted persistence operations".to_string())
        } else {
            let name = workspace.to_owned();
            tokio::task::spawn_blocking(move || {
                crate::eventlog::sync(&name)?;
                crate::eventlog::EventLog::resume_at(&name, through).map(|_| ())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()))
        }
    }

    pub(super) async fn save_snapshot(
        &mut self,
        name: String,
        snapshot: Box<uniterm_proto::checkpoint::Snapshot<uniterm_core::GridCapture>>,
    ) -> Option<AgentToCore> {
        let sequence = snapshot.event_sequence;
        let workspace = name.clone();
        let error = if self.poisoned_event_logs.contains(&name) {
            Some((
                "snapshot skipped after event-log failure".into(),
                "the event stream has an unrecorded sequence".into(),
            ))
        } else {
            let result = tokio::task::spawn_blocking(move || {
                crate::eventlog::sync(&name)?;
                crate::persist::save_capture(&name, snapshot.as_ref())
            })
            .await;
            match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(("snapshot save".into(), error.to_string())),
                Err(error) => Some(("snapshot worker".into(), error.to_string())),
            }
        };
        Some(AgentToCore::CheckpointFinished {
            workspace,
            sequence,
            error,
        })
    }
    pub(super) async fn delete_snapshot(&mut self, name: String) -> Option<AgentToCore> {
        if self.events_failed(&name) || self.failed_catalogs.contains(&name) {
            let reason = if self.events_failed(&name) {
                "the event stream has an unrecorded sequence"
            } else {
                "the latest Workspace catalog write failed"
            };
            Some(AgentToCore::DurabilityError {
                workspace: name,
                operation: "clean-stop checkpoint retained".into(),
                error: reason.into(),
            })
        } else {
            let _ = tokio::task::spawn_blocking(move || crate::persist::delete(&name)).await;
            None
        }
    }
    pub(super) async fn append_event(
        &mut self,
        name: String,
        line: String,
    ) -> (Option<AgentToCore>, Option<crate::eventlog::EventEnvelope>) {
        let reply = {
            let workspace = name.clone();
            if self.poisoned_event_logs.contains(&workspace) {
                Some(AgentToCore::DurabilityError {
                    workspace,
                    operation: "event append skipped after prior failure".into(),
                    error: "the durable stream is frozen at its last consistent prefix".into(),
                })
            } else {
                let stream_line = line.clone();
                let envelope = serde_json::from_str::<crate::eventlog::EventEnvelope>(&stream_line)
                    .ok()
                    .filter(|envelope| envelope.workspace == workspace);
                let sync = envelope.as_ref().is_some_and(|envelope| {
                    matches!(
                        envelope.event,
                        crate::eventlog::LogEvent::AutoApprovalChanged { .. }
                            | crate::eventlog::LogEvent::TimelineNote { .. }
                            | crate::eventlog::LogEvent::TimelinePrompt { .. }
                            | crate::eventlog::LogEvent::TimelineBoundary { .. }
                    )
                });
                // Check an existing stream on the first genuine append,
                // then only after another threshold of newly committed bytes.
                // No timer and no metadata lookup are added to idle work.
                let bytes = self
                    .uncompacted_event_bytes
                    .entry(workspace.clone())
                    .or_insert(crate::history::COMPACT_BYTES);
                *bytes = bytes.saturating_add(line.len() as u64);
                let maintenance = *bytes >= crate::history::COMPACT_BYTES
                    && !envelope.as_ref().is_some_and(|event| {
                        matches!(
                            event.event,
                            crate::eventlog::LogEvent::WorkspaceRenamed { .. }
                        )
                    });
                if maintenance {
                    *bytes = 0;
                }
                let mut journal = std::mem::take(&mut self.journal);
                let result = tokio::task::spawn_blocking(move || {
                    let append = journal.append(&name, &line, sync).map(|()| {
                        maintenance
                            .then(|| {
                                crate::history::compact_active_if_needed(&name, &mut journal.active)
                                    .err()
                            })
                            .flatten()
                    });
                    (journal, append)
                })
                .await
                .map(|(journal, append)| {
                    self.journal = journal;
                    append
                });
                match result {
                    Ok(Ok(maintenance_error)) => {
                        if maintenance_error.is_some() {
                            self.uncompacted_event_bytes
                                .insert(workspace.clone(), crate::history::COMPACT_BYTES);
                        }
                        let diagnostic = if let Some(error) = maintenance_error {
                            self.failed_maintenance.insert(workspace.clone());
                            Some(AgentToCore::HistoryMaintenance {
                                workspace,
                                error: Some(error.to_string()),
                            })
                        } else if maintenance && self.failed_maintenance.remove(&workspace) {
                            Some(AgentToCore::HistoryMaintenance {
                                workspace,
                                error: None,
                            })
                        } else {
                            None
                        };
                        // Optional maintenance cannot revoke an acknowledged
                        // append or freeze later writes to an intact stream.
                        return (diagnostic, envelope);
                    }
                    Ok(Err(error)) => {
                        self.poisoned_event_logs.insert(workspace.clone());
                        Some(AgentToCore::DurabilityError {
                            workspace,
                            operation: "event append".into(),
                            error: error.to_string(),
                        })
                    }
                    Err(error) => {
                        self.poisoned_event_logs.insert(workspace.clone());
                        Some(AgentToCore::DurabilityError {
                            workspace,
                            operation: "event writer".into(),
                            error: error.to_string(),
                        })
                    }
                }
            }
        };
        (reply, None)
    }
    pub(super) async fn rename_events(
        &mut self,
        request: u64,
        old: String,
        new: String,
    ) -> (Option<AgentToCore>, Option<String>) {
        if let Some(bytes) = self.uncompacted_event_bytes.remove(&old) {
            self.uncompacted_event_bytes.insert(new.clone(), bytes);
        }
        if self.failed_maintenance.remove(&old) {
            self.failed_maintenance.insert(new.clone());
        }
        let poisoned = self.poisoned_event_logs.remove(&old);
        let old_name = old.clone();
        let new_name = new.clone();
        let result = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            wait_rename_gate(&old);
            let source = Some(old.clone());
            let destination = Some(new.clone());
            if let Err(error) = crate::privacy::inbox_name_taken(&new).and_then(|taken| {
                if taken {
                    Err(std::io::Error::other(
                        "destination already has a saved Inbox",
                    ))
                } else {
                    crate::privacy::rename_inbox(&old, &new)
                }
            }) {
                return (source, Err(error));
            }
            match crate::eventlog::rename(&old, &new) {
                Ok(()) => (destination, crate::privacy::finish_rename(&old, &new)),
                Err(error) => {
                    // The stream can report a sync/cleanup error after its atomic rename.
                    // Align the Inbox with the actual owner before allowing another write.
                    if !crate::eventlog::EventLog::path(&old).is_file()
                        && crate::eventlog::EventLog::path(&new).is_file()
                    {
                        return (destination, Err(error));
                    }
                    match crate::privacy::rename_inbox(&new, &old) {
                        Ok(()) => (source, Err(error)),
                        Err(rollback) => {
                            let error = format!("event rename failed ({error}), Inbox rollback also failed: {rollback}");
                            (None, Err(std::io::Error::other(error)))
                        }
                    }
                }
            }
        })
        .await;
        let (owner, result) = result.unwrap_or_else(|error| {
            (
                None,
                Err(std::io::Error::other(format!(
                    "rename worker failed: {error}"
                ))),
            )
        });
        let error = match result {
            Ok(()) => {
                if poisoned {
                    self.poisoned_event_logs.insert(new_name.clone());
                }
                None
            }
            Err(error) => Some(error.to_string()),
        };
        if error.is_some() {
            self.poisoned_event_logs.insert(new_name.clone());
            if poisoned {
                self.poisoned_event_logs.insert(old_name.clone());
            }
        }
        (
            Some(AgentToCore::EventRenamed {
                request,
                old: old_name,
                new: new_name,
                error,
            }),
            owner,
        )
    }
    pub(super) async fn delete_events(&mut self, name: String) -> Option<AgentToCore> {
        self.journal = JournalWriter::default();
        self.poisoned_event_logs.remove(&name);
        self.uncompacted_event_bytes.remove(&name);
        let _ = tokio::task::spawn_blocking(move || crate::eventlog::delete(&name)).await;
        None
    }
    pub(super) async fn append_catalog(
        &mut self,
        name: String,
        line: String,
    ) -> Option<AgentToCore> {
        let workspace = name.clone();
        let saved = line.clone();
        let result = if self.saved_catalogs.get(&name) == Some(&line) {
            Ok(Ok(()))
        } else {
            tokio::task::spawn_blocking(move || {
                crate::workspace_catalog::append_line(&workspace, &saved)
            })
            .await
        };
        let error = match result {
            Ok(result) => result.err().map(|error| error.to_string()),
            Err(error) => Some(error.to_string()),
        };
        if error.is_some() {
            self.failed_catalogs.insert(name.clone());
        } else {
            self.failed_catalogs.remove(&name);
            self.saved_catalogs.insert(name.clone(), line.clone());
        }
        Some(AgentToCore::WorkspaceCatalogSaved { name, line, error })
    }
    pub(super) async fn rename_catalog(&mut self, old: String, new: String) -> Option<AgentToCore> {
        self.saved_catalogs.remove(&old);
        self.saved_catalogs.remove(&new);
        if self.failed_catalogs.remove(&old) {
            self.failed_catalogs.insert(new.clone());
        }
        let workspace = new.clone();
        let result =
            tokio::task::spawn_blocking(move || crate::workspace_catalog::rename(&old, &new)).await;
        let error = match result {
            Ok(result) => result.err().map(|error| error.to_string()),
            Err(error) => Some(error.to_string()),
        };
        error.map(|error| {
            self.failed_catalogs.insert(workspace.clone());
            AgentToCore::DurabilityError {
                workspace,
                operation: "Workspace catalog rename".into(),
                error,
            }
        })
    }
}

#[cfg(test)]
type RenameGateChannels = (
    crossbeam_channel::Sender<()>,
    crossbeam_channel::Receiver<()>,
);

#[cfg(test)]
fn rename_gates() -> &'static std::sync::Mutex<HashMap<String, RenameGateChannels>> {
    static GATES: std::sync::OnceLock<std::sync::Mutex<HashMap<String, RenameGateChannels>>> =
        std::sync::OnceLock::new();
    GATES.get_or_init(Default::default)
}

#[cfg(test)]
pub(crate) struct RenameGate {
    old: String,
    pub(crate) entered: crossbeam_channel::Receiver<()>,
    release: crossbeam_channel::Sender<()>,
}

#[cfg(test)]
impl RenameGate {
    pub(crate) fn release(&self) {
        let _ = self.release.try_send(());
    }
}

#[cfg(test)]
impl Drop for RenameGate {
    fn drop(&mut self) {
        self.release();
        rename_gates().lock().unwrap().remove(&self.old);
    }
}

#[cfg(test)]
pub(crate) fn hold_rename(old: &str) -> RenameGate {
    let (entered_tx, entered) = crossbeam_channel::bounded(1);
    let (release, release_rx) = crossbeam_channel::bounded(1);
    rename_gates()
        .lock()
        .unwrap()
        .insert(old.to_owned(), (entered_tx, release_rx));
    RenameGate {
        old: old.to_owned(),
        entered,
        release,
    }
}

#[cfg(test)]
fn wait_rename_gate(old: &str) {
    let gate = rename_gates().lock().unwrap().remove(old);
    if let Some((entered, release)) = gate {
        let _ = entered.send(());
        let _ = release.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_appends_and_syncs_at_emfile_and_follows_inode_replacement() {
        const CHILD: &str = "UNITERM_JOURNAL_FD_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "runtime::persistence::tests::journal_appends_and_syncs_at_emfile_and_follows_inode_replacement"])
                .env(CHILD, "1")
                .status().unwrap();
            assert!(status.success());
            return;
        }
        let limits = libc::rlimit {
            rlim_cur: 128,
            rlim_max: 128,
        };
        // SAFETY: only this isolated test process and its initialized limit are affected.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
        let name = "capacity-test";
        let mut writer = JournalWriter::default();
        writer.append(name, "first\n", false).unwrap();
        let mut held = Vec::new();
        loop {
            match std::fs::File::open("/dev/null") {
                Ok(file) => held.push(file),
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                    break;
                }
            }
        }
        writer.append(name, "second\n", true).unwrap();
        drop(held);
        let path = crate::eventlog::EventLog::path(name);
        assert_eq!(std::fs::read(&path).unwrap(), b"first\nsecond\n");
        let archived = path.with_extension("archive");
        std::fs::rename(&path, &archived).unwrap();
        std::fs::write(&path, b"compacted\n").unwrap();
        writer.append(name, "third\n", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"compacted\nthird\n");
        assert_eq!(std::fs::read(&archived).unwrap(), b"first\nsecond\n");
    }

    #[tokio::test]
    async fn clean_stop_keeps_the_last_checkpoint_after_an_event_gap() {
        let name = format!("keep-prefix-{}", std::process::id());
        crate::persist::save_bytes(&name, b"last complete checkpoint").unwrap();
        let mut persistence = Persistence::default();
        persistence.poisoned_event_logs.insert(name.clone());
        assert!(persistence.delete_snapshot(name.clone()).await.is_some());
        assert_eq!(
            std::fs::read(crate::persist::snapshot_path(&name)).unwrap(),
            b"last complete checkpoint"
        );
    }

    #[tokio::test]
    async fn compaction_failure_keeps_committed_delivery_and_later_appends() {
        let name = format!("compaction-failure-{}", std::process::id());
        let mut log = crate::eventlog::EventLog::open(&name);
        let (workspace, line) = log
            .record(crate::eventlog::LogEvent::TimelineNote {
                context: Default::default(),
                text: "x".repeat(crate::history::COMPACT_BYTES as usize),
            })
            .unwrap();
        crate::persist::ensure_private_dir(&crate::persist::state_dir()).unwrap();
        let archives = crate::history::archive_dir(&name);
        // A file where the archive directory must go injects an ordinary
        // maintenance I/O failure after the authoritative append succeeded.
        std::fs::write(&archives, b"obstruction").unwrap();
        let mut persistence = Persistence::default();
        let (error, committed) = persistence.append_event(workspace, line).await;
        assert!(matches!(
            error,
            Some(AgentToCore::HistoryMaintenance { error: Some(_), .. })
        ));
        assert_eq!(committed.unwrap().sequence, 1);
        assert!(!persistence.events_failed(&name));
        std::fs::remove_file(&archives).unwrap();
        let (workspace, line) = log
            .record(crate::eventlog::LogEvent::TaskCreated {
                id: 1,
                title: "later".into(),
                status: uniterm_core::TaskStatus::Todo,
            })
            .unwrap();
        let (error, committed) = persistence.append_event(workspace, line).await;
        assert!(matches!(
            error,
            Some(AgentToCore::HistoryMaintenance { error: None, .. })
        ));
        assert_eq!(committed.unwrap().sequence, 2);
        assert!(
            archives.is_dir(),
            "maintenance failure stayed eligible for retry"
        );
        let mut tasks = uniterm_core::TaskList::new();
        crate::eventlog::replay_tasks(&name, &mut tasks).unwrap();
        assert_eq!(tasks.get(1).unwrap().title, "later");
        crate::eventlog::delete(&name).unwrap();
    }
}
