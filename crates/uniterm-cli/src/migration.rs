//! Desktop migration, conflict handling and return to the attached session.

use crate::session::{ensure_workspace_running, start_detached_workspace};
use crate::workspace::{
    checked_socket_path, indeterminate_socket_error, lock_stopped_workspace,
    move_stopped_workspace, probe_socket, workspace_present, SocketHealth, StoppedMove,
};
use crate::{desktop_migration, output};
use std::path::{Path, PathBuf};
use uniterm_proto::MAX_WORKSPACE_NAME_BYTES;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MigrationConflictPolicy {
    Prompt,
    Rename,
    Skip,
    Merge,
    Archive,
}

struct MigrationOptions {
    data_dir: Option<PathBuf>,
    workspace: Option<String>,
    dry_run: bool,
    yes: bool,
    conflict: MigrationConflictPolicy,
}

struct PreparedWorkspace {
    source_name: String,
    key: String,
    workspace: uniterm_proto::ImportedWorkspace,
}

#[derive(Default)]
struct MigrationReport {
    targets: Vec<PathBuf>,
}

struct MigrationCommandResult {
    exit_code: i32,
    targets: Vec<PathBuf>,
}

pub(super) struct MigrationHandoff {
    pub(super) socket: PathBuf,
    pub(super) open_workspaces: bool,
}

pub(super) fn migrate(args: &[String]) -> i32 {
    run_migration_command(args, false).exit_code
}

fn run_migration_command(args: &[String], from_settings: bool) -> MigrationCommandResult {
    let Some(command) = args.first().map(String::as_str) else {
        eprintln!("uniterm migrate: usage: ut migrate from-desktop [options]");
        return MigrationCommandResult {
            exit_code: 2,
            targets: Vec::new(),
        };
    };
    if command != "from-desktop" {
        eprintln!("uniterm migrate: unknown source '{command}'");
        return MigrationCommandResult {
            exit_code: 2,
            targets: Vec::new(),
        };
    }
    if args[1..]
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        println!(
            "ut migrate from-desktop [--dry-run] [--workspace NAME] [--data-dir PATH]\n\
             \x20                         [--on-conflict prompt|rename|skip|merge|archive] [-y]"
        );
        return MigrationCommandResult {
            exit_code: 0,
            targets: Vec::new(),
        };
    }
    let options = match parse_migration_options(&args[1..]) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("uniterm migrate: {error}");
            return MigrationCommandResult {
                exit_code: 2,
                targets: Vec::new(),
            };
        }
    };
    let result = run_desktop_migration(options);
    if from_settings {
        println!();
        println!("Press Enter to return to Uniterm.");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
    match result {
        Ok(report) => MigrationCommandResult {
            exit_code: 0,
            targets: report.targets,
        },
        Err(error) => {
            eprintln!("uniterm migrate: {error}");
            MigrationCommandResult {
                exit_code: 1,
                targets: Vec::new(),
            }
        }
    }
}

pub(super) fn migrate_from_settings(current: &Path) -> Result<MigrationHandoff, i32> {
    let migration = run_migration_command(&["from-desktop".into()], true);
    let handoff = migration_handoff(current, &migration.targets);
    if handoff.socket.exists() {
        Ok(handoff)
    } else {
        Err(migration.exit_code)
    }
}

fn migration_handoff(current: &Path, targets: &[PathBuf]) -> MigrationHandoff {
    let socket = targets
        .iter()
        .find(|target| target.as_path() == current)
        .or_else(|| targets.first())
        .cloned()
        .unwrap_or_else(|| current.to_path_buf());
    MigrationHandoff {
        socket,
        open_workspaces: targets.len() > 1,
    }
}

fn parse_migration_options(args: &[String]) -> Result<MigrationOptions, String> {
    let mut options = MigrationOptions {
        data_dir: None,
        workspace: None,
        dry_run: false,
        yes: false,
        conflict: MigrationConflictPolicy::Prompt,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--dry-run" => options.dry_run = true,
            "--yes" | "-y" => options.yes = true,
            "--all" => {}
            "--data-dir" => {
                index += 1;
                options.data_dir = Some(PathBuf::from(
                    args.get(index)
                        .ok_or_else(|| "--data-dir requires a path".to_string())?,
                ));
            }
            "--workspace" => {
                index += 1;
                options.workspace = Some(
                    args.get(index)
                        .ok_or_else(|| "--workspace requires a name or id".to_string())?
                        .clone(),
                );
            }
            "--on-conflict" => {
                index += 1;
                options.conflict = match args.get(index).map(String::as_str) {
                    Some("prompt") => MigrationConflictPolicy::Prompt,
                    Some("rename") => MigrationConflictPolicy::Rename,
                    Some("skip") => MigrationConflictPolicy::Skip,
                    Some("merge") => MigrationConflictPolicy::Merge,
                    Some("archive") => MigrationConflictPolicy::Archive,
                    Some(value) => {
                        return Err(format!(
                            "unknown conflict policy '{value}' (use prompt|rename|skip|merge|archive)"
                        ));
                    }
                    None => return Err("--on-conflict requires a policy".into()),
                };
            }
            other => return Err(format!("unknown option '{other}'")),
        }
        index += 1;
    }
    Ok(options)
}

fn run_desktop_migration(options: MigrationOptions) -> Result<MigrationReport, String> {
    use std::io::IsTerminal as _;

    let data_dir = desktop_migration::detect_data_dir(options.data_dir.as_deref())?;
    let source = desktop_migration::load(data_dir)?;
    println!("Uniterm Desktop data: {}", source.data_dir.display());
    for warning in &source.warnings {
        eprintln!("warning: {warning}");
    }

    let mut prepared = Vec::new();
    let mut unavailable = Vec::new();
    for workspace in source.workspaces.iter().filter(|workspace| {
        options.workspace.as_ref().is_none_or(|wanted| {
            workspace.name.eq_ignore_ascii_case(wanted) || workspace.source_id == *wanted
        })
    }) {
        let mut projects = Vec::new();
        let mut roots = std::collections::HashSet::new();
        for project in &workspace.projects {
            match std::fs::canonicalize(&project.path) {
                Ok(root) if root.is_dir() => {
                    if !roots.insert(root.clone()) {
                        eprintln!(
                            "skip duplicate Project path: {} / {} ({})",
                            workspace.name,
                            project.name,
                            root.display()
                        );
                        continue;
                    }
                    projects.push(uniterm_proto::ImportedProject {
                        source_id: project.source_id.clone(),
                        name: if project.name.is_empty() {
                            root.file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or("Project")
                                .to_string()
                        } else {
                            project.name.clone()
                        },
                        root: root.to_string_lossy().into_owned(),
                        tabs: project.tabs.clone(),
                    });
                }
                _ => unavailable.push(format!(
                    "{} / {} ({})",
                    workspace.name, project.name, project.path
                )),
            }
        }
        if !projects.is_empty() {
            let key = if workspace.source_id == "default" {
                "default".into()
            } else {
                migration_workspace_key(&workspace.name)
            };
            prepared.push(PreparedWorkspace {
                source_name: workspace.name.clone(),
                key,
                workspace: workspace.imported(projects),
            });
        }
    }
    if options.workspace.is_some() && prepared.is_empty() && unavailable.is_empty() {
        return Err("the requested Desktop Workspace was not found".into());
    }
    for project in &unavailable {
        eprintln!("skip missing Project path: {project}");
    }
    if prepared.is_empty() {
        return Err("no Desktop Workspaces have usable Project paths".into());
    }

    let project_count: usize = prepared
        .iter()
        .map(|workspace| workspace.workspace.projects.len())
        .sum();
    let tab_count: usize = prepared
        .iter()
        .flat_map(|workspace| &workspace.workspace.projects)
        .map(|project| project.tabs.len())
        .sum();
    println!(
        "Found {} Workspaces, {project_count} Projects, and {tab_count} Tabs.",
        prepared.len()
    );
    for workspace in &prepared {
        let conflict = workspace_present(&workspace.key);
        println!(
            "  {} -> {}  ({} Projects, {} Tabs{})",
            workspace.source_name,
            workspace.key,
            workspace.workspace.projects.len(),
            workspace
                .workspace
                .projects
                .iter()
                .map(|project| project.tabs.len())
                .sum::<usize>(),
            if conflict { ", conflict" } else { "" }
        );
    }
    if options.dry_run {
        println!("Dry run only. No CLI Workspace was changed.");
        return Ok(MigrationReport::default());
    }
    if options.conflict == MigrationConflictPolicy::Prompt
        && prepared
            .iter()
            .any(|workspace| workspace_present(&workspace.key))
        && !std::io::stdin().is_terminal()
    {
        return Err("a Workspace conflict requires --on-conflict rename|skip|merge|archive".into());
    }
    if !options.yes {
        if !std::io::stdin().is_terminal() {
            return Err("confirmation requires a terminal; pass --yes for automation".into());
        }
        if !prompt_yes_no("Import this hierarchy? [y/N] ")? {
            println!("Migration cancelled.");
            return Ok(MigrationReport::default());
        }
    }

    let mut report = MigrationReport::default();
    for workspace in prepared {
        let mut target = workspace.key.clone();
        let mut mode = uniterm_proto::WorkspaceImportMode::Fresh;
        if workspace_present(&target) {
            match resolve_conflict(&workspace, options.conflict)? {
                ConflictResolution::Skip => {
                    println!("Skipped Workspace '{}'.", workspace.source_name);
                    continue;
                }
                ConflictResolution::Cancel => {
                    println!("Migration cancelled; completed imports were left intact.");
                    return Ok(report);
                }
                ConflictResolution::Rename => {
                    target = unique_workspace_key(&format!("{}-desktop", target));
                }
                ConflictResolution::Merge => {
                    mode = uniterm_proto::WorkspaceImportMode::Merge;
                    ensure_workspace_running(&target)?;
                }
                ConflictResolution::Archive => {
                    let archive = archive_workspace(&target)?;
                    println!("Archived existing Workspace '{target}' as '{archive}'.");
                }
            }
        }

        let socket = checked_socket_path(&target)?;
        let fresh = mode == uniterm_proto::WorkspaceImportMode::Fresh;
        if fresh {
            let first_root = PathBuf::from(&workspace.workspace.projects[0].root);
            start_detached_workspace(&target, Some(&first_root))?;
        }
        match uniterm_client::import_workspace(&socket, workspace.workspace, mode) {
            Ok((projects, tabs, merged)) => {
                println!(
                    "Imported '{}' as '{target}': {projects} Projects added, {tabs} Tabs added, {merged} Projects merged.",
                    workspace.source_name
                );
                report.targets.push(socket);
            }
            Err(error) => {
                if fresh {
                    let _ = uniterm_client::kill_server(&socket);
                }
                return Err(format!("Workspace '{}': {error}", workspace.source_name));
            }
        }
    }
    println!(
        "Migration complete: {} Workspaces imported.",
        report.targets.len()
    );
    Ok(report)
}

enum ConflictResolution {
    Rename,
    Merge,
    Archive,
    Skip,
    Cancel,
}

fn resolve_conflict(
    workspace: &PreparedWorkspace,
    policy: MigrationConflictPolicy,
) -> Result<ConflictResolution, String> {
    use std::io::IsTerminal as _;
    match policy {
        MigrationConflictPolicy::Rename => Ok(ConflictResolution::Rename),
        MigrationConflictPolicy::Skip => Ok(ConflictResolution::Skip),
        MigrationConflictPolicy::Merge => Ok(ConflictResolution::Merge),
        MigrationConflictPolicy::Archive => Ok(ConflictResolution::Archive),
        MigrationConflictPolicy::Prompt => {
            if !std::io::stdin().is_terminal() {
                return Err(format!(
                    "Workspace '{}' already exists; pass --on-conflict rename|skip|merge|archive",
                    workspace.key
                ));
            }
            println!();
            println!("CLI Workspace '{}' already exists.", workspace.key);
            println!("  [r] Import as a new suffixed Workspace (recommended)");
            println!("  [m] Merge only missing Projects and Tabs");
            println!("  [a] Archive the existing Workspace, then import");
            println!("  [s] Skip this Workspace");
            println!("  [c] Cancel the remaining migration");
            loop {
                let answer = prompt_line("Choose r/m/a/s/c: ")?;
                match answer.trim().to_ascii_lowercase().as_str() {
                    "r" | "rename" => return Ok(ConflictResolution::Rename),
                    "m" | "merge" => return Ok(ConflictResolution::Merge),
                    "a" | "archive" => return Ok(ConflictResolution::Archive),
                    "s" | "skip" => return Ok(ConflictResolution::Skip),
                    "c" | "cancel" | "q" => return Ok(ConflictResolution::Cancel),
                    _ => eprintln!("Please choose r, m, a, s, or c."),
                }
            }
        }
    }
}

fn prompt_yes_no(prompt: &str) -> Result<bool, String> {
    Ok(matches!(
        prompt_line(prompt)?.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn prompt_line(prompt: &str) -> Result<String, String> {
    use std::io::Write as _;
    print!("{prompt}");
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    output::check()?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    Ok(line)
}

fn migration_workspace_key(name: &str) -> String {
    let mut key = String::new();
    let mut separator = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            key.push(ch);
            separator = false;
        } else if !separator && !key.is_empty() {
            key.push('-');
            separator = true;
        }
        if key.len() >= 64 {
            break;
        }
    }
    while key.ends_with(['-', '.']) {
        key.pop();
    }
    key = key.trim_start_matches(['-', '.', '_']).to_string();
    if key.is_empty() || matches!(key.as_str(), "." | "..") {
        "desktop".into()
    } else {
        key
    }
}

fn unique_workspace_key(base: &str) -> String {
    let base = bounded_workspace_key(base, None);
    if !workspace_present(&base) {
        return base;
    }
    for suffix in 2..10_000 {
        let candidate = bounded_workspace_key(&base, Some(&suffix.to_string()));
        if !workspace_present(&candidate) {
            return candidate;
        }
    }
    bounded_workspace_key(&base, Some(&std::process::id().to_string()))
}

fn bounded_workspace_key(base: &str, suffix: Option<&str>) -> String {
    let suffix_len = suffix.map_or(0, |value| value.len() + 1);
    let keep = MAX_WORKSPACE_NAME_BYTES.saturating_sub(suffix_len);
    let mut prefix = base.chars().take(keep).collect::<String>();
    while prefix.ends_with(['.', '-']) {
        prefix.pop();
    }
    if prefix.is_empty() {
        prefix.push_str("workspace");
    }
    match suffix {
        Some(suffix) => format!("{prefix}-{suffix}"),
        None => prefix,
    }
}

fn archive_workspace(name: &str) -> Result<String, String> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let archive = unique_workspace_key(&bounded_workspace_key(
        name,
        Some(&format!("before-desktop-{timestamp}")),
    ));
    let socket = checked_socket_path(name)?;
    let live = match probe_socket(&socket) {
        SocketHealth::Live { .. } => true,
        SocketHealth::Stale => false,
        SocketHealth::Indeterminate(error) => {
            return Err(indeterminate_socket_error(name, &error));
        }
    };
    let _offline_locks = if live {
        None
    } else {
        let archive_socket = checked_socket_path(&archive)?;
        Some((
            lock_stopped_workspace(name, &socket)?,
            lock_stopped_workspace(&archive, &archive_socket)?,
        ))
    };
    if live {
        let (actual, _, _) = uniterm_client::workspace_request(
            &socket,
            uniterm_proto::ClientMessage::RenameSession {
                name: archive.clone(),
            },
        )
        .map_err(|error| format!("could not archive live Workspace: {error}"))?;
        if actual != archive {
            return Err("the existing Workspace could not be archived".into());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if uniterm_server::persist::exists(&archive) && !uniterm_server::persist::exists(name) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !uniterm_server::persist::exists(&archive) || uniterm_server::persist::exists(name) {
            return Err("timed out while archiving the existing Workspace".into());
        }
    } else if uniterm_server::persist::exists(name)
        || uniterm_server::workspace_catalog::exists(name)
    {
        match move_stopped_workspace(name, &archive)
            .map_err(|error| format!("could not archive the existing Workspace: {error}"))?
        {
            StoppedMove::Complete => {}
            // A new Workspace must not start under a name that still carries
            // the archived one's protection metadata.
            StoppedMove::Unfinished(error) => {
                return Err(format!("{error}; nothing was imported over it"));
            }
        }
    } else {
        return Err(format!("Workspace '{name}' is no longer available"));
    }
    Ok(archive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_workspace_keys_cannot_escape_storage_directories() {
        assert_eq!(migration_workspace_key("My Work"), "My-Work");
        assert_eq!(migration_workspace_key("../../outside"), "outside");
        assert_eq!(migration_workspace_key("///"), "desktop");
    }

    #[test]
    fn every_cli_socket_path_uses_the_canonical_workspace_validator() {
        assert!(checked_socket_path("work.api").is_ok());
        assert!(checked_socket_path("../outside").is_err());
        assert!(checked_socket_path("two words").is_err());

        let archived = bounded_workspace_key(
            &"x".repeat(uniterm_proto::MAX_WORKSPACE_NAME_BYTES),
            Some("before-desktop-1234567890"),
        );
        assert!(archived.len() <= uniterm_proto::MAX_WORKSPACE_NAME_BYTES);
        assert!(uniterm_proto::validate_workspace_name(&archived).is_ok());
    }

    #[test]
    fn migration_conflict_policy_is_explicitly_parsed() {
        let options =
            parse_migration_options(&["--dry-run".into(), "--on-conflict".into(), "merge".into()])
                .unwrap();
        assert!(options.dry_run);
        assert!(matches!(options.conflict, MigrationConflictPolicy::Merge));
    }

    #[test]
    fn settings_migration_handoff_uses_imported_targets_and_refreshes_many() {
        let current = PathBuf::from("/tmp/original.sock");
        let imported = PathBuf::from("/tmp/imported.sock");
        let one = migration_handoff(&current, std::slice::from_ref(&imported));
        assert_eq!(one.socket, imported);
        assert!(!one.open_workspaces);

        let multiple = migration_handoff(
            &current,
            &[PathBuf::from("/tmp/other.sock"), current.clone()],
        );
        assert_eq!(multiple.socket, current);
        assert!(multiple.open_workspaces);

        let cancelled = migration_handoff(&current, &[]);
        assert_eq!(cancelled.socket, current);
        assert!(!cancelled.open_workspaces);
    }
}
