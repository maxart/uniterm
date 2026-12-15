//! Overwatch configuration, monitoring and cleanup.

use crate::project_socket;

fn overwatch_configuration(args: &[&str]) -> Result<uniterm_core::overwatch::Operation, String> {
    let Some((provider, options)) = args.split_first() else {
        return Err("configure requires a provider".into());
    };
    if provider.starts_with('-') || provider.is_empty() {
        return Err("configure requires a provider".into());
    }
    let mut project = None;
    let mut manage = false;
    let mut model = None;
    let mut options = options.iter();
    while let Some(value) = options.next() {
        match *value {
            "--manage" if !manage => manage = true,
            "--model" if model.is_none() => {
                let value = options.next().ok_or("--model requires a value")?;
                if value.starts_with('-') {
                    return Err("--model requires a value".into());
                }
                model = Some((*value).to_string());
            }
            value if value.starts_with("--model=") && model.is_none() => {
                model = Some(value["--model=".len()..].to_string());
            }
            value if !value.starts_with('-') && project.is_none() => {
                project = Some(uniterm_core::ProjectId(
                    value.parse().map_err(|_| "Project must be a numeric ID")?,
                ));
            }
            value => return Err(format!("invalid or repeated configure option: {value}")),
        }
    }
    Ok(uniterm_core::overwatch::Operation::Configure {
        provider: (*provider).into(),
        model,
        project,
        manage,
    })
}

pub(super) fn command(args: &[String]) -> i32 {
    use uniterm_core::overwatch::Operation;
    use uniterm_proto::{ControlCommand, ControlResult};
    let (socket, args) = match project_socket(args) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("uniterm overwatch: {error}");
            return 2;
        }
    };
    if args.first().is_some_and(|a| a == "prune") {
        return cmd_overwatch_prune(&socket, &args[1..]);
    }
    let json = args.iter().any(|a| a == "--json");
    let args: Vec<&str> = args
        .iter()
        .filter(|a| a.as_str() != "--json")
        .map(String::as_str)
        .collect();
    let operation = match args.as_slice() {
        [] | ["open"] => Operation::Open,
        ["status"] => Operation::Status,
        ["on"] => Operation::Enable,
        ["off"] => Operation::Disable,
        ["retry"] => Operation::Retry,
        ["chat"] => Operation::Chat,
        ["configure", options @ ..] => match overwatch_configuration(options) {
            Ok(operation) => operation,
            Err(error) => {
                eprintln!("uniterm overwatch: {error}");
                return 2;
            }
        },
        ["model", model] => Operation::Model {
            model: Some((*model).into()),
        },
        ["select", provider, model, options @ ..] => {
            let effort = match options {
                [] => None,
                ["--effort", effort] => Some(*effort),
                [option] if option.starts_with("--effort=") => option.strip_prefix("--effort="),
                _ => {
                    eprintln!("usage: ut overwatch select PROVIDER MODEL [--effort EFFORT]");
                    return 2;
                }
            };
            Operation::Selection {
                provider: (*provider).into(),
                model: (!model.trim().is_empty()).then(|| model.trim().to_owned()),
                effort: effort
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
            }
        }
        ["context", options @ ..] => {
            let mut offset = 0usize;
            let mut limit = 64u16;
            let mut expected_sequence = None;
            for pair in options.chunks(2) {
                if pair.len() != 2 {
                    eprintln!("context options need --offset N, --limit N, or --sequence N");
                    return 2;
                }
                let valid = match pair[0] {
                    "--offset" => pair[1].parse().map(|value| offset = value).is_ok(),
                    "--limit" => pair[1].parse().map(|value| limit = value).is_ok(),
                    "--sequence" => pair[1]
                        .parse()
                        .map(|value| expected_sequence = Some(value))
                        .is_ok(),
                    _ => false,
                };
                if !valid {
                    eprintln!("invalid context option: {}", pair[0]);
                    return 2;
                }
            }
            return match uniterm_client::control_request(
                &socket,
                ControlCommand::OverwatchContextPage {
                    offset,
                    limit,
                    expected_sequence,
                },
            ) {
                Ok(response) if response.error.is_none() => {
                    println!("{}", serde_json::to_string(&response.result).unwrap());
                    0
                }
                Ok(response) => {
                    eprintln!("uniterm overwatch: {:?}", response.error);
                    1
                }
                Err(error) => {
                    eprintln!("uniterm overwatch: {error}");
                    1
                }
            };
        }
        _ => {
            eprintln!("usage: ut overwatch [open|status|configure PROVIDER [PROJECT_ID] [--manage] [--model MODEL]|model MODEL|select PROVIDER MODEL [--effort EFFORT]|on|off|retry|chat|context] [--json] [-w WORKSPACE]");
            return 2;
        }
    };
    match uniterm_client::control_request(&socket, ControlCommand::Overwatch { operation }) {
        Ok(response) => match response.result {
            Some(ControlResult::Overwatch { state }) => {
                if json {
                    println!("{}", serde_json::to_string(&state).unwrap());
                } else {
                    println!(
                        "Overwatch {} ({:?}) | {} / {} | effort: {} | {}",
                        if state.enabled { "ON" } else { "OFF" },
                        state.phase,
                        state.provider,
                        state.model.as_deref().unwrap_or("Provider default"),
                        state.effort.as_deref().unwrap_or("Provider default"),
                        state.message
                    );
                }
                0
            }
            _ => {
                eprintln!(
                    "uniterm overwatch: {}",
                    response
                        .error
                        .map_or_else(|| "unexpected response".into(), |e| e.message)
                );
                1
            }
        },
        Err(error) => {
            eprintln!("uniterm overwatch: {error}");
            1
        }
    }
}

fn cmd_overwatch_prune(socket: &std::path::Path, args: &[String]) -> i32 {
    let mut expected_sequence = None;
    let mut expected_date = None;
    let mut projects = Vec::new();
    let mut confirmed = false;
    let mut preview = false;
    let mut json = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--preview" => preview = true,
            "--json" => json = true,
            "--confirm" => confirmed = true,
            "--date" if index + 1 < args.len() => {
                index += 1;
                expected_date = Some(args[index].clone());
            }
            "--apply" if index + 1 < args.len() => {
                index += 1;
                let Ok(value) = args[index].parse() else {
                    return 2;
                };
                expected_sequence = Some(value);
            }
            "--projects" if index + 1 < args.len() => {
                index += 1;
                for value in args[index].split(',').filter(|v| !v.is_empty()) {
                    let Ok(value) = value.parse() else {
                        return 2;
                    };
                    projects.push(uniterm_core::ProjectId(value));
                }
            }
            _ => {
                eprintln!("usage: ut overwatch prune [--preview | --apply SEQUENCE --date YYYY-MM-DD --projects ID,ID --confirm] [--json]");
                return 2;
            }
        }
        index += 1;
    }
    if preview && expected_sequence.is_some() {
        eprintln!("uniterm overwatch prune: choose preview or apply, not both");
        return 2;
    }
    match uniterm_client::control_request(
        socket,
        uniterm_proto::ControlCommand::OverwatchPrune {
            expected_sequence,
            expected_date,
            projects,
            confirmed,
        },
    ) {
        Ok(response) => match response.result {
            Some(uniterm_proto::ControlResult::OverwatchPrune { report }) => {
                if json {
                    println!("{}", serde_json::to_string(&report).unwrap());
                } else {
                    println!(
                        "{} - {} - event #{}",
                        report.workspace, report.date, report.sequence
                    );
                    println!("{}", report.basis);
                    for project in &report.candidates {
                        println!(
                            "{} {}: {} ({} Panes)",
                            if report.applied {
                                "Removed"
                            } else {
                                "Candidate"
                            },
                            project.id.0,
                            project.name,
                            project.panes
                        );
                    }
                    for project in &report.retained {
                        println!(
                            "Keep {}: {} ({})",
                            project.id.0, project.name, project.reason
                        );
                    }
                    if !report.applied && !report.candidates.is_empty() {
                        println!("Apply this exact preview: ut overwatch prune --apply {} --date {} --projects {} --confirm", report.sequence, report.date, report.candidates.iter().map(|p| p.id.0.to_string()).collect::<Vec<_>>().join(","));
                    }
                }
                0
            }
            _ => {
                eprintln!(
                    "uniterm overwatch prune: {}",
                    response
                        .error
                        .map_or_else(|| "unexpected response".into(), |e| e.message)
                );
                1
            }
        },
        Err(error) => {
            eprintln!("uniterm overwatch prune: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwatch_model_configuration_parses_options_without_losing_other_choices() {
        use uniterm_core::overwatch::Operation;
        assert!(
            matches!(overwatch_configuration(&["codex", "--model", "chosen-model", "7", "--manage"]).unwrap(),
            Operation::Configure { provider, model: Some(model), project: Some(uniterm_core::ProjectId(7)), manage: true }
            if provider == "codex" && model == "chosen-model")
        );
        assert!(
            matches!(overwatch_configuration(&["codex", "--model="]).unwrap(), Operation::Configure { model: Some(model), .. } if model.is_empty())
        );
        for args in [
            vec![],
            vec!["codex", "--model"],
            vec!["codex", "--model", "--manage"],
            vec!["codex", "--model=a", "--model=b"],
            vec!["codex", "--unknown"],
        ] {
            assert!(overwatch_configuration(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn project_cleanup_rejects_mixed_preview_and_apply_before_connecting() {
        let args = ["--preview", "--apply", "42", "--confirm"].map(str::to_owned);
        assert_eq!(
            cmd_overwatch_prune(std::path::Path::new("/unused.sock"), &args),
            2
        );
    }
}
