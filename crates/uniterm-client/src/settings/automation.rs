//! Permission and connector policies in the Agents section.
use super::{panel_style, styled_line, ui_theme};

/// Keep the switch and its pointer target on the same detail row.
pub(super) const APPROVAL_CONTROL_ROW: usize = 3;

/// Resolve only the visible ON/OFF labels, never the empty space beside them.
pub(super) fn approval_choice(column: usize) -> Option<bool> {
    match column {
        2..7 => Some(true),
        10..15 => Some(false),
        _ => None,
    }
}

/// Separate the authoritative setting from its explanation.
pub(super) fn approval_lines(enabled: bool, width: usize) -> Vec<(String, usize)> {
    toggle_lines("Workspace auto-approve", enabled, &[
        ("Behavior", "Approve recognized permission and folder trust prompts immediately. Questions and unknown dialogs wait."),
        ("Workspace scope", "Default off. Enable Remember auto-approve to keep it across restarts."),
        ("Pane overrides", "A disarmed Pane or an exhausted arm stays excluded for that invocation, even with Workspace mode on."),
        ("Turn off", "Select off to revoke all Pane arms too, even when this switch already shows off."),
    ], width)
}

/// Refresh already installed connectors independently of new installs.
pub(super) fn auto_update_lines(enabled: bool, width: usize) -> Vec<(String, usize)> {
    toggle_lines("Auto-update connectors", enabled, &[
        ("Behavior", "Refresh existing connectors after updates or at startup. Preserve user hooks; skip missing CLIs."),
        ("Config (machine-wide, default on)", "auto-update-connectors = true"),
    ], width)
}

/// Keep the missing-connector policy separate from updates.
pub(super) fn auto_install_lines(enabled: bool, width: usize) -> Vec<(String, usize)> {
    toggle_lines("Auto-install connectors", enabled, &[
        ("Behavior", "Install missing connectors at startup or after updates. Preserve user hooks; skip missing CLIs."),
        ("Config (machine-wide, default on)", "auto-install-connectors = true"),
    ], width)
}

fn toggle_lines(
    title: &str,
    enabled: bool,
    paragraphs: &[(&str, &str)],
    width: usize,
) -> Vec<(String, usize)> {
    use unicode_width::UnicodeWidthStr;
    let panel = panel_style();
    let theme = ui_theme();
    let accent = format!("\x1b[1;{}m", theme.accent.sgr_fg());
    let muted = format!("\x1b[{}m", theme.muted.sgr_fg());
    let mut lines = vec![
        styled_line(&[]),
        styled_line(&[(&panel, "  "), (&accent, title)]),
        styled_line(&[]),
        styled_line(&[
            (&panel, "  "),
            (
                if enabled { &accent } else { &muted },
                if enabled { "◉ on " } else { "○ on " },
            ),
            (&panel, "   "),
            (
                if enabled { &muted } else { &accent },
                if enabled { "○ off" } else { "◉ off" },
            ),
        ]),
        styled_line(&[]),
        styled_line(&[]),
    ];
    let mut paragraph = |heading: &str, text: &str| {
        lines.push(styled_line(&[(&panel, "  "), (&accent, heading)]));
        let mut line = String::new();
        for word in text.split_whitespace() {
            if !line.is_empty() && line.width() + 1 + word.width() > width.saturating_sub(4).max(8)
            {
                lines.push(styled_line(&[(&panel, "  "), (&muted, &line)]));
                line.clear();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(styled_line(&[(&panel, "  "), (&muted, &line)]));
        lines.push(styled_line(&[]));
    };
    for (heading, text) in paragraphs {
        paragraph(heading, text);
    }
    lines
}
