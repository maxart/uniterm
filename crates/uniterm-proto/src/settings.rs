//! Settings patches, snapshots and their optional wire extensions.

use crate::{encode_frame, ClientMessage, ServerMessage};
use serde::{Deserialize, Serialize};

/// The engine's overflow thresholds, in display cells.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabWidths {
    pub tabs: u16,
    pub sub_tabs: u16,
}

/// A change to one or both strips preserves concurrent edits to the other strip.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabWidthPatch {
    pub tabs: Option<u16>,
    pub sub_tabs: Option<u16>,
}

impl SettingsPatch {
    /// Legacy servers and clients use the unextended frame for ordinary edits.
    pub fn encode_apply(self) -> Vec<u8> {
        let widths = self.tab_widths;
        let combined_projects = self.combined_projects;
        let message = ClientMessage::SettingsApply(self);
        if let Some(combined) = combined_projects {
            encode_frame(&(message, widths, Some(combined)))
        } else if widths != TabWidthPatch::default() {
            encode_frame(&(message, widths))
        } else {
            encode_frame(&message)
        }
    }
}

impl SettingsSnapshot {
    /// Append supported extensions after the entire legacy reply so older clients
    /// still read the correct saved flag and error from the same frame.
    pub fn encode_reply(self, saved: bool, error: Option<String>) -> Vec<u8> {
        let widths = self.tab_widths;
        let combined_projects = self.combined_projects;
        let tab_move = self.can_move_tabs_between_projects;
        let clone = self.can_clone_project;
        let message = ServerMessage::Settings {
            settings: Box::new(self),
            saved,
            error,
        };
        match (widths, combined_projects) {
            (Some(widths), Some(combined)) if clone => {
                encode_frame(&(message, widths, combined, tab_move, clone))
            }
            (Some(widths), Some(combined)) if tab_move => {
                encode_frame(&(message, widths, combined, tab_move))
            }
            (Some(widths), Some(combined)) => encode_frame(&(message, widths, combined)),
            (Some(widths), None) => encode_frame(&(message, widths)),
            (None, _) => encode_frame(&message),
        }
    }
}

/// Editable Settings fields. Optional values make the wire format forward
/// compatible and let one interaction update exactly one row.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SettingsPatch {
    /// Change the retention of Project inbox conversations.
    pub inbox_retention: Option<uniterm_core::inbox::Retention>,
    /// Follow native host palette events only when this server runs on Omarchy.
    pub follow_omarchy_theme: Option<bool>,
    pub theme: Option<String>,
    pub status: Option<bool>,
    pub status_top: Option<bool>,
    /// Align main Project Tabs and stack labels without changing their geometry.
    pub tab_label_alignment: Option<String>,
    /// Sent after the complete protocol-37 SettingsApply payload.
    #[serde(skip)]
    pub tab_widths: TabWidthPatch,
    /// Opt-in combined local/remote Projects rail; sent in the SettingsApply trailer.
    #[serde(skip)]
    pub combined_projects: Option<bool>,
    /// Enable the native orchestration graph explicitly.
    pub run_graph: Option<bool>,
    pub sidebar: Option<bool>,
    pub sidebar_width: Option<u16>,
    pub file_sidebar: Option<bool>,
    pub file_sidebar_width: Option<u16>,
    pub notification_delivery: Option<String>,
    pub notify_completion: Option<bool>,
    pub notification_sound: Option<String>,
    pub notification_sound_file: Option<String>,
    pub focus_follows_mouse: Option<bool>,
    /// Hold a Pane's screen still while a text selection is in progress.
    pub freeze_on_select: Option<bool>,
    /// Copy a drag selection to the clipboard when the mouse is released.
    pub copy_on_select: Option<bool>,
    pub confirm_close: Option<bool>,
    pub confirm_tab_close: Option<bool>,
    pub scrollback_limit: Option<usize>,
    pub restore: Option<bool>,
    /// Persist the connector refresh policy.
    pub auto_update_connectors: Option<bool>,
    /// Install missing connectors for locally available agent CLIs.
    pub auto_install_connectors: Option<bool>,
    /// Opt in to context-derived Tab labels.
    pub auto_tab_names: Option<bool>,
    pub auto_track_tasks: Option<bool>,
    /// Opt in to searching Tabs and agents within the current Workspace.
    pub switcher_enabled: Option<bool>,
    /// Maximum concurrently active native workflows and relays.
    pub guardrail_max_active_runs: Option<u16>,
    /// Maximum role Panes reserved by active native runs.
    pub guardrail_max_role_panes: Option<u16>,
    /// Maximum workflow or relay iterations captured at launch.
    pub guardrail_max_iterations: Option<u32>,
    /// Elapsed-time waiting boundary expressed in whole minutes.
    pub guardrail_max_elapsed_minutes: Option<u64>,
    /// Semicolon-separated exact Project names or stored roots.
    pub guardrail_allowed_projects: Option<String>,
    pub editor: Option<String>,
    /// Semicolon-separated `extension=command` overrides from Settings.
    pub editor_rules: Option<String>,
    /// Retain the last Workspace approval mode on restart; does not enable it.
    pub persist_auto_approve: Option<bool>,
    /// Independently control automatic trust of the owning Project directory.
    pub auto_trust_projects: Option<bool>,
}

/// Server-authoritative Settings projection and schema choices.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SettingsSnapshot {
    /// Current Inbox retention choice for this host.
    pub inbox_retention: uniterm_core::inbox::Retention,
    /// Host capability, also authoritative for remote clients' Settings controls.
    pub omarchy_available: bool,
    /// Requested follow preference; ineligible hosts never activate it.
    pub follow_omarchy_theme: bool,
    /// Fully resolved host colors, including custom overrides.
    pub effective_theme: uniterm_core::Theme,
    /// Last watcher/read error; transient errors preserve the last valid palette.
    pub theme_follow_error: Option<String>,
    pub theme: String,
    pub themes: Vec<String>,
    pub status: bool,
    pub status_top: bool,
    /// Current Project Tab label alignment: left, center, or right.
    pub tab_label_alignment: String,
    /// Present when the serving engine supports independent Tab minimums.
    #[serde(skip)]
    pub tab_widths: Option<TabWidths>,
    /// Present when the serving engine supports the opt-in combined Projects rail.
    #[serde(skip)]
    pub combined_projects: Option<bool>,
    /// Advertised independently of the combined Projects rail so an older host
    /// never receives an unsupported cross-Project Tab move request.
    #[serde(skip)]
    pub can_move_tabs_between_projects: bool,
    /// True when the host accepts the clone-and-open Project request.
    #[serde(skip)]
    pub can_clone_project: bool,
    /// Whether the native orchestration graph is enabled.
    pub run_graph: bool,
    pub sidebar: bool,
    pub sidebar_width: u16,
    pub file_sidebar: bool,
    pub file_sidebar_width: u16,
    pub notification_delivery: String,
    pub notification_deliveries: Vec<String>,
    pub notify_completion: bool,
    pub notification_sound: String,
    pub notification_sounds: Vec<String>,
    pub notification_sound_file: String,
    pub focus_follows_mouse: bool,
    /// Hold a Pane's screen still while a text selection is in progress.
    pub freeze_on_select: bool,
    /// Copy a drag selection to the clipboard when the mouse is released.
    pub copy_on_select: bool,
    pub confirm_close: bool,
    pub confirm_tab_close: bool,
    pub scrollback_limit: usize,
    pub restore: bool,
    /// Whether existing connectors refresh when their bundled definitions change.
    pub auto_update_connectors: bool,
    /// Install missing connectors for locally available agent CLIs.
    pub auto_install_connectors: bool,
    /// Whether unnamed Tabs follow their observed context.
    pub auto_tab_names: bool,
    pub auto_track_tasks: bool,
    /// Whether Find Tabs and Agents can be opened.
    pub switcher_enabled: bool,
    /// Maximum concurrently active native workflows and relays.
    pub guardrail_max_active_runs: u16,
    /// Maximum role Panes reserved by active native runs.
    pub guardrail_max_role_panes: u16,
    /// Maximum workflow or relay iterations captured at launch.
    pub guardrail_max_iterations: u32,
    /// Elapsed-time waiting boundary expressed in whole minutes.
    pub guardrail_max_elapsed_minutes: u64,
    /// Semicolon-separated exact Project names or stored roots.
    pub guardrail_allowed_projects: String,
    pub editor: String,
    /// Semicolon-separated `extension=command` overrides for editing.
    pub editor_rules: String,
    /// Whether Workspace approval mode survives restart.
    pub persist_auto_approve: bool,
    /// Whether complete trust dialogs for the Project root are accepted.
    pub auto_trust_projects: bool,
}
