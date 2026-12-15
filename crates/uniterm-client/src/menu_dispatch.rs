//! Menu selections, including pointer and keyboard targeting, share one
//! dispatch path. Surface state lives for the attachment, never in the server.

use super::*;

#[derive(Default)]
pub(super) struct AttachUi {
    pub(super) combined_pick: Option<(
        uniterm_proto::CombinedProjectSource,
        uniterm_core::ProjectId,
    )>,
    pub(super) tab_move_ask: Option<bool>,
    pub(super) task: Option<TaskInput>,
    pub(super) view: Option<View>,
    pub(super) menu: Option<MenuState>,
    pub(super) rename: Option<(LineInput, RenameTarget)>,
    pub(super) overwatch_state: uniterm_core::overwatch::State,
    pub(super) overwatch_picker: crate::overwatch::Picker,
    pub(super) sessions: Option<SessionsState>,
    pub(super) about: Option<AboutView>,
    pub(super) new_project: Option<NewProjectView>,
    pub(super) directory_project_pending: Option<uniterm_core::ProjectId>,
    pub(super) close_confirm: Option<(Overlay, ClientMessage)>,
    // Only open a modal for an outstanding request. An unsolicited
    // snapshot after dismissal must not reopen the surface.
    pub(super) tasks_pending: bool,
    pub(super) agents_pending: bool,
    pub(super) settings_pending: Option<SettingsTarget>,
    pub(super) projects_pending: bool,
    pub(super) sessions_pending: bool,
    // A clone hidden while its result is outstanding.
    pub(super) clone_parked: Option<NewProjectView>,
}

pub(super) struct MenuContext<'a> {
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) remote: bool,
    pub(super) sock_path: &'a std::path::Path,
    pub(super) session_name: &'a str,
    pub(super) can_clone: Option<bool>,
    pub(super) confirm_close: bool,
    pub(super) confirm_tab_close: bool,
}

impl AttachUi {
    pub(super) fn select(
        &mut self,
        index: usize,
        context: &MenuContext<'_>,
        out: &mut Vec<u8>,
    ) -> std::ops::ControlFlow<()> {
        let MenuContext {
            confirm_close,
            confirm_tab_close,
            ..
        } = *context;
        let Some(ms) = self.menu.take() else {
            return std::ops::ControlFlow::Continue(());
        };
        let action = ms.action_at(index);
        self.tab_move_ask = match action {
            MenuAction::MoveTabTo => Some(false),
            MenuAction::MoveClickedTabTo => Some(true),
            _ => None,
        };
        self.combined_pick = ms.external_at(index).zip(ms.project_at(index));
        // That id belongs to another host.
        let project = ms
            .project_at(index)
            .filter(|_| self.combined_pick.is_none());

        out.extend(encode_frame(&ClientMessage::Refresh));
        let surface = run_menu_action(
            action,
            project,
            confirm_close,
            confirm_tab_close,
            out,
            &mut self.tasks_pending,
            &mut self.agents_pending,
        );
        self.present(surface, context, out)
    }

    pub(super) fn present(
        &mut self,
        surface: Surface,
        context: &MenuContext<'_>,
        out: &mut Vec<u8>,
    ) -> std::ops::ControlFlow<()> {
        let MenuContext {
            cols,
            rows,
            remote,
            sock_path,
            session_name,
            can_clone,
            ..
        } = *context;
        match surface {
            Surface::None => {}
            Surface::Task => {
                self.task = Some(TaskInput::new());
                out.extend(encode_frame(&ClientMessage::Suggest));
            }
            Surface::Rename => {
                self.rename = Some((LineInput::new("Rename tab"), RenameTarget::Window))
            }
            Surface::NewWorkspace => {
                let input = LineInput::new("New Workspace - enter a name");
                write_stdout(&input.overlay().render(cols, rows));
                self.rename = Some((input, RenameTarget::NewWorkspace));
            }
            Surface::RenameSession => {
                self.rename = Some((
                    LineInput::with_text("Rename Workspace", session_name.to_owned()),
                    RenameTarget::Session,
                ))
            }
            Surface::ChangeProjectDirectory(project) => {
                self.directory_project_pending = Some(project);
                out.extend(encode_frame(&ClientMessage::WorkspaceState));
            }
            Surface::OverwatchChoose(index) => {
                if let Some(message) =
                    crate::overwatch::choose_provider(&self.overwatch_state, index)
                {
                    out.extend(encode_frame(&message));
                }
            }
            Surface::OverwatchPicker(action) => {
                self.overwatch_picker.action(
                    action,
                    &self.overwatch_state,
                    &mut self.menu,
                    &mut self.rename,
                    out,
                );
            }
            Surface::RenameProject(project) => {
                self.rename = Some((
                    LineInput::new("Rename Project"),
                    RenameTarget::Project(project),
                ))
            }
            Surface::Sessions => {
                if remote {
                    self.sessions_pending = true;
                    out.extend(encode_frame(&ClientMessage::WorkspaceList));
                } else {
                    self.sessions = Some(SessionsState::open(sock_path));
                }
            }
            Surface::Settings => {
                self.settings_pending = Some(SettingsTarget::General);
            }
            Surface::Inbox => {
                let inbox = inbox::InboxView::open(out);
                write_stdout(&inbox.render(cols, rows));
                self.view = Some(View::Inbox(Box::new(inbox)));
            }
            Surface::About => {
                self.tasks_pending = false;
                self.agents_pending = false;
                self.settings_pending = None;
                self.projects_pending = false;
                let about = AboutView::new();
                write_stdout(&about.render(cols, rows));
                self.about = Some(about);
            }
            Surface::Projects => {
                self.projects_pending = true;
            }
            surface @ (Surface::NewProject | Surface::CloneProject) => {
                actions::open_project_flow(
                    &mut self.new_project,
                    &mut self.clone_parked,
                    remote,
                    matches!(surface, Surface::CloneProject),
                    can_clone,
                    out,
                );
            }
            Surface::Confirm(message) => {
                let overlay = close_confirmation(&message);
                write_stdout(&overlay.render(cols, rows));
                self.close_confirm = Some((overlay, *message));
            }
            Surface::Detach => {
                out.extend(encode_frame(&ClientMessage::Detach));
                return std::ops::ControlFlow::Break(());
            }
        }

        std::ops::ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniterm_core::ProjectId;
    use uniterm_proto::ProjectMoveDirection as Direction;

    #[test]
    fn menu_moves_send_one_command_to_the_clicked_project() {
        let index = uniterm_core::menu::MENUS
            .iter()
            .position(|menu| menu.title == "Project")
            .unwrap();
        let context = MenuContext {
            cols: 80,
            rows: 24,
            remote: false,
            sock_path: std::path::Path::new("unused"),
            session_name: "test",
            can_clone: None,
            confirm_close: true,
            confirm_tab_close: true,
        };
        for (key, direction) in [
            (b'K', Direction::Up),
            (b'J', Direction::Down),
            (b'T', Direction::Top),
            (b'B', Direction::Bottom),
        ] {
            let mut menu = MenuState::anchored_project(index, ProjectId(42), 1, 4, 18, false);
            assert!(matches!(
                handle_menu_keys(&[key], &mut menu),
                MenuKeys::Run { .. }
            ));
            let selected = menu.sel;
            let mut ui = AttachUi {
                menu: Some(menu),
                ..Default::default()
            };
            let mut out = Vec::new();
            assert!(ui.select(selected, &context, &mut out).is_continue());
            assert!(ui.menu.is_none());
            let mut expected = encode_frame(&ClientMessage::Refresh);
            expected.extend(encode_frame(&ClientMessage::ProjectMove {
                project: ProjectId(42),
                direction,
            }));
            assert_eq!(out, expected);
        }
    }
}
