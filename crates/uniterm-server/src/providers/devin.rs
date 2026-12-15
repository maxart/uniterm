//! Devin CLI interactive launch, detection manifest, approvals, and model catalog.
use super::{approval, LaunchSpec, Manifest, Rule, RuleAnchor, RuleRegion};
use serde_json::Value;
use uniterm_core::agent_detail::bounded_text;
use uniterm_core::agent_models::{EffortSupport, ModelCatalog, ModelChoice};
use uniterm_core::AgentStatus;

/// Devin CLI resumes a local session by ID with `devin --resume <id>`.
pub(super) const RESUME: &[&str] = &["devin", "--resume"];

const PERMISSION_FOOTER: &str = "↑↓ select · ↵ confirm · esc cancel";
const TRUST_HEADING: &str = "do you trust the authors of this directory?";

// Priorities: workspace trust (125) and visible permission prompts (120)
// outrank animated titles (105) and grid activity (75..70). Activity is
// anchored to a spinner or the TUI's own prompt glyph so user-typed prompt
// text cannot impersonate active work.
pub(super) const MANIFEST: Manifest = Manifest {
    id: "devin",
    executables: &["devin", "devin-cli"],
    rules: &[
        Rule {
            status: AgentStatus::Permission,
            patterns: &[TRUST_HEADING],
            anchor: RuleAnchor::LineStart,
            region: RuleRegion::Bottom,
            priority: 125,
        },
        Rule {
            status: AgentStatus::Permission,
            patterns: &[PERMISSION_FOOTER],
            anchor: RuleAnchor::LineStart,
            region: RuleRegion::Bottom,
            priority: 120,
        },
        Rule {
            status: AgentStatus::Working,
            patterns: &[""],
            anchor: RuleAnchor::AnimatedTitle,
            region: RuleRegion::Title,
            priority: 105,
        },
        Rule {
            status: AgentStatus::Working,
            patterns: &["running tools", "reading shell ", "thinking", "working"],
            anchor: RuleAnchor::SpinnerLine,
            region: RuleRegion::Bottom,
            priority: 75,
        },
        Rule {
            status: AgentStatus::Working,
            patterns: &["❭ guide devin while it works"],
            anchor: RuleAnchor::LineStart,
            region: RuleRegion::Bottom,
            priority: 70,
        },
        Rule {
            status: AgentStatus::Idle,
            patterns: &["❭ ask devin to build"],
            anchor: RuleAnchor::LineStart,
            region: RuleRegion::Bottom,
            priority: 20,
        },
    ],
};

/// Interactive CLI arguments, kept beside this provider's detection rules.
pub(super) const LAUNCH: LaunchSpec = LaunchSpec {
    prefix: &[],
    prompt_flag: None,
    model_flag: Some("--model"),
    profile_flag: None,
};

pub(super) fn global_files() -> Vec<(String, std::path::PathBuf)> {
    let root = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
        })
        .map(|base| base.join("devin"));
    root.map(|root| {
        vec![
            ("Devin user instructions".into(), root.join("AGENTS.md")),
            ("Devin user settings".into(), root.join("config.json")),
        ]
    })
    .unwrap_or_default()
}

/// Recognize Devin CLI's workspace trust prompt or one-time tool permission menu.
/// Persistent allowances ("Yes, allow ..." / "Yes, always allow ...") are never
/// selected automatically.
pub(super) fn approval(screen: &str) -> Option<super::Approval> {
    trust_approval(screen).or_else(|| permission_approval(screen))
}

fn parse_numbered_choice(line: &str) -> Option<(bool, &str, &str)> {
    let text = approval::content(line);
    let (selected, rest) = if let Some(rest) = text.strip_prefix('❭') {
        (true, rest.trim_start())
    } else if let Some(rest) = text.strip_prefix('·') {
        (false, rest.trim_start())
    } else {
        return None;
    };
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let number = &rest[..digits_len];
    let after_num = &rest[digits_len..];
    let label = after_num
        .strip_prefix(". ")
        .or_else(|| after_num.strip_prefix(' '))?
        .trim();
    (!label.is_empty()).then_some((selected, number, label))
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn trust_approval(screen: &str) -> Option<super::Approval> {
    let lines: Vec<&str> = screen
        .lines()
        .filter(|line| !approval::content(line).is_empty())
        .collect();
    let heading = lines
        .iter()
        .rposition(|line| approval::content(line).eq_ignore_ascii_case(TRUST_HEADING))?;
    let tail = &lines[heading + 1..];
    let mut saw_warning = false;
    let mut allow_row = None;
    let mut deny_row = None;
    for (offset, line) in tail.iter().enumerate() {
        let lower = approval::content(line).to_ascii_lowercase();
        if allow_row.is_none() {
            if lower.contains("with untrusted content.") {
                saw_warning = true;
                continue;
            }
            if let Some((true, "1", label)) = parse_numbered_choice(line) {
                let dir = label
                    .strip_prefix("Yes, trust ")
                    .or_else(|| label.strip_prefix("yes, trust "))
                    .map(str::trim)?;
                if !dir.starts_with('/')
                    || dir.contains(['…', '\t'])
                    || dir.contains("...")
                    || dir.split('/').any(|part| part == "." || part == "..")
                {
                    return None;
                }
                allow_row = Some((offset, dir.to_string()));
                continue;
            }
            if !saw_warning && lower.contains("devin should not be run") {
                continue;
            }
            return None;
        } else if deny_row.is_none() {
            let (false, "2", label) = parse_numbered_choice(line)? else {
                return None;
            };
            if !label.eq_ignore_ascii_case("no, exit") {
                return None;
            }
            deny_row = Some(offset);
        } else if !lower.eq_ignore_ascii_case(PERMISSION_FOOTER) {
            return None;
        }
    }
    let (_, directory) = allow_row?;
    if !saw_warning || deny_row.is_none() {
        return None;
    }
    let mut choice = approval::fingerprint(&lines[heading..], b"\r");
    choice.kind = approval::ApprovalKind::WorkspaceTrust;
    choice.directory = Some(directory);
    choice.settle = std::time::Duration::from_millis(150);
    Some(choice)
}

fn permission_approval(screen: &str) -> Option<super::Approval> {
    let lines: Vec<&str> = screen
        .lines()
        .filter(|line| !approval::content(line).is_empty())
        .collect();
    let (footer, body) = lines.split_last()?;
    if !approval::content(footer).eq_ignore_ascii_case(PERMISSION_FOOTER) {
        return None;
    }
    let mut choice_start = body.len();
    while choice_start > 0 && parse_numbered_choice(body[choice_start - 1]).is_some() {
        choice_start -= 1;
    }
    let choices = &body[choice_start..];
    if choices.len() < 2 || choice_start == 0 {
        return None;
    }
    let mut selected_once = false;
    for (index, line) in choices.iter().enumerate() {
        let (selected, _, label) = parse_numbered_choice(line)?;
        let normalized = collapse_whitespace(label).to_ascii_lowercase();
        let is_last = index + 1 == choices.len();
        if selected {
            if selected_once || normalized != "yes (approve once)" {
                return None;
            }
            selected_once = true;
        } else if is_last {
            if normalized != "no" {
                return None;
            }
        } else if !normalized.starts_with("yes,") && normalized != "yes (approve once)" {
            return None;
        }
    }
    if !selected_once {
        return None;
    }
    let context_start = choice_start.saturating_sub(4);
    let mut choice = approval::fingerprint(&lines[context_start..], b"\r");
    choice.watch_for_dismissal = true;
    Some(choice)
}

/// Confirm the permission sheet closed and Devin returned to its composer.
pub(super) fn command_dismissed(term: &crate::terminal::Terminal) -> bool {
    let screen = term.evidence_text(8);
    if screen.to_ascii_lowercase().contains(PERMISSION_FOOTER) {
        return false;
    }
    screen.lines().rev().any(|line| {
        let trimmed = approval::content(line);
        trimmed.starts_with('❭') && parse_numbered_choice(line).is_none()
    })
}

fn valid_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.chars().any(char::is_whitespace)
        && !value.chars().any(char::is_control)
        && value.as_bytes()[0].is_ascii_alphanumeric()
}

/// Parse `devin models list --format json` (or plain-text fallback from `devin models list`).
pub(super) fn models(output: &str) -> Result<ModelCatalog, String> {
    if let Ok(value) = serde_json::from_str::<Value>(output.trim()) {
        return parse_json_models(&value);
    }
    parse_text_models(output)
}

fn parse_json_models(value: &Value) -> Result<ModelCatalog, String> {
    let items = value
        .as_array()
        .or_else(|| value.get("models").and_then(Value::as_array))
        .ok_or("Devin CLI returned an unrecognized JSON model catalog")?;
    let mut models: Vec<ModelChoice> = Vec::new();
    for item in items.iter().take(256) {
        let id = ["id", "model_uid", "model_id", "slug"]
            .into_iter()
            .find_map(|key| item.get(key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|id| valid_model_id(id));
        let Some(id) = id else {
            continue;
        };
        if models.iter().any(|existing| existing.id == id) {
            continue;
        }
        let label = ["name", "display_name", "label"]
            .into_iter()
            .find_map(|key| item.get(key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let mut aliases = Vec::new();
        if let Some(list) = item.get("aliases").and_then(Value::as_array) {
            for alias in list.iter().filter_map(Value::as_str).take(8) {
                let alias = alias.trim();
                if valid_model_id(alias) && alias != id && !aliases.iter().any(|a| a == alias) {
                    aliases.push(alias.to_string());
                }
            }
        }
        if let Some(alias) = item
            .get("alias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|alias| valid_model_id(alias) && *alias != id)
        {
            if !aliases.iter().any(|a| a == alias) {
                aliases.push(alias.to_string());
            }
        }
        models.push(ModelChoice {
            id: id.to_string(),
            label: bounded_text(label, 128),
            description: bounded_text(description, 256),
            aliases,
            effort_support: EffortSupport::Unsupported,
            ..Default::default()
        });
    }
    if models.is_empty() {
        return Err("Devin CLI returned no model IDs".into());
    }
    Ok(ModelCatalog {
        models,
        notice: "Available models from devin models list".into(),
        ..Default::default()
    })
}

fn parse_text_models(output: &str) -> Result<ModelCatalog, String> {
    let mut in_models = false;
    let mut models: Vec<ModelChoice> = Vec::new();
    for line in output.lines().take(512) {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("available models") {
            in_models = true;
            continue;
        }
        if trimmed.is_empty()
            || trimmed.starts_with('─')
            || trimmed.starts_with('=')
            || lower.starts_with("use ")
            || lower.starts_with("run ")
            || lower.starts_with("default model:")
        {
            continue;
        }
        let is_tsv = trimmed.contains('\t');
        if !in_models && !is_tsv {
            continue;
        }
        let cleaned = trimmed.trim_start_matches(['*', '-', '•', '>', '❭']).trim();
        let (id, rest) = if let Some((id, rest)) = cleaned.split_once('\t') {
            (id.trim(), rest.trim())
        } else if let Some((id, rest)) = cleaned.split_once(char::is_whitespace) {
            (
                id.trim().trim_end_matches(':'),
                rest.trim()
                    .trim_start_matches(['-', '\u{2013}', '\u{2014}', ':', '|'])
                    .trim(),
            )
        } else {
            (cleaned.trim_end_matches(':'), "")
        };
        if !valid_model_id(id)
            || matches!(
                id.to_ascii_lowercase().as_str(),
                "id" | "model" | "name" | "models" | "alias" | "error"
            )
            || models.iter().any(|existing| existing.id == id)
        {
            continue;
        }
        let label = if rest.is_empty() { id } else { rest };
        models.push(ModelChoice {
            id: id.to_string(),
            label: bounded_text(label, 128),
            effort_support: EffortSupport::Unsupported,
            ..Default::default()
        });
    }
    if models.is_empty() {
        return Err("Devin CLI returned no recognizable model IDs".into());
    }
    Ok(ModelCatalog {
        models,
        notice: "Available models from devin models list".into(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devin_screen_rules_detect_idle_working_trust_and_permission_states() {
        let catalog = super::super::Catalog::load_from_paths(None, None, None);

        let welcome_idle = "\
─────────────────────────────────────────────────────\n\
❭ Ask Devin to build features, fix bugs, or work on\n\
  your code\n\
─────────────────────────────────────────────────────\n\
SWE-1.6               Context: 16k / 200k tokens (7%)";
        assert_eq!(
            catalog.screen("devin", welcome_idle, "").unwrap().status,
            Some(AgentStatus::Idle)
        );

        let live_idle = "\
Done.\n\
────────────────────────────────────────────────── (bypass permissions on) ─\n\
❭\n\
────────────────────────────────────────────────────────────────────────────\n\
Claude Opus 4.6 Thinking                                    Context: 38k / 200k tokens (18%)";
        assert_eq!(
            catalog.screen("devin", live_idle, "").unwrap().status,
            Some(AgentStatus::Idle)
        );

        let typed_prompt_is_idle = "❭ explain running tools and how to trust authors\n";
        assert_eq!(
            catalog
                .screen("devin", typed_prompt_is_idle, "")
                .unwrap()
                .status,
            Some(AgentStatus::Idle)
        );

        for typed in [
            "❭ What does Yes (Approve once) mean?",
            "Output: Yes  (Approve once)",
        ] {
            assert_eq!(
                catalog.screen("devin", typed, "").unwrap().status,
                Some(AgentStatus::Idle)
            );
        }

        let working = "\
◔ Reading shell 91b655\n\
  │ Timeout: 35s\n\
\n\
⠀⡆ Running tools · 27s (esc to interrupt)\n\
─────────────────────────────────────────────────────\n\
❭ Guide Devin while it works";
        assert_eq!(
            catalog.screen("devin", working, "").unwrap().status,
            Some(AgentStatus::Working)
        );

        let braille_only_working = "⠀⡆ Running tools · 3s (esc to interrupt)";
        assert_eq!(
            catalog
                .screen("devin", braille_only_working, "")
                .unwrap()
                .status,
            Some(AgentStatus::Working)
        );

        let quarter_circle_working = "◔ Reading shell 91b655";
        assert_eq!(
            catalog
                .screen("devin", quarter_circle_working, "")
                .unwrap()
                .status,
            Some(AgentStatus::Working)
        );

        let trust_prompt = "\
Do you trust the authors of this directory?\n\
For security, devin should not be run in directories\n\
with untrusted content.\n\
❭ 1 Yes, trust /private/tmp/devin-hook-probe\n\
· 2 No, exit";
        assert_eq!(
            catalog
                .screen("devin", trust_prompt, "⠋ Working")
                .unwrap()
                .status,
            Some(AgentStatus::Permission)
        );

        let permission_prompt = "\
⏺ Running command\n\
  └ $ sleep 30\n\
\n\
❭ 1 Yes  (Approve once)\n\
· 2 Yes, allow `sleep` commands\n\
· 3 Yes, always allow `sleep` commands\n\
· 4 No\n\
↑↓ select · ↵ confirm · esc cancel";
        assert_eq!(
            catalog
                .screen("devin", permission_prompt, "⠋ Working")
                .unwrap()
                .status,
            Some(AgentStatus::Permission)
        );
    }

    #[test]
    fn devin_approvals_accept_only_trust_and_approve_once_dialogs() {
        let trust = "\
Do you trust the authors of this directory?\n\
For security, devin should not be run in directories\n\
with untrusted content.\n\
❭ 1 Yes, trust /private/tmp/devin-hook-probe\n\
· 2 No, exit";
        let choice = approval(trust).expect("trust dialog recognized");
        assert_eq!(choice.kind, approval::ApprovalKind::WorkspaceTrust);
        assert_eq!(
            choice.directory.as_deref(),
            Some("/private/tmp/devin-hook-probe")
        );
        assert_eq!(choice.keys, b"\r");

        let perm = "\
⏺ Running command\n\
  └ $ sleep 30\n\
\n\
❭ 1 Yes  (Approve once)\n\
· 2 Yes, allow `sleep` commands\n\
· 3 Yes, always allow `sleep` commands\n\
· 4 No\n\
↑↓ select · ↵ confirm · esc cancel";
        let choice = approval(perm).expect("permission dialog recognized");
        assert_eq!(choice.kind, approval::ApprovalKind::Permission);
        assert!(choice.watch_for_dismissal);
        assert_eq!(choice.keys, b"\r");

        // Never auto-approve a persistent rule option.
        let persistent_selected = "\
⏺ Running command\n\
  └ $ sleep 30\n\
\n\
· 1 Yes  (Approve once)\n\
❭ 2 Yes, allow `sleep` commands\n\
· 3 Yes, always allow `sleep` commands\n\
· 4 No\n\
↑↓ select · ↵ confirm · esc cancel";
        assert!(approval(persistent_selected).is_none());

        let mut term = crate::terminal::Terminal::new(80, 24);
        term.feed(perm.replace('\n', "\r\n").as_bytes());
        assert!(!command_dismissed(&term));
        term.feed("\x1b[2J\x1b[HDone.\r\n❭\r\nSWE-1.6  Context: 16k / 200k tokens (7%)".as_bytes());
        assert!(command_dismissed(&term));
    }

    #[test]
    fn devin_catalog_parses_json_and_text_and_builds_launch_and_resume_argv() {
        let json_catalog = models(
            r#"[
                {"id":"swe-1-6-fast","name":"SWE-1.6 Fast","description":"Fast coding model","aliases":["swe"]},
                {"model_uid":"claude-opus-4-6","display_name":"Claude Opus 4.6","alias":"opus"},
                {"id":"bad\u001bid","name":"Unsafe"}
            ]"#,
        )
        .unwrap();
        assert_eq!(json_catalog.models.len(), 2);
        assert_eq!(json_catalog.models[0].id, "swe-1-6-fast");
        assert_eq!(json_catalog.models[0].label, "SWE-1.6 Fast");
        assert_eq!(json_catalog.models[0].aliases, vec!["swe"]);
        assert_eq!(
            json_catalog.models[0].effort_support,
            EffortSupport::Unsupported
        );
        assert_eq!(json_catalog.models[1].id, "claude-opus-4-6");
        assert_eq!(json_catalog.models[1].aliases, vec!["opus"]);

        let wrapped = models(r#"{"models":[{"id":"opus","name":"Opus"}]}"#).unwrap();
        assert_eq!(wrapped.models.len(), 1);
        assert_eq!(wrapped.models[0].id, "opus");

        let text =
            models("Available models:\n  swe-1-6-fast - SWE-1.6 Fast\n  opus - Opus\n").unwrap();
        assert_eq!(text.models.len(), 2);
        assert_eq!(text.models[0].id, "swe-1-6-fast");
        assert_eq!(text.models[0].label, "SWE-1.6 Fast");
        assert!(models("You are not logged in.").is_err());

        let argv =
            super::super::launch_argv("devin", "devin", "--fix-bug", Some("opus"), None).unwrap();
        assert_eq!(argv, ["devin", "--model=opus", "--", "--fix-bug"]);
        assert_eq!(
            super::super::resume_argv("devin", "devin-session-123").unwrap(),
            ["devin", "--resume", "devin-session-123"]
        );
    }
}
