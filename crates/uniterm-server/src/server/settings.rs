//! Validate settings before changing live state. Single-setting updates
//! keep their smaller repaint scope and their existing save acknowledgements.

use super::*;
use uniterm_proto::SettingsPatch;

fn validate_tabs(patch: &SettingsPatch) -> Result<Option<uniterm_core::TabLabelAlignment>, String> {
    let widths = patch.tab_widths;
    if [widths.tabs, widths.sub_tabs]
        .into_iter()
        .flatten()
        .any(|w| !uniterm_core::config::TAB_WIDTH_RANGE.contains(&w))
    {
        return Err("Tab minimum widths must be between 4 and 80 cells".into());
    }
    patch
        .tab_label_alignment
        .as_deref()
        .map(|value| {
            uniterm_core::TabLabelAlignment::parse(value)
                .ok_or_else(|| "Tab label alignment must be left, center, or right".to_string())
        })
        .transpose()
}

impl Server {
    pub(super) fn settings_snapshot(&self) -> uniterm_proto::SettingsSnapshot {
        uniterm_proto::SettingsSnapshot {
            inbox_retention: self.config.inbox_retention,
            omarchy_available: self.omarchy.available,
            follow_omarchy_theme: self.config.follow_omarchy_theme,
            effective_theme: self.config.theme,
            theme_follow_error: self.omarchy.error.clone(),
            theme: self.config.theme_preset.name().to_string(),
            themes: uniterm_core::ThemePreset::ALL
                .iter()
                .map(|preset| preset.name().to_string())
                .collect(),
            status: self.config.status,
            status_top: self.config.status_position == StatusPosition::Top,
            tab_label_alignment: self.config.tab_label_alignment.name().into(),
            tab_widths: Some(uniterm_proto::TabWidths {
                tabs: self.config.tab_min_width,
                sub_tabs: self.config.sub_tab_min_width,
            }),
            combined_projects: Some(self.config.combined_projects),
            can_move_tabs_between_projects: true,
            can_clone_project: true,
            run_graph: self.config.run_graph,
            sidebar: self.config.sidebar,
            sidebar_width: self.config.sidebar_width,
            file_sidebar: self.config.file_sidebar,
            file_sidebar_width: self.config.file_sidebar_width,
            notification_delivery: self.config.notifications.name().to_string(),
            notification_deliveries: uniterm_core::NotificationDelivery::ALL
                .iter()
                .map(|delivery| delivery.name().to_string())
                .collect(),
            notify_completion: self.config.notify_completion,
            notification_sound: self.config.notification_sound.name().to_string(),
            notification_sounds: uniterm_core::NotificationSound::ALL
                .iter()
                .map(|sound| sound.name().to_string())
                .collect(),
            notification_sound_file: self.config.notification_sound_file.clone(),
            focus_follows_mouse: self.config.focus_follows_mouse,
            freeze_on_select: self.config.freeze_on_select,
            copy_on_select: self.config.copy_on_select,
            confirm_close: self.config.confirm_close,
            confirm_tab_close: self.config.confirm_tab_close,
            scrollback_limit: self.config.scrollback_limit,
            restore: self.config.restore,
            auto_update_connectors: self.config.auto_update_connectors,
            auto_install_connectors: self.config.auto_install_connectors,
            persist_auto_approve: self.config.persist_auto_approve,
            auto_trust_projects: self.config.auto_trust_projects,
            auto_tab_names: self.config.auto_tab_names,
            auto_track_tasks: self.config.auto_track_tasks,
            switcher_enabled: self.config.switcher_enabled,
            guardrail_max_active_runs: self.config.guardrails.max_active_runs,
            guardrail_max_role_panes: self.config.guardrails.max_role_panes,
            guardrail_max_iterations: self.config.guardrails.max_iterations,
            guardrail_max_elapsed_minutes: self.config.guardrails.max_elapsed_seconds / 60,
            guardrail_allowed_projects: self.config.guardrail_allowed_projects_text(),
            editor: self.config.editor.clone(),
            editor_rules: self.config.editor_rules_text(),
        }
    }

    fn save_settings(&mut self, token: Token) {
        self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
            client: token.0 as u64,
            text: self.config.to_text(),
        });
    }

    fn recheck_trusted_projects(&mut self, reg: &Registry) {
        let panes: Vec<_> = self.panes.keys().copied().collect();
        for pane in panes {
            self.maybe_auto_approve(reg, pane);
        }
    }

    fn apply_tab_widths(&mut self, widths: uniterm_proto::TabWidthPatch) -> bool {
        let tabs = widths.tabs.unwrap_or(self.config.tab_min_width);
        let sub_tabs = widths.sub_tabs.unwrap_or(self.config.sub_tab_min_width);
        let root_changed = tabs != self.config.tab_min_width;
        let stack_changed = sub_tabs != self.config.sub_tab_min_width;
        if !root_changed && !stack_changed {
            return false;
        }
        self.config.tab_min_width = tabs;
        self.config.sub_tab_min_width = sub_tabs;
        if self.today.is_some() || !self.config.status {
            // Wait until both strips have real geometry again.
            self.tab_scroll_follow_active = true;
        } else {
            if root_changed {
                self.tab_scroll = self.tab_bar_layout(true).scroll;
            }
            if stack_changed {
                self.stack_scroll = self.stack_tab_layout(true).scroll;
            }
        }
        true
    }

    pub(super) fn reply_settings(
        &mut self,
        reg: &Registry,
        token: Token,
        saved: bool,
        error: Option<String>,
    ) {
        let frame = self.settings_snapshot().encode_reply(saved, error);
        if let Some(client) = self.clients.get_mut(&token) {
            client.queue(&frame);
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    pub(super) fn apply_settings(&mut self, reg: &Registry, token: Token, patch: SettingsPatch) {
        let alignment = match validate_tabs(&patch) {
            Ok(value) => value,
            Err(error) => return self.reply_settings(reg, token, false, Some(error)),
        };
        if self.apply_host_preference(reg, token, &patch)
            || self.apply_local_preference(reg, token, &patch, alignment)
        {
            return;
        }
        if patch.editor.is_some() || patch.editor_rules.is_some() {
            return self.validate_editor_settings(reg, token, patch);
        }
        let selectors = match patch
            .guardrail_allowed_projects
            .as_deref()
            .map(Config::parse_guardrail_allowed_projects)
            .transpose()
        {
            Ok(value) => value,
            Err(error) => return self.reply_settings(reg, token, false, Some(error)),
        };
        let previous_focus_follows_mouse = self.config.focus_follows_mouse;
        let previous_auto_trust_projects = self.config.auto_trust_projects;
        let previous_persist_auto_approve = self.config.persist_auto_approve;
        let previous_combined_projects = self.config.combined_projects;
        let widths_changed = self.apply_layout_preferences(reg, &patch, alignment);
        self.apply_input_preferences(&patch);
        self.apply_agent_preferences(&patch, selectors);
        if self.file_manager_visible() {
            self.sync_file_manager(false);
        } else {
            self.files.focused = false;
            self.stop_file_watches();
        }
        self.relayout();
        self.full_repaint_all(reg);
        if widths_changed
            || self.config.focus_follows_mouse != previous_focus_follows_mouse
            || self.config.auto_trust_projects != previous_auto_trust_projects
            || self.config.persist_auto_approve != previous_persist_auto_approve
            || self.config.combined_projects != previous_combined_projects
        {
            self.broadcast_settings(reg);
        }
        if self.config.auto_trust_projects && !previous_auto_trust_projects {
            self.recheck_trusted_projects(reg);
        }
        self.save_settings(token);
    }

    fn apply_host_preference(
        &mut self,
        reg: &Registry,
        token: Token,
        patch: &SettingsPatch,
    ) -> bool {
        if let Some(enabled) = patch.follow_omarchy_theme {
            if !self.omarchy.available {
                self.reply_settings(
                    reg,
                    token,
                    false,
                    Some("Theme following is available only on Omarchy hosts".into()),
                );
                return true;
            }
            if *patch
                == (SettingsPatch {
                    follow_omarchy_theme: Some(enabled),
                    ..Default::default()
                })
            {
                if self.config.follow_omarchy_theme == enabled {
                    self.reply_settings(reg, token, true, None);
                } else {
                    self.set_theme_following(reg, enabled);
                    self.save_settings(token);
                }
                return true;
            }
            if patch.editor.is_some() || patch.editor_rules.is_some() {
                self.reply_settings(
                    reg,
                    token,
                    false,
                    Some("Change editor settings and theme following separately".into()),
                );
                return true;
            }
        }
        // This policy changes no geometry. A repeated value must not redraw or
        // re-inspect dialogs; Settings still gets the normal saved reply.
        if let Some(enabled) = patch.auto_trust_projects {
            if *patch
                == (SettingsPatch {
                    auto_trust_projects: Some(enabled),
                    ..Default::default()
                })
            {
                let changed = self.config.auto_trust_projects != enabled;
                self.config.auto_trust_projects = enabled;
                if changed {
                    self.broadcast_settings(reg);
                    if enabled {
                        self.recheck_trusted_projects(reg);
                    }
                }
                self.save_settings(token);
                return true;
            }
        }
        false
    }

    fn apply_local_preference(
        &mut self,
        reg: &Registry,
        token: Token,
        patch: &SettingsPatch,
        tab_label_alignment: Option<uniterm_core::TabLabelAlignment>,
    ) -> bool {
        let widths = patch.tab_widths;
        // Combined Projects is a client-driven presentation preference; toggling it
        // changes no terminal geometry and an unchanged value emits no repaint.
        if let Some(enabled) = patch.combined_projects {
            if *patch
                == (SettingsPatch {
                    combined_projects: Some(enabled),
                    ..Default::default()
                })
            {
                if self.config.combined_projects == enabled {
                    self.reply_settings(reg, token, true, None);
                    return true;
                }
                self.config.combined_projects = enabled;
                // The footer changes even before another host is known.
                let mut changed = Vec::new();
                for (&client_token, client) in &mut self.clients {
                    if !client.remote && client.attached && client.direct.is_none() {
                        if !enabled {
                            client.combined_projects = None;
                            client.combined_project_scroll = 0;
                        }
                        changed.push(client_token);
                    }
                }
                if self.sidebar_width() > 0 {
                    for client_token in changed {
                        self.repaint_chrome_client(reg, client_token);
                    }
                }
                self.broadcast_settings(reg);
                self.save_settings(token);
                return true;
            }
        }
        if let Some(retention) = patch.inbox_retention {
            if *patch
                == (SettingsPatch {
                    inbox_retention: Some(retention),
                    ..Default::default()
                })
            {
                if retention != self.config.inbox_retention {
                    self.set_inbox_retention(retention);
                }
                // A previous save may have failed after the running board adopted this value.
                self.save_settings(token);
                return true;
            }
        }
        // Tab strip edits affect chrome only. Follow focus once on a width change.
        if (patch.tab_label_alignment.is_some() || widths != Default::default())
            && *patch
                == (SettingsPatch {
                    tab_label_alignment: patch.tab_label_alignment.clone(),
                    tab_widths: widths,
                    ..Default::default()
                })
        {
            let width_changed = self.apply_tab_widths(widths);
            let alignment = tab_label_alignment.unwrap_or(self.config.tab_label_alignment);
            if width_changed || alignment != self.config.tab_label_alignment {
                self.config.tab_label_alignment = alignment;
                self.repaint_visible_chrome(reg);
                self.broadcast_settings(reg);
            }
            self.save_settings(token);
            return true;
        }
        if (patch.sidebar_width.is_some() || patch.file_sidebar_width.is_some())
            && *patch
                == (SettingsPatch {
                    sidebar_width: patch.sidebar_width,
                    file_sidebar_width: patch.file_sidebar_width,
                    ..Default::default()
                })
        {
            self.apply_sidebar_width_settings(
                reg,
                token,
                patch.sidebar_width,
                patch.file_sidebar_width,
                true,
            );
            return true;
        }
        false
    }

    fn validate_editor_settings(&mut self, reg: &Registry, token: Token, mut patch: SettingsPatch) {
        let editor = patch
            .editor
            .take()
            .unwrap_or_else(|| self.config.editor.clone())
            .trim()
            .to_string();
        if editor.is_empty() {
            self.reply_settings(
                reg,
                token,
                false,
                Some("Default editor command cannot be empty".into()),
            );
            return;
        }
        let editor_rules = match patch.editor_rules.take() {
            Some(value) => match Config::parse_editor_rules(&value) {
                Ok(rules) => rules,
                Err(error) => {
                    self.reply_settings(reg, token, false, Some(error));
                    return;
                }
            },
            None => self.config.editor_rules.clone(),
        };
        self.agents
            .send(uniterm_proto::CoreToAgent::EditorSettingsValidate {
                client: token.0 as u64,
                editor,
                editor_rules,
            });
    }

    fn apply_layout_preferences(
        &mut self,
        reg: &Registry,
        patch: &SettingsPatch,
        tab_label_alignment: Option<uniterm_core::TabLabelAlignment>,
    ) -> bool {
        if let Some(enabled) = patch.follow_omarchy_theme {
            if patch.theme.is_none() {
                self.set_theme_following(reg, enabled);
            }
        }
        if let Some(retention) = patch.inbox_retention {
            self.set_inbox_retention(retention);
        }
        if let Some(alignment) = tab_label_alignment {
            self.config.tab_label_alignment = alignment;
        }
        if let Some(theme) = &patch.theme {
            self.config.follow_omarchy_theme = false;
            self.configure_theme_watcher();
            let old = self.config.theme;
            self.config.select_theme(theme);
            self.omarchy.manual_theme = Some(self.config.theme);
            let selected = self.config.theme;
            self.config.theme = old;
            self.apply_effective_theme(reg, selected);
            self.broadcast_settings(reg);
        }
        if let Some(status) = patch.status {
            self.config.status = status;
        }
        if let Some(top) = patch.status_top {
            self.config.status_position = if top {
                StatusPosition::Top
            } else {
                StatusPosition::Bottom
            };
        }
        if let Some(enabled) = patch.run_graph {
            self.config.run_graph = enabled;
            if !enabled && self.today.as_ref().is_some_and(|view| view.graph.is_some()) {
                self.close_today();
            }
        }
        if let Some(sidebar) = patch.sidebar {
            self.config.sidebar = sidebar;
        }
        if let Some(width) = patch.sidebar_width {
            self.config.sidebar_width = width.clamp(16, 40);
        }
        if let Some(sidebar) = patch.file_sidebar {
            self.config.file_sidebar = sidebar;
        }
        if let Some(width) = patch.file_sidebar_width {
            self.config.file_sidebar_width = width.clamp(22, 52);
        }
        self.apply_tab_widths(patch.tab_widths)
    }
    fn apply_input_preferences(&mut self, patch: &SettingsPatch) {
        if let Some(delivery) = &patch.notification_delivery {
            self.config.notifications = uniterm_core::NotificationDelivery::parse(delivery);
            if self.config.notifications == uniterm_core::NotificationDelivery::Off {
                self.pending_notifications.clear();
                self.notification = None;
            }
        }
        if let Some(completion) = patch.notify_completion {
            self.config.notify_completion = completion;
        }
        if let Some(sound) = &patch.notification_sound {
            self.config.notification_sound = uniterm_core::NotificationSound::parse(sound);
        }
        if let Some(file) = &patch.notification_sound_file {
            self.config.notification_sound_file = file.trim().to_string();
        }
        if let Some(enabled) = patch.combined_projects {
            self.config.combined_projects = enabled;
            if !enabled {
                for client in self.clients.values_mut() {
                    if !client.remote {
                        client.combined_projects = None;
                        client.combined_project_scroll = 0;
                    }
                }
            }
        }
        if let Some(focus) = patch.focus_follows_mouse {
            self.config.focus_follows_mouse = focus;
        }
        if let Some(freeze) = patch.freeze_on_select {
            self.config.freeze_on_select = freeze;
        }
        if let Some(copy) = patch.copy_on_select {
            self.config.copy_on_select = copy;
        }
        if let Some(confirm) = patch.confirm_close {
            self.config.confirm_close = confirm;
        }
        if let Some(confirm) = patch.confirm_tab_close {
            self.config.confirm_tab_close = confirm;
        }
        if let Some(limit) = patch.scrollback_limit {
            self.config.scrollback_limit = limit.clamp(100, 1_000_000);
            for pane in self.panes.values_mut() {
                pane.term.set_scrollback_limit(self.config.scrollback_limit);
            }
        }
    }
    fn apply_agent_preferences(
        &mut self,
        patch: &SettingsPatch,
        guardrail_allowed_projects: Option<Vec<String>>,
    ) {
        if let Some(enabled) = patch.auto_trust_projects {
            self.config.auto_trust_projects = enabled;
        }
        if let Some(enabled) = patch.persist_auto_approve {
            self.config.persist_auto_approve = enabled;
        }
        if let Some(enabled) = patch.auto_update_connectors {
            self.config.auto_update_connectors = enabled;
        }
        if let Some(enabled) = patch.auto_track_tasks {
            if self.config.auto_track_tasks != enabled {
                self.agents
                    .send(uniterm_proto::CoreToAgent::TaskTrackingSet { enabled });
                self.config.auto_track_tasks = enabled;
            }
        }
        if let Some(enabled) = patch.auto_tab_names {
            if enabled && !self.config.auto_tab_names {
                for (&pane, current) in &self.panes {
                    if let Some(pid) = current.foreground_pid {
                        self.agents
                            .send(uniterm_proto::CoreToAgent::PaneProcessName { pane, pid });
                    }
                }
            }
            self.config.auto_tab_names = enabled;
            for pane in self.panes.values_mut() {
                pane.auto_name_enabled = enabled;
                if !enabled {
                    pane.process_name_probe = None;
                }
            }
        }
        if let Some(enabled) = patch.switcher_enabled {
            self.config.switcher_enabled = enabled;
        }
        if let Some(enabled) = patch.auto_install_connectors {
            self.config.auto_install_connectors = enabled;
        }
        if let Some(restore) = patch.restore {
            self.config.restore = restore;
        }
        if let Some(limit) = patch.guardrail_max_active_runs {
            self.config.guardrails.max_active_runs =
                limit.clamp(1, uniterm_core::GUARDRAIL_MAX_ACTIVE_RUNS);
        }
        if let Some(limit) = patch.guardrail_max_role_panes {
            self.config.guardrails.max_role_panes =
                limit.clamp(1, uniterm_core::GUARDRAIL_MAX_ROLE_PANES);
        }
        if let Some(limit) = patch.guardrail_max_iterations {
            self.config.guardrails.max_iterations =
                limit.clamp(1, uniterm_core::GUARDRAIL_MAX_ITERATIONS);
        }
        if let Some(minutes) = patch.guardrail_max_elapsed_minutes {
            let max_minutes = uniterm_core::GUARDRAIL_MAX_ELAPSED_SECONDS / 60;
            self.config.guardrails.max_elapsed_seconds = minutes.clamp(1, max_minutes) * 60;
        }
        if let Some(selectors) = guardrail_allowed_projects {
            self.config.guardrail_allowed_projects = selectors;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_validation_accepts_edges_and_rejects_invalid_mixed_patches() {
        let mut patch = SettingsPatch::default();
        assert_eq!(validate_tabs(&patch), Ok(None));
        patch.tab_widths.tabs = Some(4);
        patch.tab_widths.sub_tabs = Some(80);
        patch.tab_label_alignment = Some("right".into());
        assert_eq!(
            validate_tabs(&patch),
            Ok(Some(uniterm_core::TabLabelAlignment::Right))
        );
        patch.tab_widths.tabs = Some(3);
        assert!(validate_tabs(&patch).is_err());
        patch.tab_widths.tabs = None;
        patch.tab_widths.sub_tabs = Some(81);
        assert!(validate_tabs(&patch).is_err());
        patch.tab_widths.sub_tabs = None;
        patch.tab_label_alignment = Some("bogus".into());
        assert!(validate_tabs(&patch).is_err());
    }
}
