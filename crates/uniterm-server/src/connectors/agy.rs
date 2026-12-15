//! agy shares the global named hook-group file with Antigravity App and IDE.
use super::{home, read_json, ConnectorStatus, MARKER};
use serde_json::{json, Map, Value};
use std::io;
use std::path::{Path, PathBuf};

const GROUP: &str = "uniterm-notify";
pub(super) fn path() -> Option<PathBuf> {
    Some(home()?.join(".gemini/config/hooks.json"))
}

fn group() -> Value {
    fn handler(reply: &str) -> Value {
        // "allow" defers to the remaining hooks and the native permission
        // policy. On Stop only "continue" restarts the execution loop.
        json!({"type":"command", "timeout":5, "command":format!(
            "if [ -n \"$UNITERM\" ]; then \"${{UNITERM_BIN:-ut}}\" agent hook agy >/dev/null 2>&1 || cat >/dev/null; else cat >/dev/null; fi; printf '%s\\n' '{reply}' # {MARKER}"
        )})
    }
    let context = format!(
        "reply=; if [ -n \"$UNITERM\" ] && [ -n \"$UNITERM_SOCKET\" ]; then reply=$(\"${{UNITERM_BIN:-ut}}\" agent inbox-context agy 2>/dev/null) || reply=; else cat >/dev/null; fi; if [ -n \"$reply\" ]; then printf '%s\\n' \"$reply\"; else printf '{{}}\\n'; fi # {MARKER}"
    );
    json!({
        "SessionStart": [handler("{}"), {"type":"command","timeout":5,"command":context}],
        "PreInvocation": [handler("{}")],
        "PreToolUse": [{"matcher":"*", "hooks":[handler(r#"{"decision":"allow"}"#)]}],
        "PostToolUse": [{"matcher":"*", "hooks":[handler("{}")]}],
        "Stop": [handler(r#"{"decision":"stop"}"#)]
    })
}

// A named group can acquire user-owned handlers after installation. Strip
// only our commands, preserving neighboring matchers, handlers and options.
fn strip_handlers(group: &mut Value) -> bool {
    fn owned(handler: &Value) -> bool {
        handler["command"]
            .as_str()
            .is_some_and(|s| s.contains(MARKER))
    }
    let mut changed = false;
    if let Some(events) = group.as_object_mut() {
        events.retain(|_, handlers| {
            let Some(rows) = handlers.as_array_mut() else {
                return true;
            };
            let before = rows.len();
            rows.retain_mut(|row| {
                if owned(row) {
                    return false;
                }
                if let Some(items) = row.get_mut("hooks").and_then(Value::as_array_mut) {
                    let len = items.len();
                    items.retain(|item| !owned(item));
                    if items.len() != len {
                        changed = true;
                        return !items.is_empty();
                    }
                }
                true
            });
            changed |= before != rows.len();
            before == 0 || !rows.is_empty()
        });
    }
    changed
}

fn merged(existing: Option<&Value>, install: bool) -> io::Result<Value> {
    let mut value = existing.cloned().unwrap_or_else(|| json!({}));
    if existing.is_some() && !strip_handlers(&mut value) {
        if !install {
            return Ok(value);
        }
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Antigravity hook group uniterm-notify is already in use",
        ));
    }
    if install {
        for (event, handlers) in group().as_object().expect("static hook group") {
            let entries = value
                .as_object_mut()
                .expect("managed hook group")
                .entry(event)
                .or_insert_with(|| json!([]));
            let rows = entries.as_array_mut().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Expected Antigravity event handler array",
                )
            })?;
            rows.extend_from_slice(handlers.as_array().expect("static hook array"));
        }
    }
    Ok(value)
}

pub(super) fn status(path: &Path) -> ConnectorStatus {
    let Ok(root) = read_json(path) else {
        return ConnectorStatus::NotInstalled;
    };
    let Some(existing) = root.get(GROUP) else {
        return ConnectorStatus::NotInstalled;
    };
    match merged(Some(existing), true) {
        Ok(current) if current == *existing => ConnectorStatus::Installed,
        Ok(_) => ConnectorStatus::Outdated,
        Err(_) => ConnectorStatus::NotInstalled,
    }
}

pub(super) fn toggle(install: bool) -> Option<io::Result<()>> {
    Some(update(&path()?, install))
}

fn update(path: &Path, install: bool) -> io::Result<()> {
    let mut root = read_json(path)?;
    let groups = root.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected Antigravity hook groups",
        )
    })?;
    let current = groups.get(GROUP);
    if !install && current.is_none() {
        return Ok(());
    }
    let next = merged(current, install)?;
    if Some(&next) == current {
        return Ok(());
    }
    if !install && next == json!({}) {
        groups.remove(GROUP);
    } else {
        groups.insert(GROUP.into(), next);
    }
    super::write_user_config(path, &serde_json::to_string_pretty(&root)?)
}

pub(super) fn fields(input: &[u8]) -> Option<Map<String, Value>> {
    let hook: Value = serde_json::from_slice(input).ok()?;
    let prompt = hook["lastUserInput"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 16_384 && !s.contains('\0'));
    let event = match hook["hookEventName"].as_str()? {
        "SessionStart" => "session_start",
        "PreInvocation" if hook["invocationNum"] == 0 && prompt.is_some() => "prompt_submit",
        "PreInvocation" => "invocation_start",
        "PreToolUse" if hook["toolCall"]["name"] == "ask_question" => "question",
        "PreToolUse" => "tool_start",
        "PostToolUse" => "tool_end",
        "Stop" if hook["terminationReason"] == "ERROR" => "error",
        "Stop" if hook["fullyIdle"] == true => "idle",
        "Stop" if hook["terminationReason"] == "USER_CANCELED" => "turn_interrupted",
        "Stop"
            if matches!(
                hook["terminationReason"].as_str(),
                Some("NO_TOOL_CALL" | "TERMINAL_STEP_TYPE")
            ) =>
        {
            "turn_complete"
        }
        _ => return None,
    };
    let mut fields = Map::from_iter([("event".into(), json!(event))]);
    for (source, target, limit) in [
        ("conversationId", "session_id", 512),
        ("transcriptPath", "transcript_path", 4096),
        ("modelName", "model", 256),
    ] {
        if let Some(value) = hook[source]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= limit && !s.chars().any(char::is_control))
        {
            fields.insert(target.into(), json!(value));
        }
    }
    if event == "prompt_submit" {
        if let Some(prompt) = prompt {
            fields.insert("prompt".into(), json!(prompt));
        }
    }
    if hook["hookEventName"] == "Stop" {
        match hook["terminationReason"].as_str() {
            Some("ERROR" | "USER_CANCELED") => {
                fields.insert("turn_interrupted".into(), json!(true));
            }
            Some("NO_TOOL_CALL" | "TERMINAL_STEP_TYPE") => {
                fields.insert("turn_complete".into(), json!(true));
            }
            _ => {}
        }
    }
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agy_session_context_returns_json_when_helper_has_no_output() {
        let group = group();
        let command = group["SessionStart"][1]["command"].as_str().unwrap();
        for helper in ["/bin/true", "/bin/false"] {
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", command])
                .env_clear()
                .env("UNITERM", "1")
                .env("UNITERM_SOCKET", "unused")
                .env("UNITERM_BIN", helper)
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"{}\n");
        }
    }
    #[test]
    fn agy_uses_provider_events_for_questions_and_task_boundaries() {
        let submit = fields(br#"{"hookEventName":"PreInvocation","invocationNum":0,"lastUserInput":"hello","modelName":"gemini-4-neon-high"}"#).unwrap();
        assert_eq!(submit["event"], "prompt_submit");
        assert_eq!(submit["prompt"], "hello");
        assert_eq!(submit["model"], "gemini-4-neon-high");
        assert_eq!(
            fields(br#"{"hookEventName":"PreInvocation","invocationNum":0,"lastUserInput":"  "}"#)
                .unwrap()["event"],
            "invocation_start"
        );
        let next = fields(
            br#"{"hookEventName":"PreInvocation","invocationNum":1,"lastUserInput":"hello"}"#,
        )
        .unwrap();
        assert_eq!(next["event"], "invocation_start");
        assert!(!next.contains_key("prompt"));
        let question =
            fields(br#"{"hookEventName":"PreToolUse","toolCall":{"name":"ask_question"}}"#)
                .unwrap();
        assert_eq!(question["event"], "question");
        assert_eq!(
            fields(br#"{"hookEventName":"PreToolUse","toolCall":{"name":"run_command"}}"#).unwrap()
                ["event"],
            "tool_start"
        );
        assert!(
            super::super::inbox_context("agy", br#"{"hookEventName":"SessionStart"}"#).unwrap()
                ["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("ut inbox")
        );
        assert!(
            super::super::inbox_context("agy", br#"{"hookEventName":"PreInvocation"}"#).is_none()
        );
    }
    #[test]
    fn agy_config_preserves_relative_links_and_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let path = super::super::tests::temp_file("agy-link", "hooks.json");
        let target = path.with_file_name("original.json");
        std::fs::write(&target, r#"{"mine":{}}"#).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink("original.json", &path).unwrap();
        for install in [true, true, false] {
            update(&path, install).unwrap();
            assert_eq!(
                std::fs::read_link(&path).unwrap(),
                Path::new("original.json")
            );
            assert_eq!(
                target.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
            let json = read_json(&target).unwrap();
            assert_eq!(json["mine"], json!({}));
            assert_eq!(json.get(GROUP).is_some(), install);
        }
        std::fs::remove_file(&target).unwrap();
        assert!(update(&path, true).is_err());
        assert!(path.is_symlink());
    }

    #[test]
    fn agy_preserves_neighbor_groups_and_reports_hook_lifecycle() {
        use super::super::write_json;
        let path = super::super::tests::temp_file("agy", "hooks.json");
        write_json(&path, &json!({"mine":{"enabled":false}})).unwrap();
        update(&path, true).unwrap();
        assert_eq!(status(&path), ConnectorStatus::Installed);
        let mut edited = read_json(&path).unwrap();
        edited[GROUP]["PreInvocation"]
            .as_array_mut()
            .unwrap()
            .push(json!({"command":"my-hook"}));
        edited[GROUP]["PreToolUse"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"command":"my-tool-hook"}));
        write_json(&path, &edited).unwrap();
        update(&path, true).unwrap();
        assert_eq!(status(&path), ConnectorStatus::Installed);
        update(&path, false).unwrap();
        assert_eq!(
            read_json(&path).unwrap(),
            json!({"mine":{"enabled":false},GROUP:{"PreInvocation":[{"command":"my-hook"}],"PreToolUse":[{"matcher":"*","hooks":[{"command":"my-tool-hook"}]}]}})
        );
        let fields = fields(br#"{"hookEventName":"Stop","fullyIdle":true,"terminationReason":"USER_CANCELED","conversationId":"123"}"#).unwrap();
        assert_eq!(fields["session_id"], "123");
        assert_eq!(fields["turn_interrupted"], true);
        assert!(fields.get("turn_complete").is_none());
        assert!(super::fields(br#"{"hookEventName":"Stop","fullyIdle":false}"#).is_none());
    }
}
