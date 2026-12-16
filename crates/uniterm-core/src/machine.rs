//! Machine profiles are metadata only; SSH owns authentication and host trust.
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{Color, Theme};

/// Default single-cell indicator for local Projects in a combined sidebar.
pub const DEFAULT_LOCAL_ICON: &str = "●";
/// Default single-cell indicator for remote servers without a saved profile id.
pub const DEFAULT_REMOTE_ICON: &str = "◆";
/// Stable 1-cell default icons assigned deterministically by saved Server id.
pub const SERVER_DEFAULT_ICONS: [&str; 8] = ["◆", "▲", "■", "★", "◈", "✦", "❖", "◇"];
/// Built-in named colors accepted by saved Server profiles.
pub const SERVER_COLOR_PRESETS: [&str; 8] = [
    "blue", "green", "amber", "red", "purple", "cyan", "pink", "orange",
];

/// Deterministic fallback icon for a saved server without an explicit icon.
pub fn default_server_icon(id: u64) -> &'static str {
    if id == 0 {
        DEFAULT_REMOTE_ICON
    } else {
        SERVER_DEFAULT_ICONS[((id - 1) as usize) % SERVER_DEFAULT_ICONS.len()]
    }
}

/// Deterministic fallback color preset for a saved server without an explicit color.
pub fn default_server_color(id: u64) -> &'static str {
    // Shift the palette once per round of icons so every icon/color pair
    // appears before the first repeats. Adjacent profiles still change both.
    let colors = SERVER_COLOR_PRESETS.len() as u64;
    let icons = SERVER_DEFAULT_ICONS.len() as u64;
    let index = id.saturating_sub(1) % (icons * colors);
    SERVER_COLOR_PRESETS[((index + index / icons) % colors) as usize]
}

/// A saved target has an identity independent of its editable display label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineProfile {
    /// Monotonic catalog identity; never inferred from the display label.
    pub id: u64,
    /// Human-selected printable label shown in the Servers surface.
    pub label: String,
    /// OpenSSH host, user@host, URI or configured alias.
    pub target: String,
    /// Default remote Workspace; discovery can select a different one.
    pub workspace: String,
    /// Disabled profiles remain saved but cannot start a connection.
    pub enabled: bool,
    /// Optional single-grapheme icon (1-2 display cells) shown for this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Optional preset color name or `#rrggbb` hex value for this server's badge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// Catalog mutations are appended before a client observes their projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MachineEvent {
    Saved(MachineProfile),
    Removed(u64),
}

/// Reject option injection, control bytes and ambiguous whitespace before SSH.
pub fn validate_target(target: &str) -> Result<(), &'static str> {
    if target.is_empty()
        || target.len() > 1024
        || target.starts_with('-')
        || target.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(
            "SSH target must be a nonempty host or SSH alias without whitespace or leading '-'",
        );
    }
    Ok(())
}

/// Check the display label before the editor or event log accepts it.
pub fn validate_label(label: &str) -> Result<(), &'static str> {
    if label.trim().is_empty() || label.len() > 128 || label.chars().any(char::is_control) {
        return Err("Server label must contain 1 to 128 bytes of printable text");
    }
    Ok(())
}

/// Check a per-server badge glyph: one visible grapheme of 1 or 2 display cells.
pub fn validate_icon(icon: &str) -> Result<(), &'static str> {
    if icon.is_empty()
        || icon.len() > 32
        || icon.chars().any(|c| c.is_control() || c.is_whitespace())
        || icon.graphemes(true).count() != 1
        || !(1..=2).contains(&icon.width())
    {
        return Err("Server icon must be one visible symbol or emoji (1-2 display cells)");
    }
    Ok(())
}

/// Normalize a preset color name or `#RRGGBB` hex value for storage and display.
pub fn canonical_color(color: &str) -> Option<String> {
    let trimmed = color.trim();
    if let Some(preset) = SERVER_COLOR_PRESETS
        .iter()
        .find(|preset| preset.eq_ignore_ascii_case(trimmed))
    {
        return Some((*preset).to_owned());
    }
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(format!("#{}", hex.to_ascii_lowercase()));
    }
    None
}

/// Check a per-server color before the editor, CLI or event log accepts it.
pub fn validate_color(color: &str) -> Result<(), &'static str> {
    if canonical_color(color).is_none() {
        return Err(
            "Server color must be blue, green, amber, red, purple, cyan, pink, orange, or #RRGGBB",
        );
    }
    Ok(())
}

/// Resolve a saved server color into a terminal `Color`, falling back to `theme.accent`.
pub fn resolve_server_color(color: Option<&str>, theme: &Theme) -> Color {
    let Some(color) = color.and_then(canonical_color) else {
        return theme.accent;
    };
    match color.as_str() {
        "blue" => Color::Rgb(0x62, 0xa0, 0xea),
        "green" => theme.success,
        "amber" => theme.warning,
        "red" => theme.error,
        "purple" => Color::Rgb(0xbd, 0x93, 0xf9),
        "cyan" => Color::Rgb(0x56, 0xd4, 0xdd),
        "pink" => Color::Rgb(0xf3, 0x8b, 0xa8),
        "orange" => Color::Rgb(0xfa, 0xb3, 0x87),
        hex => {
            if let Some(hex) = hex.strip_prefix('#') {
                if hex.len() == 6 {
                    if let (Ok(r), Ok(g), Ok(b)) = (
                        u8::from_str_radix(&hex[0..2], 16),
                        u8::from_str_radix(&hex[2..4], 16),
                        u8::from_str_radix(&hex[4..6], 16),
                    ) {
                        return Color::Rgb(r, g, b);
                    }
                }
            }
            theme.accent
        }
    }
}

/// Keep a colored badge legible when painted on top of a selected card background.
/// When the server color sits too close to `bg`, fall back to `fallback` (the
/// theme's active foreground) so the icon never disappears into the selection fill.
pub fn contrasting_badge_fg(badge: Color, bg: Color, fallback: Color) -> Color {
    match (badge, bg) {
        (Color::Rgb(br, bgc, bb), Color::Rgb(sr, sg, sb)) => {
            let l1 = relative_luminance(br, bgc, bb);
            let l2 = relative_luminance(sr, sg, sb);
            let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
            let ratio = (hi + 0.05) / (lo + 0.05);
            if ratio >= 3.0 {
                badge
            } else {
                fallback
            }
        }
        (a, b) if a == b => fallback,
        _ => badge,
    }
}

fn relative_luminance(r: u8, g: u8, b: u8) -> f64 {
    fn channel(c: u8) -> f64 {
        let s = f64::from(c) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

impl MachineProfile {
    /// Display glyph for this server, falling back to a stable per-id default.
    pub fn display_icon(&self) -> &str {
        self.icon
            .as_deref()
            .unwrap_or_else(|| default_server_icon(self.id))
    }

    /// Display color name or hex value, falling back to a stable per-id preset.
    pub fn display_color(&self) -> &str {
        self.color
            .as_deref()
            .unwrap_or_else(|| default_server_color(self.id))
    }

    /// Validate bounded metadata before it enters the durable catalog or UI.
    pub fn validate(&self) -> Result<(), &'static str> {
        validate_target(&self.target)?;
        if self.id == 0 {
            return Err("Server identity must be nonzero");
        }
        validate_label(&self.label)?;
        if self.workspace.is_empty()
            || self.workspace.len() > 64
            || self.workspace == "."
            || self.workspace == ".."
            || !self
                .workspace
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("invalid remote Workspace name");
        }
        if let Some(icon) = &self.icon {
            validate_icon(icon)?;
        }
        if let Some(color) = &self.color {
            validate_color(color)?;
        }
        Ok(())
    }
}

/// Replay one validated event without consulting processes, disks or clocks.
pub fn apply(profiles: &mut Vec<MachineProfile>, event: MachineEvent) -> Result<(), &'static str> {
    match event {
        MachineEvent::Saved(profile) => {
            profile.validate()?;
            if profiles
                .iter()
                .any(|p| p.id != profile.id && p.label.eq_ignore_ascii_case(&profile.label))
            {
                return Err("Server label already exists");
            }
            if let Some(old) = profiles.iter_mut().find(|p| p.id == profile.id) {
                *old = profile;
            } else if profiles.len() < 128 {
                profiles.push(profile);
            } else {
                return Err("saved Server limit reached (128)");
            }
        }
        MachineEvent::Removed(id) => profiles.retain(|p| p.id != id),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiles_replay_rename_disable_and_remove_without_reusing_identity() {
        let mut state = Vec::new();
        let mut p = MachineProfile {
            id: 1,
            label: "Build".into(),
            target: "user@host".into(),
            workspace: "work".into(),
            enabled: true,
            icon: Some("★".into()),
            color: Some("amber".into()),
        };
        apply(&mut state, MachineEvent::Saved(p.clone())).unwrap();
        p.label = "Build two".into();
        p.enabled = false;
        apply(&mut state, MachineEvent::Saved(p.clone())).unwrap();
        assert_eq!(state, [p]);
        apply(&mut state, MachineEvent::Removed(1)).unwrap();
        assert!(state.is_empty());
    }

    #[test]
    fn legacy_profiles_without_icon_or_color_deserialize_and_validate() {
        let legacy: MachineProfile = serde_json::from_str(
            r#"{"id":1,"label":"Build","target":"user@host","workspace":"default","enabled":true}"#,
        )
        .unwrap();
        let second: MachineProfile = serde_json::from_str(
            r#"{"id":2,"label":"GPU","target":"user@gpu","workspace":"default","enabled":true}"#,
        )
        .unwrap();
        assert_eq!(legacy.icon, None);
        assert_eq!(legacy.color, None);
        assert_eq!(legacy.display_icon(), SERVER_DEFAULT_ICONS[0]);
        assert_eq!(legacy.display_color(), SERVER_COLOR_PRESETS[0]);
        assert_ne!(legacy.display_icon(), second.display_icon());
        assert_ne!(legacy.display_color(), second.display_color());
        for icon in SERVER_DEFAULT_ICONS {
            assert!(validate_icon(icon).is_ok(), "{icon:?}");
            assert_eq!(icon.width(), 1, "{icon:?}");
        }
        assert!(legacy.validate().is_ok());
    }

    #[test]
    fn default_server_badges_use_every_icon_and_color_pair() {
        let period = (SERVER_DEFAULT_ICONS.len() * SERVER_COLOR_PRESETS.len()) as u64;
        let badges: std::collections::BTreeSet<_> = (1..=period)
            .map(|id| (default_server_icon(id), default_server_color(id)))
            .collect();
        assert_eq!(badges.len() as u64, period);
        assert_eq!(default_server_color(period + 1), default_server_color(1));
        assert_eq!(
            default_server_color(u64::MAX),
            default_server_color(u64::MAX % period)
        );
    }

    #[test]
    fn icon_and_color_validate_canonicalize_and_preserve_selection_contrast() {
        for valid in ["★", "◆", "B", "🚀", "e\u{301}"] {
            assert!(validate_icon(valid).is_ok(), "{valid:?}");
        }
        for invalid in ["", "ab", " ", "\n", "\x1b", "\u{301}", "a b"] {
            assert!(validate_icon(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(canonical_color("BLUE"), Some("blue".into()));
        assert_eq!(canonical_color(" #AAbbCC "), Some("#aabbcc".into()));
        for invalid in ["", "chartreuse", "#12345", "#gggggg", "123"] {
            assert!(validate_color(invalid).is_err(), "{invalid:?}");
        }
        let theme = Theme::dark();
        assert_eq!(resolve_server_color(None, &theme), theme.accent);
        assert_eq!(resolve_server_color(Some("green"), &theme), theme.success);
        assert_eq!(
            resolve_server_color(Some("#112233"), &theme),
            Color::Rgb(0x11, 0x22, 0x33)
        );
        // Same color as selection background falls back to status_active_fg.
        assert_eq!(
            contrasting_badge_fg(
                theme.selection_bg,
                theme.selection_bg,
                theme.status_active_fg
            ),
            theme.status_active_fg
        );
        // High-contrast badge keeps its color on dark selection backgrounds.
        assert_eq!(
            contrasting_badge_fg(
                Color::Rgb(0xff, 0xff, 0xff),
                Color::Rgb(0x10, 0x13, 0x18),
                Color::Rgb(0x00, 0x00, 0x00),
            ),
            Color::Rgb(0xff, 0xff, 0xff)
        );
    }
    #[test]
    fn ssh_targets_reject_option_and_terminal_injection() {
        for invalid in [
            "",
            "-oProxyCommand=bad",
            "host\n",
            "two hosts",
            "host\x1b]0;bad",
        ] {
            assert!(validate_target(invalid).is_err());
        }
        for valid in ["build", "user@host", "ssh://user@host:2222"] {
            assert!(validate_target(valid).is_ok());
        }
    }
}
