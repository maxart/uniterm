//! Antigravity CLI interactive launch and native catalog (agy models).
use super::{LaunchSpec, Manifest, Rule, RuleAnchor, RuleRegion};
use uniterm_core::agent_models::{ModelCatalog, ModelChoice};
use uniterm_core::AgentStatus;

pub(super) const RESUME: &[&str] = &["agy", "--conversation"];
pub(super) const MANIFEST: Manifest = Manifest {
    id: "agy",
    executables: &["agy"],
    rules: &[
        Rule {
            status: AgentStatus::Permission,
            patterns: &[
                "do you trust the contents of this project?",
                "run this command?",
                "allow access to this url?",
                "allow calling this tool?",
            ],
            anchor: RuleAnchor::LineStart,
            region: RuleRegion::Bottom,
            priority: 120,
        },
        Rule {
            status: AgentStatus::Working,
            patterns: &["thinking"],
            anchor: RuleAnchor::SpinnerLine,
            region: RuleRegion::Bottom,
            priority: 75,
        },
    ],
};
pub(super) const LAUNCH: LaunchSpec = LaunchSpec {
    prefix: &[],
    prompt_flag: Some("--prompt-interactive"),
    model_flag: Some("--model"),
    profile_flag: Some("--agent"),
};
pub(super) fn effort_args(effort: &str) -> Result<Vec<String>, String> {
    match effort {
        "low" | "medium" | "high" | "xhigh" | "max" => Ok(vec![format!("--effort={effort}")]),
        _ => Err("Antigravity effort must be low, medium, high, xhigh, or max".into()),
    }
}

pub(super) fn models(output: &str) -> Result<ModelCatalog, String> {
    // agy advertises exact IDs including effort-specific variants. Its TSV
    // doesn't describe which separate effort overrides each model supports.
    let models: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let mut columns = line.split('\t');
            let id = columns.next()?;
            let label = columns.next()?.trim();
            if id.eq_ignore_ascii_case("id")
                || id.chars().any(char::is_control)
                || label.chars().any(char::is_control)
            {
                return None;
            }
            if id.is_empty() || id.chars().any(char::is_whitespace) || label.is_empty() {
                return None;
            }
            Some(ModelChoice {
                id: id.into(),
                label: label.into(),
                ..Default::default()
            })
        })
        .collect();
    if models.is_empty() {
        return Err("Antigravity CLI returned no model IDs".into());
    }
    Ok(ModelCatalog {
        models,
        notice: "Available models from agy models".into(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agy_folder_trust_survives_the_cursor_below_the_modal() {
        // agy 1.5.25 startup modal, with the status row below the selector.
        let mut term = crate::terminal::Terminal::new(64, 32);
        term.feed(b"Accessing workspace:\r\n\r\n/tmp/project\r\n\r\nDo you trust the contents of this project?\r\n\r\nAntigravity CLI requires permission to read, edit, and\r\nexecute files here.\r\n");
        term.feed("\x1b[24;1H> Yes, I trust this folder\r\n  No, exit\r\n\r\n  ↑/↓ Navigate · enter Confirm\x1b[32;1Hauto · Gemini 4 Neon · high".as_bytes());
        let text = super::super::status_evidence(&term, Some("agy"));
        let catalog = super::super::Catalog::load_from_paths(None, None, None);
        assert_eq!(
            catalog.screen("agy", &text, "").unwrap().status,
            Some(AgentStatus::Permission)
        );
        assert_eq!(
            catalog
                .screen("agy", "> Run this command?", "")
                .unwrap()
                .status,
            Some(AgentStatus::Idle)
        );
    }
    #[test]
    fn agy_catalog_preserves_native_variant_ids_and_launches_interactively() {
        let catalog =
            models("Fetching available models...\nID\tNAME\nbad\tunsafe\x1b[31m\ngemini-4-neon-high\tGemini 4 Neon (High)\textra column\n")
                .unwrap();
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0].id, "gemini-4-neon-high");
        assert_eq!(catalog.models[0].label, "Gemini 4 Neon (High)");
        let saved = ["agy", "--effort=low", "--conversation", "abc"].map(String::from);
        let selected =
            super::super::model_catalog::selection_argv("agy", &saved, None, Some("high"), None)
                .unwrap();
        assert!(selected.contains(&"--effort=high".into()));
        assert!(!selected.contains(&"--effort=low".into()));
        assert!(super::super::model_catalog::selection_argv(
            "agy",
            &saved,
            None,
            Some("unknown"),
            None
        )
        .is_err());
        assert!(models("Fetching available models...").is_err());
        let argv =
            super::super::launch_argv("agy", "agy", "--hello", Some("gemini-4-neon-high"), None)
                .unwrap();
        assert_eq!(
            argv,
            [
                "agy",
                "--model=gemini-4-neon-high",
                "--prompt-interactive=--hello"
            ]
        );
        assert_eq!(
            super::super::resume_argv("agy", "abc").unwrap(),
            ["agy", "--conversation", "abc"]
        );
    }
}
