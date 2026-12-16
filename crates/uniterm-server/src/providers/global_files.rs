//! Provider-owned global locations. Keep the documentation links and scope
//! notes in docs/GLOBAL_FILES.md in sync with this allowlist.
use super::*;
use std::collections::BTreeMap;

type Files = Vec<(String, PathBuf)>;

pub(crate) fn global_files() -> Files {
    catalog(|name| std::env::var_os(name).map(PathBuf::from))
}

fn catalog(env: impl Fn(&str) -> Option<PathBuf>) -> Files {
    let absolute = |name: &str| env(name).filter(|p| p.is_absolute());
    let home = absolute("HOME");
    let user = |path: &str| home.as_ref().map(|h| h.join(path));
    let root = |name: &str, path: &str| absolute(name).or_else(|| user(path));
    let xdg = |path: &str| root("XDG_CONFIG_HOME", ".config").map(|dir| dir.join(path));
    let system = |name: &str| {
        PathBuf::from(if cfg!(target_os = "macos") {
            "/Library/Application Support"
        } else {
            "/etc"
        })
        .join(name)
    };
    let mut files = BTreeMap::<PathBuf, (Vec<&str>, &str)>::new();
    // Only explicitly named files may be created. Additional rules and custom
    // agents are discoverable only while present under a known directory.
    let mut add = |ids: &'static [&'static str],
                   dir: Option<PathBuf>,
                   names: &[(&str, &'static str)],
                   folders: &[(&str, &str, &'static str)]| {
        let Some(dir) = dir else { return };
        let mut register = |path: PathBuf, role: &'static str| {
            if path
                .to_str()
                .is_none_or(|p| p.chars().any(char::is_control))
            {
                return;
            }
            let owners = &mut files.entry(path).or_insert_with(|| (Vec::new(), role)).0;
            for id in ids {
                if !owners.contains(id) {
                    owners.push(id);
                }
            }
        };
        for &(file, role) in names {
            register(
                if file.is_empty() {
                    dir.clone()
                } else {
                    dir.join(file)
                },
                role,
            );
        }
        for &(folder, extension, role) in folders {
            let Ok(entries) = std::fs::read_dir(dir.join(folder)) else {
                continue;
            };
            let mut paths: Vec<_> = entries
                .take(512)
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|name| !name.starts_with('.') && name.ends_with(extension))
                        && e.file_type().is_ok_and(|t| t.is_file())
                })
                .map(|e| e.path())
                .collect();
            paths.sort_unstable();
            for path in paths.into_iter().take(32) {
                register(path, role);
            }
        }
    };
    const INSTRUCTIONS: (&str, &str) = ("AGENTS.md", "Instructions");
    const SETTINGS: (&str, &str) = ("settings.json", "Settings");
    const MCP: (&str, &str) = ("mcp.json", "MCP servers");
    const HOOKS: (&str, &str) = ("hooks.json", "Hooks");
    const KEYS: (&str, &str) = ("keybindings.json", "Key bindings");
    const AGENTS: (&str, &str, &str) = ("agents", ".md", "Custom agent");
    const COMMANDS: (&str, &str, &str) = ("commands", ".md", "Command");
    const RULES: (&str, &str, &str) = ("rules", ".md", "Rule");
    const HOOK_DIR: (&str, &str, &str) = ("hooks", ".json", "Hook");
    let claude = root("CLAUDE_CONFIG_DIR", ".claude");
    add(
        &["claude"],
        claude.clone(),
        &[("CLAUDE.md", "Instructions"), SETTINGS, KEYS],
        &[AGENTS, RULES, COMMANDS],
    );
    add(
        &["claude"],
        home.clone(),
        &[(".claude.json", "Preferences and MCP")],
        &[],
    );
    add(
        &["claude"],
        Some(system(if cfg!(target_os = "macos") {
            "ClaudeCode"
        } else {
            "claude-code"
        })),
        &[
            ("CLAUDE.md", "System instructions"),
            ("managed-settings.json", "Managed settings"),
            ("managed-mcp.json", "Managed MCP"),
        ],
        &[("managed-settings.d", ".json", "Managed settings")],
    );
    add(
        &["codex"],
        root("CODEX_HOME", ".codex"),
        &[
            INSTRUCTIONS,
            ("AGENTS.override.md", "Instruction override"),
            ("config.toml", "Settings and MCP"),
            HOOKS,
            ("rules/default.rules", "Command rules"),
        ],
        &[
            ("agents", ".toml", "Custom agent"),
            ("rules", ".rules", "Command rules"),
        ],
    );
    add(
        &["codex"],
        Some("/etc/codex".into()),
        &[
            ("config.toml", "System settings"),
            ("requirements.toml", "Requirements"),
            ("hooks.json", "System hooks"),
        ],
        &[],
    );
    add(
        &["opencode"],
        xdg("opencode"),
        &[
            INSTRUCTIONS,
            ("opencode.json", "Settings and MCP"),
            ("opencode.jsonc", "Settings with comments"),
            ("config.json", "Legacy settings"),
            ("cli.json", "CLI settings"),
            ("tui.json", "Terminal UI"),
            ("tui.jsonc", "Terminal UI"),
        ],
        &[AGENTS, COMMANDS],
    );
    if let Some(file) = absolute("OPENCODE_CONFIG") {
        add(&["opencode"], Some(file), &[("", "Custom settings")], &[]);
    }
    add(
        &["opencode"],
        Some(system("opencode")),
        &[
            ("opencode.json", "System settings"),
            ("opencode.jsonc", "System settings with comments"),
        ],
        &[AGENTS, COMMANDS],
    );
    add(
        &["opencode"],
        absolute("OPENCODE_CONFIG_DIR"),
        &[],
        &[AGENTS, COMMANDS],
    );
    add(
        &["opencode", "kilo"],
        user(".claude"),
        &[("CLAUDE.md", "Fallback instructions")],
        &[],
    );
    add(
        &["agy"],
        user(".gemini/antigravity-cli"),
        &[SETTINGS, KEYS],
        &[],
    );
    add(
        &["agy"],
        user(".gemini/config"),
        &[HOOKS, ("mcp_config.json", "MCP servers")],
        &[],
    );
    add(
        &["agy"],
        user(".gemini"),
        &[INSTRUCTIONS, ("GEMINI.md", "Instructions")],
        &[],
    );
    add(
        &["devin"],
        xdg("devin"),
        &[INSTRUCTIONS, ("config.json", "Settings and hooks")],
        &[AGENTS, COMMANDS],
    );
    let gemini = absolute("GEMINI_CLI_HOME")
        .or_else(|| home.clone())
        .map(|p| p.join(".gemini"));
    add(
        &["gemini"],
        gemini,
        &[("GEMINI.md", "Instructions"), SETTINGS],
        &[
            AGENTS,
            ("commands", ".toml", "Command"),
            ("policies", ".toml", "Policy"),
        ],
    );
    let managed = system(if cfg!(target_os = "macos") {
        "GeminiCli"
    } else {
        "gemini-cli"
    });
    for (key, name, role) in [
        (
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
            "system-defaults.json",
            "System defaults",
        ),
        (
            "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
            "settings.json",
            "System settings",
        ),
    ] {
        add(
            &["gemini"],
            Some(absolute(key).unwrap_or_else(|| managed.join(name))),
            &[("", role)],
            &[],
        );
    }
    add(
        &["grok"],
        root("GROK_HOME", ".grok"),
        &[
            INSTRUCTIONS,
            ("config.toml", "Settings and MCP"),
            ("lsp.json", "Language servers"),
            ("sandbox.toml", "Sandbox profiles"),
        ],
        &[HOOK_DIR, ("agents", ".toml", "Custom agent"), RULES],
    );
    add(
        &["kiro"],
        user(".kiro"),
        &[
            ("settings/cli.json", "CLI settings"),
            ("settings/mcp.json", "MCP servers"),
            ("settings/permissions.yaml", "Permissions"),
            ("settings/sandbox.json", "Sandbox"),
            ("agents/kiro_default.json", "Default agent"),
        ],
        &[
            ("steering", ".md", "Steering"),
            ("agents", ".json", "Custom agent"),
            HOOK_DIR,
            ("hooks", ".kiro.hook", "Hook"),
        ],
    );
    add(
        &["cursor"],
        root("CURSOR_CONFIG_DIR", ".cursor"),
        &[("cli-config.json", "CLI settings"), MCP, HOOKS],
        &[("rules", ".mdc", "Rule"), AGENTS, COMMANDS],
    );
    let pi = root("PI_CODING_AGENT_DIR", ".pi/agent");
    // Offer the conventional spelling for new files. Recognize Pi's
    // alternate extension without duplicating files on case-insensitive disks.
    let mut instructions = "AGENTS.md";
    let mut fallback = "CLAUDE.md";
    if let Some(dir) = &pi {
        if !dir.join(instructions).exists() && dir.join("AGENTS.MD").is_file() {
            instructions = "AGENTS.MD";
        }
        if !dir.join(fallback).exists() && dir.join("CLAUDE.MD").is_file() {
            fallback = "CLAUDE.MD";
        }
    }
    add(
        &["pi"],
        pi,
        &[
            (instructions, "Instructions"),
            ("AGENTS.override.md", "Instruction override"),
            (fallback, "Fallback instructions"),
            SETTINGS,
            KEYS,
            MCP,
            ("models.json", "Models"),
            ("SYSTEM.md", "System prompt"),
            ("APPEND_SYSTEM.md", "Extra instructions"),
        ],
        &[RULES, ("prompts", ".md", "Prompt")],
    );
    add(
        &["omp"],
        user(".omp/agent"),
        &[
            INSTRUCTIONS,
            ("RULES.md", "Sticky rules"),
            ("config.yml", "Settings"),
            ("config.yaml", "Alternate settings"),
            ("settings.json", "Legacy settings"),
            KEYS,
            MCP,
            (".mcp.json", "Alternate MCP"),
        ],
        &[AGENTS, RULES],
    );
    add(
        &["copilot"],
        root("COPILOT_HOME", ".copilot"),
        &[
            ("copilot-instructions.md", "Instructions"),
            SETTINGS,
            ("mcp-config.json", "MCP servers"),
            ("lsp-config.json", "Language servers"),
            ("providers.json", "Providers"),
            ("permissions-config.json", "Permissions"),
        ],
        &[
            AGENTS,
            HOOK_DIR,
            ("instructions", ".instructions.md", "Instructions"),
        ],
    );
    add(
        &["kimi"],
        root("KIMI_CODE_HOME", ".kimi-code"),
        &[("config.toml", "Settings"), MCP],
        &[],
    );
    add(
        &["kimi"],
        root("KIMI_SHARE_DIR", ".kimi"),
        &[
            ("config.toml", "Legacy settings"),
            ("mcp.json", "Legacy MCP"),
        ],
        &[],
    );
    add(&["kimi"], user(".agents"), &[INSTRUCTIONS], &[]);
    add(
        &["droid"],
        user(".factory"),
        &[
            INSTRUCTIONS,
            SETTINGS,
            ("settings.local.json", "Local overrides"),
            MCP,
            HOOKS,
        ],
        &[("droids", ".md", "Custom droid"), COMMANDS],
    );
    add(
        &["amp"],
        xdg("amp"),
        &[
            INSTRUCTIONS,
            SETTINGS,
            ("settings.jsonc", "Settings with comments"),
        ],
        &[],
    );
    add(
        &["amp"],
        xdg(""),
        &[("AGENTS.md", "Fallback instructions")],
        &[],
    );
    add(
        &["hermes"],
        root("HERMES_HOME", ".hermes"),
        &[
            ("config.yaml", "Settings and MCP"),
            ("SOUL.md", "Personality"),
        ],
        &[],
    );
    add(
        &["kilo"],
        xdg("kilo"),
        &[
            INSTRUCTIONS,
            ("kilo.json", "Settings and MCP"),
            ("kilo.jsonc", "Settings with comments"),
            ("tui.json", "Terminal UI"),
            ("opencode.json", "Compatibility settings"),
        ],
        &[AGENTS, COMMANDS],
    );
    add(
        &["qoder", "qodercli"],
        user(".qoder"),
        &[INSTRUCTIONS, SETTINGS],
        &[AGENTS, COMMANDS, RULES],
    );
    let mut result: Files = files
        .into_iter()
        .map(|(path, (ids, role))| (format!("{} · {role}", ids.join(" + ")), path))
        .collect();
    result.sort_unstable();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn global_catalog_covers_manifest_owners_and_merges_shared_paths() {
        let root = std::env::temp_dir().join(format!("ut-files-{}", std::process::id()));
        std::fs::create_dir_all(root.join("custom/agents")).unwrap();
        std::fs::write(root.join("custom/agents/reviewer.toml"), "").unwrap();
        std::fs::create_dir_all(root.join("pi")).unwrap();
        std::fs::write(root.join("pi/AGENTS.MD"), "").unwrap();
        std::fs::write(root.join("custom/agents/check.md"), "").unwrap();
        let files = catalog(|key| match key {
            "HOME" => Some(root.clone()),
            "CODEX_HOME" => Some(root.join("custom")),
            "OPENCODE_CONFIG_DIR" => Some(root.join("custom")),
            "PI_CODING_AGENT_DIR" => Some(root.join("pi")),
            "GEMINI_CLI_SYSTEM_SETTINGS_PATH" => Some(root.join("managed.json")),
            "XDG_CONFIG_HOME" => Some(root.join("cfg")),
            _ => None,
        });
        assert!(files
            .iter()
            .any(|(label, p)| label.starts_with("opencode")
                && p == &root.join("custom/agents/check.md")));
        let owners: std::collections::BTreeSet<_> = files
            .iter()
            .flat_map(|(label, _)| label.split_once(" · ").unwrap().0.split(" + "))
            .collect();
        assert_eq!(owners, BUILT_INS.iter().map(|m| m.id).collect());
        assert!(files
            .iter()
            .any(|(_, p)| p == &root.join("custom/agents/reviewer.toml")));
        assert!(files
            .iter()
            .any(|(label, p)| label.starts_with("gemini") && p == &root.join("managed.json")));
        assert!(files.iter().any(|(label, p)| label.starts_with("pi")
            && p.is_file()
            && p.ends_with(if root.join("pi/AGENTS.md").exists() {
                "AGENTS.md"
            } else {
                "AGENTS.MD"
            })));
        assert!(files
            .iter()
            .any(|(_, p)| p == &root.join("cfg/devin/config.json")));
        assert!(files
            .iter()
            .any(|(l, p)| p == &root.join(".gemini/GEMINI.md") && l.contains("agy + gemini")));
        assert!(!files
            .iter()
            .any(|(_, p)| p.ends_with("auth.json") || p.ends_with(".env")));
        std::fs::remove_dir_all(root).unwrap();
    }
}
