//! Shared pointer and keyboard dispatch for native context menus.

use super::*;

impl Server {
    pub(super) fn open_context_menu(&mut self, reg: &Registry, cx: u16, cy: u16) {
        let file_sidebar = self.observatory_width();
        let target = if self.observatory_tab == ObservatoryTab::Agents
            && file_sidebar > 0
            && cx >= self.cols.saturating_sub(file_sidebar)
        {
            self.agent_context_target(cy)
        } else if self.observatory_tab == ObservatoryTab::WebServers
            && file_sidebar > 0
            && cx >= self.cols.saturating_sub(file_sidebar)
        {
            self.dev_server_context_target(cy)
        } else if self.file_manager_visible()
            && file_sidebar > 0
            && cx >= self.cols.saturating_sub(file_sidebar)
        {
            self.files.focused = true;
            let area = self.sidebar_area();
            let rows = self.file_sidebar_rows(area);
            let row = if let Some(slot) = rows.slot_at(cy) {
                let capacity = rows.capacity();
                let first = self.files.first_visible(capacity);
                self.files.select_at(slot, first, capacity)
            } else {
                None
            };
            Some(match row {
                Some(row) => ContextTarget::File {
                    path: row.path,
                    name: row.name,
                    is_dir: row.is_dir,
                    expanded: row.expanded,
                },
                None => ContextTarget::FileRoot {
                    path: self.files.root.clone(),
                    show_hidden: self.files.show_hidden,
                },
            })
        } else {
            self.current_layout
                .panes
                .iter()
                .find(|(_, rect)| rect.contains(cx, cy))
                .map(|(pane, _)| ContextTarget::Pane(*pane))
        };

        if matches!(target, Some(ContextTarget::Pane(_))) {
            self.files.focused = false;
        }
        self.mouse_sel = None;
        self.context_menu = target.map(|target| match target {
            ContextTarget::Pane(pane) => ContextMenu::pane(
                pane,
                cx,
                cy,
                self.pane_move_destinations(pane),
                self.windows[self.active_window].layout_mode,
            ),
            other => ContextMenu::new(other, cx, cy),
        });
        self.full_repaint_all(reg);
    }

    pub(super) fn handle_context_mouse(
        &mut self,
        reg: &Registry,
        client: Token,
        cx: u16,
        cy: u16,
        kind: MouseKind,
    ) {
        match kind {
            MouseKind::Hover => {
                if self
                    .context_menu
                    .as_mut()
                    .is_some_and(|menu| menu.hover(self.cols, self.rows, cx, cy))
                {
                    self.full_repaint_all(reg);
                }
            }
            MouseKind::Click | MouseKind::Release => {
                let (cols, rows) = (self.cols, self.rows);
                let result = self
                    .context_menu
                    .as_mut()
                    .map(|menu| menu.click(cols, rows, cx, cy));
                if let Some(result) = result {
                    self.apply_context_input(reg, client, result);
                }
            }
            MouseKind::WheelUp | MouseKind::WheelDown => {
                // A wheel step at the end of a scrolled list changes nothing
                // and must not repaint.
                if self.context_menu.as_mut().is_some_and(|menu| {
                    menu.wheel(self.cols, self.rows, kind == MouseKind::WheelUp)
                }) {
                    self.full_repaint_all(reg);
                }
            }
            MouseKind::RightClick
            | MouseKind::Drag
            | MouseKind::WheelLeft
            | MouseKind::WheelRight => {}
        }
    }

    pub(super) fn handle_context_input(&mut self, reg: &Registry, client: Token, input: &[u8]) {
        let (cols, rows) = (self.cols, self.rows);
        let result = self
            .context_menu
            .as_mut()
            .map(|menu| menu.handle(cols, rows, input))
            .unwrap_or(ContextInput::None);
        self.apply_context_input(reg, client, result);
    }

    /// Keyboard and pointer input reach the menu through different entry
    /// points but end here, so navigating, dismissing, and running an item
    /// mean the same thing for both.
    pub(super) fn apply_context_input(
        &mut self,
        reg: &Registry,
        client: Token,
        result: ContextInput,
    ) {
        match result {
            ContextInput::None => {}
            ContextInput::Redraw => self.full_repaint_all(reg),
            ContextInput::Close => {
                self.context_menu = None;
                self.full_repaint_all(reg);
            }
            ContextInput::Run(action) => {
                if let Some(menu) = self.context_menu.take() {
                    self.run_context_action(reg, client, menu, action);
                }
            }
        }
    }

    pub(super) fn run_context_action(
        &mut self,
        reg: &Registry,
        client: Token,
        menu: ContextMenu,
        action: ContextAction,
    ) {
        match action {
            ContextAction::FocusAgent | ContextAction::CopyAgentPath | ContextAction::StopAgent => {
                self.run_agent_context_action(reg, client, menu.target, action);
                self.full_repaint_all(reg);
            }
            ContextAction::OpenServer
            | ContextAction::CopyServerAddress
            | ContextAction::FocusServer
            | ContextAction::StopServer => {
                self.full_repaint_all(reg);
                self.run_dev_server_action(reg, client, menu.target, action);
            }
            ContextAction::PaneLayout(mode) => {
                if let ContextTarget::Pane(pane) = menu.target {
                    self.set_pane_layout(reg, pane, mode);
                }
                self.full_repaint_all(reg);
            }
            ContextAction::SplitRight | ContextAction::SplitDown => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    let axis = if action == ContextAction::SplitRight {
                        SplitAxis::LeftRight
                    } else {
                        SplitAxis::TopBottom
                    };
                    self.handle_command(reg, Command::Split(axis));
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::Zoom => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    self.handle_command(reg, Command::ZoomToggle);
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::Overview => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    self.handle_command(reg, Command::Overview);
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::CopyMode => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    self.handle_command(reg, Command::CopyMode);
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::NewTab => self.handle_command(reg, Command::NewWindow),
            ContextAction::MoveToTab(target) => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                // The index was resolved when the menu opened; a Tab that
                // closed since would make it name a different Tab.
                let moved = self
                    .resolve_move_target(target, menu.anchor_for(action))
                    .is_some_and(|target| self.move_pane_to_window(reg, pane, target));
                if !moved {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::MoveToNewTab => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if !self.move_pane_to_new_window(reg, pane) {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::ClosePane => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                self.close_pane(reg, pane);
            }
            // The two navigation actions are consumed inside the menu; like
            // Cancel, reaching here with one only clears the menu.
            ContextAction::Cancel | ContextAction::OpenMoveSubmenu | ContextAction::Back => {
                self.full_repaint_all(reg)
            }
            ContextAction::Open
            | ContextAction::OpenFileManager
            | ContextAction::CopyPath
            | ContextAction::CopyRelativePath
            | ContextAction::NewFile
            | ContextAction::NewFolder
            | ContextAction::Rename
            | ContextAction::Delete
            | ContextAction::ConfirmFileDelete
            | ContextAction::Refresh
            | ContextAction::ToggleHidden => self.run_file_context_action(reg, menu, action),
        }
    }

    pub(super) fn run_file_context_action(
        &mut self,
        reg: &Registry,
        menu: ContextMenu,
        action: ContextAction,
    ) {
        let (path, is_dir, name, is_root) = match &menu.target {
            ContextTarget::File {
                path, name, is_dir, ..
            } => (path.clone(), *is_dir, Some(name.clone()), false),
            ContextTarget::FileRoot { path, .. } => (path.clone(), true, None, true),
            ContextTarget::ConfirmFileDelete { path, is_dir } => {
                (path.clone(), *is_dir, None, false)
            }
            _ => {
                self.full_repaint_all(reg);
                return;
            }
        };
        let file_action = match action {
            ContextAction::Open if !is_root => self.files.open_path(&path, is_dir),
            ContextAction::CopyPath => FileAction::Copy(path),
            ContextAction::CopyRelativePath => FileAction::Copy(self.files.relative_path(&path)),
            ContextAction::NewFile => self.files.begin_create(&path, is_dir, false),
            ContextAction::NewFolder => self.files.begin_create(&path, is_dir, true),
            ContextAction::Rename if !is_root => self
                .files
                .begin_rename(&path, name.as_deref().unwrap_or("")),
            ContextAction::Delete if !is_root => {
                self.context_menu = Some(ContextMenu::new(
                    ContextTarget::ConfirmFileDelete { path, is_dir },
                    menu.x,
                    menu.y,
                ));
                self.full_repaint_all(reg);
                return;
            }
            ContextAction::ConfirmFileDelete => {
                FileAction::Mutate(uniterm_proto::FileOperation::Delete { path })
            }
            ContextAction::Refresh | ContextAction::OpenFileManager => {
                let directory = if is_dir {
                    path
                } else {
                    Path::new(&path)
                        .parent()
                        .unwrap_or_else(|| Path::new(&self.files.root))
                        .to_string_lossy()
                        .into_owned()
                };
                if action == ContextAction::OpenFileManager {
                    FileAction::OpenFileManager(directory)
                } else {
                    FileAction::Refresh(vec![directory])
                }
            }
            ContextAction::ToggleHidden if is_root => self.files.toggle_hidden(),
            _ => FileAction::Redraw,
        };
        self.handle_file_action(reg, file_action);
    }
}
