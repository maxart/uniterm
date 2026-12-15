//! Mouse routing: chrome hit testing, selection, wheel handling, and the
//! reports forwarded to an application that asked for them.
//!
//! Clicks resolve to the same semantic commands the keybindings and the CLI
//! use, so a chrome control can never drift from its keyboard equivalent.

use super::*;
use crate::server::chrome_ui::SidebarProjectItem;

fn scroll_step(current: usize, kind: MouseKind) -> usize {
    if kind == MouseKind::WheelUp {
        current.saturating_sub(1)
    } else {
        current.saturating_add(1)
    }
}

impl Server {
    pub(super) fn handle_status_mouse(
        &mut self,
        reg: &Registry,
        client: Token,
        cx: u16,
        cy: u16,
        kind: MouseKind,
    ) -> bool {
        if self.handle_stack_mouse(reg, client, cx, cy, kind) {
            return true;
        }
        let (_, status_row) = self.chrome_area();
        if Some(cy) != status_row {
            return false;
        }
        if kind == MouseKind::Click && cx < self.workspace_button_width() {
            self.request_chrome_menu(
                reg,
                client,
                uniterm_proto::ChromeMenu::Workspace,
                Rect::new(0, cy, self.workspace_button_width(), 1),
                self.config.status_position == StatusPosition::Bottom,
            );
            return true;
        }
        if kind == MouseKind::Click {
            if let Some((tab, _, _)) = self
                .observatory_tab_slots()
                .into_iter()
                .find(|(_, rect, _)| rect.contains(cx, cy))
            {
                self.select_observatory_tab(reg, tab);
                return true;
            }
        }

        if self.today.is_some() {
            return true;
        }
        let layout = self.tab_bar_layout(false);
        if kind == MouseKind::Click && layout.new_tab.is_some_and(|rect| rect.contains(cx, cy)) {
            self.tab_scroll_follow_active = true;
            self.handle_command(reg, Command::NewWindow);
            return true;
        }
        if let Some(scroll) = layout.scroll_target(cx, cy, kind) {
            if scroll != layout.scroll {
                self.tab_scroll = scroll;
                self.tab_scroll_follow_active = false;
                self.repaint_visible_chrome(reg);
            }
            return true;
        }
        let Some(slot) = layout
            .tabs
            .into_iter()
            .find(|slot| slot.rect.contains(cx, cy))
        else {
            return true;
        };
        let Some(window) = self.root_tabs().get(slot.item).copied() else {
            return true;
        };
        if matches!(kind, MouseKind::Click | MouseKind::RightClick) {
            let left_today = self.close_today();
            let left_overview = self.overview.take().is_some();
            let files_released = self.focus_terminal_input();
            if kind == MouseKind::Click {
                self.tab_drag = Some((client, self.windows[window].active, (cx, cy)));
            }
            if window != self.active_window || left_today || left_overview {
                self.activate_window(reg, window);
                self.relayout();
                self.tab_scroll_follow_active = true;
                self.full_repaint_all(reg);
                self.persist();
            } else if files_released {
                self.repaint_chrome_all(reg);
            }
            if kind == MouseKind::RightClick {
                // The index is still valid: activation does not reorder Tabs.
                self.pin_tab_menu(client, window);
                self.request_chrome_menu(
                    reg,
                    client,
                    uniterm_proto::ChromeMenu::Tabs,
                    slot.rect,
                    self.config.status_position == StatusPosition::Bottom,
                );
            }
        }
        true
    }

    fn scroll_observatory_cards(&mut self, reg: &Registry, kind: MouseKind) {
        let index = self.observatory_tab.index();
        let before = self.observatory_scroll[index];
        self.observatory_scroll[index] = scroll_step(before, kind);
        let slots = match self.observatory_tab {
            ObservatoryTab::Agents => {
                self.observatory_agent_slots(self.observatory_agent_entries().len())
            }
            ObservatoryTab::WebServers => {
                self.observatory_web_slots(self.observatory_dev_server_entries().len())
            }
            _ => return,
        };
        self.observatory_scroll[index] = slots.first().map_or(0, |slot| slot.item);
        if self.observatory_scroll[index] != before {
            self.repaint_visible_chrome(reg);
        }
    }

    /// Resolve a mouse event at 1-based cell `(x, y)`: a click on a status-line
    /// window number selects that window; a click over a pane returns keyboard
    /// input to it. Hover does so only when focus-follows-mouse is enabled.
    pub(super) fn on_mouse(
        &mut self,
        reg: &Registry,
        client: Token,
        x: u16,
        y: u16,
        kind: MouseKind,
    ) {
        let cx = x.saturating_sub(1);
        let cy = y.saturating_sub(1);
        // The topmost menu owns its whole gesture. A press can move a Pane or
        // dismiss the menu before its release arrives at this attachment.
        let menu_open = self.context_menu.is_some();
        if let Some(attachment) = self.clients.get_mut(&client) {
            match kind {
                MouseKind::Click => attachment.context_mouse_pressed = menu_open,
                MouseKind::RightClick => attachment.context_mouse_pressed = false,
                MouseKind::Release if std::mem::take(&mut attachment.context_mouse_pressed) => {
                    return
                }
                MouseKind::Drag if attachment.context_mouse_pressed => return,
                _ => {}
            }
        }
        if self.context_menu.as_ref().is_some_and(|menu| {
            kind != MouseKind::RightClick || menu.contains(self.cols, self.rows, cx, cy)
        }) {
            self.handle_context_mouse(reg, client, cx, cy, kind);
            return;
        }
        if self.handle_sidebar_resize(reg, client, cx, cy, kind) {
            return;
        }
        self.hover_sidebar_label(reg, client, cx, cy);
        // Release outside the bar also cancels the drag. Only its initiating
        // client may move the Tab, and a closed source cannot move a replacement.
        if let Some((owner, pane, origin)) = self.tab_drag {
            if owner == client && matches!(kind, MouseKind::Drag | MouseKind::Release) {
                if kind == MouseKind::Release {
                    self.tab_drag = None;
                    if (cx, cy) == origin {
                        return;
                    }
                    let target = self
                        .tab_bar_layout(false)
                        .tabs
                        .into_iter()
                        .find(|slot| slot.rect.contains(cx, cy))
                        .and_then(|slot| self.root_tabs().get(slot.item).copied())
                        .or_else(|| {
                            self.stack_tab_layout(false)
                                .tabs
                                .into_iter()
                                .find(|slot| slot.rect.contains(cx, cy))
                                .and_then(|slot| self.stack_tabs().get(slot.item).copied())
                        });
                    let source = self.windows.iter().position(|tab| {
                        tab.project == self.active_project && tab.layout.contains_pane(pane)
                    });
                    if let (Some(source), Some(target)) = (source, target) {
                        let project_tabs = self.project_window_indices(self.active_project);
                        if self.move_tab_to(
                            source,
                            project_tabs
                                .iter()
                                .position(|index| *index == target)
                                .unwrap_or(0),
                        ) {
                            self.repaint_chrome_all(reg);
                        }
                    }
                }
                return;
            }
            if owner == client && kind == MouseKind::Click {
                self.tab_drag = None;
            }
        }
        if self.context_menu.is_none() && self.handle_scrolling_mouse(reg, client, cx, cy, kind) {
            return;
        }
        if self.handle_status_mouse(reg, client, cx, cy, kind) {
            return;
        }
        let sidebar = self.sidebar_width();
        if self.today.is_some() && self.chrome_area().0.contains(cx, cy) {
            let focus_changed = kind == MouseKind::Click && self.focus_terminal_input();
            self.today_mouse(reg, cx, cy, kind);
            if focus_changed {
                self.repaint_chrome_all(reg);
            }
            return;
        }
        if kind == MouseKind::RightClick && sidebar > 0 && cx < sidebar {
            let hit = self
                .client_project_slots(client)
                .into_iter()
                .find(|slot| cy >= slot.rect.y && cy < slot.rect.bottom());
            let combined = self
                .clients
                .get(&client)
                .and_then(|c| c.combined_projects.as_ref());
            if let Some(slot) = hit {
                match self.sidebar_project_item(combined, slot.item) {
                    Some(SidebarProjectItem::Current(project)) => {
                        let id = project.id;
                        self.request_chrome_menu(
                            reg,
                            client,
                            uniterm_proto::ChromeMenu::Project(id),
                            Rect::new(0, slot.rect.y, sidebar.saturating_sub(1), slot.rect.h),
                            cy >= self.rows / 2,
                        );
                    }
                    // External host Projects cannot target local Project mutations.
                    Some(SidebarProjectItem::External(_, _)) => {}
                    None => {}
                }
                return;
            }
            self.request_chrome_menu(
                reg,
                client,
                uniterm_proto::ChromeMenu::Projects,
                Rect::new(0, cy, sidebar.saturating_sub(1), 1),
                cy >= self.rows / 2,
            );
            return;
        }
        if self.handle_overwatch_mouse(reg, client, cx, cy, kind) {
            return;
        }
        if kind == MouseKind::RightClick {
            if self.config.pane_right_click {
                if let Some(pane) = self
                    .current_layout
                    .panes
                    .iter()
                    .find(|(_, rect)| rect.contains(cx, cy))
                    .map(|(pane, _)| *pane)
                    .filter(|pane| {
                        self.panes
                            .get(pane)
                            .is_some_and(|pane| pane.term.mouse_mode() != MouseMode::Off)
                    })
                {
                    let files_released = self.focus_terminal_input();
                    let wi = self.active_window;
                    if self.windows[wi].active != pane {
                        self.last_active_pane = Some(self.windows[wi].active);
                        self.windows[wi].active = pane;
                        let unzoomed = self.windows[wi].zoomed.take().is_some();
                        let promoted = self.promote_window_now(reg, wi);
                        self.finish_pane_focus(reg, unzoomed || promoted);
                    } else if files_released {
                        self.repaint_chrome_all(reg);
                    }
                    self.forward_mouse_to_app(reg, pane, cx, cy, kind);
                    return;
                }
            }
            self.open_context_menu(reg, cx, cy);
            return;
        }
        let observatory_width = self.observatory_width();
        if observatory_width > 0 && cx >= self.cols.saturating_sub(observatory_width) {
            let area = self.sidebar_area();
            match self.observatory_tab {
                ObservatoryTab::Overwatch => {}
                ObservatoryTab::Agents => {
                    if kind == MouseKind::Click {
                        if let Some((action, _, _)) = self
                            .observatory_agent_action_slots()
                            .into_iter()
                            .find(|(_, rect, _)| rect.contains(cx, cy))
                        {
                            if let Some(client_state) = self.clients.get_mut(&client) {
                                client_state.queue(&encode_frame(
                                    &ServerMessage::OpenChromeAction { action },
                                ));
                                client_state.flush();
                                let _ = set_interest(reg, client_state, client);
                            }
                            return;
                        }
                    }
                    if cy == area.bottom().saturating_sub(1) {
                        return;
                    }
                    let (scope_x, scope_width, _) =
                        self.observatory_scope_button(self.sidebar_agent_scope);
                    if kind == MouseKind::Click
                        && self.right_panel_layout(2).heading_row() == Some(cy)
                        && cx >= scope_x
                        && cx < scope_x.saturating_add(scope_width)
                    {
                        self.sidebar_agent_scope = self.sidebar_agent_scope.toggle();
                        self.observatory_scroll[ObservatoryTab::Agents.index()] = 0;
                        self.repaint_visible_chrome(reg);
                        self.persist_workspace_definition();
                        return;
                    }
                    if matches!(kind, MouseKind::WheelUp | MouseKind::WheelDown) {
                        self.scroll_observatory_cards(reg, kind);
                    } else if kind == MouseKind::Click {
                        if let Some(target) = self.agent_context_target(cy) {
                            self.run_agent_context_action(
                                reg,
                                client,
                                target,
                                ContextAction::FocusAgent,
                            );
                        }
                    }
                }
                ObservatoryTab::Files => {
                    let (sort_x, sort_width, _) = self.file_sort_button();
                    if kind == MouseKind::Click
                        && self.right_panel_layout(3).heading_row() == Some(cy)
                        && cx >= sort_x
                        && cx < sort_x.saturating_add(sort_width)
                    {
                        self.handle_command(reg, Command::FileSort(self.files.sort.toggle()));
                        return;
                    }
                    if matches!(kind, MouseKind::WheelUp | MouseKind::WheelDown) {
                        self.files.focused = true;
                        let input: &[u8] = if kind == MouseKind::WheelUp {
                            b"\x1b[A"
                        } else {
                            b"\x1b[B"
                        };
                        let action = self.files.handle(input);
                        self.handle_file_action(reg, action);
                    } else if kind == MouseKind::Click {
                        let rows = self.file_sidebar_rows(area);
                        if let Some(slot) = rows.slot_at(cy) {
                            let capacity = rows.capacity();
                            let first = self.files.first_visible(capacity);
                            let action = self.files.click(slot, first, capacity);
                            self.handle_file_action(reg, action);
                        } else {
                            self.files.focused = true;
                            self.full_repaint_all(reg);
                        }
                    }
                }
                ObservatoryTab::WebServers => {
                    if kind == MouseKind::Click
                        && self
                            .web_refresh_button()
                            .is_some_and(|rect| rect.contains(cx, cy))
                    {
                        self.refresh_web_servers();
                        return;
                    }
                    let (scope_x, scope_width, _) =
                        self.observatory_scope_button(self.sidebar_server_scope);
                    if kind == MouseKind::Click
                        && self.right_panel_layout(2).heading_row() == Some(cy)
                        && cx >= scope_x
                        && cx < scope_x.saturating_add(scope_width)
                    {
                        self.sidebar_server_scope = self.sidebar_server_scope.toggle();
                        self.observatory_scroll[ObservatoryTab::WebServers.index()] = 0;
                        self.repaint_visible_chrome(reg);
                        self.persist_workspace_definition();
                        return;
                    }
                    if matches!(kind, MouseKind::WheelUp | MouseKind::WheelDown) {
                        self.scroll_observatory_cards(reg, kind);
                    } else if kind == MouseKind::Click {
                        if let Some(target) = self.dev_server_context_target(cy) {
                            self.run_dev_server_action(
                                reg,
                                client,
                                target,
                                ContextAction::OpenServer,
                            );
                        }
                    }
                }
            }
            return;
        }

        if sidebar > 0 && cx < sidebar {
            if kind == MouseKind::Click {
                if let Some(index) = self
                    .machine_navigation_slots()
                    .iter()
                    .position(|rect| rect.contains(cx, cy))
                {
                    self.request_machine_navigation(reg, client, index == 0);
                    return;
                }
            }
            if matches!(kind, MouseKind::WheelUp | MouseKind::WheelDown) {
                let is_combined = self
                    .clients
                    .get(&client)
                    .is_some_and(|c| c.combined_projects.is_some());
                if is_combined {
                    let area = self.sidebar_area();
                    let start = self.sidebar_project_start();
                    let end = area.bottom().saturating_sub(1);
                    let own_len = self.projects.len();
                    let changed = self.clients.get_mut(&client).is_some_and(|c| {
                        let Some(state) = c.combined_projects.as_ref() else {
                            return false;
                        };
                        let total = state.view.before.len() + own_len + state.view.after.len();
                        let requested = scroll_step(c.combined_project_scroll, kind);
                        let clamped = chrome::project_card_slots(start, end, total, requested)
                            .first()
                            .map_or(0, |slot| slot.item);
                        if clamped == c.combined_project_scroll {
                            return false;
                        }
                        c.combined_project_scroll = clamped;
                        true
                    });
                    if changed {
                        self.repaint_chrome_client(reg, client);
                    }
                } else {
                    let before = self.project_scroll;
                    self.project_scroll = scroll_step(before, kind);
                    self.project_scroll = self.project_slots().first().map_or(0, |slot| slot.item);
                    if self.project_scroll != before {
                        self.repaint_visible_chrome(reg);
                    }
                }
            } else if kind == MouseKind::Click {
                if let Some(index) = chrome::card_at(&self.client_project_slots(client), cy) {
                    let combined = self
                        .clients
                        .get(&client)
                        .and_then(|c| c.combined_projects.as_ref());
                    let target = match self.sidebar_project_item(combined, index) {
                        Some(SidebarProjectItem::Current(project)) => Ok(project.id),
                        Some(SidebarProjectItem::External(entry, _)) => {
                            Err((entry.source.clone(), entry.project))
                        }
                        None => return,
                    };
                    match target {
                        Ok(project) => self.switch_project(reg, project),
                        Err((source, project)) => {
                            self.request_combined_project_select(reg, client, source, project);
                        }
                    }
                }
            }
            return;
        }

        // The overview captures the mouse: hover selects the tile under the
        // pointer, a click switches to it.
        if self.today.is_some() {
            self.today_mouse(reg, cx, cy, kind);
            return;
        }
        if let Some(sel) = self.overview {
            if kind == MouseKind::Click {
                self.focus_terminal_input();
            }
            let (area, _) = self.chrome_area();
            let tiles = uniterm_core::layout::overview_tiles(
                area,
                self.project_window_indices(self.active_project).len(),
            );
            let hit = tiles.iter().position(|t| t.contains(cx, cy));
            match (kind, hit) {
                (MouseKind::Click, Some(i)) => self.leave_overview(reg, Some(i)),
                (MouseKind::Hover, Some(i)) if i != sel => {
                    self.overview = Some(i);
                    self.full_repaint_all(reg);
                }
                _ => {}
            }
            return;
        }
        if kind == MouseKind::Click
            && self
                .notification_rect()
                .is_some_and(|rect| rect.contains(cx, cy))
        {
            let pane = self.notification.as_ref().map(|toast| toast.pane);
            self.notification = None;
            if let Some(pane) = pane {
                if let Some(window) = self
                    .windows
                    .iter()
                    .position(|tab| tab.layout.contains_pane(pane))
                {
                    self.windows[window].active = pane;
                    self.activate_window(reg, window);
                    self.promote_pane_now(reg, pane);
                    self.relayout();
                }
            }
            self.full_repaint_all(reg);
            return;
        }
        // A divider under the left button resizes its split: the pointer sets
        // the ratio directly, so the divider follows the hand. Dividers are
        // not inside any Pane, so nothing here competes with app mouse modes.
        if let Some(divider) = self.divider_drag {
            match kind {
                MouseKind::Drag => {
                    let (area, _) = self.chrome_area();
                    let wi = self.active_window;
                    if self.windows[wi].zoomed.is_none()
                        && self.windows[wi]
                            .layout
                            .set_divider_at(area, divider.rect, cx, cy)
                    {
                        self.relayout();
                        self.divider_drag =
                            moved_divider(&self.current_layout, divider, cx, cy).or(Some(divider));
                        self.full_repaint_all(reg);
                    }
                    return;
                }
                MouseKind::Release => {
                    self.divider_drag = None;
                    self.persist();
                    return;
                }
                _ => {}
            }
        }
        if kind == MouseKind::Click
            && self.mouse_sel.is_none()
            && self.windows[self.active_window].layout_mode
                == uniterm_core::layout::PaneLayout::Split
        {
            if let Some(divider) = self
                .current_layout
                .dividers
                .iter()
                .find(|divider| divider.rect.contains(cx, cy))
            {
                self.divider_drag = Some(*divider);
                return;
            }
        }
        // Copy-mode's Latest button acts on release so a drag that starts on
        // it can still become an ordinary selection. Releasing on the button
        // resumes the live screen and consumes the unmatched app release.
        if kind == MouseKind::Release {
            let target = self
                .current_layout
                .panes
                .iter()
                .find_map(|(pane_id, rect)| {
                    let pane = self.panes.get(pane_id)?;
                    let copy = pane.copy.as_ref()?;
                    copy.latest_button_rect(pane.term.grid(), *rect)
                        .filter(|button| button.contains(cx, cy))
                        .map(|_| *pane_id)
                });
            if let Some(pane_id) = target {
                self.mouse_sel = None;
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.copy = None;
                }
                self.full_repaint_all(reg);
                return;
            }
        }
        // An in-flight text selection follows the press's pane even when the
        // pointer leaves it, so handle drag/release before the pane hit-test.
        if kind == MouseKind::Release {
            if let Some((target, url)) = self.plain_click_url(cx, cy) {
                self.mouse_sel = None;
                if let Some(client) = self.clients.get_mut(&target) {
                    client.queue(&encode_frame(&ServerMessage::OpenUrl { url }));
                    client.flush();
                    let _ = set_interest(reg, client, target);
                }
                return;
            }
        }
        match kind {
            MouseKind::Drag if self.drag_selection(reg, cx, cy) => return,
            MouseKind::Release if self.finish_selection(reg, cx, cy) => return,
            _ => {}
        }
        // Otherwise resolve the pane under the cursor.
        let hit = self
            .current_layout
            .panes
            .iter()
            .find(|(_, r)| r.contains(cx, cy))
            .map(|(p, _)| *p);
        let Some(pid) = hit else {
            return;
        };
        match kind {
            MouseKind::Hover | MouseKind::Click => {
                if kind == MouseKind::Hover && !self.config.focus_follows_mouse {
                    return;
                }
                let files_released = self.focus_terminal_input();
                let wi = self.active_window;
                if self.windows[wi].active != pid {
                    self.last_active_pane = Some(self.windows[wi].active);
                    self.windows[wi].active = pid;
                    let promoted = self.promote_pane_now(reg, pid);
                    self.finish_pane_focus(reg, promoted);
                } else if files_released {
                    self.repaint_chrome_all(reg);
                }
                if kind == MouseKind::Click && self.arm_selection(client, pid, cx, cy) {
                    // The press waits for the release to say whether it was
                    // a plain click (delivered then) or started a selection.
                    return;
                }
                self.forward_mouse_to_app(reg, pid, cx, cy, kind);
            }
            MouseKind::Drag | MouseKind::Release | MouseKind::WheelLeft | MouseKind::WheelRight => {
                self.forward_mouse_to_app(reg, pid, cx, cy, kind);
            }
            MouseKind::WheelUp | MouseKind::WheelDown => {
                self.on_wheel(reg, pid, cx, cy, kind == MouseKind::WheelUp);
            }
            MouseKind::RightClick => {}
        }
    }

    /// Arm a text selection at a press. An app that owns the mouse (vim with
    /// `mouse=a`, an agent UI on the alternate screen) normally receives the
    /// press instead and does its own selection. With `freeze-on-select`
    /// uniterm keeps left-button drags for itself everywhere: the press is
    /// withheld (returns `true`) until the release shows whether it was a
    /// plain click, which the app then receives whole. A pane frozen in
    /// copy-mode is always selectable.
    pub(super) fn arm_selection(
        &mut self,
        client: Token,
        pane_id: PaneId,
        cx: u16,
        cy: u16,
    ) -> bool {
        let Some(pane) = self.panes.get(&pane_id) else {
            return false;
        };
        let app_owns_mouse = pane.copy.is_none() && pane.term.mouse_mode() != MouseMode::Off;
        if app_owns_mouse && !self.config.freeze_on_select {
            self.mouse_sel = None;
            return false;
        }
        self.mouse_sel = Some(MouseSel {
            client,
            pane: pane_id,
            press: (cx, cy),
            selecting: false,
            deferred_press: app_owns_mouse,
        });
        app_owns_mouse
    }

    pub(super) fn plain_click_url(&self, cx: u16, cy: u16) -> Option<(Token, String)> {
        let selection = self.mouse_sel?;
        if selection.selecting || selection.press != (cx, cy) {
            return None;
        }
        let rect = self.visible_pane_rect(selection.pane)?;
        let pane = self.panes.get(&selection.pane)?;
        if pane.term.mouse_mode() != MouseMode::Off || !rect.contains(cx, cy) {
            return None;
        }
        let x = cx.checked_sub(rect.x)?;
        let y = cy.checked_sub(rect.y)?;
        let url = match &pane.copy {
            Some(copy) => pane
                .term
                .url_at_line(x, copy.link_line(pane.term.grid(), x, y)?),
            None => pane.term.url_at(x, y),
        }?;
        Some((selection.client, url))
    }

    /// Continue a click-drag text selection; `false` when none is armed (the
    /// drag then falls through to app forwarding). The first drag enters
    /// copy-mode (if needed) and anchors at the press cell.
    pub(super) fn drag_selection(&mut self, reg: &Registry, cx: u16, cy: u16) -> bool {
        let Some(mut ms) = self.mouse_sel else {
            return false;
        };
        let freeze_on_select = self.config.freeze_on_select;
        let (Some(rect), Some(pane)) = (
            self.visible_pane_rect(ms.pane),
            self.panes.get_mut(&ms.pane),
        ) else {
            self.mouse_sel = None;
            return false;
        };
        if pane.copy.is_none() {
            pane.copy = Some(CopyState::new(pane.term.grid(), rect));
        }
        let copy = pane.state.copy.as_mut().expect("just ensured");
        if !ms.selecting {
            // The setting is read at the drag, so a copy-mode opened earlier
            // by the wheel or the keyboard honours a change made since.
            copy.set_freeze_on_select(freeze_on_select);
            copy.mouse_anchor(pane.term.grid(), rect, ms.press.0, ms.press.1);
            ms.selecting = true;
        }
        copy.mouse_drag(rect, cx, cy);
        self.mouse_sel = Some(ms);
        self.full_repaint_all(reg);
        true
    }

    /// Finish a click-drag selection on release. With `copy-on-select` the
    /// text is yanked to the clipboard (OSC 52) and the pane returns to the
    /// live screen; otherwise the selection stays highlighted in the frozen
    /// pane until `y` or Enter copies it, or Esc, `q`, or a plain click
    /// dismisses it. `false` when no drag selected anything and the click is
    /// not uniterm's to answer.
    pub(super) fn finish_selection(&mut self, reg: &Registry, cx: u16, cy: u16) -> bool {
        let Some(ms) = self.mouse_sel.take() else {
            return false;
        };
        if !ms.selecting {
            if ms.deferred_press {
                // A plain click in an app that owns the mouse: deliver the
                // press it was owed, then the release, both to that pane.
                self.forward_mouse_to_app(reg, ms.pane, ms.press.0, ms.press.1, MouseKind::Click);
                self.forward_mouse_to_app(reg, ms.pane, cx, cy, MouseKind::Release);
                return true;
            }
            let finished = self
                .panes
                .get(&ms.pane)
                .and_then(|pane| pane.copy.as_ref())
                .is_some_and(CopyState::mouse_selection_finished);
            if finished {
                if let Some(pane) = self.panes.get_mut(&ms.pane) {
                    pane.copy = None;
                }
                self.full_repaint_all(reg);
                return true;
            }
            return false;
        }
        let copy_on_select = self.config.copy_on_select;
        if let Some(pane) = self.panes.get_mut(&ms.pane) {
            if !copy_on_select {
                if let Some(copy) = pane.state.copy.as_mut() {
                    copy.finish_mouse_selection();
                }
            } else if let Some(copy) = pane.copy.take() {
                let text = copy.yank(pane.term.grid());
                if !text.trim().is_empty() {
                    let clip = crate::copymode::osc52(&text);
                    self.send_raw_ops(reg, &clip);
                }
            }
        }
        self.full_repaint_all(reg);
        true
    }

    /// Forward a mouse event to the pane's app as a translated (pane-relative)
    /// report, if - and at the granularity - the app asked for mouse tracking.
    /// A pane frozen in copy-mode gets nothing.
    pub(super) fn forward_mouse_to_app(
        &mut self,
        reg: &Registry,
        pane_id: PaneId,
        cx: u16,
        cy: u16,
        kind: MouseKind,
    ) {
        let Some(rect) = self.visible_pane_rect(pane_id) else {
            return;
        };
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        if pane.copy.is_some() {
            return;
        }
        let mode = pane.term.mouse_mode();
        let wanted = match (mode, kind) {
            (MouseMode::Off, _) => false,
            (MouseMode::X10, k) => k == MouseKind::Click, // X10: presses only
            (m, MouseKind::Hover) => m == MouseMode::Any,
            (m, MouseKind::Drag) => matches!(m, MouseMode::Button | MouseMode::Any),
            (_, MouseKind::RightClick) => self.config.pane_right_click,
            _ => true, // Normal and up: press, release, wheel
        };
        if !wanted {
            return;
        }
        // X11-style button codes: 0 left, +32 motion flag, 3+32 no-button motion.
        let (btn, press) = match kind {
            MouseKind::Click => (0u8, true),
            MouseKind::Release => (0, false),
            MouseKind::Drag => (32, true),
            MouseKind::Hover => (35, true),
            MouseKind::WheelUp => (64, true),
            MouseKind::WheelDown => (65, true),
            MouseKind::WheelLeft => (66, true),
            MouseKind::WheelRight => (67, true),
            MouseKind::RightClick => (2, true),
        };
        let px = cx.saturating_sub(rect.x) + 1;
        let py = cy.saturating_sub(rect.y) + 1;
        let seq = encode_mouse_report(pane.term.mouse_sgr(), btn, press, px, py);
        Self::queue_pane_input(reg, pane, &seq);
    }

    /// Route a wheel event over a pane: copy-mode scrolls its frozen viewport;
    /// an app that asked for mouse tracking gets the report (translated to
    /// pane-relative coordinates); other alt-screen apps get arrow keys (the
    /// standard muxer emulation); otherwise the wheel scrolls the pane's
    /// scrollback via copy-mode, and wheel-down at the live bottom leaves it.
    pub(super) fn on_wheel(&mut self, reg: &Registry, pane_id: PaneId, cx: u16, cy: u16, up: bool) {
        /// Lines per wheel notch, matching common terminal defaults.
        const WHEEL_LINES: i32 = 3;
        let Some(rect) = self.visible_pane_rect(pane_id) else {
            return;
        };
        let freeze_on_select = self.config.freeze_on_select;
        let mut repaint = false;
        {
            let Some(pane) = self.panes.get_mut(&pane_id) else {
                return;
            };
            if let Some(copy) = pane.state.copy.as_mut() {
                let delta = if up { -WHEEL_LINES } else { WHEEL_LINES };
                let at_bottom = copy.scroll(pane.term.grid(), delta);
                if !up && at_bottom {
                    pane.copy = None; // back at the live screen: resume following
                }
                repaint = true;
            } else if matches!(
                pane.term.mouse_mode(),
                MouseMode::Normal | MouseMode::Button | MouseMode::Any
            ) {
                let btn = if up { 64 } else { 65 };
                let px = cx.saturating_sub(rect.x) + 1;
                let py = cy.saturating_sub(rect.y) + 1;
                let seq = encode_mouse_report(pane.term.mouse_sgr(), btn, true, px, py);
                Self::queue_pane_input(reg, pane, &seq);
            } else if pane.term.is_alt_screen() {
                // No mouse mode but a full-screen app: emulate with arrows.
                let arrow: &[u8] = match (pane.term.app_cursor(), up) {
                    (true, true) => b"\x1bOA",
                    (true, false) => b"\x1bOB",
                    (false, true) => b"\x1b[A",
                    (false, false) => b"\x1b[B",
                };
                let seq: Vec<u8> = arrow.repeat(WHEEL_LINES as usize);
                Self::queue_pane_input(reg, pane, &seq);
            } else if up && pane.term.grid().scrollback_len() > 0 {
                // Plain shell screen: wheel-up opens the scrollback.
                let grid = pane.term.grid();
                let mut copy = CopyState::new(grid, rect);
                copy.set_freeze_on_select(freeze_on_select);
                copy.scroll(grid, -WHEEL_LINES);
                pane.copy = Some(copy);
                repaint = true;
            }
        }
        if repaint {
            self.full_repaint_all(reg);
        }
    }
}

/// Encode a mouse event for a pane's app: SGR (`?1006h`) or legacy X10 bytes,
/// with 1-based pane-relative coordinates. Legacy coordinates are clamped to
/// the encodable 223 maximum.
pub(super) fn encode_mouse_report(sgr: bool, btn: u8, press: bool, px: u16, py: u16) -> Vec<u8> {
    if sgr {
        format!(
            "\x1b[<{};{};{}{}",
            btn,
            px,
            py,
            if press { 'M' } else { 'm' }
        )
        .into_bytes()
    } else {
        // ESC [ M Cb Cx Cy, all offset by 32; a release encodes as button 3.
        let b = if press { btn } else { 3 };
        vec![
            0x1b,
            b'[',
            b'M',
            32 + b,
            32 + px.min(223) as u8,
            32 + py.min(223) as u8,
        ]
    }
}

/// After a drag moved `previous`, find the same divider in the recomputed
/// layout: the one with the same orientation and cross-axis span that now sits
/// nearest the pointer along the drag axis.
fn moved_divider(
    layout: &Layout,
    previous: uniterm_core::Divider,
    x: u16,
    y: u16,
) -> Option<uniterm_core::Divider> {
    layout
        .dividers
        .iter()
        .filter(|candidate| candidate.dir == previous.dir)
        .filter(|candidate| match previous.dir {
            SplitDir::Horizontal => {
                candidate.rect.y == previous.rect.y && candidate.rect.h == previous.rect.h
            }
            SplitDir::Vertical => {
                candidate.rect.x == previous.rect.x && candidate.rect.w == previous.rect.w
            }
        })
        .min_by_key(|candidate| match previous.dir {
            SplitDir::Horizontal => candidate.rect.x.abs_diff(x),
            SplitDir::Vertical => candidate.rect.y.abs_diff(y),
        })
        .copied()
}
