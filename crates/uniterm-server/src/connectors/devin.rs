//! Devin CLI global hooks in `~/.config/devin/config.json` (or
//! `$XDG_CONFIG_HOME/devin/config.json`). Devin accepts JSONC comments in
//! `config.json`, so edits use a CST and preserve comments, formatting,
//! dotfile symlinks, and neighboring user settings and hooks.
use super::{
    entry_set, helper_command, home, inbox_context_entry, lifecycle_fields, HookEntry, MARKER,
};
use jsonc_parser::cst::{CstInputValue, CstObject, CstRootNode};
use jsonc_parser::ParseOptions;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use uniterm_core::agent_detail::{bounded_text, DETAIL_TEXT_LIMIT};
use uniterm_proto::ConnectorStatus;

/// Devin CLI lifecycle events mapped to OSC 777 events.
pub(super) const EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session_start"),
    ("UserPromptSubmit", "prompt_submit"),
    ("PreToolUse", "tool_start"),
    ("PostToolUse", "tool_end"),
    // Devin does not always emit a follow-up hook when a permission prompt
    // is cancelled or interrupted; keep session identity fresh and record
    // tool context while letting the visible approval UI own the wait.
    ("PermissionRequest", "notification"),
    ("Stop", "idle"),
    ("SessionEnd", "session_end"),
];

pub(super) fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(home()?.join(".config")))?;
    Some(base.join("devin/config.json"))
}

pub(super) fn entries() -> Vec<HookEntry> {
    let mut entries: Vec<_> = EVENTS
        .iter()
        .map(|(name, event)| HookEntry {
            event: (*name).into(),
            matcher: None,
            command: helper_command("devin", (*name != "PermissionRequest").then_some(*event)),
        })
        .collect();
    entries.push(inbox_context_entry("devin"));
    entries
}

pub(super) fn hook_fields(input: &[u8]) -> Option<Map<String, Value>> {
    let hook: Value = serde_json::from_slice(input).ok()?;
    let mut fields = lifecycle_fields(input, EVENTS)?;
    if hook.get("hook_event_name").and_then(Value::as_str) == Some("PermissionRequest") {
        fields.insert(
            "notification_kind".into(),
            Value::String("permission_request".into()),
        );
        if let Some(tool) = hook
            .get("tool_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let tool = bounded_text(tool, DETAIL_TEXT_LIMIT);
            let preview = hook
                .get("tool_input")
                .map(tool_preview)
                .filter(|text| !text.is_empty());
            let message = match preview {
                Some(preview) => bounded_text(&format!("{tool}: {preview}"), DETAIL_TEXT_LIMIT),
                None => tool,
            };
            fields.insert("message".into(), Value::String(message));
        }
    }
    Some(fields)
}

fn tool_preview(input: &Value) -> String {
    for key in [
        "command",
        "file_path",
        "path",
        "url",
        "pattern",
        "query",
        "description",
    ] {
        if let Some(text) = input.get(key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return bounded_text(trimmed, DETAIL_TEXT_LIMIT);
            }
        }
    }
    String::new()
}

fn parse_options() -> ParseOptions {
    ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    }
}

fn parse_config(text: &str, path: &Path) -> io::Result<CstRootNode> {
    let root = CstRootNode::parse(
        text.strip_prefix('\u{feff}').unwrap_or(text),
        &parse_options(),
    )
    .map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", path.display()),
        )
    })?;
    if root.value().is_some() && root.object_value().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: expected Devin config object", path.display()),
        ));
    }
    if let Some(object) = root.object_value() {
        let hooks_count = object
            .properties()
            .iter()
            .filter(|property| property.decoded_name().as_deref() == Some("hooks"))
            .count();
        if hooks_count > 1 || (hooks_count == 1 && object.object_value("hooks").is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: expected Devin hooks object", path.display()),
            ));
        }
    }
    Ok(root)
}

fn string_prop(object: &CstObject, key: &str) -> Option<String> {
    object
        .get(key)?
        .value()?
        .as_string_lit()?
        .decoded_value()
        .ok()
}

fn marked_entries_from_root(root: &CstRootNode) -> BTreeSet<HookEntry> {
    let mut out = BTreeSet::new();
    let Some(hooks) = root
        .object_value()
        .and_then(|object| object.object_value("hooks"))
    else {
        return out;
    };
    for prop in hooks.properties() {
        let Some(event) = prop.decoded_name() else {
            continue;
        };
        let Some(groups) = prop.value().and_then(|value| value.as_array()) else {
            continue;
        };
        for group_node in groups.elements() {
            let Some(group) = group_node.as_object() else {
                continue;
            };
            let matcher = string_prop(&group, "matcher");
            let Some(items) = group.array_value("hooks") else {
                continue;
            };
            for item_node in items.elements() {
                let Some(item) = item_node.as_object() else {
                    continue;
                };
                if let Some(command) =
                    string_prop(&item, "command").filter(|cmd| cmd.contains(MARKER))
                {
                    out.insert(HookEntry {
                        event: event.clone(),
                        matcher: matcher.clone(),
                        command,
                    });
                }
            }
        }
    }
    out
}

pub(super) fn status(path: &Path) -> ConnectorStatus {
    let Ok(text) = std::fs::read_to_string(path) else {
        return ConnectorStatus::NotInstalled;
    };
    if !text.contains(MARKER) {
        return ConnectorStatus::NotInstalled;
    }
    let Ok(root) = parse_config(&text, path) else {
        return ConnectorStatus::Outdated;
    };
    if marked_entries_from_root(&root) == entry_set(&entries()) {
        ConnectorStatus::Installed
    } else {
        ConnectorStatus::Outdated
    }
}

pub(super) fn toggle(install: bool) -> Option<io::Result<()>> {
    Some(update(&config_path()?, install))
}

fn strip_marked(root: &CstRootNode) -> bool {
    let Some(object) = root.object_value() else {
        return false;
    };
    let Some(hooks) = object.object_value("hooks") else {
        return false;
    };
    let mut changed = false;
    let mut removed_any_event = false;
    for prop in hooks.properties() {
        let Some(groups) = prop.value().and_then(|value| value.as_array()) else {
            continue;
        };
        let mut removed_any_group = false;
        for group_node in groups.elements() {
            let Some(group) = group_node.as_object() else {
                continue;
            };
            let Some(items) = group.array_value("hooks") else {
                continue;
            };
            let mut removed_any_item = false;
            for item_node in items.elements() {
                let Some(item) = item_node.as_object() else {
                    continue;
                };
                if string_prop(&item, "command").is_some_and(|cmd| cmd.contains(MARKER)) {
                    item_node.remove();
                    removed_any_item = true;
                    changed = true;
                }
            }
            if removed_any_item && items.elements().is_empty() {
                group_node.remove();
                removed_any_group = true;
            }
        }
        if removed_any_group && groups.elements().is_empty() {
            prop.remove();
            removed_any_event = true;
        }
    }
    if removed_any_event && hooks.properties().is_empty() {
        if let Some(hooks_prop) = object.get("hooks") {
            hooks_prop.remove();
        }
    }
    changed
}

fn add_entries(root: &CstRootNode, entries: &[HookEntry], path: &Path) -> io::Result<()> {
    let object = root.object_value_or_create().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: expected Devin config object", path.display()),
        )
    })?;
    let hooks = object.object_value_or_create("hooks").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: expected Devin hooks object", path.display()),
        )
    })?;
    for entry in entries {
        let groups = hooks.array_value_or_create(&entry.event).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: expected Devin hooks.{} array",
                    path.display(),
                    entry.event
                ),
            )
        })?;
        let mut group = Vec::new();
        if let Some(matcher) = &entry.matcher {
            group.push(("matcher".into(), CstInputValue::String(matcher.clone())));
        }
        group.push((
            "hooks".into(),
            CstInputValue::Array(vec![CstInputValue::Object(vec![
                ("type".into(), CstInputValue::String("command".into())),
                (
                    "command".into(),
                    CstInputValue::String(entry.command.clone()),
                ),
                ("timeout".into(), CstInputValue::Number("5".into())),
            ])]),
        ));
        groups.append(CstInputValue::Object(group));
    }
    Ok(())
}

fn write_preserving_symlink(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let write_path = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => path.canonicalize()?,
        Ok(_) => path.to_path_buf(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
        Err(error) => return Err(error),
    };
    let directory = write_path
        .parent()
        .ok_or_else(|| io::Error::other("missing config directory"))?;
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(
        ".uniterm-devin-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let permissions = std::fs::metadata(&write_path).map(|metadata| metadata.permissions());
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        if let Ok(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.write_all(text.as_bytes())?;
        std::fs::rename(&temporary, &write_path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn update(path: &Path, install: bool) -> io::Result<()> {
    let (original, existed) = match std::fs::read_to_string(path) {
        Ok(text) => (text, true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !install {
                return Ok(());
            }
            ("{}\n".into(), false)
        }
        Err(error) => return Err(error),
    };
    let root = parse_config(&original, path)?;
    let had_bom = original.starts_with('\u{feff}');
    if install && existed && marked_entries_from_root(&root) == entry_set(&entries()) {
        return Ok(());
    }
    let stripped = strip_marked(&root);
    if !install && !stripped {
        return Ok(());
    }
    if install {
        add_entries(&root, &entries(), path)?;
    }
    let rendered = root.to_string();
    let final_text = if had_bom {
        format!("\u{feff}{rendered}")
    } else {
        rendered
    };
    if existed && final_text == original {
        return Ok(());
    }
    write_preserving_symlink(path, &final_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn devin_connector_preserves_jsonc_comments_user_hooks_and_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = super::super::tests::temp_file("devin-jsonc", "config.json")
            .parent()
            .unwrap()
            .to_path_buf();
        let target = dir.join("dot-devin.json");
        let link = dir.join("config.json");
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&link);
        let original = "\
// Devin user preferences\n\
{\n\
  \"theme_mode\": \"dark\",\n\
  \"agent\": {\n\
    \"model\": \"swe-1-6-fast\",\n\
  },\n\
  \"hooks\": {\n\
    \"PreToolUse\": [\n\
      {\n\
        \"matcher\": \"exec\",\n\
        \"hooks\": [{ \"type\": \"command\", \"command\": \"./check.sh\" }]\n\
      }\n\
    ]\n\
  }\n\
}\n";
        std::fs::write(&target, original).unwrap();
        symlink(&target, &link).unwrap();

        assert_eq!(status(&link), ConnectorStatus::NotInstalled);
        update(&link, true).unwrap();
        assert_eq!(status(&link), ConnectorStatus::Installed);
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        let installed = std::fs::read_to_string(&link).unwrap();
        assert!(installed.contains("// Devin user preferences"));
        assert!(installed.contains("\"swe-1-6-fast\""));
        assert!(installed.contains("./check.sh"));
        assert!(installed.contains("\"timeout\": 5") || installed.contains("\"timeout\":5"));
        assert!(installed.contains("agent inbox-context devin"));

        // Second install is an exact no-op.
        update(&link, true).unwrap();
        assert_eq!(std::fs::read_to_string(&link).unwrap(), installed);

        // Stale entry triggers Outdated and cleanly upgrades.
        let stale = installed.replace("agent hook devin", "agent hook devin --old");
        std::fs::write(&target, &stale).unwrap();
        assert_eq!(status(&link), ConnectorStatus::Outdated);
        update(&link, true).unwrap();
        assert_eq!(status(&link), ConnectorStatus::Installed);

        // Uninstall strips only Uniterm entries, keeping comments and user hooks.
        update(&link, false).unwrap();
        assert_eq!(status(&link), ConnectorStatus::NotInstalled);
        let removed = std::fs::read_to_string(&link).unwrap();
        assert!(removed.contains("// Devin user preferences"));
        assert!(removed.contains("./check.sh"));
        assert!(!removed.contains(MARKER));
        assert!(!removed.contains("SessionStart"));
    }

    #[test]
    fn devin_connector_aborts_on_invalid_config_without_data_loss() {
        let path = super::super::tests::temp_file("devin-bad", "config.json");
        let corrupt = "{ not valid json";
        std::fs::write(&path, corrupt).unwrap();
        assert!(update(&path, true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);

        let wrong_hooks = r#"{"hooks": ["not-an-object"]}"#;
        std::fs::write(&path, wrong_hooks).unwrap();
        assert!(update(&path, true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), wrong_hooks);
    }

    #[test]
    fn devin_hooks_report_lifecycle_sessions_tasks_and_safe_permission_notifications() {
        let start = super::super::hook_envelope(
            "devin",
            &serde_json::to_vec(&json!({
                "hook_event_name": "SessionStart",
                "session_id": "devin-sess-1",
                "source": "startup"
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(start.contains(r#""agent":"devin""#));
        assert!(start.contains(r#""event":"session_start""#));
        assert!(start.contains(r#""session_id":"devin-sess-1""#));

        let prompt = super::super::hook_envelope(
            "devin",
            &serde_json::to_vec(&json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "devin-sess-1",
                "prompt_id": "turn-42",
                "prompt": "Fix the failing parser test"
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(prompt.contains(r#""event":"prompt_submit""#));
        assert!(prompt.contains(r#""prompt":"Fix the failing parser test""#));
        assert!(prompt.contains(r#""turn_id":"turn-42""#));

        // PermissionRequest stays a notification with tool context so Esc
        // cancellation never leaves the pane pinned in cooperative Permission.
        let perm = super::super::hook_envelope(
            "devin",
            &serde_json::to_vec(&json!({
                "hook_event_name": "PermissionRequest",
                "session_id": "devin-sess-1",
                "tool_name": "exec",
                "tool_input": { "command": "cargo test" }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(perm.contains(r#""event":"notification""#));
        assert!(perm.contains(r#""notification_kind":"permission_request""#));
        assert!(perm.contains(r#""message":"exec: cargo test""#));
        assert!(perm.contains(r#""session_id":"devin-sess-1""#));

        let stop = super::super::hook_envelope(
            "devin",
            &serde_json::to_vec(&json!({
                "hook_event_name": "Stop",
                "session_id": "devin-sess-1",
                "prompt_id": "turn-42",
                "stop_hook_active": false,
                "last_assistant_message": "All tests pass."
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(stop.contains(r#""event":"idle""#));
        assert!(stop.contains(r#""turn_complete":true"#));
        assert!(stop.contains(r#""turn_id":"turn-42""#));

        // Inbox context injection uses Devin's SessionStart additionalContext channel.
        let ctx = super::super::inbox_context(
            "devin",
            br#"{"hook_event_name":"SessionStart","session_id":"devin-sess-1"}"#,
        )
        .unwrap();
        assert_eq!(ctx["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert!(ctx["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("ut inbox"));
        assert!(
            super::super::inbox_context("devin", br#"{"hook_event_name":"PreToolUse"}"#).is_none()
        );
    }
}
