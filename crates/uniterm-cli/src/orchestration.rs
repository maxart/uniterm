//! Workflow and relay submission, run history and artifacts.

use crate::{control_mutation, project_socket};
use std::path::PathBuf;

/// `uniterm relay submit <token> [--status done|failed] [--verdict approved|fix|replan] [--summary TEXT]`
/// (and the identical `uniterm workflow submit ...`). This is the completion
/// contract's client end (`docs/07`): an agent signals it is done by calling
/// this with the per-activation token embedded in its injected prompt.
///
/// The pure decision engine lives in `uniterm_core::orchestrate`; the parsed
/// submission is delivered to the session named by `$UNITERM_SOCKET` (exported
/// into every pane the server spawns) and routed into the live run there.
pub(super) fn submit(kind: &str, args: &[String]) -> i32 {
    if args.first().map(String::as_str) != Some("submit") {
        eprintln!("uniterm {kind}: usage: {kind} submit <token> [--status done|failed] [--verdict approved|fix|replan] [--summary TEXT]");
        return 2;
    }
    let rest = &args[1..];
    let Some(token) = rest.first().and_then(|t| t.parse::<u64>().ok()) else {
        eprintln!("uniterm {kind}: submit needs a numeric <token>");
        return 2;
    };
    let mut status = "done".to_string();
    let mut verdict: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut artifacts = Vec::new();
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--status" => {
                i += 1;
                if let Some(v) = rest.get(i) {
                    status = v.clone();
                }
            }
            "--verdict" => {
                i += 1;
                verdict = rest.get(i).cloned();
            }
            "--summary" => {
                i += 1;
                summary = rest.get(i).cloned();
            }
            "--artifact" => {
                i += 1;
                if let Some(path) = rest.get(i) {
                    artifacts.push(parse_artifact_claim(path));
                }
            }
            other => {
                eprintln!("uniterm {kind}: unknown flag '{other}'");
                return 2;
            }
        }
        i += 1;
    }
    if !matches!(status.as_str(), "done" | "needs_input" | "failed") {
        eprintln!("uniterm {kind}: --status must be done|needs_input|failed");
        return 2;
    }
    if let Some(v) = &verdict {
        if !matches!(v.as_str(), "approved" | "fix" | "replan") {
            eprintln!("uniterm {kind}: --verdict must be approved|fix|replan");
            return 2;
        }
        if kind == "relay" {
            eprintln!("uniterm relay: a verdict applies to workflows, not relay turns");
            return 2;
        }
    }
    // Deliver to the session this pane belongs to: the server exports
    // UNITERM_SOCKET into every pane it spawns.
    let Some(sock) = std::env::var_os("UNITERM_SOCKET").map(PathBuf::from) else {
        eprintln!(
            "uniterm {kind}: not inside a uniterm pane (UNITERM_SOCKET unset); nothing delivered"
        );
        return 1;
    };
    if !sock.exists() {
        eprintln!(
            "uniterm {kind}: Workspace socket {} is gone; nothing delivered",
            sock.display()
        );
        return 1;
    }
    let orchestration_kind = if kind == "relay" {
        uniterm_proto::OrchestrationKind::Relay
    } else {
        uniterm_proto::OrchestrationKind::Workflow
    };
    let submission_status = match status.as_str() {
        "done" => uniterm_proto::SubmissionStatus::Done,
        "needs_input" => uniterm_proto::SubmissionStatus::NeedsInput,
        "failed" => uniterm_proto::SubmissionStatus::Failed,
        _ => unreachable!(),
    };
    match uniterm_client::orchestration_submit(
        &sock,
        orchestration_kind,
        token,
        submission_status,
        verdict.clone(),
        summary.clone().unwrap_or_default(),
        artifacts,
    ) {
        Ok(()) => {
            let mut line = format!("uniterm {kind}: submitted (token {token}, status {status}");
            if let Some(v) = verdict {
                line.push_str(&format!(", verdict {v}"));
            }
            if let Some(s) = summary {
                line.push_str(&format!(", summary \"{s}\""));
            }
            line.push(')');
            println!("{line}");
            0
        }
        Err(e) => {
            eprintln!("uniterm {kind}: delivery failed: {e}");
            1
        }
    }
}

fn parse_artifact_claim(value: &str) -> uniterm_proto::ArtifactClaim {
    let typed = value.split_once('=').and_then(|(kind, path)| {
        let kind = match kind {
            "file" => uniterm_proto::ArtifactKind::File,
            "plan" => uniterm_proto::ArtifactKind::Plan,
            "patch" => uniterm_proto::ArtifactKind::Patch,
            "report" => uniterm_proto::ArtifactKind::Report,
            "test-evidence" => uniterm_proto::ArtifactKind::TestEvidence,
            "findings" => uniterm_proto::ArtifactKind::Findings,
            _ => return None,
        };
        Some((kind, path))
    });
    let (kind, path) = typed.unwrap_or((uniterm_proto::ArtifactKind::File, value));
    uniterm_proto::ArtifactClaim {
        kind,
        path: path.to_string(),
    }
}

pub(super) fn run(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm run: {error}");
            return 2;
        }
    };
    if args.first().is_some_and(|value| value == "graph") {
        if args.len() != 1 {
            eprintln!("usage: ut run graph [-w Workspace]");
            return 2;
        }
        return control_mutation(&socket, uniterm_proto::ControlCommand::RunGraphOpen, false);
    }
    if args.first().is_some_and(|value| value == "fork") {
        if !(4..=5).contains(&args.len()) {
            eprintln!("usage: ut run fork PARENT NAME PATH [BASE] [-w Workspace]");
            return 2;
        }
        let Some(parent) = args[1]
            .parse::<u64>()
            .ok()
            .filter(|parent| *parent > 0)
            .map(uniterm_core::RunId)
        else {
            eprintln!("uniterm run fork: PARENT needs a positive Run id");
            return 2;
        };
        let mut path = PathBuf::from(&args[3]);
        if path.is_relative() {
            let Ok(current) = std::env::current_dir() else {
                eprintln!("uniterm run fork: could not resolve the current directory");
                return 1;
            };
            path = current.join(path);
        }
        let request = uniterm_proto::RunForkRequest {
            parent,
            name: args[2].clone(),
            path: path.to_string_lossy().into_owned(),
            base: args.get(4).cloned(),
        };
        return match uniterm_client::run_fork(&socket, request) {
            Ok(result) if result.worktree.accepted => {
                let child = result
                    .child
                    .map_or_else(|| "?".into(), |run| run.0.to_string());
                let item = result.worktree.items.first();
                println!(
                    "Run {} forked as child Run {} in {}",
                    result.parent.0,
                    child,
                    item.map_or("the new worktree", |item| item.registration.path.as_str())
                );
                0
            }
            Ok(result) => {
                eprintln!(
                    "uniterm run fork: {}",
                    result
                        .worktree
                        .error
                        .as_deref()
                        .unwrap_or("child Run was not created")
                );
                1
            }
            Err(error) => {
                eprintln!("uniterm run fork: {error}");
                1
            }
        };
    }
    let mut options: &[String] = &args;
    if options
        .first()
        .is_some_and(|value| matches!(value.as_str(), "list" | "ls"))
    {
        options = &options[1..];
    }
    let mut json = false;
    let mut active_only = false;
    let mut project = None;
    let mut index = 0;
    while index < options.len() {
        match options[index].as_str() {
            "--json" => json = true,
            "--active" => active_only = true,
            "--project" => {
                index += 1;
                let Some(value) = options
                    .get(index)
                    .and_then(|value| value.parse::<u64>().ok())
                else {
                    eprintln!("uniterm run list: --project needs a numeric Project id");
                    return 2;
                };
                project = Some(uniterm_core::ProjectId(value));
            }
            other => {
                eprintln!("uniterm run list: unknown option '{other}'");
                eprintln!("usage: ut run list [-w Workspace] [--project ID] [--active] [--json]");
                return 2;
            }
        }
        index += 1;
    }
    match uniterm_client::run_list(&socket, project, active_only) {
        Ok((workspace, runs)) if json => {
            match serde_json::to_string_pretty(&serde_json::json!({
                "workspace": workspace,
                "runs": runs,
            })) {
                Ok(output) => {
                    println!("{output}");
                    0
                }
                Err(error) => {
                    eprintln!("uniterm run list: could not encode JSON: {error}");
                    1
                }
            }
        }
        Ok((workspace, runs)) if runs.is_empty() => {
            println!("Workspace {workspace}: no matching runs");
            0
        }
        Ok((workspace, runs)) => {
            println!("Workspace {workspace}");
            for run in runs {
                let parent = run
                    .parent
                    .map(|parent| parent.0.to_string())
                    .unwrap_or_else(|| "-".into());
                println!(
                    "{}\t{}\t{}\tProject {}\tTask {}\tparent {}\t{}",
                    run.id.0,
                    run.kind.label(),
                    run.status.label(),
                    run.project.0,
                    run.task_id,
                    parent,
                    run.title
                );
                for role in run.roles {
                    let activation = role.activation.as_ref().map_or_else(
                        || "never".to_string(),
                        |activation| {
                            format!(
                                "activation {} {}",
                                activation.id,
                                if activation.active {
                                    "active"
                                } else {
                                    "closed"
                                }
                            )
                        },
                    );
                    println!(
                        "  role {}\t{}\tPane {}\t{}\t{}",
                        role.id.0, role.name, role.pane.0, role.provider, activation
                    );
                }
                if !run.children.is_empty() {
                    let children = run
                        .children
                        .iter()
                        .map(|child| child.0.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    println!("  children {children}");
                }
            }
            0
        }
        Err(error) => {
            eprintln!("uniterm run list: {error}");
            1
        }
    }
}

pub(super) fn artifact(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm artifact: {error}");
            return 2;
        }
    };
    let mut options: &[String] = &args;
    if options
        .first()
        .is_some_and(|value| matches!(value.as_str(), "list" | "ls"))
    {
        options = &options[1..];
    }
    let mut json = false;
    let mut include_superseded = false;
    let mut project = None;
    let mut run = None;
    let mut index = 0;
    while index < options.len() {
        match options[index].as_str() {
            "--json" => json = true,
            "--all" => include_superseded = true,
            "--project" => {
                index += 1;
                let Some(value) = options
                    .get(index)
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|value| *value != 0)
                else {
                    eprintln!(
                        "uniterm artifact list: --project needs a nonzero numeric Project id"
                    );
                    return 2;
                };
                project = Some(uniterm_core::ProjectId(value));
            }
            "--run" => {
                index += 1;
                let Some(value) = options
                    .get(index)
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|value| *value != 0)
                else {
                    eprintln!("uniterm artifact list: --run needs a nonzero numeric Run id");
                    return 2;
                };
                run = Some(uniterm_core::RunId(value));
            }
            other => {
                eprintln!("uniterm artifact list: unknown option '{other}'");
                eprintln!(
                    "usage: ut artifact list [-w Workspace] [--project ID] [--run ID] [--all] [--json]"
                );
                return 2;
            }
        }
        index += 1;
    }
    match uniterm_client::artifact_list(&socket, project, run, include_superseded) {
        Ok((workspace, artifacts)) if json => {
            match serde_json::to_string_pretty(&serde_json::json!({
                "workspace": workspace,
                "artifacts": artifacts,
            })) {
                Ok(output) => {
                    println!("{output}");
                    0
                }
                Err(error) => {
                    eprintln!("uniterm artifact list: could not encode JSON: {error}");
                    1
                }
            }
        }
        Ok((workspace, artifacts)) if artifacts.is_empty() => {
            println!("Workspace {workspace}: no matching artifacts");
            0
        }
        Ok((workspace, artifacts)) => {
            println!("Workspace {workspace}");
            for artifact in artifacts {
                println!(
                    "{}\t{}\t{}\tProject {}\tRun {}\tRole {}\t{} bytes\t{}\t{}",
                    artifact.id.0,
                    artifact.kind.label(),
                    artifact.status.label(),
                    artifact.project.0,
                    artifact.producer_run.0,
                    artifact.producer_role.0,
                    artifact.size,
                    artifact.digest,
                    artifact.path
                );
            }
            0
        }
        Err(error) => {
            eprintln!("uniterm artifact list: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_claims_accept_typed_prefixes_without_stealing_equals_from_paths() {
        let plan = parse_artifact_claim("plan=WORKFLOW_PLAN.md");
        assert_eq!(plan.kind, uniterm_core::ArtifactKind::Plan);
        assert_eq!(plan.path, "WORKFLOW_PLAN.md");

        let path = parse_artifact_claim("reports/result=green.txt");
        assert_eq!(path.kind, uniterm_core::ArtifactKind::File);
        assert_eq!(path.path, "reports/result=green.txt");
    }
}
