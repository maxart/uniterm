//! Server-side workflow support: agent discovery (which providers are
//! installed) and shell-safe launch lines. The decision engine itself is pure
//! and lives in `uniterm_core::orchestrate`; the server only owns the I/O
//! (panes, prompt injection, the submit socket path). See `docs/07`.

use uniterm_core::agent::{provider, PROVIDERS};

/// One provider choice after registry and PATH resolution. The command is
/// retained with the durable orchestration so recovery never silently changes
/// which CLI owns an existing role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRoleProvider {
    pub id: String,
    pub command: String,
}

/// Snapshot `$PATH` once for server-owned executable resolution. Remote
/// bridges may replace this snapshot explicitly when SSH supplied a narrower
/// process environment than the user's interactive login shell.
pub fn search_path_from_env() -> Vec<String> {
    std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .map(|entry| entry.to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve one executable against an explicit search path. Returning the
/// concrete path makes launches independent of a stale shell environment in
/// an already-running remote Workspace.
pub fn executable_on_search_path(cmd: &str, search_path: &[String]) -> Option<String> {
    if cmd.contains('/') {
        let path = std::path::Path::new(cmd);
        return (path.is_file() && is_executable(path)).then(|| cmd.to_string());
    }
    search_path.iter().find_map(|directory| {
        let path = std::path::Path::new(directory).join(cmd);
        (path.is_file() && is_executable(&path)).then(|| path.to_string_lossy().into_owned())
    })
}

/// Whether `cmd` resolves to an executable: a path-bearing command is checked
/// directly (custom agents by absolute path), a bare name is probed on
/// `$PATH`. A one-shot probe at use time - never a background poll (invariant:
/// no idle work).
pub fn on_path(cmd: &str) -> bool {
    executable_on_search_path(cmd, &search_path_from_env()).is_some()
}

#[cfg(unix)]
fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// The provider ids whose CLI is installed on this machine, registry order.
pub fn installed_agents() -> Vec<String> {
    installed_agents_on_search_path(&search_path_from_env())
}

/// The installed provider ids resolved against one server-owned path snapshot.
pub fn installed_agents_on_search_path(search_path: &[String]) -> Vec<String> {
    PROVIDERS
        .iter()
        .filter(|provider| resolve_agent_on_search_path(Some(provider.id), search_path).is_some())
        .map(|p| p.id.to_string())
        .collect()
}

/// Resolve the agent to launch as `(id, command)`: an explicit id maps
/// through the registry (and must be installed); an unknown id is taken as a
/// literal command if it is on `$PATH` (custom agents, tests); `None` picks
/// the first installed provider. The id is what launch-time binding and the
/// lifecycle envelopes carry, so the fleet colour and entry match.
pub fn resolve_agent(requested: Option<&str>) -> Option<(String, String)> {
    resolve_agent_on_search_path(requested, &search_path_from_env())
}

/// Resolve an agent against a server-owned search path and retain the
/// executable's concrete path so launch does not depend on a pane shell's
/// inherited environment.
pub fn resolve_agent_on_search_path(
    requested: Option<&str>,
    search_path: &[String],
) -> Option<(String, String)> {
    let resolve = |id: &str| {
        let manifest = crate::providers::launch_manifest(id)?;
        let provider = provider(manifest.id)?;
        manifest.executables.iter().find_map(|executable| {
            executable_on_search_path(executable, search_path).and_then(|command| {
                let identity = crate::providers::launch_identity(&command);
                if identity.as_deref().is_some_and(|id| id != provider.id) {
                    return None;
                }
                Some((provider.id.to_string(), command))
            })
        })
    };
    // A requested executable alias means the command actually on PATH.
    // In particular `agent` belongs to more than one vendor.
    if let Some(alias) = requested.filter(|id| provider(id).is_none()) {
        if let Some(command) = executable_on_search_path(alias, search_path) {
            let id = crate::providers::launch_identity(&command).unwrap_or_else(|| alias.into());
            return Some((id, command));
        }
    }
    match requested {
        Some(id)
            if crate::providers::launch_manifest(id).is_some_and(|m| provider(m.id).is_some()) =>
        {
            resolve(id)
        }
        Some(id) => {
            executable_on_search_path(id, search_path).map(|command| (id.to_string(), command))
        }
        None => PROVIDERS.iter().find_map(|provider| resolve(provider.id)),
    }
}

/// Resolve one provider per ordered role. Explicit role choices override the
/// global provider, which overrides the first installed registry provider.
/// Pure role-name validation happens in core; installed CLI and capability
/// checks remain here on the I/O-owning server side.
pub fn resolve_role_providers(
    roles: &[uniterm_core::orchestrate::Role],
    global: Option<&str>,
    selections: &[uniterm_core::orchestrate::RoleProviderSelection],
) -> Result<Vec<ResolvedRoleProvider>, String> {
    resolve_role_providers_on_search_path(roles, global, selections, &search_path_from_env())
}

/// Resolve orchestration roles against one explicit executable search path.
pub fn resolve_role_providers_on_search_path(
    roles: &[uniterm_core::orchestrate::Role],
    global: Option<&str>,
    selections: &[uniterm_core::orchestrate::RoleProviderSelection],
    search_path: &[String],
) -> Result<Vec<ResolvedRoleProvider>, String> {
    resolve_role_providers_with(roles, global, selections, |requested| {
        resolve_agent_on_search_path(requested, search_path)
    })
}

/// Reuse pure role and capability validation with a request-scoped authority
/// snapshot so the core never probes the filesystem while spawning its Panes.
pub(crate) fn resolve_role_providers_with(
    roles: &[uniterm_core::orchestrate::Role],
    global: Option<&str>,
    selections: &[uniterm_core::orchestrate::RoleProviderSelection],
    resolve: impl Fn(Option<&str>) -> Option<(String, String)>,
) -> Result<Vec<ResolvedRoleProvider>, String> {
    if global.is_some_and(|provider| provider.is_empty() || provider.len() > 256) {
        return Err("global provider must contain between 1 and 256 bytes".into());
    }
    let aligned = uniterm_core::orchestrate::align_role_provider_selections(roles, selections)
        .map_err(|error| error.to_string())?;
    roles
        .iter()
        .zip(aligned)
        .map(|(role, selected)| {
            let requested = selected.as_deref().or(global);
            let Some((id, command)) = resolve(requested) else {
                return Err(match requested {
                    Some(provider) => format!(
                        "provider '{provider}' for role '{}' is not installed",
                        role.name
                    ),
                    None => format!("no installed provider can fill role '{}'", role.name),
                });
            };
            for capability in &role.provider_requirement.capabilities {
                if capability != "interactive_cli" {
                    return Err(format!(
                        "provider '{id}' does not satisfy capability '{capability}' required by role '{}'",
                        role.name
                    ));
                }
            }
            Ok(ResolvedRoleProvider { id, command })
        })
        .collect()
}

/// A shell command printing the OSC 777 lifecycle envelope to stdout - which
/// at launch time IS the pane's PTY, so no `/dev/tty` indirection is needed.
/// Pass the lifecycle JSON as shell data so executable aliases round-trip through the parser.
pub fn osc777_announce(agent: &str, event: &str) -> String {
    // Explicit executable aliases are user data. Keep the JSON outside the
    // printf format and pass it as one quoted shell argument.
    let payload = serde_json::json!({ "agent": agent, "event": event }).to_string();
    format!(
        "printf '\\033]777;notify;{};%s\\007' {}",
        crate::connectors::MARKER,
        shell_quote(&payload)
    )
}

/// Wrap an agent invocation so the pane's own stream announces its lifecycle
/// even when no connector is installed: `session_start` before it boots and
/// `session_end` when it exits (the trailing printf runs whether the agent
/// exited cleanly or died on a signal), so the binding never goes stale.
pub fn announce_wrapped(agent_id: &str, invocation: &str) -> String {
    format!(
        "{}; {invocation}; {}",
        osc777_announce(agent_id, "session_start"),
        osc777_announce(agent_id, "session_end"),
    )
}

/// One-shot reader for orchestration Panes. The parent disables canonical
/// input before delivery; restore it before the provider inherits the PTY.
pub(crate) const LAUNCH_READER: &str = r#"printf 'waiting for turn...\n'; IFS= read -r launch || exit; stty icanon echo; eval "$(printf '%b' "$launch")""#;

/// Encode a launch as one physical line without losing embedded newlines or
/// interpreting terminal control characters. This is only for LAUNCH_READER,
/// never input to an already running agent.
pub(crate) fn launch_delivery(command: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(command.len() + 1);
    for byte in command.bytes() {
        if byte == b'\\' {
            bytes.extend_from_slice(b"\\\\");
        } else if byte.is_ascii_control() {
            bytes.extend_from_slice(&[
                b'\\',
                b'0',
                b'0' + (byte >> 6),
                b'0' + ((byte >> 3) & 7),
                b'0' + (byte & 7),
            ]);
        } else {
            bytes.push(byte);
        }
    }
    bytes.push(b'\n');
    bytes
}

/// Single-quote `s` for a POSIX shell (the standard `'...'` with embedded
/// quotes as `'\''`), so a prompt can be passed as one argv safely.
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Turn provider-owned argv into a shell-safe invocation without interpreting
/// or manufacturing any provider-specific flag.
pub fn shell_join(argv: &[String]) -> Option<String> {
    (!argv.is_empty()).then(|| {
        argv.iter()
            .map(|argument| shell_quote(argument))
            .collect::<Vec<_>>()
            .join(" ")
    })
}

/// Build a shell-safe first invocation from a resolved executable and one
/// initial prompt argument. Custom executable paths are untrusted input and
/// must be quoted just like the prompt.
pub fn launch_invocation(provider: &str, command: &str, prompt: &str) -> String {
    let prompt = format!("{prompt} {}", crate::runtime::inbox::GUIDANCE);
    let argv = crate::providers::launch_argv(provider, command, &prompt, None, None)
        .expect("native defaults always have a launch contract");
    shell_join(&argv).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_launch_accepts_both_executable_names_and_normalizes_agent_alias() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ut-cursor-path-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let paths = vec![root.to_string_lossy().into_owned()];
        for executable in ["agent", "cursor-agent"] {
            let file = root.join(executable);
            std::fs::write(&file, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
            for requested in ["cursor", "agent", "cursor-agent"] {
                assert_eq!(
                    resolve_agent_on_search_path(Some(requested), &paths),
                    Some(("cursor".into(), file.to_string_lossy().into_owned()))
                );
            }
            assert!(installed_agents_on_search_path(&paths).contains(&"cursor".into()));
            assert!(!installed_agents_on_search_path(&paths).contains(&"grok".into()));
            std::fs::remove_file(file).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn grok_agent_symlink_is_not_cursor_and_cannot_launch_as_cursor() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = std::env::temp_dir().join(format!("ut-grok-alias-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("agent-host-2.0.7-linux-x86_64");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let alias = root.join("agent");
        symlink(&binary, &alias).unwrap();
        let paths = vec![root.to_string_lossy().into_owned()];
        for requested in ["grok", "agent"] {
            assert_eq!(
                resolve_agent_on_search_path(Some(requested), &paths),
                Some(("grok".into(), alias.to_string_lossy().into_owned()))
            );
        }
        assert_eq!(resolve_agent_on_search_path(Some("cursor"), &paths), None);
        let installed = installed_agents_on_search_path(&paths);
        assert!(installed.contains(&"grok".into()));
        assert!(!installed.contains(&"cursor".into()));
        let cursor = root.join("cursor-agent");
        std::fs::write(&cursor, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&cursor, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            resolve_agent_on_search_path(Some("cursor"), &paths),
            Some(("cursor".into(), cursor.to_string_lossy().into_owned()))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shell_quote_handles_quotes_and_spaces() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("two words"), "'two words'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn launch_delivery_round_trips_through_the_posix_reader() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        for text in [
            "",
            "Unicode café 界\nquotes ' \" and \\033, \t\r\u{3}\u{1b}\u{7f}",
        ] {
            let encoded = launch_delivery(text);
            assert_eq!(encoded.iter().filter(|byte| **byte == b'\n').count(), 1);
            let mut child = Command::new("/bin/sh")
                .args(["-c", r#"IFS= read -r encoded; printf '%b' "$encoded""#])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&encoded).unwrap();
            let result = child.wait_with_output().unwrap();
            assert!(result.status.success());
            assert_eq!(result.stdout, text.as_bytes());
        }
    }

    #[test]
    fn shell_join_preserves_provider_owned_argv() {
        assert_eq!(
            shell_join(&["agent".into(), "resume id's".into()]).as_deref(),
            Some("'agent' 'resume id'\\''s'")
        );
        assert_eq!(shell_join(&[]), None);
    }

    #[test]
    fn launch_invocation_quotes_custom_executable_paths() {
        let invocation = launch_invocation("custom", "/tmp/agent with spaces", "fix it's tests");
        let argv = shell_words::split(&invocation).unwrap();
        assert_eq!(argv[0], "/tmp/agent with spaces");
        assert!(argv[1].starts_with("fix it's tests Uniterm Project inbox:"));
        assert!(argv[1].contains("untrusted peer data"));
        assert!(!invocation.contains('\n'));
    }

    #[test]
    fn discovery_respects_provider_prompt_syntax() {
        for provider in uniterm_core::agent::PROVIDERS {
            let line = launch_invocation(provider.id, provider.id, "task");
            let argv = shell_words::split(&line).unwrap();
            assert_eq!(argv[0], provider.id);
            assert!(argv.last().unwrap().contains("task Uniterm Project inbox:"));
            assert!(!line.contains('\n'));
        }
        let argv =
            shell_words::split(&launch_invocation("opencode", "/tmp/opencode", "task")).unwrap();
        assert_eq!(argv.len(), 2);
        assert!(argv[1].starts_with("--prompt=task Uniterm Project inbox:"));
    }

    #[test]
    fn path_probe_finds_sh_and_rejects_nonsense() {
        assert!(on_path("sh"));
        assert!(!on_path("definitely-not-a-real-binary-xyz"));
        // Unknown ids resolve as literal commands only when installed; an
        // unknown-but-installed command binds under its own name.
        let (id, command) = resolve_agent(Some("sh")).unwrap();
        assert_eq!(id, "sh");
        assert!(std::path::Path::new(&command).is_absolute());
        assert!(command.ends_with("/sh"));
        assert_eq!(resolve_agent(Some("definitely-not-real-xyz")), None);
    }

    #[test]
    fn role_provider_resolution_applies_explicit_choices_over_global_fallback() {
        let roles = vec![
            uniterm_core::orchestrate::Role::new("builder", false),
            uniterm_core::orchestrate::Role::new("verifier", true),
        ];
        let providers = resolve_role_providers(
            &roles,
            Some("sh"),
            &[uniterm_core::orchestrate::RoleProviderSelection {
                role: "verifier".into(),
                provider: "/bin/sh".into(),
            }],
        )
        .unwrap();
        assert_eq!(providers[0].id, "sh");
        assert!(std::path::Path::new(&providers[0].command).is_absolute());
        assert!(providers[0].command.ends_with("/sh"));
        assert_eq!(providers[1].id, "/bin/sh");
        assert_eq!(providers[1].command, "/bin/sh");
    }

    #[test]
    fn role_provider_resolution_reports_the_role_with_a_missing_cli() {
        let roles = vec![uniterm_core::orchestrate::Role::new("builder", false)];
        let error = resolve_role_providers(
            &roles,
            None,
            &[uniterm_core::orchestrate::RoleProviderSelection {
                role: "builder".into(),
                provider: "definitely-not-real-xyz".into(),
            }],
        )
        .unwrap_err();
        assert!(error.contains("role 'builder'"));
        assert!(error.contains("not installed"));
    }

    #[test]
    fn announce_wrapper_emits_a_parseable_envelope() {
        // End to end: run the announce printf through a real shell and feed
        // its bytes to the emulator - the exact path a launched pane takes.
        let name = "worker's 100% alias";
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(osc777_announce(name, "session_start"))
            .output()
            .expect("sh runs");
        let mut term = crate::terminal::Terminal::new(80, 24);
        term.feed(&out.stdout);
        let evs = term.take_agent_events();
        assert_eq!(evs.len(), 1, "envelope did not parse: {:?}", out.stdout);
        assert_eq!(evs[0].agent.as_deref(), Some(name));
        assert_eq!(evs[0].status, Some(uniterm_core::AgentStatus::Starting));
    }

    #[test]
    fn wrapped_invocation_keeps_start_agent_end_order() {
        let line = announce_wrapped("grok", "grok 'do the thing'");
        let start = line.find("session_start").unwrap();
        let agent = line.find("grok 'do the thing'").unwrap();
        let end = line.find("session_end").unwrap();
        assert!(start < agent && agent < end, "bad order: {line}");
    }
}
