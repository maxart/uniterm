use super::{Manifest, Rule, RuleAnchor, RuleRegion};
use uniterm_core::AgentStatus;

/// Cursor Agent resumes a chat by id with `cursor-agent --resume <id>`.
pub const RESUME: &[&str] = &["cursor-agent", "--resume"];

// Priorities: visible blocked prompts beat activity titles (120 to 115);
// activity titles beat grid activity (110 to 100). Activity is anchored to a spinner or a
// line start so typed prompt text cannot impersonate it (75 to 60), and idle
// hints are the weakest positive signal (20 to 10). No rule matching means
// idle: the matcher never treats output volume as evidence.
pub const MANIFEST: Manifest = Manifest {
    id: "cursor",
    executables: &["agent", "cursor-agent"],
    rules: &[
        Rule {
            status: AgentStatus::Working,
            patterns: &[""],
            anchor: RuleAnchor::SpinnerLine,
            region: RuleRegion::Title,
            priority: 105,
        },
        Rule {
            status: AgentStatus::Permission,
            patterns: &[
                "approval required",
                "approve this command",
                "allow this command",
                "run (once) (y)",
                "skip (esc or n)",
                "write to this file?",
                "reject & propose changes",
            ],
            anchor: RuleAnchor::Anywhere,
            region: RuleRegion::Bottom,
            priority: 120,
        },
        Rule {
            status: AgentStatus::Question,
            patterns: &["answer the question", "select an option", "enter to select"],
            anchor: RuleAnchor::Anywhere,
            region: RuleRegion::Bottom,
            priority: 115,
        },
        Rule {
            status: AgentStatus::Error,
            patterns: &[
                "not authenticated",
                "authentication failed",
                "usage limit",
                "rate limit",
                "request failed",
            ],
            anchor: RuleAnchor::Anywhere,
            region: RuleRegion::Bottom,
            priority: 80,
        },
        Rule {
            status: AgentStatus::Working,
            patterns: &[""],
            anchor: RuleAnchor::SpinnerLine,
            region: RuleRegion::Bottom,
            priority: 75,
        },
        Rule {
            status: AgentStatus::Working,
            patterns: &["ctrl+c to stop"],
            anchor: RuleAnchor::Anywhere,
            region: RuleRegion::Bottom,
            priority: 60,
        },
        Rule {
            status: AgentStatus::Idle,
            patterns: &["plan, search, build anything", "add a follow-up"],
            anchor: RuleAnchor::Anywhere,
            region: RuleRegion::Bottom,
            priority: 20,
        },
        Rule {
            status: AgentStatus::Idle,
            patterns: &["cursor agent"],
            anchor: RuleAnchor::Anywhere,
            region: RuleRegion::Bottom,
            priority: 10,
        },
    ],
};

/// Interactive CLI arguments, kept beside this provider's detection rules.
pub(super) const LAUNCH: super::LaunchSpec = super::LaunchSpec {
    prefix: &[],
    prompt_flag: None,
    model_flag: Some("--model"),
    profile_flag: None,
};

/// The launcher can be replaced on disk while the original process runs.
/// Identify Cursor's bundled Node by its actual entry point and executable,
/// even when the launcher used exec -a to preserve the shared agent alias.
pub(super) fn owns_node_process(executable: &std::path::Path, command: &str) -> bool {
    if executable.file_name().is_none_or(|name| name != "node") {
        return false;
    }
    let Some(package) = executable.parent() else {
        return false;
    };
    let packaged = package.ancestors().any(|dir| {
        dir.ends_with("cursor-agent/versions") || dir.ends_with("installs/cursor-agent")
    });
    let mut words = command.split_whitespace().skip(1);
    let entry = words.find(|word| !matches!(*word, "--disable-sigusr1" | "--use-system-ca"));
    packaged && entry.is_some_and(|entry| std::path::Path::new(entry) == package.join("index.js"))
}

// Cursor Agent advertises a direct one-time shortcut in its active command
// panel. Match from the bottom so transcript text and newer prompts cannot
// supply missing choices. Hash the preview, independent of spinner updates.
pub(super) fn approval(screen: &str) -> Option<super::Approval> {
    // The review shortcut is independent of the permission dialog and can
    // remain visible after the agent has made an edit.
    let mut rows = screen.trim_end().lines().rev().peekable();
    if rows.peek()?.trim() == "ctrl+r to review changed files" {
        rows.next();
        while rows.peek().is_some_and(|row| row.trim().is_empty()) {
            rows.next();
        }
    }
    let queued = rows.peek()?.trim() == "←/→ to switch approval";
    if queued {
        rows.next();
        if !rows.next()?.trim().is_empty() {
            return None;
        }
    }
    if rows.next()?.trim() != "Skip & tell the agent what to do instead (esc or n)" {
        return None;
    }
    if rows.peek()?.trim() == "Run Everything (shift+tab)" {
        rows.next();
    }
    let mut selected = rows.next()?.trim();
    let mut allowlist = None;
    if selected.ends_with("to allowlist? (tab)") {
        // At narrow widths Ink wraps the unselected persistent option. Only
        // consume its indented continuations and never move the selection.
        let mut fragments = vec![selected];
        while !fragments.last()?.starts_with("Add Shell(") {
            let row = rows.next()?.strip_prefix("    ")?;
            fragments.push(row.trim());
        }
        fragments.reverse();
        allowlist = Some(fragments.join(" "));
        selected = rows.next()?.trim();
    }
    if selected != "→ Run (once) (y)" {
        return None;
    }
    // Ink wraps the reason and the preview at different columns. Compare
    // both rendered copies so a separate advisory cannot become a continuation.
    let mut reason = Vec::new();
    loop {
        let row = rows.next()?.strip_prefix(' ')?;
        if let Some(first) = row.strip_prefix("Not in allowlist: ") {
            reason.push(first);
            break;
        }
        if row.is_empty() || row.starts_with(char::is_whitespace) {
            return None;
        }
        reason.push(row);
    }
    if rows.next()?.trim() != "Run this command?" || !rows.next()?.trim().is_empty() {
        return None;
    }
    let mut preview = Vec::new();
    loop {
        let row = rows.next()?;
        if let Some(first) = row.trim_start().strip_prefix("$ ") {
            preview.push(first.trim_start());
            break;
        }
        preview.push(row.strip_prefix("    ")?);
    }
    if queued {
        if !rows.next()?.trim().is_empty() {
            return None;
        }
        let (index, count) = rows
            .next()?
            .trim()
            .strip_prefix("Approval ")?
            .split_once(" of ")?;
        let index: usize = index.parse().ok()?;
        let count: usize = count.parse().ok()?;
        if index == 0 || index > count || count < 2 {
            return None;
        }
    }
    let divider = rows.next()?.trim();
    if !divider.starts_with("────────") || !divider.chars().all(|c| c == '─') {
        return None;
    }
    reason.reverse();
    preview.reverse();
    let reason = reason.concat();
    let mut preview_text = preview.concat();
    // Wrapping at the space between "in" and a working directory can
    // consume the separating cell. Recover only that final boundary.
    if let [head @ .., last] = preview.as_slice() {
        if head.last().is_some_and(|s| s.ends_with(" in")) {
            preview_text = format!("{} {last}", head.concat());
        }
    }
    let (command, directory) = preview_text.rsplit_once(" in ")?;
    if command.is_empty()
        || directory.trim().is_empty()
        || reason.is_empty()
        || preview_text.contains('…')
        || reason.contains('•')
    {
        return None;
    }
    let reason_matches = match allowlist.as_deref() {
        Some(option) => {
            option
                .strip_prefix("Add Shell(")?
                .strip_suffix(") to allowlist? (tab)")?
                == reason
                && (command == reason || command.strip_prefix(&reason)?.starts_with(' '))
        }
        None => command == reason,
    };
    if !reason_matches {
        return None;
    }
    let preview = preview_text;
    let mut choice = super::approval::fingerprint(&[&preview], b"y");
    // A queued successor can be painted before Ink switches its key handler.
    // Recheck the same picker and foreground owner once after the transition.
    choice.settle = std::time::Duration::from_millis(250);
    choice.watch_for_dismissal = true;
    Some(choice)
}

// Cursor wraps a long draft and may scroll its beginning out of the input
// box. Require its visible tail, the native composer marker and model/path
// footer. A permission menu or a newly opened question is a different view.
struct Composer<'a> {
    first: &'a str,
    rest: &'a [&'a str],
    footer: &'a [&'a str],
}

fn composer<'a>(rows: &'a [&'a str]) -> Option<Composer<'a>> {
    let start = rows.iter().rposition(|line| line.starts_with("  → "))?;
    let directory = rows
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(i, line)| (line.starts_with("  /") || line.starts_with("  ~/")).then_some(i))?;
    if directory < start + 3
        || rows[directory - 1].trim().is_empty()
        || !rows[directory - 2].trim().is_empty()
    {
        return None;
    }
    let first = rows[start].strip_prefix("  → ")?.trim_end();
    let rest = &rows[start + 1..directory - 2];
    if rest
        .iter()
        .any(|line| !line.trim().is_empty() && !line.starts_with("    "))
    {
        return None;
    }
    Some(Composer {
        first,
        rest,
        footer: &rows[directory..],
    })
}

// Cursor aligns its busy-turn shortcut in a separate right-hand column.
fn without_busy_hint(first: &str) -> Option<&str> {
    first.strip_suffix("  ctrl+c to stop").map(str::trim_end)
}

pub(super) fn empty_draft_footer(term: &crate::terminal::Terminal) -> Option<String> {
    let screen = term.evidence_text(48);
    let rows: Vec<_> = screen.trim_end().lines().collect();
    let draft = composer(&rows)?;
    let first = without_busy_hint(draft.first).unwrap_or(draft.first);
    (matches!(first, "Add a follow-up" | "Plan, search, build anything")
        && draft.rest.iter().all(|s| s.trim().is_empty()))
    .then(|| draft.footer.join("\n"))
}

pub(super) fn draft_visible(
    term: &crate::terminal::Terminal,
    expected: &str,
    lines: usize,
    footer: &str,
) -> bool {
    let screen = term.evidence_text(48);
    let rows: Vec<_> = screen.trim_end().lines().collect();
    let Some(Composer {
        first,
        rest,
        footer: observed,
    }) = composer(&rows)
    else {
        return false;
    };
    // Allow a startup hint to disappear, but never accept a newer modal below
    // the draft or a different working directory as proof that pasting finished.
    let same_footer = observed.iter().copied().eq(footer.lines());
    let only_directory = observed.len() == 1 && observed.first().copied() == footer.lines().next();
    if !(same_footer || only_directory) {
        return false;
    }
    let matches = |first| draft_content_matches(first, rest, expected, lines, term.grid().width());
    matches(first) || without_busy_hint(first).is_some_and(matches)
}

fn draft_content_matches(
    first: &str,
    rest: &[&str],
    expected: &str,
    lines: usize,
    width: u16,
) -> bool {
    if let Some(marker) = first
        .strip_prefix("[Pasted text #")
        .and_then(|s| s.strip_suffix(" lines]"))
    {
        if let Some((serial, count)) = marker.split_once(" +") {
            return rest.iter().all(|row| row.trim().is_empty())
                && serial.parse::<usize>().is_ok_and(|n| n > 0)
                && count.parse::<usize>() == Ok(lines);
        }
    }
    let visible: String = std::iter::once(first)
        .chain(rest.iter().copied())
        .flat_map(str::chars)
        .filter(|ch| !ch.is_whitespace())
        .collect();
    !visible.is_empty()
        && (visible == expected
            || (rest.iter().filter(|row| !row.trim().is_empty()).count() >= 2
                && visible.chars().count() >= usize::from(width)
                && expected.ends_with(&visible)))
}

pub(super) fn command_dismissed(term: &crate::terminal::Terminal) -> bool {
    let screen = term.evidence_text(10);
    let mut rows = screen
        .lines()
        .rev()
        .map(str::trim)
        .filter(|row| !row.is_empty());
    let Some(directory) = rows.next() else {
        return false;
    };
    (directory.starts_with('/') || directory.starts_with("~/"))
        && rows
            .next()
            .is_some_and(|model| model.contains(" · ") && model.contains('%'))
        && rows.next() == Some("→ Add a follow-up")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_accepts_the_current_hosts_footer_and_preserves_existing_drafts() {
        let mut term = crate::terminal::Terminal::new(90, 24);
        let paint = |term: &mut crate::terminal::Terminal, draft: &str, footer: &str| {
            term.feed(
                format!(
                    "\x1b[2J\x1b[H  → {draft}\r\n\r\n\r\n  Gemini 4 Neon\r\n  ~/project{footer}"
                )
                .as_bytes(),
            );
        };
        let hint = "\r\n  A host-specific startup hint";
        paint(&mut term, "Add a follow-up", hint);
        let footer = empty_draft_footer(&term).unwrap();
        paint(&mut term, "example.", hint);
        assert!(empty_draft_footer(&term).is_none());
        assert!(draft_visible(&term, "example.", 1, &footer));
        paint(&mut term, ".", hint);
        assert!(!draft_visible(&term, "example.", 1, &footer));
        paint(&mut term, "example.", "\r\n  New dialog");
        assert!(!draft_visible(&term, "example.", 1, &footer));
        paint(&mut term, "example.", "");
        assert!(draft_visible(&term, "example.", 1, &footer));
    }

    #[test]
    fn busy_shortcut_shares_the_composer_row_without_hiding_literal_text() {
        let mut term = crate::terminal::Terminal::new(90, 24);
        let paint = |term: &mut crate::terminal::Terminal, draft: &str| {
            term.feed(format!("\x1b[2J\x1b[H  → {draft}     ctrl+c to stop\r\n\r\n\r\n  Gemini 4 Neon\r\n  ~/project").as_bytes());
        };
        paint(&mut term, "Add a follow-up");
        let footer = empty_draft_footer(&term).unwrap();
        paint(&mut term, "type ctrl+c to stop");
        assert!(draft_visible(&term, "typectrl+ctostop", 1, &footer));
        assert!(!draft_visible(&term, "type", 1, &footer));
        paint(&mut term, "[Pasted text #1 +47 lines]");
        assert!(draft_visible(&term, "example", 47, &footer));
        assert!(!draft_visible(&term, "example", 46, &footer));
    }

    #[test]
    fn collapsed_paste_requires_the_matching_line_count_and_active_composer() {
        let mut term = crate::terminal::Terminal::new(90, 24);
        term.feed(
            "  → [Pasted text #2 +47 lines]\r\n\r\n\r\n  Gemini 4 Neon\r\n  ~/project".as_bytes(),
        );
        assert!(draft_visible(&term, "example", 47, "  ~/project"));
        assert!(!draft_visible(&term, "example", 48, "  ~/project"));
        term.feed(b"\r\nRun this command?");
        assert!(!draft_visible(&term, "example", 47, "  ~/project"));
    }
}
