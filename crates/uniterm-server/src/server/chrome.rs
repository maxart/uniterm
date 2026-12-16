//! Chrome geometry and painting: the status line, sidebars, the overview,
//! notifications, and the repaint paths that push them to clients.
//!
//! Everything here is damage-driven; nothing redraws on a timer.

use super::projects::{AgentAttention, TabMarker};
use super::*;

const MACHINE_TABS: [&str; 2] = ["Local", "Servers"];

impl AgentAttention {
    fn project_badge(self) -> String {
        let mut badge = if self.waiting > 0 {
            format!(" !{}", self.waiting)
        } else {
            String::new()
        };
        if self.completed {
            badge.push_str(" ●");
        }
        badge
    }
}

/// Keep the Project's badges visible even when its name overflows the rail.
fn project_name_with_attention(name: &str, badge: &str, width: usize) -> String {
    let name = sanitize_chrome_text(name, 256);
    if badge.is_empty() || name.width() + badge.width() <= width {
        return name + badge;
    }
    chrome::unpadded_label(
        &name,
        width.saturating_sub(badge.width()),
        uniterm_core::TabLabelAlignment::Left,
    ) + badge
}

/// Root and stack slots share the same padding and keep their ordinal beside an alert.
pub(super) fn numbered_tab_label(
    ordinal: usize,
    name: Option<&str>,
    marker: Option<TabMarker>,
    width: usize,
    alignment: uniterm_core::TabLabelAlignment,
) -> String {
    let mut label = ordinal.to_string();
    if let Some(marker) = marker {
        let inner = width.saturating_sub(2 * usize::from(width >= 5));
        let glyph = marker.glyph();
        let compact_width = 1 + label.width();
        if inner <= compact_width {
            let compact = if width >= compact_width {
                format!("{glyph}{label}")
            } else {
                glyph.to_string()
            };
            return if inner >= compact.width() {
                chrome::project_tab_label(&compact, width, alignment)
            } else {
                chrome::unpadded_label(&compact, width, alignment)
            };
        }
        label = format!("{glyph} {label}");
        if label.width() == inner {
            return chrome::project_tab_label(&label, width, alignment);
        }
    }
    if let Some(name) = name {
        label.push(':');
        label.push_str(&sanitize_chrome_text(name, 512));
    }
    chrome::project_tab_label(&label, width, alignment)
}

/// Pre-resolved badge appearance for one host entry so sidebar repaints do no
/// color string parsing or contrast math on the hot render path.
pub(super) struct ResolvedBadge {
    pub(super) icon: String,
    pub(super) icon_width: usize,
    pub(super) host_label: String,
    pub(super) unselected_icon_style: String,
    pub(super) selected_icon_style: String,
}

impl ResolvedBadge {
    fn from_badge(badge: &uniterm_proto::CombinedServerBadge, theme: &uniterm_core::Theme) -> Self {
        let icon = badge.icon.as_deref().unwrap_or(if badge.local {
            uniterm_core::machine::DEFAULT_LOCAL_ICON
        } else {
            uniterm_core::machine::DEFAULT_REMOTE_ICON
        });
        let safe_icon = sanitize_chrome_text(icon, 32);
        let icon_width = safe_icon.width();
        let raw_color = if badge.local && badge.color.is_none() {
            theme.muted
        } else {
            uniterm_core::machine::resolve_server_color(badge.color.as_deref(), theme)
        };
        let selected_fg = uniterm_core::machine::contrasting_badge_fg(
            raw_color,
            theme.selection_bg,
            theme.status_active_fg,
        );
        Self {
            icon: safe_icon,
            icon_width,
            host_label: sanitize_chrome_text(&badge.label, 128),
            unselected_icon_style: format!("\x1b[0;{};49m", raw_color.sgr_fg()),
            selected_icon_style: format!(
                "\x1b[0;1;{};{}m",
                selected_fg.sgr_fg(),
                theme.selection_bg.sgr_bg()
            ),
        }
    }
}

/// Attachment-local combined Projects view paired with theme-resolved badges.
pub(super) struct CombinedProjectsState {
    pub(super) view: uniterm_proto::CombinedProjectsView,
    pub(super) current: ResolvedBadge,
    pub(super) before: Vec<ResolvedBadge>,
    pub(super) after: Vec<ResolvedBadge>,
}

impl CombinedProjectsState {
    pub(super) fn new(
        view: uniterm_proto::CombinedProjectsView,
        theme: &uniterm_core::Theme,
    ) -> Self {
        let current = ResolvedBadge::from_badge(&view.current, theme);
        let before = view
            .before
            .iter()
            .map(|entry| ResolvedBadge::from_badge(&entry.badge, theme))
            .collect();
        let after = view
            .after
            .iter()
            .map(|entry| ResolvedBadge::from_badge(&entry.badge, theme))
            .collect();
        Self {
            view,
            current,
            before,
            after,
        }
    }

    pub(super) fn recompute_styles(&mut self, theme: &uniterm_core::Theme) {
        self.current = ResolvedBadge::from_badge(&self.view.current, theme);
        self.before = self
            .view
            .before
            .iter()
            .map(|entry| ResolvedBadge::from_badge(&entry.badge, theme))
            .collect();
        self.after = self
            .view
            .after
            .iter()
            .map(|entry| ResolvedBadge::from_badge(&entry.badge, theme))
            .collect();
    }
}

/// One attachment's combined rail and its scroll offset, or the shared rail.
pub(super) type Rail<'a> = Option<(&'a CombinedProjectsState, usize)>;

/// Resolved item in the left Projects rail for either normal or combined mode.
pub(super) enum SidebarProjectItem<'a> {
    Current(&'a Project),
    External(&'a uniterm_proto::CombinedProjectEntry, &'a ResolvedBadge),
}

/// Full and chrome repaints share one encoded frame per visible connection type.
/// Clients with a moving label or an opt-in combined Projects rail get their own
/// attachment-local frame without disturbing peers.
#[derive(Default)]
pub(super) struct WorkspaceFrames {
    shared: [Vec<u8>; 2],
    revealed: HashMap<Token, Vec<u8>>,
}

impl WorkspaceFrames {
    pub(super) fn for_client(&self, token: Token, remote: bool) -> &[u8] {
        self.revealed
            .get(&token)
            .unwrap_or(&self.shared[usize::from(remote)])
    }
}

/// Shared ANSI chrome for right panels; an embedded PTY owns its content cells.
pub(super) struct RightPanelChrome {
    pub(super) layout: chrome::RightPanelLayout,
    border: String,
    heading: String,
    button: String,
}

impl RightPanelChrome {
    pub(super) fn new(layout: chrome::RightPanelLayout, theme: &uniterm_core::Theme) -> Self {
        Self {
            layout,
            border: format!("\x1b[0;{};49m", theme.divider.sgr_fg()),
            heading: format!("\x1b[0;1;{};49m", theme.muted.sgr_fg()),
            button: footer_button_style(theme),
        }
    }

    /// A slow terminal may display any prefix of the output. Paint only
    /// unoccupied rows here, never blank a heading, card or button first.
    pub(super) fn frame(&self, ops: &mut Vec<u8>) {
        for y in self.layout.area.y..self.layout.content.y {
            if Some(y) != self.layout.heading_row() {
                self.blank_rows(ops, y..y + 1);
            }
        }
        if self.layout.footer.h == 2 {
            self.border(ops, self.layout.footer.y + 1);
        }
    }

    pub(super) fn blank_rows(&self, ops: &mut Vec<u8>, rows: std::ops::Range<u16>) {
        for y in rows {
            self.border(ops, y);
            ops.extend_from_slice(b"\x1b[0;39;49m");
            ops.extend(std::iter::repeat_n(b' ', self.layout.content.w as usize));
        }
    }

    fn card_gaps(&self, ops: &mut Vec<u8>, slots: &[chrome::CardSlot]) {
        let mut y = self.layout.content.y;
        for slot in slots {
            self.blank_rows(ops, y..slot.rect.y);
            y = slot.rect.bottom();
        }
        self.blank_rows(ops, y..self.layout.content.bottom());
    }

    pub(super) fn border(&self, ops: &mut Vec<u8>, y: u16) {
        let Some(divider) = self.layout.divider() else {
            return;
        };
        ops.extend_from_slice(
            format!(
                "\x1b[{};{}H{}\u{2502}",
                y + 1,
                divider.rect.x + 1,
                self.border
            )
            .as_bytes(),
        );
    }

    pub(super) fn row(&self, ops: &mut Vec<u8>, y: u16, text: &str, style: &str) {
        if self.layout.area.w == 0 || y < self.layout.area.y || y >= self.layout.area.bottom() {
            return;
        }
        self.border(ops, y);
        let fitted = fit_cell_text(
            &sanitize_chrome_text(text, 4096),
            self.layout.content.w as usize,
        );
        ops.extend_from_slice(style.as_bytes());
        ops.extend_from_slice(fitted.as_bytes());
    }

    pub(super) fn heading(&self, ops: &mut Vec<u8>, text: &str) {
        if let Some(y) = self.layout.heading_row() {
            self.row(ops, y, text, &self.heading);
        }
    }

    fn heading_with_control(
        &self,
        ops: &mut Vec<u8>,
        text: &str,
        (x, _, label): (u16, u16, &str),
        theme: &uniterm_core::Theme,
    ) {
        let Some(y) = self.layout.heading_row() else {
            return;
        };
        self.border(ops, y);
        let width = x.saturating_sub(self.layout.content.x) as usize;
        let heading = fit_cell_text(&sanitize_chrome_text(text, 4096), width);
        ops.extend_from_slice(self.heading.as_bytes());
        ops.extend_from_slice(heading.as_bytes());
        ops.extend_from_slice(format!("\x1b[0;{};49m{label} ", theme.muted.sgr_fg()).as_bytes());
    }

    pub(super) fn footer_divider(&self, ops: &mut Vec<u8>) {
        if self.layout.footer.h >= 2 {
            self.row(
                ops,
                self.layout.footer.y,
                &"\u{2500}".repeat(self.layout.footer.w as usize),
                &self.border,
            );
        }
    }

    pub(super) fn footer_button(&self, ops: &mut Vec<u8>, rect: Rect, label: &str) {
        paint_footer_button(ops, rect, label, &self.button);
    }
}

fn footer_button_style(theme: &uniterm_core::Theme) -> String {
    format!(
        "\x1b[0;1;{};{}m",
        theme.foreground.sgr_fg(),
        theme.status_bg.sgr_bg()
    )
}

fn paint_footer_button(ops: &mut Vec<u8>, rect: Rect, label: &str, style: &str) {
    let fitted = fit_centered_button_label(label, usize::from(rect.w));
    ops.extend_from_slice(format!("\x1b[{};{}H{style}{fitted}", rect.y + 1, rect.x + 1).as_bytes());
}

impl Server {
    pub(super) fn render_session_template(&self, template: &str) -> Option<String> {
        let window = self.windows.get(self.active_window)?;
        let pane = self.panes.get(&window.active)?;
        let project = self
            .projects
            .iter()
            .find(|project| project.id == self.active_project)?;
        let tabs = self.project_window_indices(self.active_project);
        let tab_index = tabs
            .iter()
            .position(|index| *index == self.active_window)
            .unwrap_or(0);
        let tab = self
            .effective_tab_name(self.active_window)
            .unwrap_or_else(|| (tab_index + 1).to_string());
        let pane_id = window.active.0.to_string();
        let agent = pane.agent.as_ref().map_or("", |agent| agent.id.as_str());
        let status = pane.agent.as_ref().map_or("", |agent| agent.status.label());
        let zoom = if window.zoomed.is_some() { "ZOOM" } else { "" };
        render_named_template(template, |token| match token {
            "hostname" => Some(self.hostname.as_str()),
            "workspace" => Some(self.name.as_str()),
            "project" => Some(project.name.as_str()),
            "tab" => Some(tab.as_str()),
            "pane" => Some(pane_id.as_str()),
            "terminal_title" => Some(pane.term.terminal_title()),
            "agent" => Some(agent),
            "agent_status" => Some(status),
            "zoom" => Some(zoom),
            _ => None,
        })
    }

    pub(super) fn window_title(&self) -> Option<String> {
        (!self.config.window_title.is_empty())
            .then(|| self.render_session_template(&self.config.window_title))
            .flatten()
            .map(|title| sanitize_chrome_text(&title, 512))
    }

    pub(super) fn status_right_text(&self) -> String {
        self.render_session_template(&self.config.status_right)
            .map(|text| sanitize_chrome_text(text.trim(), 48))
            .unwrap_or_default()
    }

    pub(super) fn status_right_rect(&self) -> Option<Rect> {
        if self.today.is_some() {
            return None;
        }
        let (_, row) = self.chrome_area();
        let row = row?;
        let text = self.status_right_text();
        let width = u16::try_from(text.width()).ok()?.min(48);
        if width == 0 {
            return None;
        }
        let left = self.workspace_button_width().saturating_add(1);
        let right = self.cols.saturating_sub(self.observatory_width());
        let x = right.saturating_sub(width);
        (x.saturating_sub(left) >= self.config.tab_min_width.saturating_add(3))
            .then_some(Rect::new(x, row, width, 1))
    }

    pub(super) fn workspace_button(&self) -> String {
        let width = usize::from(self.workspace_button_width());
        if width < 3 {
            return fit_cell_text("\u{25BE}", width);
        }
        let name = if self.storage_error().is_some() {
            format!("! {}", self.name)
        } else {
            self.name.clone()
        };
        format!(
            " {}\u{25BE} ",
            fit_cell_text(&name, width.saturating_sub(3))
        )
    }

    /// Width of the colored Workspace button. The following cell continues
    /// the Projects rail divider through the status row.
    pub(super) fn workspace_button_width(&self) -> u16 {
        let sidebar = self.sidebar_width();
        if sidebar > 0 {
            sidebar.saturating_sub(1)
        } else {
            // A long Workspace name must leave room to browse its Tabs when
            // there is no Projects rail to constrain the button.
            let available = self.cols.saturating_sub(self.observatory_width());
            u16::try_from(self.name.width().saturating_add(4))
                .unwrap_or(u16::MAX)
                .min(available / 2)
        }
    }

    pub(super) fn tab_bar_layout(&self, follow_active: bool) -> chrome::TabBarLayout {
        if self.today.is_some() {
            return chrome::TabBarLayout::default();
        }
        let (_, status_row) = self.chrome_area();
        let Some(row) = status_row else {
            return chrome::TabBarLayout::default();
        };
        let x = self
            .workspace_button_width()
            .saturating_add(1)
            .min(self.cols);
        let right = self
            .status_right_rect()
            .map_or_else(
                || self.cols.saturating_sub(self.observatory_width()),
                |rect| rect.x,
            )
            .max(x);
        let area = Rect::new(x, row, right.saturating_sub(x), 1);
        let tabs = self.root_tabs();
        let root = self.stack_root(self.active_window);
        let active = tabs.iter().position(|window| *window == root).unwrap_or(0);
        chrome::tab_bar_layout(
            area,
            tabs.len(),
            active,
            self.tab_scroll,
            follow_active,
            self.config.tab_min_width,
        )
    }

    pub(super) fn observatory_tab_slots(&self) -> Vec<(ObservatoryTab, Rect, &'static str)> {
        let width = self.observatory_width();
        let (_, status_row) = self.chrome_area();
        let Some(row) = status_row.filter(|_| width > 0) else {
            return Vec::new();
        };
        let tabs = ObservatoryTab::ALL
            .into_iter()
            .zip(ObservatoryTab::LABELS)
            .filter(|(tab, _)| *tab != ObservatoryTab::Overwatch || self.overwatch.enabled);
        let content_width = width.saturating_sub(1);
        let area = Rect::new(
            self.cols.saturating_sub(width).saturating_add(1),
            row,
            content_width,
            1,
        );
        let slots = chrome::tab_strip_slots(area, tabs.clone().count());
        tabs.zip(slots)
            .map(|((tab, label), rect)| (tab, rect, label))
            .collect()
    }

    pub(super) fn observatory_agent_action_slots(
        &self,
    ) -> Vec<(uniterm_proto::ChromeAction, Rect, &'static str)> {
        let actions = [
            (uniterm_proto::ChromeAction::NewTask, "New Task"),
            (uniterm_proto::ChromeAction::Tasks, "Tasks..."),
            (uniterm_proto::ChromeAction::Config, "Config"),
        ];
        actions
            .into_iter()
            .zip(self.right_panel_layout(2).footer_buttons(actions.len()))
            .map(|((action, label), rect)| (action, rect, label))
            .collect()
    }

    /// Geometry shared by every Observatory host, including embedded terminals.
    pub(super) fn right_panel_layout(&self, footer_rows: u16) -> chrome::RightPanelLayout {
        let area = self.sidebar_area();
        let width = self.observatory_width();
        chrome::RightPanelLayout::new(
            Rect::new(self.cols.saturating_sub(width), area.y, width, area.h),
            footer_rows,
        )
    }

    /// Vertical bounds shared by both sidebars, excluding only the main bar.
    /// Child tabs consume space inside the center content, never in either rail.
    pub(super) fn sidebar_area(&self) -> Rect {
        let visible = self.config.status && self.rows >= 2;
        let y = u16::from(visible && self.config.status_position == StatusPosition::Top);
        Rect::new(0, y, self.cols, self.rows - u16::from(visible))
    }

    /// Main content before reserving its optional Scrolling-layout scrollbar.
    pub(super) fn content_area(&self) -> (Rect, Option<u16>) {
        let mut area = self.sidebar_area();
        area.x = self.sidebar_width();
        area.w = self
            .cols
            .saturating_sub(area.x)
            .saturating_sub(self.observatory_width())
            .max(1);
        if !self.config.status || self.rows < 2 {
            return (area, None);
        }
        if self.rows >= 4 && !self.stack_tabs().is_empty() {
            area.h -= 1;
            if self.config.status_position == StatusPosition::Top {
                area.y += 1;
            }
        }
        let status_row = if self.config.status_position == StatusPosition::Top {
            0
        } else {
            self.rows - 1
        };
        (area, Some(status_row))
    }

    /// Pane cells exclude all content controls while sidebar geometry stays fixed.
    pub(super) fn chrome_area(&self) -> (Rect, Option<u16>) {
        let (mut area, row) = self.content_area();
        if self.scrolling_bar_area(area).is_some() {
            area.h -= 1;
        }
        (area, row)
    }

    pub(super) fn sidebar_width(&self) -> u16 {
        if !self.config.sidebar || self.cols < 72 || self.rows < 8 {
            return 0;
        }
        // Honor the saved width on compact terminals too. A visible right rail
        // retains at least 22 cells and the center retains 40; without it the
        // established 48-cell center minimum remains in force.
        let reserved = if self.config.file_sidebar && self.cols >= 88 {
            62
        } else {
            48
        };
        self.config
            .sidebar_width
            .clamp(16, 40)
            .min(self.cols.saturating_sub(reserved))
    }

    pub(super) fn observatory_width(&self) -> u16 {
        if !self.config.file_sidebar {
            return 0;
        }
        self.observatory_width_when_visible()
    }

    /// Hidden terminal hosts need the same available width before the rail opens.
    pub(super) fn observatory_width_when_visible(&self) -> u16 {
        if self.cols < 88 || self.rows < 8 {
            return 0;
        }
        let left = self.sidebar_width();
        let available = self.cols.saturating_sub(left);
        self.config
            .file_sidebar_width
            .clamp(22, 52)
            .min(available.saturating_sub(40))
    }

    pub(super) fn file_sidebar_rows(&self, area: Rect) -> FileSidebarRows {
        file_sidebar_rows_for(
            area,
            self.files
                .git_stats()
                .is_some_and(|stats| stats.has_changes()),
        )
    }

    pub(super) fn sync_file_viewport(&mut self) {
        if !self.file_manager_visible() {
            return;
        }
        let area = self.sidebar_area();
        let capacity = self.file_sidebar_rows(area).capacity();
        self.files.sync_viewport(capacity);
    }

    pub(super) fn sync_chrome_viewports(&mut self) {
        if self.sidebar_width() > 0 {
            self.project_scroll = self.project_slots().first().map_or(0, |slot| slot.item);
            let area = self.sidebar_area();
            let start = self.sidebar_project_start();
            let end = area.bottom();
            let own_len = self.projects.len();
            for client in self.clients.values_mut() {
                if let Some(combined) = &client.combined_projects {
                    let total = combined.view.before.len() + own_len + combined.view.after.len();
                    client.combined_project_scroll = chrome::project_card_slots(
                        start,
                        end,
                        total,
                        client.combined_project_scroll,
                    )
                    .first()
                    .map_or(0, |slot| slot.item);
                }
            }
        }
        if self.observatory_width() > 0 {
            let agents = self.observatory_agent_entries();
            let agent_index = ObservatoryTab::Agents.index();
            self.observatory_scroll[agent_index] = self
                .observatory_agent_slots(agents.len())
                .first()
                .map_or(0, |slot| slot.item);
            let servers = self.observatory_dev_server_entries();
            let web_index = ObservatoryTab::WebServers.index();
            self.observatory_scroll[web_index] = self
                .observatory_web_slots(servers.len())
                .first()
                .map_or(0, |slot| slot.item);
        }
        if self.today.is_none() && self.config.status {
            let tabs = self.tab_bar_layout(self.tab_scroll_follow_active);
            self.tab_scroll = tabs.scroll;
            self.stack_scroll = self.stack_tab_layout(self.tab_scroll_follow_active).scroll;
            self.tab_scroll_follow_active = false;
        }
    }

    pub(super) fn sidebar_project_start(&self) -> u16 {
        chrome::sidebar_content_start(self.sidebar_area().y)
    }

    /// An SSH attachment brings its own preference. Locally the setting is
    /// authoritative even before any other host has supplied Project cards.
    fn machine_navigation_area(&self, remote: bool, combined: bool) -> Rect {
        let area = self.sidebar_area();
        let h = u16::from(area.h > 0 && !combined && (remote || !self.config.combined_projects));
        Rect::new(
            0,
            area.bottom() - h,
            self.sidebar_width().saturating_sub(1),
            h,
        )
    }

    /// Resolve a selector click with the same attachment and slots as paint.
    /// Only a Servers click needs a client-side picker. Older clients ignore
    /// this trailer and still receive the ordinary Servers dialog command.
    pub(super) fn machine_navigation_click(
        &mut self,
        reg: &Registry,
        token: Token,
        x: u16,
        y: u16,
    ) -> bool {
        let Some(client) = self.clients.get(&token) else {
            return false;
        };
        let area = self.machine_navigation_area(client.remote, client.combined_projects.is_some());
        if !area.contains(x, y) {
            return false;
        }
        let tabs = chrome::tab_strip_slots(area, MACHINE_TABS.len());
        let [local, _] = tabs.as_slice() else {
            return false;
        };
        let local = *local;
        if local.contains(x, y) {
            self.request_machine_navigation(reg, token, true);
        } else {
            let top = self.sidebar_area().y;
            let body = Rect::new(0, top, area.w, area.y.saturating_sub(top));
            let cards = chrome::machine_cards(body);
            let theme = &self.config.theme;
            let mut selector = Vec::new();
            let mut enable_connect = Vec::new();
            let row = Rect::new(0, area.y.saturating_sub(2), area.w, 1);
            let buttons = chrome::footer_button_slots(row, if area.w >= 23 { 3 } else { 2 });
            let normal = footer_button_style(theme);
            let disabled = format!(
                "\x1b[0;{};{}m",
                theme.muted.sgr_fg(),
                theme.status_bg.sgr_bg()
            );
            for (&rect, label) in buttons.iter().zip(["+ Add", "Manage", "Connect"]) {
                let style = if label == "Connect" {
                    paint_footer_button(&mut enable_connect, rect, label, &normal);
                    &disabled
                } else {
                    &normal
                };
                paint_footer_button(&mut selector, rect, label, style);
            }
            // Separate the action row from the persistent view selector.
            selector.extend_from_slice(
                format!(
                    "\x1b[{};1H\x1b[0;{};49m{}",
                    area.y,
                    theme.divider.sgr_fg(),
                    "─".repeat(usize::from(area.w))
                )
                .as_bytes(),
            );
            chrome::render_tab_strip(&mut selector, area, &MACHINE_TABS, 1, theme);
            let rail = uniterm_proto::MachineRail {
                size: (self.cols, self.rows),
                body,
                cards,
                local,
                selector,
                buttons,
                enable_connect,
            };
            self.send_machine_navigation(reg, token, false, Some(rail));
        }
        true
    }

    pub(super) fn project_slots(&self) -> Vec<chrome::CardSlot> {
        // The shared offset must remain reachable by the smaller viewport
        // when a peer keeps the selector and a local client hides it.
        self.project_slots_for(None, true)
    }

    pub(super) fn project_slots_for(
        &self,
        combined: Rail<'_>,
        remote: bool,
    ) -> Vec<chrome::CardSlot> {
        let (total, scroll) = match combined {
            Some((state, scroll)) => (self.sidebar_project_count(Some(state)), scroll),
            None => (self.projects.len(), self.project_scroll),
        };
        chrome::project_card_slots(
            self.sidebar_project_start(),
            self.machine_navigation_area(remote, combined.is_some()).y,
            total,
            scroll,
        )
    }

    pub(super) fn client_project_slots(&self, client: Token) -> Vec<chrome::CardSlot> {
        let combined = self.clients.get(&client).and_then(|c| {
            c.combined_projects
                .as_ref()
                .map(|state| (state, c.combined_project_scroll))
        });
        self.project_slots_for(
            combined,
            self.clients.get(&client).is_some_and(|c| c.remote),
        )
    }

    pub(super) fn sidebar_project_count(&self, combined: Option<&CombinedProjectsState>) -> usize {
        match combined {
            Some(state) => state.view.before.len() + self.projects.len() + state.view.after.len(),
            None => self.projects.len(),
        }
    }

    pub(super) fn sidebar_project_item<'a>(
        &'a self,
        combined: Option<&'a CombinedProjectsState>,
        index: usize,
    ) -> Option<SidebarProjectItem<'a>> {
        match combined {
            None => self.projects.get(index).map(SidebarProjectItem::Current),
            Some(state) => {
                if let Some((entry, badge)) =
                    state.view.before.get(index).zip(state.before.get(index))
                {
                    return Some(SidebarProjectItem::External(entry, badge));
                }
                let local_index = index - state.view.before.len();
                if let Some(project) = self.projects.get(local_index) {
                    return Some(SidebarProjectItem::Current(project));
                }
                let after_index = local_index - self.projects.len();
                state
                    .view
                    .after
                    .get(after_index)
                    .zip(state.after.get(after_index))
                    .map(|(entry, badge)| SidebarProjectItem::External(entry, badge))
            }
        }
    }

    /// Badge styles are resolved when a view or the theme changes, never per
    /// repaint, so a card costs the render path no color parsing or contrast math.
    pub(super) fn recompute_combined_styles(&mut self) {
        let theme = self.config.theme;
        for client in self.clients.values_mut() {
            if let Some(combined) = &mut client.combined_projects {
                combined.recompute_styles(&theme);
            }
        }
    }

    /// Keep the newly selected Project visible in every attachment-local rail.
    /// Without a combined attachment this allocates nothing.
    pub(super) fn follow_active_project_in_combined_rails(&mut self) {
        if self.clients.values().all(|c| c.combined_projects.is_none()) {
            return;
        }
        let tokens: Vec<Token> = self
            .clients
            .iter()
            .filter_map(|(&token, client)| client.combined_projects.as_ref().map(|_| token))
            .collect();
        for token in tokens {
            self.scroll_active_project_into_combined_view(token);
        }
    }

    pub(super) fn scroll_active_project_into_combined_view(&mut self, token: Token) {
        if self.sidebar_width() == 0 {
            return;
        }
        let Some(active_local) = self
            .projects
            .iter()
            .position(|project| project.id == self.active_project)
        else {
            return;
        };
        let area = self.sidebar_area();
        let start = self.sidebar_project_start();
        let end = area.bottom();
        let own_len = self.projects.len();
        let Some(client) = self.clients.get_mut(&token) else {
            return;
        };
        let Some(state) = &client.combined_projects else {
            return;
        };
        let total = state.view.before.len() + own_len + state.view.after.len();
        let active_index = state.view.before.len() + active_local;
        let slots = chrome::project_card_slots(start, end, total, client.combined_project_scroll);
        let capacity = slots.len();
        if capacity == 0 {
            client.combined_project_scroll = 0;
            return;
        }
        let first = slots.first().map_or(0, |s| s.item);
        let last = slots.last().map_or(0, |s| s.item);
        if active_index < first {
            client.combined_project_scroll = active_index;
        } else if active_index > last {
            client.combined_project_scroll =
                active_index.saturating_add(1).saturating_sub(capacity);
        }
    }

    pub(super) fn observatory_agent_slots(&self, total: usize) -> Vec<chrome::CardSlot> {
        let content = self.right_panel_layout(2).content;
        chrome::card_slots(
            content.y,
            content.bottom(),
            total,
            self.observatory_scroll[ObservatoryTab::Agents.index()],
        )
    }

    pub(super) fn observatory_web_slots(&self, total: usize) -> Vec<chrome::CardSlot> {
        let content = self.right_panel_layout(2).content;
        chrome::card_slots(
            content.y,
            content.bottom(),
            total,
            self.observatory_scroll[ObservatoryTab::WebServers.index()],
        )
    }

    /// Painting and clicks share the same full-width footer target.
    pub(super) fn web_refresh_button(&self) -> Option<Rect> {
        self.right_panel_layout(2)
            .footer_buttons(1)
            .into_iter()
            .next()
    }

    pub(super) fn observatory_scope_button(&self, scope: SidebarScope) -> (u16, u16, &'static str) {
        let width = self.observatory_width();
        let inner = width.saturating_sub(1) as usize;
        let label = scope.label(inner);
        let label_width = u16::try_from(label.len()).unwrap_or(u16::MAX);
        let x = self.cols.saturating_sub(label_width).saturating_sub(1);
        (x, label_width, label)
    }

    pub(super) fn file_sort_button(&self) -> (u16, u16, &'static str) {
        let label = self.files.sort.label();
        let width = label.len() as u16;
        (self.cols.saturating_sub(width + 1), width, label)
    }

    pub(super) fn file_manager_visible(&self) -> bool {
        self.observatory_tab == ObservatoryTab::Files && self.observatory_width() > 0
    }

    /// Recompute the active window's layout and resize its panes' terminals and
    /// PTYs to match. A zoomed window lays its zoomed pane over the full area.
    pub(super) fn relayout(&mut self) {
        let (area, _) = self.chrome_area();
        let win = &mut self.windows[self.active_window];
        let layout = match win.zoomed {
            Some(z) => {
                let mut l = Layout::default();
                l.panes.push((z, area));
                l
            }
            None => {
                win.layout
                    .compute_mode(area, win.layout_mode, win.active, &mut win.layout_scroll)
            }
        };
        for (pid, rect) in &layout.panes {
            if let Some(pane) = self.panes.get_mut(pid) {
                let at_bottom = pane
                    .copy
                    .as_ref()
                    .map(|copy| copy.at_bottom(pane.term.grid()));
                pane.resize_terminal(rect.w, rect.h);
                if let (Some(copy), Some(at_bottom)) = (pane.state.copy.as_mut(), at_bottom) {
                    copy.resize(pane.term.grid(), *rect, at_bottom);
                }
                let _ = pane.pty.resize(rect.w, rect.h);
            }
        }
        self.current_layout = layout;
        if self.overwatch_rect().is_none() {
            self.overwatch_focused = false;
        }
        self.resize_overwatch();
    }

    // This one-shot wait belongs to undelivered bytes. Quiet connections and
    // already suspended viewports never schedule a timer.
    pub(super) fn client_deadlines(
        &self,
        dead_clients: &mut Vec<Token>,
    ) -> (Option<std::time::Instant>, Option<std::time::Instant>) {
        let mut control = None;
        let mut viewport = None;
        for (&token, client) in &self.clients {
            if client.dead {
                dead_clients.push(token);
                continue;
            }
            if let Some(due) = client.first_request_deadline {
                if due <= std::time::Instant::now() {
                    dead_clients.push(token);
                    continue;
                }
                control = control.into_iter().chain(Some(due)).min();
            }
            if let Some(wait) = &client.pending_wait {
                control = control.into_iter().chain(Some(wait.deadline())).min();
            }
            if client.attached && self.clients.len() > 1 {
                if let ViewportDelivery::Waiting(due) = client.viewport_delivery {
                    viewport = viewport.into_iter().chain(Some(due)).min();
                }
            }
        }
        (control, viewport)
    }

    pub(super) fn expire_blocked_viewports(&mut self, reg: &Registry, now: std::time::Instant) {
        let mut changed = false;
        for client in self.clients.values_mut() {
            if client.attached
                && matches!(client.viewport_delivery, ViewportDelivery::Waiting(due) if due <= now)
            {
                client.viewport_delivery = ViewportDelivery::Stalled;
                changed = true;
            }
        }
        if changed && self.recompute_client_geometry() {
            self.relayout();
            self.full_repaint_all(reg);
        }
    }

    /// Use the smallest receiving viewport so the shared layout fits each
    /// client still displaying it. Larger clients receive the same deterministic canvas with the
    /// remainder cleared, rather than silently resizing all peers on each
    /// individual WINCH.
    pub(super) fn recompute_client_geometry(&mut self) -> bool {
        let geometry = self
            .clients
            .values()
            .filter(|client| {
                client.attached
                    && !client.dead
                    && client.viewport_delivery != ViewportDelivery::Stalled
            })
            .map(|client| (client.cols.max(1), client.rows.max(1)))
            .reduce(|(aw, ah), (bw, bh)| (aw.min(bw), ah.min(bh)));
        let Some((cols, rows)) = geometry else {
            return false;
        };
        if (cols, rows) == (self.cols, self.rows) {
            return false;
        }
        self.finish_any_sidebar_drag();
        if let Some(menu) = &mut self.context_menu {
            menu.resize(cols, rows);
        }
        if cols < self.cols {
            self.tab_scroll_follow_active = true;
        }
        self.cols = cols;
        self.rows = rows;
        true
    }

    /// Tell attached clients why a refused destructive request did nothing.
    pub(super) fn show_guardrail_toast(&mut self, reg: &Registry, body: &str) {
        let pane = self.windows[self.active_window].active;
        self.notification = Some(AgentToast {
            pane,
            title: "Guardrail".into(),
            body: body.into(),
            expires: std::time::Instant::now() + std::time::Duration::from_secs(8),
        });
        self.repaint_chrome_all(reg);
    }

    pub(super) fn sync_window_titles(&mut self, reg: &Registry) {
        let Some(title) = self.window_title() else {
            return;
        };
        if self.last_broadcast_title.as_deref() == Some(title.as_str()) {
            return;
        }
        let encoded = encode_frame(&ServerMessage::WindowTitle {
            title: title.clone(),
        });
        for (token, client) in &mut self.clients {
            if !client.attached {
                continue;
            }
            client.queue(&encoded);
            client.flush();
            let _ = set_interest(reg, client, *token);
        }
        self.last_broadcast_title = Some(title);
    }

    #[cfg(test)]
    pub(super) fn build_full_frame(&self) -> Vec<u8> {
        self.build_workspace_frame(false, None)
    }

    /// Build a complete Workspace frame with the machine selector for this connection.
    pub(super) fn build_workspace_frame(
        &self,
        remote: bool,
        combined: Option<(&CombinedProjectsState, usize)>,
    ) -> Vec<u8> {
        if let Some(view) = &self.today {
            let area = self.chrome_area().0;
            let mut ops = b"\x1b[r\x1b[2J".to_vec();
            Renderer::new().render_pane_full(&view.grid, area.x, area.y, &mut ops);
            self.draw_sidebar_for(&mut ops, remote, combined);
            self.draw_observatory_sidebar(&mut ops);
            self.draw_overwatch_terminal(&mut ops);
            self.draw_status(&mut ops);
            self.draw_notification(&mut ops);
            if let Some(menu) = &self.context_menu {
                menu.render(&self.config.theme, self.cols, self.rows, &mut ops);
            }
            self.append_cursor(&mut ops);
            return ops;
        }
        if let Some(sel) = self.overview {
            return self.build_overview_frame(sel, remote, combined);
        }
        self.paint_workspace(remote, combined, true)
    }

    /// A blocked writer still needs a full baseline, but the receiving
    /// terminal can keep showing its old cells until each replacement arrives.
    fn build_recovery_frame(&self, remote: bool, combined: Rail<'_>) -> Vec<u8> {
        if self.overview.is_some() || self.today.is_some() {
            return self.build_workspace_frame(remote, combined);
        }
        self.paint_workspace(remote, combined, false)
    }

    fn paint_workspace(&self, remote: bool, combined: Rail<'_>, clear: bool) -> Vec<u8> {
        let mut r = Renderer::new();
        // Reset margins even on recovery. A fresh attach or a smaller
        // shared viewport also needs to erase the surrounding area.
        let mut ops = b"\x1b[r".to_vec();
        if clear {
            ops.extend_from_slice(b"\x1b[2J");
        }
        for (pid, rect) in &self.current_layout.panes {
            if let Some(pane) = self.panes.get(pid) {
                match &pane.copy {
                    Some(copy) => copy.render(pane.term.grid(), *rect, &mut ops),
                    None => {
                        // Child terminal content is never recoloured to express
                        // focus. The semantic divider and active chrome carry
                        // that state without corrupting application palettes.
                        r.set_dim(false);
                        r.render_pane_full(pane.term.grid(), rect.x, rect.y, &mut ops);
                    }
                }
            }
        }
        draw_dividers(&self.current_layout, self.config.theme.divider, &mut ops);
        self.draw_sidebar_for(&mut ops, remote, combined);
        self.draw_observatory_sidebar(&mut ops);
        self.draw_overwatch_terminal(&mut ops);
        self.draw_status(&mut ops);
        self.draw_notification(&mut ops);
        if let Some(menu) = &self.context_menu {
            menu.render(&self.config.theme, self.cols, self.rows, &mut ops);
        }
        self.append_cursor(&mut ops);
        ops
    }

    fn draw_sidebar_for(
        &self,
        ops: &mut Vec<u8>,
        remote: bool,
        combined: Option<(&CombinedProjectsState, usize)>,
    ) {
        let width = self.sidebar_width();
        if width == 0 {
            return;
        }
        let area = self.sidebar_area();
        // The rail and inactive Projects belong to the terminal canvas, so
        // they follow the host terminal's foreground and background.
        let base = "\x1b[0;39;49m";
        let muted = "\x1b[0;2;39;49m";
        let end_row = format!("\x1b[0;{};49m\u{2502}", self.config.theme.divider.sgr_fg());
        let active = format!(
            "\x1b[0;1;{};{}m",
            self.config.theme.status_active_fg.sgr_fg(),
            self.config.theme.selection_bg.sgr_bg()
        );
        // The selected card's detail line drops the bold, never the contrast.
        // Faint text is blended toward the accent by the host terminal (kitty
        // draws it at 40% opacity), which left the root path unreadable.
        let active_detail = format!(
            "\x1b[0;{};{}m",
            self.config.theme.status_active_fg.sgr_fg(),
            self.config.theme.selection_bg.sgr_bg()
        );
        let Some(divider) = chrome::sidebar_divider(Rect::new(0, area.y, width, area.h), false)
        else {
            return;
        };
        let inner = usize::from(divider.rect.x);
        let write_row = |ops: &mut Vec<u8>, row: u16, text: &str, style: &str| {
            if row >= area.bottom() {
                return;
            }
            let _ = write!(ops, "\x1b[{};1H{style}", row + 1);
            if text.is_empty() {
                ops.extend(std::iter::repeat_n(b' ', inner));
            } else {
                ops.extend_from_slice(fit_cell_text(text, inner).as_bytes());
            }
            ops.extend_from_slice(end_row.as_bytes());
        };
        let navigation = self.machine_navigation_area(remote, combined.is_some());
        write_row(ops, area.y, "", base);
        if navigation.h != 0 {
            chrome::render_tab_strip(
                ops,
                navigation,
                &MACHINE_TABS,
                usize::from(remote),
                &self.config.theme,
            );
            let _ = write!(ops, "\x1b[{};{width}H{end_row}", navigation.y + 1);
        }
        let heading = format!("\x1b[0;1;{};49m", self.config.theme.muted.sgr_fg());
        let combined_view = combined.map(|(view, _)| view);
        let project_slots = self.project_slots_for(combined, remote);
        let total = self.sidebar_project_count(combined_view);
        let first = project_slots.first().map_or(0, |slot| slot.item);
        let last = project_slots.last().map_or(0, |slot| slot.item + 1);
        let range = if total > project_slots.len() {
            format!(" {}-{}/{}", first + 1, last, total)
        } else {
            String::new()
        };
        write_row(
            ops,
            area.y.saturating_add(1),
            &format!(" PROJECTS{range}"),
            &heading,
        );
        let half_padding = format!("\x1b[0;7;{};49m", self.config.theme.selection_bg.sgr_fg());
        let upper_half = "\u{2580}".repeat(inner);
        let lower_half = "\u{2584}".repeat(inner);
        let write_padding =
            |ops: &mut Vec<u8>, row: u16, upper_selected: bool, lower_selected: bool| match (
                upper_selected,
                lower_selected,
            ) {
                (false, false) => write_row(ops, row, "", base),
                (true, true) => write_row(ops, row, "", active.as_str()),
                (true, false) => write_row(ops, row, &lower_half, &half_padding),
                (false, true) => write_row(ops, row, &upper_half, &half_padding),
            };
        let is_selected = |item_index: usize| {
            matches!(
                self.sidebar_project_item(combined_view, item_index),
                Some(SidebarProjectItem::Current(project))
                    if self.today.is_none() && project.id == self.active_project
            )
        };
        let first_selected = project_slots
            .first()
            .is_some_and(|slot| is_selected(slot.item));
        if let Some(first) = project_slots.first() {
            write_padding(ops, first.rect.y.saturating_sub(1), false, first_selected);
        }
        let unused_start = project_slots
            .last()
            .map_or(area.y + 2, |slot| slot.rect.bottom());
        for row in unused_start..navigation.y {
            write_row(ops, row, "", base);
        }
        for (visible_index, slot) in project_slots.iter().enumerate() {
            let Some(item) = self.sidebar_project_item(combined_view, slot.item) else {
                continue;
            };
            let selected = is_selected(slot.item);
            let next_selected = project_slots
                .get(visible_index + 1)
                .is_some_and(|next| is_selected(next.item));
            let marker = if selected { "\u{25B8}" } else { " " };
            let name_style = if selected { active.as_str() } else { base };
            let detail_style = if selected {
                active_detail.as_str()
            } else {
                muted
            };
            match (combined_view, item) {
                (None, SidebarProjectItem::Current(project)) => {
                    let signals = self
                        .attention
                        .projects
                        .get(&project.id)
                        .copied()
                        .unwrap_or_default();
                    let name = project_name_with_attention(
                        &project.name,
                        &signals.project_badge(),
                        inner.saturating_sub(3),
                    );
                    let detail = Self::worktree_registration(project)
                        .map(|worktree| {
                            format!(
                                "{} \u{00B7} {}",
                                worktree.branch,
                                compact_project_path(&worktree.repository)
                            )
                        })
                        .or_else(|| {
                            ["branch", "environment", "task"]
                                .iter()
                                .find_map(|key| project.metadata.get(*key))
                                .cloned()
                        })
                        .unwrap_or_else(|| compact_project_path(&project.root));
                    write_row(ops, slot.rect.y, &format!(" {marker} {name}"), name_style);
                    write_row(
                        ops,
                        slot.rect.y.saturating_add(1),
                        &format!("   {detail}"),
                        detail_style,
                    );
                }
                (Some(state), item) => {
                    let (name, signals, raw_detail, resolved_badge) = match item {
                        SidebarProjectItem::Current(project) => {
                            let detail = Self::worktree_registration(project)
                                .map(|worktree| {
                                    format!(
                                        "{} \u{00B7} {}",
                                        worktree.branch,
                                        compact_project_path(&worktree.repository)
                                    )
                                })
                                .or_else(|| {
                                    ["branch", "environment", "task"]
                                        .iter()
                                        .find_map(|key| project.metadata.get(*key))
                                        .cloned()
                                })
                                .unwrap_or_else(|| compact_project_path(&project.root));
                            (
                                project.name.as_str(),
                                self.attention
                                    .projects
                                    .get(&project.id)
                                    .copied()
                                    .unwrap_or_default(),
                                detail,
                                &state.current,
                            )
                        }
                        SidebarProjectItem::External(entry, badge) => (
                            entry.name.as_str(),
                            AgentAttention {
                                waiting: entry.attention,
                                completed: false,
                            },
                            entry.detail.clone(),
                            badge,
                        ),
                    };
                    let badge = signals.project_badge();
                    let icon_style = if selected {
                        resolved_badge.selected_icon_style.as_str()
                    } else {
                        resolved_badge.unselected_icon_style.as_str()
                    };
                    if slot.rect.y < area.bottom() {
                        let rest_width = inner.saturating_sub(2 + resolved_badge.icon_width);
                        if inner >= 2 + resolved_badge.icon_width
                            && resolved_badge.icon_width > 0
                            && (badge.is_empty() || rest_width > badge.width())
                        {
                            let name = project_name_with_attention(
                                name,
                                &badge,
                                rest_width.saturating_sub(1),
                            );
                            let rest = fit_cell_text(&format!(" {name}"), rest_width);
                            ops.extend_from_slice(
                                format!(
                                    "\x1b[{};1H{name_style} {marker}{icon_style}{}{name_style}{rest}{end_row}",
                                    slot.rect.y + 1,
                                    resolved_badge.icon
                                )
                                .as_bytes(),
                            );
                        } else {
                            write_row(
                                ops,
                                slot.rect.y,
                                &format!(
                                    " {marker} {}",
                                    project_name_with_attention(
                                        name,
                                        &badge,
                                        inner.saturating_sub(3)
                                    )
                                ),
                                name_style,
                            );
                        }
                    }
                    let host_label = resolved_badge.host_label.as_str();
                    let detail_body = sanitize_chrome_text(&raw_detail, 256);
                    let detail = if host_label.is_empty() {
                        detail_body
                    } else if detail_body.is_empty() {
                        host_label.to_string()
                    } else {
                        format!("{host_label} \u{00B7} {detail_body}")
                    };
                    write_row(
                        ops,
                        slot.rect.y.saturating_add(1),
                        &format!("   {detail}"),
                        detail_style,
                    );
                }
                (None, SidebarProjectItem::External(_, _)) => {}
            }
            write_padding(ops, slot.rect.y.saturating_add(2), selected, next_selected);
        }
        ops.extend_from_slice(b"\x1b[0m");
    }

    pub(super) fn observatory_agent_entries(&self) -> Vec<(PaneId, ProjectId)> {
        let mut panes: Vec<(PaneId, ProjectId)> = self
            .panes
            .iter()
            .filter_map(|(pane, value)| {
                let project = self
                    .windows
                    .iter()
                    .find(|tab| tab.layout.contains_pane(*pane))?
                    .project;
                (value.agent.is_some()
                    && (self.sidebar_agent_scope == SidebarScope::Workspace
                        || project == self.active_project))
                    .then_some((*pane, project))
            })
            .collect();
        panes.sort_by_key(|(pane, project)| {
            let started_at = self
                .panes
                .get(pane)
                .and_then(|pane| pane.agent.as_ref())
                .map(|agent| agent.started_at);
            (
                self.projects
                    .iter()
                    .position(|item| item.id == *project)
                    .unwrap_or(usize::MAX),
                started_at,
                pane.0,
            )
        });
        panes
    }

    pub(super) fn draw_observatory_sidebar(&self, ops: &mut Vec<u8>) {
        match self.observatory_tab {
            ObservatoryTab::Agents => self.draw_agent_sidebar(ops),
            ObservatoryTab::Files => self.draw_file_sidebar(ops),
            ObservatoryTab::WebServers => self.draw_web_server_sidebar(ops),
            ObservatoryTab::Overwatch => self.draw_overwatch_sidebar(ops),
        }
    }

    pub(super) fn draw_agent_sidebar(&self, ops: &mut Vec<u8>) {
        let panel = RightPanelChrome::new(self.right_panel_layout(2), &self.config.theme);
        if panel.layout.area.w == 0 {
            return;
        }
        let muted = "\x1b[0;2;39;49m";
        panel.frame(ops);
        let write_row = |ops: &mut Vec<u8>, row: u16, text: &str, style: &str| {
            panel.row(ops, row, text, style);
        };

        let entries = self.observatory_agent_entries();
        let slots = self.observatory_agent_slots(entries.len());
        let first = slots.first().map_or(0, |slot| slot.item);
        let last = slots.last().map_or(0, |slot| slot.item + 1);
        let range = if entries.len() > slots.len() {
            format!(" {}-{}/{}", first + 1, last, entries.len())
        } else {
            format!(" {}", entries.len())
        };
        panel.heading_with_control(
            ops,
            &format!(" AGENTS{range}"),
            self.observatory_scope_button(self.sidebar_agent_scope),
            &self.config.theme,
        );
        panel.card_gaps(ops, &slots);
        for slot in slots {
            let Some((pane_id, project_id)) = entries.get(slot.item).copied() else {
                continue;
            };
            let Some(pane) = self.panes.get(&pane_id) else {
                continue;
            };
            let Some(agent) = &pane.agent else {
                continue;
            };
            let glyph = match agent.status {
                AgentStatus::Permission | AgentStatus::Question => "!",
                AgentStatus::Working | AgentStatus::Tool | AgentStatus::Starting => "\u{25CF}",
                AgentStatus::Idle => "\u{2713}",
                AgentStatus::Error => "\u{00D7}",
                AgentStatus::Exited => "\u{25CB}",
                AgentStatus::Unknown => "?",
            };
            let active = self.windows[self.active_window].active == pane_id;
            let marker = if active { "\u{25B8}" } else { " " };
            let agent_style = if active {
                format!("\x1b[0;1;{};49m", agent.color.sgr_fg())
            } else {
                format!("\x1b[0;{};49m", agent.color.sgr_fg())
            };
            let metadata = ["task", "model", "branch", "title", "cwd"]
                .iter()
                .find_map(|key| pane.metadata.get(*key))
                .map(|value| format!(" \u{00B7} {}", value.value))
                .unwrap_or_default();
            let owner = self
                .projects
                .iter()
                .find(|project| project.id == project_id);
            let project = if self.sidebar_agent_scope == SidebarScope::Workspace {
                owner
                    .map(|project| format!(" \u{00B7} {}", project.name))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            // Only a Project that is a Git worktree shows its branch, so an
            // agent working on `main` in the primary checkout stays unmarked
            // and one in a detached worktree says exactly where it is.
            let worktree = owner
                .and_then(Self::worktree_registration)
                .map(|registration| format!(" \u{00B7} \u{2387} {}", registration.branch))
                .unwrap_or_default();
            let run = self
                .run_graph
                .active_for_pane(pane_id)
                .and_then(|(run, role)| {
                    self.run_graph
                        .role(role)
                        .map(|role| format!(" \u{00B7} Run {} / {}", run.0, role.name))
                })
                .unwrap_or_default();
            write_row(
                ops,
                slot.rect.y,
                &format!(
                    " {marker} {glyph} {}",
                    uniterm_core::agent::agent_name(&agent.id)
                ),
                &agent_style,
            );
            write_row(
                ops,
                slot.rect.y.saturating_add(1),
                &format!(
                    "    {}{worktree}{project}{run}{metadata}",
                    agent.status.label()
                ),
                muted,
            );
        }

        panel.footer_divider(ops);
        let mut x = panel.layout.footer.x;
        for (_, rect, label) in self.observatory_agent_action_slots() {
            if x < rect.x {
                // The preceding button leaves the cursor at the gap.
                ops.extend_from_slice(b"\x1b[0;39;49m");
                ops.extend(std::iter::repeat_n(b' ', usize::from(rect.x - x)));
            }
            panel.footer_button(ops, rect, label);
            x = rect.right();
        }
        ops.extend_from_slice(b"\x1b[0m");
    }

    pub(super) fn draw_web_server_sidebar(&self, ops: &mut Vec<u8>) {
        let panel = RightPanelChrome::new(self.right_panel_layout(2), &self.config.theme);
        if panel.layout.area.w == 0 {
            return;
        }
        let muted = "\x1b[0;2;39;49m";
        panel.frame(ops);
        let write_row = |ops: &mut Vec<u8>, row: u16, text: &str, style: &str| {
            panel.row(ops, row, text, style);
        };

        let servers = self.observatory_dev_server_entries();
        let slots = self.observatory_web_slots(servers.len());
        let first = slots.first().map_or(0, |slot| slot.item);
        let last = slots.last().map_or(0, |slot| slot.item + 1);
        let range = if servers.len() > slots.len() {
            format!(" {}-{}/{}", first + 1, last, servers.len())
        } else {
            format!(" {}", servers.len())
        };
        panel.heading_with_control(
            ops,
            &format!(" WEB SERVERS{range}"),
            self.observatory_scope_button(self.sidebar_server_scope),
            &self.config.theme,
        );
        panel.card_gaps(ops, &slots);
        let live = format!("\x1b[0;1;{};49m", self.config.theme.success.sgr_fg());
        for slot in slots {
            let Some(server) = servers.get(slot.item) else {
                continue;
            };
            write_row(
                ops,
                slot.rect.y,
                &format!(" \u{25C6} {} :{}", server.label, server.port),
                &live,
            );
            let project = if self.sidebar_server_scope == SidebarScope::Workspace {
                format!("{} \u{00B7} ", server.project_name)
            } else {
                String::new()
            };
            write_row(
                ops,
                slot.rect.y.saturating_add(1),
                &format!("   {project}{}", server.url),
                muted,
            );
        }
        panel.footer_divider(ops);
        if let Some(rect) = self.web_refresh_button() {
            panel.footer_button(ops, rect, "Refresh");
        }
        ops.extend_from_slice(b"\x1b[0m");
    }

    pub(super) fn draw_file_sidebar(&self, ops: &mut Vec<u8>) {
        let panel = RightPanelChrome::new(self.right_panel_layout(3), &self.config.theme);
        if panel.layout.area.w == 0 {
            return;
        }
        let area = panel.layout.area;
        let inner = panel.layout.content.w as usize;
        let base = "\x1b[0;39;49m";
        let muted = format!("\x1b[0;2;{};49m", self.config.theme.muted.sgr_fg());
        let border = &panel.border;
        let selection = if self.files.focused {
            format!(
                "\x1b[0;{};{}m",
                self.config.theme.selection_bg.sgr_bg(),
                self.config.theme.status_active_fg.sgr_fg()
            )
        } else {
            format!("\x1b[0;1;{};49m", self.config.theme.accent.sgr_fg())
        };
        panel.frame(ops);
        let write_row = |ops: &mut Vec<u8>, row: u16, text: &str, style: &str| {
            panel.row(ops, row, text, style);
        };

        let project = self
            .projects
            .iter()
            .find(|project| project.id == self.files.project)
            .map(|project| project.name.as_str())
            .unwrap_or("Project");
        panel.heading_with_control(
            ops,
            &format!(" FILES \u{00B7} {project}"),
            self.file_sort_button(),
            &self.config.theme,
        );
        let sidebar_rows = self.file_sidebar_rows(area);
        let git_stats = self.files.git_stats().filter(|stats| stats.has_changes());
        if let Some(stats) = git_stats {
            let git_row = panel.layout.content.y;
            if git_row < panel.layout.content.bottom() {
                panel.border(ops, git_row);
                ops.extend_from_slice(format!("{muted} Git").as_bytes());
                let mut used = 4_usize;
                let segments = [
                    (
                        stats.insertions,
                        "+",
                        format!("\x1b[0;{};49m", self.config.theme.success.sgr_fg()),
                    ),
                    (
                        stats.deletions,
                        "-",
                        format!("\x1b[0;{};49m", self.config.theme.error.sgr_fg()),
                    ),
                    (
                        stats.untracked,
                        "?",
                        format!("\x1b[0;{};49m", self.config.theme.warning.sgr_fg()),
                    ),
                ];
                for (count, prefix, style) in segments {
                    if count == 0 {
                        continue;
                    }
                    let text = format!(" {prefix}{}", format_change_count(count));
                    if used + text.len() > inner {
                        break;
                    }
                    ops.extend_from_slice(style.as_bytes());
                    ops.extend_from_slice(text.as_bytes());
                    used += text.len();
                }
                ops.extend_from_slice(b"\x1b[0;39;49m");
                ops.extend(std::iter::repeat_n(b' ', inner.saturating_sub(used)));
            }
        }
        if let Some(divider) = sidebar_rows
            .divider
            .filter(|y| *y < panel.layout.content.bottom())
        {
            write_row(ops, divider, &"\u{2500}".repeat(inner), border);
        }

        let rows = self.files.rows();
        let capacity = sidebar_rows.capacity();
        let first = self.files.first_visible(capacity);
        for slot in 0..capacity {
            let Some(row) = rows.get(first + slot) else {
                panel.blank_rows(
                    ops,
                    sidebar_rows.tree_start + slot as u16..panel.layout.content.bottom(),
                );
                break;
            };
            let indent = "  ".repeat(row.depth.min(8));
            let glyph = if row.is_dir {
                if row.expanded {
                    "\u{25BE}"
                } else {
                    "\u{25B8}"
                }
            } else if row.is_symlink {
                "@"
            } else {
                " "
            };
            let suffix = if row.is_dir { "/" } else { "" };
            let text = format!(" {indent}{glyph} {}{suffix}", row.name);
            let style = if first + slot == self.files.selected {
                selection.as_str()
            } else {
                base
            };
            write_row(ops, sidebar_rows.tree_start + slot as u16, &text, style);
        }
        if panel.layout.footer.h >= 3 {
            panel.footer_divider(ops);
            let status = if let Some((label, value)) = self.files.prompt_label() {
                format!(" {label}: {value}\u{2588}")
            } else {
                format!(" {}", self.files.status_line())
            };
            write_row(ops, panel.layout.footer.y + 1, &status, &muted);
            write_row(
                ops,
                panel.layout.footer.y + 2,
                " n:new N:dir R:rename d:delete",
                &muted,
            );
        }
        ops.extend_from_slice(b"\x1b[0m");
    }

    pub(super) fn notification_rect(&self) -> Option<Rect> {
        self.notification.as_ref()?;
        if self.overview.is_some() {
            return None;
        }
        let (area, _) = self.chrome_area();
        if area.w < 24 || area.h < 4 {
            return None;
        }
        let width = area.w.min(44);
        Some(Rect::new(
            area.right().saturating_sub(width),
            area.y.saturating_add(1),
            width,
            3,
        ))
    }

    pub(super) fn draw_notification(&self, ops: &mut Vec<u8>) {
        let Some(toast) = &self.notification else {
            return;
        };
        let Some(rect) = self.notification_rect() else {
            return;
        };
        let style = format!(
            "\x1b[0;{};{}m",
            self.config.theme.foreground.sgr_fg(),
            self.config.theme.surface.sgr_bg()
        );
        let accent = format!(
            "\x1b[0;1;{};{}m",
            self.config.theme.attention.sgr_fg(),
            self.config.theme.surface.sgr_bg()
        );
        let width = rect.w as usize;
        for row in 0..rect.h {
            let (text, row_style) = match row {
                0 => (format!(" ! {}", toast.title), accent.as_str()),
                1 => (format!("   {}", toast.body), style.as_str()),
                _ => ("   click to open  \u{00B7}  8s".into(), style.as_str()),
            };
            let fitted = fit_cell_text(&text, width);
            ops.extend_from_slice(
                format!(
                    "\x1b[{};{}H{row_style}{fitted}",
                    rect.y + row + 1,
                    rect.x + 1
                )
                .as_bytes(),
            );
        }
        ops.extend_from_slice(b"\x1b[0m");
    }

    /// The zoom-out overview frame (S2): every window as a bordered tile with
    /// its number/name and a snapshot of its active pane's most recent output.
    /// Static by design - it is a picker, not a monitor; pane damage is not
    /// broadcast while it is open (no idle work, no streaming repaints).
    pub(super) fn build_overview_frame(
        &self,
        sel: usize,
        remote: bool,
        combined: Option<(&CombinedProjectsState, usize)>,
    ) -> Vec<u8> {
        let mut ops = Vec::new();
        ops.extend_from_slice(b"\x1b[r\x1b[2J");
        let (area, _) = self.chrome_area();
        let tabs = self.project_window_indices(self.active_project);
        let n = tabs.len();
        let sel = sel.min(n.saturating_sub(1));
        let tiles = uniterm_core::layout::overview_tiles(area, n);
        for (i, (window, tile)) in tabs.iter().zip(&tiles).enumerate() {
            self.draw_overview_tile(&self.windows[*window], i, *tile, i == sel, &mut ops);
        }
        self.draw_sidebar_for(&mut ops, remote, combined);
        self.draw_observatory_sidebar(&mut ops);
        self.draw_overwatch_terminal(&mut ops);
        self.draw_status(&mut ops);
        self.append_cursor(&mut ops);
        ops
    }

    /// One overview tile: a border (bold + active colour when selected), a
    /// ` i:name ` label in the top edge, and the bottom-left crop of the
    /// window's active pane (its most recent output), dimmed.
    pub(super) fn draw_overview_tile(
        &self,
        win: &Win,
        idx: usize,
        tile: Rect,
        selected: bool,
        ops: &mut Vec<u8>,
    ) {
        if tile.w < 4 || tile.h < 3 {
            return; // too small to draw a box with content
        }
        let t = &self.config.theme;
        let color = if selected {
            t.status_active_bg
        } else {
            t.divider
        };
        let (x, y) = (tile.x, tile.y);
        let right = tile.right() - 1;
        let bottom = tile.bottom() - 1;
        let inner_w = (tile.w - 2) as usize;
        ops.extend_from_slice(format!("\x1b[0;{}m", color.sgr_fg()).as_bytes());
        if selected {
            ops.extend_from_slice(b"\x1b[1m");
        }
        // Top edge with the label (1-based, matching the status line and the
        // digit bindings).
        let num = idx + 1;
        let name = match &win.name {
            Some(nm) => format!(" {num}:{} ", sanitize_chrome_text(nm, 512)),
            None => format!(" {num} "),
        };
        let label_width = name.width().min(inner_w - 1);
        let label = fit_cell_text(&name, label_width);
        let mut top = String::from("\u{250C}");
        top.push_str(&label);
        for _ in label_width..inner_w {
            top.push('\u{2500}');
        }
        top.push('\u{2510}');
        ops.extend_from_slice(format!("\x1b[{};{}H{}", y + 1, x + 1, top).as_bytes());
        // Sides.
        for row in (y + 1)..bottom {
            ops.extend_from_slice(format!("\x1b[{};{}H\u{2502}", row + 1, x + 1).as_bytes());
            ops.extend_from_slice(format!("\x1b[{};{}H\u{2502}", row + 1, right + 1).as_bytes());
        }
        // Bottom edge.
        let mut bot = String::from("\u{2514}");
        for _ in 0..inner_w {
            bot.push('\u{2500}');
        }
        bot.push('\u{2518}');
        ops.extend_from_slice(format!("\x1b[{};{}H{}", bottom + 1, x + 1, bot).as_bytes());
        // Content: a true miniature of the window - its real split layout
        // computed at tile size (mini dividers included), every pane's grid
        // sampled down into its scaled rect with colours preserved. The
        // selected tile renders at full brightness, the rest faint.
        let interior = Rect::new(tile.x + 1, tile.y + 1, tile.w - 2, tile.h - 2);
        let mini = match win.zoomed {
            Some(z) => {
                let mut l = Layout::default();
                l.panes.push((z, interior));
                l
            }
            None => win.layout.compute(interior),
        };
        draw_dividers(&mini, t.divider, ops);
        for (pid, mr) in &mini.panes {
            let Some(pane) = self.panes.get(pid) else {
                continue;
            };
            if mr.w == 0 || mr.h == 0 {
                continue;
            }
            let g = pane.term.grid();
            let cursor_row = pane.term.cursor().1;
            for my in 0..mr.h {
                let sy = mini_source(my, mr.h, g.height(), cursor_row);
                ops.extend_from_slice(format!("\x1b[{};{}H", mr.y + my + 1, mr.x + 1).as_bytes());
                ops.extend_from_slice(if selected { b"\x1b[0m" } else { b"\x1b[0;2m" });
                let mut row = String::with_capacity(mr.w as usize * 2);
                let mut last: Option<(Color, Color)> = None;
                for mx in 0..mr.w {
                    let source = sy.zip(mini_source(mx, mr.w, g.width(), 0));
                    let Some((sy, sx)) = source else {
                        // Past the edge of a pane smaller than its miniature.
                        if last != Some((Color::Default, Color::Default)) {
                            row.push_str("\x1b[39;49m");
                            last = Some((Color::Default, Color::Default));
                        }
                        row.push(' ');
                        continue;
                    };
                    let cell = g.get(sx, sy);
                    if last != Some((cell.fg, cell.bg)) {
                        row.push_str(&format!("\x1b[{};{}m", cell.fg.sgr_fg(), cell.bg.sgr_bg()));
                        last = Some((cell.fg, cell.bg));
                    }
                    if cell.is_continuation() {
                        row.push(' ');
                    } else if cell.width == 2 {
                        // Miniatures have one cell per sample. Emitting a wide
                        // glyph here would shift the remaining tile columns.
                        row.push('#');
                    } else {
                        let text = g.cell_text_owned(cell);
                        if text.chars().any(|ch| (ch as u32) < 0x20) {
                            row.push(' ');
                        } else {
                            row.push_str(&text);
                        }
                    }
                }
                ops.extend_from_slice(row.as_bytes());
            }
        }
        ops.extend_from_slice(b"\x1b[0m");
    }

    /// Drive the overview from raw key bytes: arrows/hjkl move the selection,
    /// digits jump, Enter switches to the selected window, Esc/q/w cancels.
    pub(super) fn handle_overview_input(&mut self, reg: &Registry, bytes: &[u8]) {
        let n = self.project_window_indices(self.active_project).len();
        let cols = uniterm_core::layout::overview_cols(n);
        let Some(cur) = self.overview else {
            return;
        };
        let mut sel = cur.min(n.saturating_sub(1));
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == 0x1b {
                if bytes.get(i + 1) == Some(&b'[') {
                    match bytes.get(i + 2) {
                        Some(b'A') => sel = sel.saturating_sub(cols),
                        Some(b'B') => {
                            if sel + cols < n {
                                sel += cols;
                            }
                        }
                        Some(b'C') => {
                            if sel + 1 < n {
                                sel += 1;
                            }
                        }
                        Some(b'D') => sel = sel.saturating_sub(1),
                        _ => {}
                    }
                    i += 3;
                    continue;
                }
                self.leave_overview(reg, None); // lone Esc cancels
                return;
            }
            match b {
                b'q' | b'w' | 0x03 => {
                    self.leave_overview(reg, None);
                    return;
                }
                0x0d | 0x0a => {
                    self.leave_overview(reg, Some(sel));
                    return;
                }
                b'k' => sel = sel.saturating_sub(cols),
                b'j' => {
                    if sel + cols < n {
                        sel += cols;
                    }
                }
                b'l' => {
                    if sel + 1 < n {
                        sel += 1;
                    }
                }
                b'h' => sel = sel.saturating_sub(1),
                d @ b'0'..=b'9' => {
                    // 1-based like the tile labels: `1` is the first window,
                    // `0` jumps to window 10.
                    let idx = if d == b'0' { 9 } else { (d - b'1') as usize };
                    if idx < n {
                        self.leave_overview(reg, Some(idx));
                        return;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if self.overview != Some(sel) {
            self.overview = Some(sel);
            self.full_repaint_all(reg);
        }
    }

    /// Close the overview, optionally switching to a picked window.
    pub(super) fn leave_overview(&mut self, reg: &Registry, pick: Option<usize>) {
        self.overview = None;
        if let Some(tab) = pick {
            if let Some(wi) = self
                .project_window_indices(self.active_project)
                .get(tab)
                .copied()
            {
                self.activate_window(reg, wi);
                self.relayout();
                self.persist();
            }
        }
        self.full_repaint_all(reg);
    }

    /// Draw the status line as three aligned controls: the colored Workspace
    /// button, the horizontally scrollable Tab bar, and Observatory tabs.
    fn draw_status(&self, ops: &mut Vec<u8>) {
        self.draw_scrolling_bar(ops);
        self.draw_stack_tabs(ops);
        let (_, status_row) = self.chrome_area();
        let Some(row) = status_row else {
            return;
        };
        let t = &self.config.theme;
        let cols = self.cols as usize;
        let base = format!("\x1b[0;{};{}m", t.status_bg.sgr_bg(), t.status_fg.sgr_fg());
        let active = format!(
            "\x1b[1;{};{}m",
            t.status_active_bg.sgr_bg(),
            t.status_active_fg.sgr_fg()
        );
        let (button, disabled) = chrome::tab_control_styles(t);
        let rail_divider = format!("\x1b[0;{};{}m", t.status_bg.sgr_bg(), t.divider.sgr_fg());

        ops.extend_from_slice(format!("\x1b[{};1H", row + 1).as_bytes());
        ops.extend_from_slice(base.as_bytes());

        let mut col = 0usize;
        let put = |ops: &mut Vec<u8>, s: &str, col: &mut usize| {
            for grapheme in s.graphemes(true) {
                let width = grapheme.width();
                if (*col).saturating_add(width) > cols {
                    break;
                }
                ops.extend_from_slice(grapheme.as_bytes());
                *col += width;
            }
        };

        let workspace_width = usize::from(self.workspace_button_width()).min(cols);
        let workspace_label = fit_cell_text(&self.workspace_button(), workspace_width);
        ops.extend_from_slice(button.as_bytes());
        put(ops, &workspace_label, &mut col);
        ops.extend_from_slice(base.as_bytes());
        ops.extend_from_slice(rail_divider.as_bytes());
        put(ops, "\u{2502}", &mut col);
        ops.extend_from_slice(base.as_bytes());

        let pad_to = |ops: &mut Vec<u8>, target: usize, col: &mut usize| {
            while *col < target.min(cols) {
                ops.push(b' ');
                *col += 1;
            }
        };
        let tabs = self.tab_bar_layout(false);
        let roots = self.root_tabs();
        let project = self.project_window_indices(self.active_project);
        let active_root = self.stack_root(self.active_window);
        if let Some(rect) = tabs.scroll_left {
            pad_to(ops, usize::from(rect.x), &mut col);
            ops.extend_from_slice(if tabs.hidden_before {
                button.as_bytes()
            } else {
                disabled.as_bytes()
            });
            put(ops, chrome::tab_control_label(" < ", rect.w), &mut col);
            ops.extend_from_slice(base.as_bytes());
        }
        for slot in &tabs.tabs {
            pad_to(ops, usize::from(slot.rect.x), &mut col);
            // Resolve names only for Tabs that have a slot in the viewport.
            let window = roots[slot.item];
            let ordinal = project.binary_search(&window).unwrap_or(0) + 1;
            let marker = self
                .attention
                .tabs
                .get(&window)
                .max(self.attention.stacks.get(&window))
                .copied();
            let label = numbered_tab_label(
                ordinal,
                self.effective_tab_name(window).as_deref(),
                marker,
                usize::from(slot.rect.w),
                self.config.tab_label_alignment,
            );
            if window == active_root {
                ops.extend_from_slice(active.as_bytes());
            }
            put(ops, &label, &mut col);
            if window == active_root {
                ops.extend_from_slice(base.as_bytes());
            }
        }
        if let Some(rect) = tabs.scroll_right {
            pad_to(ops, usize::from(rect.x), &mut col);
            ops.extend_from_slice(if tabs.hidden_after {
                button.as_bytes()
            } else {
                disabled.as_bytes()
            });
            put(ops, chrome::tab_control_label(" > ", rect.w), &mut col);
            ops.extend_from_slice(base.as_bytes());
        }
        if let Some(rect) = tabs.new_tab {
            pad_to(ops, usize::from(rect.x), &mut col);
            ops.extend_from_slice(button.as_bytes());
            put(ops, chrome::tab_control_label(" + ", rect.w), &mut col);
            ops.extend_from_slice(base.as_bytes());
        }
        if let Some(rect) = self.status_right_rect() {
            pad_to(ops, usize::from(rect.x), &mut col);
            ops.extend_from_slice(disabled.as_bytes());
            put(
                ops,
                &fit_cell_text(&self.status_right_text(), usize::from(rect.w)),
                &mut col,
            );
            ops.extend_from_slice(base.as_bytes());
        }
        let observatory_x = self.cols.saturating_sub(self.observatory_width());
        pad_to(ops, usize::from(observatory_x), &mut col);
        if self.observatory_width() > 0 {
            ops.extend_from_slice(rail_divider.as_bytes());
            put(ops, "\u{2502}", &mut col);
            ops.extend_from_slice(base.as_bytes());
        }
        let slots = self.observatory_tab_slots();
        if let (Some((_, first, _)), Some((_, last, _))) = (slots.first(), slots.last()) {
            let mut labels = [""; ObservatoryTab::ALL.len()];
            for (label, (_, _, text)) in labels.iter_mut().zip(&slots) {
                *label = text;
            }
            let selected = slots
                .iter()
                .position(|(tab, _, _)| *tab == self.observatory_tab)
                .unwrap_or(0);
            chrome::render_tab_strip(
                ops,
                Rect::new(first.x, first.y, last.right() - first.x, 1),
                &labels[..slots.len()],
                selected,
                t,
            );
            col = usize::from(last.right());
            ops.extend_from_slice(base.as_bytes());
        }
        while col < cols {
            ops.push(b' ');
            col += 1;
        }
        ops.extend_from_slice(b"\x1b[0m");
    }

    /// Screen position of the active pane's visible cursor (its copy-mode
    /// cursor when in copy-mode, otherwise the terminal cursor). `None` once
    /// the last window has closed: output that arrived in the same poll turn
    /// as the pane's end of file is still broadcast after the close.
    pub(super) fn active_cursor_pos(&self) -> Option<(u16, u16)> {
        let active = self.input_pane();
        let pane = self.panes.get(&active)?;
        let rect = self.visible_pane_rect(active)?;
        Some(match &pane.copy {
            Some(copy) => copy.cursor_pos(rect),
            None => {
                let (cx, cy) = pane.term.cursor();
                (rect.x + cx, rect.y + cy)
            }
        })
    }

    pub(super) fn active_cursor_visible(&self) -> bool {
        if (self.today.is_some() || self.overview.is_some()) && !self.overwatch_focused {
            return false;
        }
        if self.context_menu.is_some()
            || (self.overwatch_focused && self.overwatch_chat_pane().is_none())
        {
            return false;
        }
        if self.files.focused && self.file_manager_visible() {
            return false;
        }
        self.panes
            .get(&self.input_pane())
            .is_none_or(|pane| pane.copy.is_some() || pane.term.cursor_visible())
    }

    /// The cursor-position escape for the active pane. Only for full frames,
    /// where every client's renderer is invalidated around the send; on the
    /// incremental path the cursor must go through `Renderer::place_cursor`
    /// so the position cache stays truthful.
    pub(super) fn append_cursor(&self, ops: &mut Vec<u8>) {
        if let Some((col, row)) = self.active_cursor_pos() {
            ops.extend_from_slice(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
        }
        ops.extend_from_slice(if self.active_cursor_visible() {
            b"\x1b[?25h"
        } else {
            b"\x1b[?25l"
        });
    }

    pub(super) fn full_repaint_direct_client(&mut self, reg: &Registry, token: Token) {
        let Server { clients, panes, .. } = self;
        let Some(pane_id) = clients
            .get(&token)
            .and_then(|client| client.direct.as_ref().map(|direct| direct.pane))
        else {
            return;
        };
        let Some(pane) = panes.get(&pane_id) else {
            return;
        };
        let cursor = pane.term.cursor();
        let cursor_visible = pane.term.cursor_visible();
        let Some(client) = clients.get_mut(&token) else {
            return;
        };
        let mut ops = Vec::new();
        client.renderer.set_dim(false);
        client.renderer.render_full(pane.term.grid(), &mut ops);
        client.renderer.place_cursor(cursor.0, cursor.1, &mut ops);
        ops.extend_from_slice(if cursor_visible {
            b"\x1b[?25h"
        } else {
            b"\x1b[?25l"
        });
        if let Some(direct) = client.direct.as_mut() {
            direct.last_cursor_visible = Some(cursor_visible);
        }
        client.queue_render(&encode_frame(&ServerMessage::RenderOps(ops)));
        client.flush();
        let _ = set_interest(reg, client, token);
    }

    pub(super) fn attach_direct_client(
        &mut self,
        reg: &Registry,
        token: Token,
        pane: PaneId,
        role: PaneAttachRole,
    ) {
        let was_attached = self
            .clients
            .get(&token)
            .is_some_and(|client| client.attached);
        self.close_inbox_reader(token);
        if let Some(client) = self.clients.get_mut(&token) {
            client.direct_only = true;
            client.attached = false;
        }
        self.promote_pane_now(reg, pane);
        let Some(target) = self.panes.get(&pane) else {
            if let Some(client) = self.clients.get_mut(&token) {
                client.queue(&encode_frame(&ServerMessage::PaneAttachRejected {
                    pane,
                    reason: "Pane does not exist".into(),
                }));
                client.flush();
                let _ = set_interest(reg, client, token);
            }
            if was_attached && self.recompute_client_geometry() {
                self.relayout();
                self.full_repaint_all(reg);
            }
            return;
        };
        let cols = target.term.grid().width();
        let rows = target.term.grid().height();
        let controller = self.clients.iter().find_map(|(candidate, client)| {
            (*candidate != token)
                .then_some(client.direct.as_ref())
                .flatten()
                .filter(|direct| direct.pane == pane && direct.role.can_control())
                .map(|_| *candidate)
        });
        if role == PaneAttachRole::Controller && controller.is_some() {
            if let Some(client) = self.clients.get_mut(&token) {
                client.queue(&encode_frame(&ServerMessage::PaneAttachRejected {
                    pane,
                    reason: "Pane already has a controller; request takeover explicitly".into(),
                }));
                client.flush();
                let _ = set_interest(reg, client, token);
            }
            if was_attached && self.recompute_client_geometry() {
                self.relayout();
                self.full_repaint_all(reg);
            }
            return;
        }
        if role == PaneAttachRole::Takeover {
            let revoked: Vec<Token> = self
                .clients
                .iter()
                .filter_map(|(candidate, client)| {
                    (*candidate != token)
                        .then_some(client.direct.as_ref())
                        .flatten()
                        .filter(|direct| direct.pane == pane && direct.role.can_control())
                        .map(|_| *candidate)
                })
                .collect();
            for revoked_token in revoked {
                if let Some(client) = self.clients.get_mut(&revoked_token) {
                    if let Some(direct) = client.direct.as_mut() {
                        direct.role = PaneAttachRole::Observer;
                    }
                    client.queue(&encode_frame(&ServerMessage::PaneAttachRevoked {
                        pane,
                        reason: "another attachment took control".into(),
                    }));
                    client.flush();
                    let _ = set_interest(reg, client, revoked_token);
                }
            }
        }

        if let Some(client) = self.clients.get_mut(&token) {
            client.attached = false;
            client.overlay = false;
            client.direct = Some(DirectAttachment {
                pane,
                role,
                last_cursor_visible: None,
            });
            client.renderer.invalidate();
            client.queue(&encode_frame(&ServerMessage::PaneAttached {
                pane,
                role,
                cols,
                rows,
            }));
            client.flush();
            let _ = set_interest(reg, client, token);
        }
        if was_attached && self.recompute_client_geometry() {
            self.relayout();
            self.full_repaint_all(reg);
        }
        self.full_repaint_direct_client(reg, token);
    }

    pub(super) fn active_nested_input(&self) -> bool {
        if ((self.today.is_some() || self.overview.is_some()) && !self.overwatch_focused)
            || self.context_menu.is_some()
        {
            return false;
        }
        self.panes
            .get(&self.input_pane())
            .is_some_and(|pane| pane.term.nested_input())
    }

    pub(super) fn broadcast_nested_input(&mut self, reg: &Registry) {
        let message = encode_frame(&ServerMessage::NestedInput {
            enabled: self.active_nested_input(),
        });
        for (token, client) in &mut self.clients {
            if client.attached && client.direct.is_none() {
                client.queue(&message);
                client.flush();
                let _ = set_interest(reg, client, *token);
            }
        }
    }

    pub(super) fn workspace_frames(
        &self,
        only: Option<Token>,
        draw: fn(&Self, bool, Rail<'_>) -> Vec<u8>,
    ) -> WorkspaceFrames {
        let mut frames = WorkspaceFrames::default();
        if let Some(token) = only {
            let Some(client) = self.clients.get(&token) else {
                return frames;
            };
            if client.direct.is_some() {
                return frames;
            }
            if let Some(state) = client.combined_projects.as_ref() {
                if !client.attached {
                    return frames;
                }
                let mut ops = draw(
                    self,
                    client.remote,
                    Some((state, client.combined_project_scroll)),
                );
                if let Some(reveal) = self.sidebar_label_ops_for(token) {
                    ops.extend(reveal);
                }
                frames
                    .revealed
                    .insert(token, encode_frame(&ServerMessage::RenderOps(ops)));
            } else {
                let ops = draw(self, client.remote, None);
                frames
                    .revealed
                    .extend(self.sidebar_label_frames(&ops, client.remote, Some(token)));
                frames.shared[usize::from(client.remote)] =
                    encode_frame(&ServerMessage::RenderOps(ops));
            }
            return frames;
        }
        for remote in [false, true] {
            let needed = self.clients.values().any(|client| {
                client.attached
                    && client.direct.is_none()
                    && client.remote == remote
                    && client.combined_projects.is_none()
            });
            if needed {
                let ops = draw(self, remote, None);
                frames
                    .revealed
                    .extend(self.sidebar_label_frames(&ops, remote, None));
                frames.shared[usize::from(remote)] = encode_frame(&ServerMessage::RenderOps(ops));
            }
        }
        for (&token, client) in &self.clients {
            if !client.attached || client.direct.is_some() {
                continue;
            }
            let Some(state) = client.combined_projects.as_ref() else {
                continue;
            };
            let mut ops = draw(
                self,
                client.remote,
                Some((state, client.combined_project_scroll)),
            );
            if let Some(reveal) = self.sidebar_label_ops_for(token) {
                ops.extend(reveal);
            }
            frames
                .revealed
                .insert(token, encode_frame(&ServerMessage::RenderOps(ops)));
        }
        frames
    }

    pub(super) fn full_repaint_all(&mut self, reg: &Registry) {
        self.sync_attention(true);
        self.broadcast_switcher(reg);
        let replacing_with_today = self.today.is_some();
        let area = self.chrome_area().0;
        if let Some(view) = self.today.as_mut() {
            if (view.grid.width(), view.grid.height()) != (area.w, area.h) {
                view.grid = uniterm_core::Grid::new(area.w, area.h);
            }
            view.graph_enabled = self.config.run_graph;
            view.compose(&self.config.theme);
            view.grid.clear_damage();
        }
        self.sync_chrome_viewports();
        self.sync_file_viewport();
        let frames = self.workspace_frames(None, Self::build_workspace_frame);
        let nested_input = self.active_nested_input();
        // The frame parked the cursor itself (except the overview, which has
        // no pane cursor); record what clients now show so the next
        // cursor-only broadcast compares against reality.
        self.last_cursor = if self.context_menu.is_some() {
            None
        } else {
            self.active_cursor_pos()
        };
        self.last_cursor_visible = Some(self.active_cursor_visible());
        // Visible panes' damage is now reflected in the full frame; clear it so
        // the next incremental render starts clean.
        let visible: Vec<PaneId> = self
            .current_layout
            .panes
            .iter()
            .map(|(p, _)| *p)
            .chain(
                self.overwatch_chat_pane()
                    .filter(|_| self.overwatch_rect().is_some()),
            )
            .collect();
        for pid in visible {
            self.cancel_pane_render(pid);
            if let Some(p) = self.panes.get_mut(&pid) {
                p.term.grid_mut().clear_damage();
            }
        }
        let title = self.window_title();
        // Every attached client receives this title, so later output must not
        // send it again until it changes.
        self.last_broadcast_title = title.clone();
        let direct_tokens: Vec<Token> = self
            .clients
            .iter()
            .filter_map(|(token, client)| client.direct.as_ref().map(|_| *token))
            .collect();
        let Server { clients, .. } = self;
        for (tok, c) in clients.iter_mut() {
            if !c.attached {
                continue;
            }
            if let Some(title) = &title {
                c.queue(&encode_frame(&ServerMessage::WindowTitle {
                    title: title.clone(),
                }));
            }
            if c.overlay {
                c.flush();
                let _ = set_interest(reg, c, *tok);
                continue;
            }
            if c.direct.is_some() {
                continue;
            }
            if replacing_with_today {
                c.final_frame = None;
            }
            c.renderer.invalidate();
            c.queue_render(frames.for_client(*tok, c.remote));
            c.queue(&encode_frame(&ServerMessage::NestedInput {
                enabled: nested_input,
            }));
            c.flush();
            let _ = set_interest(reg, c, *tok);
        }
        for token in direct_tokens {
            self.full_repaint_direct_client(reg, token);
        }
    }

    /// Build only the event-driven chrome: both rails, the status
    /// bar, and any notification or context menu, then park the cursor back on
    /// the active pane. Unlike [`Server::build_workspace_frame`] this emits no
    /// screen clear and repaints no pane cell, so a chrome change (an agent
    /// status pill, a git stat, a fleet entry) never blanks the terminal.
    pub(super) fn build_chrome_ops(
        &self,
        remote: bool,
        combined: Option<(&CombinedProjectsState, usize)>,
    ) -> Vec<u8> {
        // Split lines belong to the layout. They are already on screen and
        // pane damage is clipped to the content on either side of them.
        let mut ops = Vec::new();
        self.draw_sidebar_for(&mut ops, remote, combined);
        self.draw_observatory_sidebar(&mut ops);
        self.draw_status(&mut ops);
        self.draw_notification(&mut ops);
        if let Some(menu) = &self.context_menu {
            menu.render(&self.config.theme, self.cols, self.rows, &mut ops);
        }
        self.append_cursor(&mut ops);
        ops
    }

    /// Repaint only chrome for one attachment (for example when its opt-in
    /// combined Projects rail changes or scrolls) without disturbing peers.
    pub(super) fn repaint_chrome_client(&mut self, reg: &Registry, token: Token) {
        if self.clients.get(&token).is_none_or(|client| {
            !client.attached || client.dead || client.overlay || client.direct.is_some()
        }) {
            return;
        }
        self.sync_chrome_viewports();
        let frames = self.workspace_frames(Some(token), Self::build_chrome_ops);
        if let Some(c) = self.clients.get_mut(&token) {
            c.renderer.invalidate();
            c.queue_render(frames.for_client(token, c.remote));
            c.flush();
            let _ = set_interest(reg, c, token);
        }
    }

    /// Repaint the chrome for every attached client without a screen clear or
    /// a pane repaint (Decision R2/R3). Use this for event-driven chrome
    /// updates that leave the layout and pane content unchanged - agent
    /// status, git stats, fleet membership, dev servers, the waiting queue -
    /// where [`Server::full_repaint_all`] would clear the whole screen and
    /// flicker the static rails while a pane streams. Pane content stays
    /// current through [`Server::broadcast_pane_damage`]. Overview tiles stay
    /// static while their surrounding Tab and Project attention markers can change.
    pub(super) fn repaint_chrome_all(&mut self, reg: &Registry) {
        self.broadcast_switcher(reg);
        let changed = self.sync_attention(false);
        if !changed && self.overview.is_some() && self.overwatch_rect().is_none() {
            return;
        }
        self.repaint_visible_chrome(reg);
    }

    /// Explicit tab-strip changes also repaint the chrome drawn in overview.
    pub(super) fn repaint_visible_chrome(&mut self, reg: &Registry) {
        self.repaint_chrome_except(reg, None);
    }

    // A viewer about to receive a complete frame already gets the new markers.
    fn repaint_chrome_except(&mut self, reg: &Registry, skip: Option<Token>) {
        self.sync_chrome_viewports();
        self.sync_file_viewport();
        let frames = self.workspace_frames(None, Self::build_chrome_ops);
        let title = self.window_title();
        // The chrome frame parked the cursor on the active pane, so record
        // what clients now show for the next cursor-only broadcast.
        let cursor = if self.context_menu.is_some() {
            None
        } else {
            self.active_cursor_pos()
        };
        let cursor_visible = self.active_cursor_visible();
        // The window title rarely changes on a chrome tick (it carries no agent
        // status), so only broadcast it when it actually changed - re-setting
        // the terminal title on every status flip is its own kind of flicker.
        let title_changed = title != self.last_broadcast_title;
        if title_changed {
            self.last_broadcast_title = title.clone();
        }
        self.last_cursor = cursor;
        self.last_cursor_visible = Some(cursor_visible);
        let Server { clients, .. } = self;
        for (tok, c) in clients.iter_mut() {
            if !c.attached || Some(*tok) == skip {
                continue;
            }
            // A direct client streams one pane and shows no chrome.
            if c.direct.is_some() {
                continue;
            }
            if title_changed {
                if let Some(title) = &title {
                    c.queue(&encode_frame(&ServerMessage::WindowTitle {
                        title: title.clone(),
                    }));
                }
            }
            // An overlay client (a modal) owns its screen; it will repaint the
            // chrome itself when the overlay closes.
            if c.overlay {
                c.flush();
                let _ = set_interest(reg, c, *tok);
                continue;
            }
            // The chrome ops are raw CUP/SGR the per-client renderer did not
            // author, so its cursor and style caches are now stale. Invalidate
            // them (this does not force a full pane repaint - the next render
            // still paints only damaged cells, just with an explicit position
            // and style) so no later pane run paints at the wrong place.
            c.renderer.invalidate();
            c.queue_render(frames.for_client(*tok, c.remote));
            c.flush();
            let _ = set_interest(reg, c, *tok);
        }
    }

    pub(super) fn full_repaint_client(&mut self, reg: &Registry, token: Token) {
        self.repaint_client(reg, token, false);
    }

    pub(super) fn recover_client(&mut self, reg: &Registry, token: Token) {
        self.repaint_client(reg, token, true);
    }

    fn repaint_client(&mut self, reg: &Registry, token: Token, recovery: bool) {
        if let Some(client) = self.clients.get(&token) {
            if client.direct.is_some() {
                self.full_repaint_direct_client(reg, token);
                return;
            }
            if client.direct_only {
                return;
            }
        }
        self.sync_chrome_viewports();
        self.sync_file_viewport();
        let attention_changed = self.sync_attention(true);
        let same_size = self
            .clients
            .get(&token)
            .is_some_and(|client| (client.cols, client.rows) == (self.cols, self.rows));
        let frames = self.workspace_frames(
            Some(token),
            if recovery && same_size {
                Self::build_recovery_frame
            } else {
                Self::build_workspace_frame
            },
        );
        let nested_input = self.active_nested_input();
        if self.context_menu.is_none() {
            self.last_cursor = self.active_cursor_pos();
        }
        self.last_cursor_visible = Some(self.active_cursor_visible());
        let title = self.window_title();
        // When this is the only attached client, its title is the broadcast
        // state; with peers, the next change still reaches everyone.
        let sole_client = self
            .clients
            .values()
            .filter(|client| client.attached)
            .count()
            <= 1;
        if attention_changed && !sole_client {
            self.repaint_chrome_except(reg, Some(token));
        }
        if sole_client {
            self.last_broadcast_title = title.clone();
        }
        let Server { clients, .. } = self;
        if let Some(c) = clients.get_mut(&token) {
            if let Some(title) = title {
                c.queue(&encode_frame(&ServerMessage::WindowTitle { title }));
            }
            c.renderer.invalidate();
            c.queue_render(frames.for_client(token, c.remote));
            c.queue(&encode_frame(&ServerMessage::NestedInput {
                enabled: nested_input,
            }));
            c.flush();
            let _ = set_interest(reg, c, token);
        }
    }

    pub(super) fn broadcast_direct_pane_damage(&mut self, reg: &Registry, pane_id: PaneId) {
        let Server { clients, panes, .. } = self;
        let Some(pane) = panes.get(&pane_id) else {
            return;
        };
        let cursor = pane.term.cursor();
        let cursor_visible = pane.term.cursor_visible();
        for (token, client) in clients.iter_mut() {
            if client
                .direct
                .as_ref()
                .is_none_or(|direct| direct.pane != pane_id)
            {
                continue;
            }
            let Some(mut ops) = client.begin_damage() else {
                continue;
            };
            let session = &mut client.session;
            session.renderer.set_dim(false);
            session
                .renderer
                .render_live_pane(pane_id, pane.term.grid(), (0, 0), true, &mut ops);
            let Some(direct) = session.direct.as_mut() else {
                continue;
            };
            session.renderer.place_cursor(cursor.0, cursor.1, &mut ops);
            if direct.last_cursor_visible != Some(cursor_visible) {
                ops.extend_from_slice(if cursor_visible {
                    b"\x1b[?25h"
                } else {
                    b"\x1b[?25l"
                });
                direct.last_cursor_visible = Some(cursor_visible);
            }
            client.finish_damage(reg, *token, ops);
        }
    }

    /// Paint one pane's damage to Workspace and direct attachments, then clear it.
    /// Also re-parks the visible cursor whenever it moved since the last
    /// frame, even with no damage at all - typing a space over an already
    /// blank cell changes no cell but does move the cursor.
    pub(super) fn broadcast_pane_damage(&mut self, reg: &Registry, pane_id: PaneId) {
        self.cancel_pane_render(pane_id);
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            let grid = pane.term.grid();
            let replaced_screen = grid.height() > 0 && grid.pending_scroll_up() >= grid.height();
            pane.output_render
                .painted(std::time::Instant::now(), replaced_screen);
        }
        self.broadcast_direct_pane_damage(reg, pane_id);
        // The overview is a static picker; pane output keeps updating the
        // model silently and repaints when the overview closes.
        if ((self.today.is_some() || self.overview.is_some())
            && self.overwatch_chat_pane() != Some(pane_id))
            || self.context_menu.is_some()
        {
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                pane.term.grid_mut().clear_damage();
            }
            return;
        }
        let Some(rect) = self.visible_pane_rect(pane_id) else {
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                pane.term.grid_mut().clear_damage();
            }
            return; // pane is in a background window or occluded by zoom
        };
        let cursor = self.active_cursor_pos();
        let cursor_visible = self.active_cursor_visible();
        let terminal_cols = self.cols;
        let Server {
            clients,
            panes,
            last_cursor,
            last_cursor_visible,
            ..
        } = self;
        let Some(pane) = panes.get_mut(&pane_id) else {
            return;
        };
        // In copy-mode the viewport is frozen; live output updates the model
        // (and scrollback) but must not paint over the copy view.
        if pane.copy.is_some() {
            return;
        }
        // Zero frames when nothing visible changed: no damage and the cursor
        // is already where the clients show it.
        if !pane.term.grid().is_dirty()
            && cursor == *last_cursor
            && Some(cursor_visible) == *last_cursor_visible
        {
            return;
        }
        for (tok, c) in clients.iter_mut() {
            if !c.attached || c.overlay {
                continue;
            }
            let Some(mut ops) = c.begin_damage() else {
                continue;
            };
            c.renderer.set_dim(false);
            c.renderer.render_live_pane(
                pane_id,
                pane.term.grid(),
                (rect.x, rect.y),
                rect.x == 0 && rect.w == terminal_cols,
                &mut ops,
            );
            // Park the visible cursor through the renderer so its position
            // cache stays truthful; a raw CUP appended here desyncs the cache
            // and the next batch paints its runs at the wrong place.
            if let Some((col, row)) = cursor {
                c.renderer.place_cursor(col, row, &mut ops);
            }
            if Some(cursor_visible) != *last_cursor_visible {
                ops.extend_from_slice(if cursor_visible {
                    b"\x1b[?25h"
                } else {
                    b"\x1b[?25l"
                });
            }
            c.finish_damage(reg, *tok, ops);
        }
        pane.term.grid_mut().clear_damage();
        *last_cursor = cursor;
        *last_cursor_visible = Some(cursor_visible);
    }
}

pub(super) fn format_change_count(value: u32) -> String {
    if value >= 100_000 {
        format!("{}k", value.saturating_add(500) / 1_000)
    } else if value >= 10_000 {
        let tenths = value.saturating_add(50) / 100;
        format!("{}.{:01}k", tenths / 10, tenths % 10)
    } else {
        value.to_string()
    }
}

pub(super) fn fit_cell_text(text: &str, width: usize) -> String {
    let mut fitted = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let grapheme_width = grapheme.width();
        if used.saturating_add(grapheme_width) > width {
            break;
        }
        fitted.push_str(grapheme);
        used = used.saturating_add(grapheme_width);
    }
    fitted.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    fitted
}

pub(super) fn sanitize_chrome_text(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|character| !character.is_control() && *character != '\u{7f}')
        .take(limit)
        .collect()
}

/// Render a small bounded template without allocation proportional to unknown
/// input. Unknown or unclosed tokens reject the whole template, so a typo never
/// leaks literal braces into terminal chrome. Doubled braces are literals.
pub(super) fn render_named_template<'a>(
    template: &str,
    mut value: impl FnMut(&str) -> Option<&'a str>,
) -> Option<String> {
    if template.len() > 2048 {
        return None;
    }
    let mut output = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'{' if bytes.get(index + 1) == Some(&b'{') => {
                output.push('{');
                index += 2;
            }
            b'}' if bytes.get(index + 1) == Some(&b'}') => {
                output.push('}');
                index += 2;
            }
            b'{' => {
                let rest = &template[index + 1..];
                let end = rest.find('}')?;
                output.push_str(value(&rest[..end])?);
                index += end + 2;
            }
            b'}' => return None,
            _ => {
                let character = template[index..].chars().next()?;
                output.push(character);
                index += character.len_utf8();
            }
        }
        if output.len() > 4096 {
            return None;
        }
    }
    Some(output)
}

pub(super) fn fit_centered_ellipsis(text: &str, width: usize) -> String {
    chrome::unpadded_label(text, width, uniterm_core::TabLabelAlignment::Center)
}

/// Center a button label while placing an indivisible spare cell on its
/// leading side. This keeps near-full-width labels from appearing left-aligned.
pub(super) fn fit_centered_button_label(text: &str, width: usize) -> String {
    let text_width = text.width();
    if text_width > width {
        return fit_centered_ellipsis(text, width);
    }
    let remaining = width - text_width;
    let left = remaining.div_ceil(2);
    let right = remaining - left;
    format!("{}{}{}", " ".repeat(left), text, " ".repeat(right))
}

pub(super) fn file_sidebar_rows_for(area: Rect, has_git_changes: bool) -> FileSidebarRows {
    let content = chrome::RightPanelLayout::new(area, 3).content;
    let content_start = content.y;
    let divider = has_git_changes.then(|| content_start.saturating_add(1));
    let tree_start = divider.map_or(content_start, |row| row.saturating_add(1));
    let tree_end = content.bottom().max(tree_start);
    FileSidebarRows {
        divider,
        tree_start,
        tree_end,
    }
}

/// Shell-prompt-style Project path: home becomes `~` and every parent folder
/// is reduced to its first grapheme while the leaf stays readable. A hidden
/// folder keeps the grapheme after its dot, as fish's `prompt_pwd` does, so
/// `.local` reads `.l` rather than a bare `.`.
pub(super) fn compact_project_path(path: &str) -> String {
    let home = std::env::var_os("HOME")
        .and_then(|value| value.into_string().ok())
        .filter(|value| path == value || path.starts_with(&format!("{value}/")));
    let (prefix, relative) = if let Some(home) = home {
        (
            "~",
            path.strip_prefix(&home)
                .unwrap_or(path)
                .trim_start_matches('/'),
        )
    } else if path.starts_with('/') {
        ("", path.trim_start_matches('/'))
    } else {
        ("", path)
    };
    let parts: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return if prefix == "~" {
            "~".into()
        } else {
            "/".into()
        };
    }
    let mut out = if prefix == "~" {
        "~/".to_string()
    } else if path.starts_with('/') {
        "/".to_string()
    } else {
        String::new()
    };
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push('/');
        }
        if index + 1 == parts.len() {
            out.push_str(part);
        } else {
            let keep = if part.starts_with('.') { 2 } else { 1 };
            out.extend(part.graphemes(true).take(keep));
        }
    }
    out
}

/// The source row or column that one overview miniature cell shows along an
/// axis, or `None` past the end of a source smaller than its miniature.
///
/// Real reductions sample nearest-neighbour. Close to 1:1, as for a lone Tab
/// whose tile only loses its border, sampling deletes isolated cells mid-word
/// ("payment webhooks" read "payment ebhooks"), so a reduction of at most a
/// quarter crops instead, the way a smaller terminal shows the pane: the
/// leading edge stays, unless that would hide `keep` (the cursor row).
pub(super) fn mini_source(index: u16, mini: u16, source: u16, keep: u16) -> Option<u16> {
    if mini >= source {
        return (index < source).then_some(index);
    }
    if u32::from(mini) * 4 >= u32::from(source) * 3 {
        let start = keep
            .saturating_add(1)
            .saturating_sub(mini)
            .min(source - mini);
        return Some(start + index);
    }
    let sampled = u32::from(index) * u32::from(source) / u32::from(mini);
    Some(sampled.min(u32::from(source) - 1) as u16)
}

/// Draw the pane-boundary dividers (box-drawing lines in the theme colour).
pub(super) fn draw_dividers(layout: &Layout, color: uniterm_core::Color, ops: &mut Vec<u8>) {
    if layout.dividers.is_empty() {
        return;
    }
    // The last pane cell can leave blink, reverse video or a background
    // active, even across frames. Start the divider with its own rendition.
    ops.extend_from_slice(format!("\x1b[0;{};49m", color.sgr_fg()).as_bytes());
    for d in &layout.dividers {
        match d.dir {
            SplitDir::Horizontal => {
                for y in d.rect.y..d.rect.bottom() {
                    ops.extend_from_slice(format!("\x1b[{};{}H", y + 1, d.rect.x + 1).as_bytes());
                    ops.extend_from_slice("\u{2502}".as_bytes()); // vertical line
                }
            }
            SplitDir::Vertical => {
                ops.extend_from_slice(
                    format!("\x1b[{};{}H", d.rect.y + 1, d.rect.x + 1).as_bytes(),
                );
                for _ in 0..d.rect.w {
                    ops.extend_from_slice("\u{2500}".as_bytes()); // horizontal line
                }
            }
        }
    }
    ops.extend_from_slice(b"\x1b[0m");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_dividers_do_not_inherit_blink_or_background_from_pane_output() {
        use uniterm_core::Attrs;

        let color = Color::Rgb(127, 137, 155);
        let mut ops = Vec::new();
        let area = Rect::new(0, 0, 5, 5);
        let single = LayoutNode::Leaf(PaneId(1));
        draw_dividers(&single.compute(area), color, &mut ops);
        assert!(ops.is_empty());

        for (dir, glyph) in [(SplitDir::Horizontal, '│'), (SplitDir::Vertical, '─')] {
            let mut tree = single.clone();
            assert!(tree.split(PaneId(1), dir, PaneId(2)));
            let layout = tree.compute(area);
            let rect = layout.rect_of(PaneId(2)).unwrap();
            let mut pane = Terminal::new(rect.w, rect.h);
            pane.grid_mut().clear_damage();
            pane.feed(b"\x1b[999;999H\x1b[5;7;41mZ\x1b[0m");

            // The last painted cell sets the host's rendition on attach.
            // A divider repair can also follow styled pane damage.
            let mut screen = Terminal::new(area.w, area.h);
            for full in [true, false] {
                ops.clear();
                if full {
                    Renderer::new().render_pane_full(pane.grid(), rect.x, rect.y, &mut ops);
                } else {
                    Renderer::new().render_pane_damage(pane.grid(), rect.x, rect.y, &mut ops);
                    screen.feed(&ops);
                    ops.clear();
                }
                draw_dividers(&layout, color, &mut ops);
                screen.feed(&ops);
                assert_ne!(screen.grid().get(4, 4).attrs.0 & Attrs::BLINK.0, 0);
                let line = layout.dividers[0].rect;
                for y in line.y..line.bottom() {
                    for x in line.x..line.right() {
                        let cell = screen.grid().get(x, y);
                        assert_eq!(cell.ch, glyph);
                        assert_eq!(cell.fg, color);
                        assert_eq!(cell.attrs, Attrs::NONE);
                        assert_eq!(cell.bg, Color::Default);
                    }
                }
            }
        }
    }

    #[test]
    fn tab_indicators_keep_the_ordinal_in_tight_slots_and_fit_unicode_names() {
        use uniterm_core::TabLabelAlignment::{Center, Left, Right};
        for alignment in [Left, Center, Right] {
            for (width, number, expected) in [
                (1, 7, "!"),
                (2, 7, "!7"),
                (3, 7, "! 7"),
                (5, 12, "!12"),
                (5, 123, "!123"),
            ] {
                let label = numbered_tab_label(
                    number,
                    Some("work"),
                    Some(TabMarker::Waiting),
                    width,
                    alignment,
                );
                assert_eq!(label.width(), width);
                assert_eq!(label.trim(), expected);
            }
            let label =
                numbered_tab_label(3, Some("修👩‍💻👩‍💻"), Some(TabMarker::Completed), 10, alignment);
            assert_eq!(label.width(), 10);
            assert_eq!(label.trim(), "● 3:修…");
        }
    }

    #[test]
    fn project_name_clipping_reserves_both_attention_indicators() {
        let both = AgentAttention {
            waiting: 2,
            completed: true,
        }
        .project_badge();
        assert_eq!(project_name_with_attention("A", &both, 12), "A !2 ●");
        assert_eq!(
            project_name_with_attention("日本語で長い", &both, 10),
            "日本… !2 ●"
        );
    }

    #[test]
    fn fixed_chrome_text_clips_and_pads_to_its_cell_width() {
        assert_eq!(fit_cell_text("workspace", 4), "work");
        assert_eq!(fit_cell_text("tab", 8), "tab     ");
        assert_eq!(fit_cell_text("馈x", 2), "馈");
        assert_eq!(fit_cell_text("👩‍💻x", 2), "👩‍💻");
    }

    #[test]
    fn observatory_tab_labels_center_and_ellipsize() {
        assert_eq!(fit_centered_ellipsis("Agents", 12), "   Agents   ");
        assert_eq!(fit_centered_ellipsis("Files", 12), "   Files    ");
        assert_eq!(fit_centered_ellipsis("Servers", 6), "Serve…");
        assert_eq!(fit_centered_ellipsis("Servers", 1), "…");
        assert_eq!(fit_centered_ellipsis("馈x", 6), " 馈x  ");
    }

    #[test]
    fn templates_reject_unknown_tokens_and_sanitize_terminal_controls() {
        let workspace = "Uniterm";
        assert_eq!(
            render_named_template("{{{workspace}}}", |token| {
                (token == "workspace").then_some(workspace)
            })
            .as_deref(),
            Some("{Uniterm}")
        );
        assert!(render_named_template("{misspelled}", |_| None).is_none());
        assert_eq!(
            sanitize_chrome_text("safe\x1b]9;forged\x07", 512),
            "safe]9;forged"
        );
    }

    #[test]
    fn footer_button_labels_keep_odd_padding_on_the_leading_side() {
        assert_eq!(fit_centered_button_label("New Task", 9), " New Task");
        assert_eq!(fit_centered_button_label("Tasks...", 11), "  Tasks... ");
        assert_eq!(fit_centered_button_label("Config", 11), "   Config  ");
    }

    #[test]
    fn file_sidebar_click_rows_follow_the_optional_git_summary() {
        let area = Rect::new(0, 1, 30, 12);
        let clean = file_sidebar_rows_for(area, false);
        assert_eq!(clean.divider, None);
        assert_eq!(clean.slot_at(3), None);
        assert_eq!(clean.slot_at(4), Some(0));

        let changed = file_sidebar_rows_for(area, true);
        assert_eq!(changed.divider, Some(5));
        assert_eq!(changed.slot_at(5), None);
        assert_eq!(changed.slot_at(6), Some(0));
        assert_eq!(changed.capacity(), clean.capacity().saturating_sub(2));
    }

    #[test]
    fn overview_miniatures_crop_near_full_size_and_sample_real_reductions() {
        let axis = |mini, source, keep| -> Vec<Option<u16>> {
            (0..mini)
                .map(|i| mini_source(i, mini, source, keep))
                .collect()
        };
        // A lone Tab's tile loses two border cells: crop, never drop a cell
        // mid-line. Columns keep the left edge; rows keep the cursor in view.
        assert_eq!(axis(8, 10, 0), (0..8).map(Some).collect::<Vec<_>>());
        assert_eq!(axis(8, 10, 2), (0..8).map(Some).collect::<Vec<_>>());
        assert_eq!(axis(8, 10, 9), (2..10).map(Some).collect::<Vec<_>>());
        assert_eq!(axis(8, 10, 8), (1..9).map(Some).collect::<Vec<_>>());
        // A tile at least as large as the pane shows it 1:1 with blank cells.
        assert_eq!(axis(4, 3, 2), vec![Some(0), Some(1), Some(2), None]);
        assert_eq!(axis(2, 0, 0), vec![None, None]);
        // Below three quarters the miniature samples the whole source.
        assert_eq!(
            axis(5, 10, 9),
            vec![Some(0), Some(2), Some(4), Some(6), Some(8)]
        );
        assert_eq!(axis(7, 10, 0).len(), 7);
        assert_eq!(axis(7, 10, 0)[6], Some(8));
    }

    #[test]
    fn large_git_change_counts_stay_compact() {
        assert_eq!(format_change_count(9_999), "9999");
        assert_eq!(format_change_count(12_345), "12.3k");
        assert_eq!(format_change_count(250_000), "250k");
    }

    #[test]
    fn project_paths_use_shell_prompt_abbreviation() {
        assert_eq!(compact_project_path("/var/lib/uniterm"), "/v/l/uniterm");
        assert_eq!(
            compact_project_path("/srv/.local/share/uniterm"),
            "/s/.l/s/uniterm"
        );
        assert_eq!(compact_project_path("/srv/./.x/uniterm"), "/s/./.x/uniterm");
        if let Some(home) = std::env::var_os("HOME").and_then(|value| value.into_string().ok()) {
            assert_eq!(
                compact_project_path(&format!("{home}/Work/uniterm")),
                "~/W/uniterm"
            );
        }
    }
}
