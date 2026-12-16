//! Surface actions shared by the key, mouse, and menu paths.
//!
//! Every modal reports what the user asked for as a small action enum; this
//! module is the single place that turns one of those into state changes plus
//! outbound frames. Clicks, key bindings, and menu entries therefore run the
//! same semantic command path and cannot drift apart.

use uniterm_core::menu::MenuAction;
use uniterm_proto::{encode_frame, ClientMessage, Command, SplitAxis};

use crate::about::{self, AboutAction, AboutView};
use crate::agents::{AgentsAction, AgentsView};
use crate::observatory::ObservatoryAction;
use crate::overlay::Overlay;
use crate::projects::{NewProjectAction, NewProjectView, ProjectAction, ProjectsView};
use crate::settings::{SettingsAction, SettingsTarget, SettingsView};
use crate::task::{LineInput, TaskInput, TaskSubmit};
use crate::taskview::{TaskAction, TaskView};
use crate::tty::write_stdout;
use crate::View;

/// Apply a task-manager action to the modal state + outbound queue - one
/// definition shared by the key and mouse paths, so they cannot drift.
pub(crate) fn apply_task_action(
    action: TaskAction,
    taskman: &mut Option<TaskView>,
    server_out: &mut Vec<u8>,
    cols: u16,
    rows: u16,
) {
    match action {
        TaskAction::None => {}
        TaskAction::Redraw => {
            if let Some(tv) = taskman {
                write_stdout(&tv.render(cols, rows));
            }
        }
        TaskAction::Close => {
            *taskman = None;
            server_out.extend(encode_frame(&ClientMessage::TasksClose));
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        TaskAction::SetStatus(id, status) => {
            server_out.extend(encode_frame(&ClientMessage::TaskSetStatus { id, status }));
        }
        TaskAction::Retitle(id, title) => {
            server_out.extend(encode_frame(&ClientMessage::TaskRetitle { id, title }));
        }
        TaskAction::Notes(id, notes) => {
            server_out.extend(encode_frame(&ClientMessage::TaskNotes { id, notes }));
        }
        TaskAction::Resume(id) => {
            server_out.extend(encode_frame(&ClientMessage::WaitingAct {
                id,
                action: uniterm_proto::WaitingAction::Resume,
                text: String::new(),
            }));
        }
        TaskAction::WaitingFocus(id) => {
            *taskman = None;
            server_out.extend(encode_frame(&ClientMessage::TasksClose));
            server_out.extend(encode_frame(&ClientMessage::WaitingAct {
                id,
                action: uniterm_proto::WaitingAction::Focus,
                text: String::new(),
            }));
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        TaskAction::Answer(id, text) => {
            server_out.extend(encode_frame(&ClientMessage::WaitingAct {
                id,
                action: uniterm_proto::WaitingAction::Answer,
                text,
            }));
        }
        TaskAction::Compose(id) => {
            if let Some(view) = taskman {
                view.compose_pending = Some(id);
            }
            server_out.extend(encode_frame(&ClientMessage::TaskCompose { id }));
        }
        TaskAction::Focus(pane) => {
            *taskman = None;
            server_out.extend(encode_frame(&ClientMessage::TasksClose));
            server_out.extend(encode_frame(&ClientMessage::AgentFocus { pane }));
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        TaskAction::Delete(id) => {
            server_out.extend(encode_frame(&ClientMessage::TaskDelete { id }));
        }
    }
    if let Some(tv) = taskman {
        for request in tv.requests() {
            server_out.extend(encode_frame(&request));
        }
    }
}

/// Apply a Manage Agents action to the modal state + outbound queue - one
/// definition shared by the key and mouse paths, so they cannot drift.
pub(crate) fn apply_agents_action(
    action: AgentsAction,
    agentman: &mut Option<AgentsView>,
    pending: &mut Option<SettingsTarget>,
    server_out: &mut Vec<u8>,
    cols: u16,
    rows: u16,
) {
    if *pending == Some(SettingsTarget::Agents) {
        if action != AgentsAction::Close {
            return;
        }
        *pending = None;
    }
    match action {
        AgentsAction::None => {}
        AgentsAction::Redraw => {
            if let Some(av) = agentman {
                write_stdout(&av.render(cols, rows));
            }
        }
        AgentsAction::Close => {
            *agentman = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        AgentsAction::LoadFiles => {
            server_out.extend(encode_frame(&ClientMessage::AgentConfigFiles));
            if let Some(view) = agentman {
                write_stdout(&view.render(cols, rows));
            }
        }
        AgentsAction::EditFile(path) => {
            server_out.extend(encode_frame(&ClientMessage::AgentConfigEdit { path }));
        }
        AgentsAction::OpenSettings => {
            *pending = Some(SettingsTarget::Agents);
            server_out.extend(encode_frame(&ClientMessage::Settings));
        }
        AgentsAction::InstallAllConnectors => {
            server_out.extend(encode_frame(&ClientMessage::ConnectorsInstallAll));
        }
        AgentsAction::ToggleConnector(agent) => {
            server_out.extend(encode_frame(&ClientMessage::ConnectorToggle { agent }));
        }
        AgentsAction::Launch(agent, target) => {
            server_out.extend(encode_frame(&ClientMessage::AgentLaunch { agent, target }));
            // Close so the user lands on the agent.
            *agentman = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        AgentsAction::StopAll => {
            // The Agents view already ran its two-step confirm.
            server_out.extend(encode_frame(&ClientMessage::AgentsStopAll {
                scope: uniterm_proto::StopScope::Workspace,
                confirmed: true,
            }));
        }
    }
}

pub(crate) fn apply_about_action(
    action: AboutAction,
    about: &mut Option<AboutView>,
    server_out: &mut Vec<u8>,
) -> bool {
    match action {
        AboutAction::Update => return true,
        AboutAction::None => {}
        AboutAction::Close => {
            *about = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        AboutAction::OpenDocs => {
            if open_desktop_url(about::DOCS_URL).is_err() {
                write_stdout(b"\x07");
            }
        }
    }
    false
}

pub(crate) fn apply_settings_action(
    action: SettingsAction,
    settings: &mut Option<SettingsView>,
    server_out: &mut Vec<u8>,
    cols: u16,
    rows: u16,
) -> Option<crate::Outcome> {
    match action {
        SettingsAction::Update => return Some(crate::Outcome::Update),
        SettingsAction::None => {}
        SettingsAction::Redraw => {
            if let Some(view) = settings {
                write_stdout(&view.render(cols, rows));
            }
        }
        SettingsAction::Close => {
            *settings = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        SettingsAction::Apply(patch) => {
            server_out.extend(patch.encode_apply());
            if let Some(view) = settings {
                view.save_submitted();
                write_stdout(&view.render(cols, rows));
            }
        }
        SettingsAction::AutoApprove(enabled) => {
            server_out.extend(encode_frame(&ClientMessage::AutoApprove {
                enabled: Some(enabled),
                confirmed: false,
            }));
        }
        SettingsAction::Overwatch => {
            *settings = None;
            server_out.extend(encode_frame(&ClientMessage::Command(Command::Overwatch)));
        }
        SettingsAction::InstallAllConnectors => {
            server_out.extend(encode_frame(&ClientMessage::ConnectorsInstallAll));
        }
        SettingsAction::MigrateDesktop => {
            *settings = None;
            return Some(crate::Outcome::MigrateDesktop);
        }
    }
    None
}

/// What opening a Project flow needs to know about this connection.
pub(crate) struct ProjectFlow<'a> {
    /// The Workspace host is another machine, so its paths are not ours.
    pub(crate) remote: bool,
    /// A clone hidden while it runs.
    pub(crate) parked: &'a mut Option<NewProjectView>,
    /// Whether the host said it can clone, once it has said.
    pub(crate) can_clone: Option<bool>,
}

pub(crate) fn apply_project_action(
    action: ProjectAction,
    projects: &mut Option<ProjectsView>,
    new_project: &mut Option<NewProjectView>,
    rename: &mut Option<(LineInput, RenameTarget)>,
    server_out: &mut Vec<u8>,
    size: (u16, u16),
    flow: ProjectFlow<'_>,
) {
    let (cols, rows) = size;
    match action {
        ProjectAction::None => {}
        ProjectAction::Redraw => {
            if let Some(view) = projects {
                write_stdout(&view.overlay().render(cols, rows));
            }
        }
        ProjectAction::Close => {
            *projects = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        ProjectAction::Switch(project) => {
            server_out.extend(encode_frame(&ClientMessage::ProjectSwitch { project }));
            *projects = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        ProjectAction::Create => {
            *projects = None;
            open_project_flow(
                new_project,
                flow.parked,
                flow.remote,
                false,
                flow.can_clone,
                server_out,
            );
            if let Some(view) = new_project {
                write_stdout(&view.overlay().render(cols, rows));
            }
        }
        ProjectAction::Rename(project, name) => {
            *projects = None;
            *rename = Some((
                LineInput::with_text("Rename Project", name),
                RenameTarget::Project(project),
            ));
            if let Some((input, _)) = rename {
                write_stdout(&input.overlay().render(cols, rows));
            }
        }
        ProjectAction::Move(project, direction) => {
            server_out.extend(encode_frame(&ClientMessage::ProjectMove {
                project,
                direction,
            }));
            if let Some(view) = projects {
                write_stdout(&view.overlay().render(cols, rows));
            }
        }
        ProjectAction::Remove(project) => {
            // The Projects view already ran its two-step confirm.
            server_out.extend(encode_frame(&ClientMessage::ProjectRemove {
                project,
                confirmed: true,
            }));
        }
    }
}

/// Open the Project flow, or return to a clone that is still running or has
/// failed out of sight. Completion arrives as one uncorrelated
/// `ProjectCreated`, so a second create must not start while one is owed.
pub(crate) fn open_project_flow(
    new_project: &mut Option<NewProjectView>,
    parked: &mut Option<NewProjectView>,
    remote: bool,
    clone: bool,
    can_clone: Option<bool>,
    server_out: &mut Vec<u8>,
) {
    if let Some(view) = parked.take() {
        *new_project = Some(view);
        return;
    }
    if can_clone.is_none() {
        // An older host cannot decode the clone request, so its Settings
        // answer, which it has always understood, is asked first.
        server_out.extend(encode_frame(&ClientMessage::Settings));
    }
    let mut view = if clone {
        NewProjectView::clone_repository(remote, can_clone)
    } else if remote {
        NewProjectView::for_remote()
    } else {
        NewProjectView::new()
    };
    view.hint_clone_support(can_clone);
    *new_project = Some(view);
}

/// What a create or clone receipt did to the client's surfaces.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CreateReceipt {
    /// Nothing visible changed: the receipt belonged to a hidden clone, whose
    /// failure is kept, editable, for the next open, or to nothing still open.
    Hidden,
    /// The visible dialog that asked now shows the host's refusal.
    Rejected,
    /// The visible dialog that asked closed; the host opened the Project.
    Opened,
}

fn settle(error: Option<String>, dialog: &mut Option<NewProjectView>) -> CreateReceipt {
    match error {
        Some(error) => {
            if let Some(view) = dialog {
                view.reject(error);
            }
            CreateReceipt::Rejected
        }
        None => {
            *dialog = None;
            CreateReceipt::Opened
        }
    }
}

/// Apply a `ProjectCreated` receipt. It answers an ordinary create only, so
/// it never touches a clone, running or parked, or a directory edit.
pub(crate) fn finish_project_create(
    error: Option<String>,
    new_project: &mut Option<NewProjectView>,
) -> CreateReceipt {
    if new_project
        .as_ref()
        .is_some_and(NewProjectView::is_creating)
    {
        settle(error, new_project)
    } else {
        CreateReceipt::Hidden
    }
}

/// Apply a `ProjectCloned` receipt to the clone that is waiting for it: the
/// parked one, else the visible one. An ordinary create, a directory edit and
/// any other modal are left alone, and a hidden failure never opens itself.
pub(crate) fn finish_project_clone(
    error: Option<String>,
    new_project: &mut Option<NewProjectView>,
    parked: &mut Option<NewProjectView>,
) -> CreateReceipt {
    if parked.as_ref().is_some_and(NewProjectView::is_cloning) {
        settle(error, parked);
        CreateReceipt::Hidden
    } else if new_project.as_ref().is_some_and(NewProjectView::is_cloning) {
        settle(error, new_project)
    } else {
        CreateReceipt::Hidden
    }
}

pub(crate) fn apply_new_project_action(
    action: NewProjectAction,
    new_project: &mut Option<NewProjectView>,
    parked: &mut Option<NewProjectView>,
    project_create_pending: &mut bool,
    server_out: &mut Vec<u8>,
    cols: u16,
    rows: u16,
) {
    match action {
        NewProjectAction::None => {}
        NewProjectAction::Redraw => {
            if let Some(view) = new_project {
                write_stdout(&view.overlay().render(cols, rows));
            }
        }
        NewProjectAction::Close => {
            *new_project = None;
            *project_create_pending = false;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        NewProjectAction::ChangeDirectory { project, root } => {
            server_out.extend(encode_frame(&ClientMessage::ProjectDirectory {
                project,
                root,
            }));
            if let Some(view) = new_project {
                write_stdout(&view.overlay().render(cols, rows));
            }
        }
        NewProjectAction::Submit { name, root } => {
            server_out.extend(encode_frame(&ClientMessage::ProjectCreate { name, root }));
            // Keep the modal until the host confirms that its PTY opened at
            // the requested path. A remote path must never fail silently. On
            // success the server has already switched to the new Project's
            // Tab, so the client closes its overlays and the user is in it.
            *project_create_pending = true;
        }
        NewProjectAction::Clone { name, root, url } => {
            server_out.extend(encode_frame(&ClientMessage::ProjectClone {
                name,
                root,
                url,
            }));
            // The clone has its own receipt; the ordinary flag stays clear.
            if let Some(view) = new_project {
                write_stdout(&view.overlay().render(cols, rows));
            }
        }
        NewProjectAction::Park => {
            *parked = new_project.take();
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
    }
}

pub(crate) fn apply_observatory_action(
    action: ObservatoryAction,
    view: &mut Option<View>,
    server_out: &mut Vec<u8>,
    cols: u16,
    rows: u16,
) {
    match action {
        ObservatoryAction::None => {}
        ObservatoryAction::Redraw => {
            if let Some(View::Observatory(observatory)) = view {
                write_stdout(&observatory.render(cols, rows));
            }
        }
        ObservatoryAction::Close => {
            *view = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        ObservatoryAction::Refresh => {
            server_out.extend(encode_frame(&ClientMessage::Observatory));
        }
        ObservatoryAction::Jump(pane) => {
            server_out.extend(encode_frame(&ClientMessage::AgentFocus { pane }));
            *view = None;
            server_out.extend(encode_frame(&ClientMessage::Refresh));
        }
        ObservatoryAction::Stop(pane) => {
            server_out.extend(encode_frame(&ClientMessage::AgentStop { pane }));
            server_out.extend(encode_frame(&ClientMessage::Observatory));
        }
        ObservatoryAction::Waiting { id, action, text } => {
            server_out.extend(encode_frame(&ClientMessage::WaitingAct {
                id,
                action,
                text,
            }));
        }
        ObservatoryAction::OpenUrl(url) => {
            if open_desktop_url(&url).is_err() {
                write_stdout(b"\x07");
            }
        }
    }
}

pub(crate) fn open_desktop_url(url: &str) -> std::io::Result<()> {
    if !is_safe_http_url(url) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "only HTTP(S) links can be opened",
        ));
    }

    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("open").arg(url).spawn()?;

    #[cfg(target_os = "windows")]
    let child = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn()?;

    #[cfg(all(unix, not(target_os = "macos")))]
    let child = {
        let mut last = None;
        let mut started = None;
        for (program, prefix) in [("xdg-open", None), ("gio", Some("open")), ("wslview", None)] {
            let mut command = std::process::Command::new(program);
            if let Some(prefix) = prefix {
                command.arg(prefix);
            }
            match command.arg(url).spawn() {
                Ok(child) => {
                    started = Some(child);
                    break;
                }
                Err(error) => last = Some(error),
            }
        }
        started.ok_or_else(|| {
            last.unwrap_or_else(|| std::io::Error::other("no desktop URL opener is available"))
        })?
    };

    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    Ok(())
}

pub(crate) fn is_safe_http_url(url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
        && url
            .split_once("//")
            .is_some_and(|(_, rest)| !rest.is_empty())
}

/// Turn a submitted New Task line into a server message, or `None` if there is
/// nothing to launch (empty, or a client-only `/save`).
pub(crate) fn submit_task(ti: &TaskInput) -> Option<ClientMessage> {
    let parsed = ti.parse();
    let agent = parsed.agent;
    let role_providers = parsed.role_providers;
    let task = |prompt: String, relay: bool, workflow: Option<String>, project: Option<String>| {
        Some(ClientMessage::NewTask {
            prompt,
            relay,
            agent,
            role_providers,
            workflow,
            project: project.or_else(|| ti.project.clone()),
            options: uniterm_proto::TaskLaunchOptions {
                save: false,
                target: Some(
                    [
                        uniterm_proto::LaunchTarget::NewPane,
                        uniterm_proto::LaunchTarget::NewWindow,
                        uniterm_proto::LaunchTarget::NewStack,
                    ][ti.target],
                ),
                model: (!ti.model.is_empty()).then(|| ti.model.clone()),
                profile: (!ti.profile.is_empty()).then(|| ti.profile.clone()),
                source_task: ti.source_task,
            },
        })
    };
    match parsed.submit {
        TaskSubmit::Empty => None,
        TaskSubmit::Prompt(p) => task(p, false, None, None),
        TaskSubmit::Relay(spec) => task(spec, true, None, None),
        TaskSubmit::Workflow { name, prompt } => task(prompt, false, Some(name), None),
        TaskSubmit::Project { name, prompt } => task(prompt, false, None, Some(name)),
        // /save <title>: record a task without launching; empty just refreshes
        // (persistence is already automatic).
        TaskSubmit::Save(title) if !title.is_empty() => {
            let mut message = task(title, false, None, None);
            if let Some(ClientMessage::NewTask { options, .. }) = &mut message {
                options.save = true;
            }
            message
        }
        TaskSubmit::Save(_) => Some(ClientMessage::Refresh),
    }
}

/// A client-side surface a menu action needs to open (beyond frames already
/// appended to the outbound buffer).
pub(crate) enum Surface {
    None,
    Task,
    Rename,
    RenameSession,
    NewWorkspace,
    RenameProject(uniterm_core::ProjectId),
    OverwatchPicker(MenuAction),
    OverwatchChoose(usize),
    ChangeProjectDirectory(uniterm_core::ProjectId),
    Sessions,
    Settings,
    About,
    Inbox,
    Projects,
    NewProject,
    CloneProject,
    /// Boxed: a `ClientMessage` carries a whole settings patch.
    Confirm(Box<ClientMessage>),
    Detach,
}

pub(crate) fn close_confirmation(message: &ClientMessage) -> Overlay {
    let (target, consequence) = match message {
        ClientMessage::Command(Command::KillWindow) => (
            "Close this Tab and every Pane in it?",
            "This terminates its running process.",
        ),
        ClientMessage::ProjectRemove { .. } => (
            "Remove this Project from the Workspace?",
            "This closes every Tab and Pane it owns and stops their processes.",
        ),
        _ => (
            "Close the focused Pane?",
            "This terminates its running process.",
        ),
    };
    Overlay::with_footer(
        "Confirm close",
        vec![target.into(), consequence.into()],
        &[("Y / Enter", "close"), ("any other key", "cancel")],
    )
}

/// Which thing an open rename input renames on Enter.
pub(crate) enum RenameTarget {
    NewWorkspace,
    Window(Option<uniterm_core::PaneId>),
    Session,
    Project(uniterm_core::ProjectId),
    OverwatchModel { request: u64 },
    OverwatchEffort { request: u64 },
}

/// Edit the manual name of a context-menu Tab. An untargeted keyboard
/// action (or an older host) uses the existing active-window prompt.
pub(crate) fn rename_tab_input(
    tab: Option<(uniterm_core::PaneId, String)>,
) -> (LineInput, RenameTarget) {
    match tab {
        Some((pane, name)) => (
            LineInput::with_text("Rename tab", name),
            RenameTarget::Window(Some(pane)),
        ),
        None => (LineInput::new("Rename tab"), RenameTarget::Window(None)),
    }
}

/// Submit to the Tab this prompt opened for, including after a focus change.
pub(crate) fn rename_tab_message(
    pane: Option<uniterm_core::PaneId>,
    name: String,
) -> ClientMessage {
    match pane {
        Some(pane) => ClientMessage::RenameClickedTab { pane, name },
        None => ClientMessage::RenameWindow { name },
    }
}

/// Append the frames a menu action implies; returns which client-side surface
/// (if any) the caller must open.
pub(crate) fn run_menu_action(
    a: MenuAction,
    project: Option<uniterm_core::ProjectId>,
    confirm_close: bool,
    confirm_tab_close: bool,
    out: &mut Vec<u8>,
    tasks_pending: &mut bool,
    agents_pending: &mut bool,
) -> Surface {
    let mut cmd = |c: Command| out.extend(encode_frame(&ClientMessage::Command(c)));
    match a {
        MenuAction::FocusLeft => cmd(Command::Focus(uniterm_proto::FocusDir::Left)),
        MenuAction::FocusDown => cmd(Command::Focus(uniterm_proto::FocusDir::Down)),
        MenuAction::FocusUp => cmd(Command::Focus(uniterm_proto::FocusDir::Up)),
        MenuAction::FocusRight => cmd(Command::Focus(uniterm_proto::FocusDir::Right)),
        MenuAction::ResizeLeft => cmd(Command::ResizePane(uniterm_proto::FocusDir::Left)),
        MenuAction::ResizeDown => cmd(Command::ResizePane(uniterm_proto::FocusDir::Down)),
        MenuAction::ResizeUp => cmd(Command::ResizePane(uniterm_proto::FocusDir::Up)),
        MenuAction::ResizeRight => cmd(Command::ResizePane(uniterm_proto::FocusDir::Right)),
        MenuAction::LastPane => cmd(Command::LastPane),
        MenuAction::FileSidebar => cmd(Command::FileSidebarToggle),
        MenuAction::SelectTab(index) => cmd(Command::SelectWindow(index)),
        MenuAction::SplitRight => cmd(Command::Split(SplitAxis::LeftRight)),
        MenuAction::SplitDown => cmd(Command::Split(SplitAxis::TopBottom)),
        MenuAction::Zoom => cmd(Command::ZoomToggle),
        MenuAction::ZoomOut => cmd(Command::Overview),
        MenuAction::CopyMode => cmd(Command::CopyMode),
        MenuAction::ClosePane if confirm_close => {
            return Surface::Confirm(Box::new(ClientMessage::Command(Command::KillPane)))
        }
        MenuAction::ClosePane => cmd(Command::KillPane),
        MenuAction::NewTab => cmd(Command::NewWindow),
        MenuAction::SwitchProject => {
            if let Some(project) = project {
                out.extend(encode_frame(&ClientMessage::ProjectSwitch { project }));
            }
        }
        MenuAction::NewProjectTab => {
            if let Some(project) = project {
                out.extend(encode_frame(&ClientMessage::ProjectSwitch { project }));
                out.extend(encode_frame(&ClientMessage::Command(Command::NewWindow)));
            }
        }
        MenuAction::ChangeProjectDirectory => {
            if let Some(project) = project {
                return Surface::ChangeProjectDirectory(project);
            }
        }
        MenuAction::RenameProject => {
            if let Some(project) = project {
                return Surface::RenameProject(project);
            }
        }
        MenuAction::NewStackTab => {
            out.extend(encode_frame(&ClientMessage::Command(Command::NewStackTab)));
        }
        MenuAction::UnstackTab => {
            out.extend(encode_frame(&ClientMessage::Command(Command::UnstackTab)));
        }
        MenuAction::PaneLayout(mode) => {
            out.extend(encode_frame(&ClientMessage::Command(Command::PaneLayout(
                mode,
            ))));
        }
        MenuAction::MoveProjectUp
        | MenuAction::MoveProjectDown
        | MenuAction::MoveProjectTop
        | MenuAction::MoveProjectBottom => {
            if let Some(project) = project {
                let direction = match a {
                    MenuAction::MoveProjectUp => uniterm_proto::ProjectMoveDirection::Up,
                    MenuAction::MoveProjectDown => uniterm_proto::ProjectMoveDirection::Down,
                    MenuAction::MoveProjectTop => uniterm_proto::ProjectMoveDirection::Top,
                    _ => uniterm_proto::ProjectMoveDirection::Bottom,
                };
                out.extend(encode_frame(&ClientMessage::ProjectMove {
                    project,
                    direction,
                }));
            }
        }
        MenuAction::CloseProject => {
            if let Some(project) = project {
                return Surface::Confirm(Box::new(ClientMessage::ProjectRemove {
                    project,
                    confirmed: true,
                }));
            }
        }
        MenuAction::CloseTab if confirm_tab_close => {
            return Surface::Confirm(Box::new(ClientMessage::Command(Command::KillWindow)))
        }
        MenuAction::CloseTab => cmd(Command::KillWindow),
        MenuAction::NextTab => cmd(Command::NextWindow),
        MenuAction::PrevTab => cmd(Command::PrevWindow),
        MenuAction::Inbox => return Surface::Inbox,
        MenuAction::Today => cmd(Command::Today),
        MenuAction::Servers => cmd(Command::Servers),
        MenuAction::Overwatch => cmd(Command::Overwatch),
        MenuAction::OverwatchSet(enabled) => out.extend(encode_frame(&ClientMessage::Overwatch {
            operation: if enabled {
                uniterm_core::overwatch::Operation::Enable
            } else {
                uniterm_core::overwatch::Operation::Disable
            },
        })),
        MenuAction::OverwatchChat => out.extend(encode_frame(&ClientMessage::Overwatch {
            operation: uniterm_core::overwatch::Operation::Chat,
        })),
        MenuAction::OverwatchRetry => out.extend(encode_frame(&ClientMessage::Overwatch {
            operation: uniterm_core::overwatch::Operation::Retry,
        })),
        MenuAction::OverwatchChoose(index) => {
            return Surface::OverwatchChoose(index);
        }
        MenuAction::OverwatchManage(enabled) => {
            out.extend(encode_frame(&ClientMessage::Overwatch {
                operation: uniterm_core::overwatch::Operation::Management { enabled },
            }))
        }
        MenuAction::OverwatchModel
        | MenuAction::OverwatchEffort
        | MenuAction::OverwatchModelChoice(_)
        | MenuAction::OverwatchModelDefault
        | MenuAction::OverwatchModelCustom
        | MenuAction::OverwatchModelsRefresh
        | MenuAction::OverwatchEffortChoice(_)
        | MenuAction::OverwatchEffortDefault
        | MenuAction::OverwatchEffortCustom
        | MenuAction::OverwatchModelsBack => return Surface::OverwatchPicker(a),
        MenuAction::Switcher => cmd(Command::Switcher),
        MenuAction::FocusPane(pane) => out.extend(encode_frame(&ClientMessage::PaneFocus { pane })),
        MenuAction::RunGraph => cmd(Command::RunGraph),
        MenuAction::MoveTabLeft => cmd(Command::MoveTab(uniterm_proto::TabMoveDirection::Previous)),
        MenuAction::MoveTabRight => cmd(Command::MoveTab(uniterm_proto::TabMoveDirection::Next)),
        // The attach loop owns this exchange: it opens a pending picker and
        // numbers the request so a late offer can be dropped.
        MenuAction::MoveTabTo | MenuAction::MoveClickedTabTo => {}
        MenuAction::MoveTabToProject {
            pane,
            from,
            project,
        } => out.extend(encode_frame(&ClientMessage::TabMoveToProject {
            pane,
            from,
            project,
        })),
        MenuAction::Observatory => {
            out.extend(encode_frame(&ClientMessage::Command(Command::Observatory)))
        }
        MenuAction::Tasks => {
            *tasks_pending = true;
            out.extend(encode_frame(&ClientMessage::Tasks));
        }
        MenuAction::ManageAgents => {
            *agents_pending = true;
            out.extend(encode_frame(&ClientMessage::Agents));
        }
        // The menu item is the consent: terminating the session is what it
        // says on the label.
        MenuAction::KillSession => out.extend(encode_frame(&ClientMessage::KillServer)),
        MenuAction::RenameTab => return Surface::Rename,
        MenuAction::RenameSession => return Surface::RenameSession,
        MenuAction::NewTask => return Surface::Task,
        MenuAction::Sessions => return Surface::Sessions,
        MenuAction::NewWorkspace => return Surface::NewWorkspace,
        MenuAction::Settings => {
            out.extend(encode_frame(&ClientMessage::Settings));
            return Surface::Settings;
        }
        MenuAction::About => return Surface::About,
        MenuAction::Projects => {
            out.extend(encode_frame(&ClientMessage::WorkspaceState));
            return Surface::Projects;
        }
        MenuAction::NewProject => return Surface::NewProject,
        MenuAction::CloneProject => return Surface::CloneProject,
        MenuAction::Sidebar => cmd(Command::SidebarToggle),
        MenuAction::Detach => return Surface::Detach,
    }
    Surface::None
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniterm_proto::FrameDecoder;

    fn decode_inputs(bytes: &[u8]) -> Vec<ClientMessage> {
        let mut d = FrameDecoder::new();
        d.push(bytes);
        let mut out = Vec::new();
        while let Ok(Some(m)) = d.decode::<ClientMessage>() {
            out.push(m);
        }
        out
    }

    #[test]
    fn new_task_preserves_explicit_role_provider_selections() {
        let mut input = TaskInput::new();
        for character in "/workflow pair @claude @verifier=codex ship it".chars() {
            input.insert(character);
        }
        assert!(matches!(
            submit_task(&input),
            Some(ClientMessage::NewTask {
                prompt,
                agent: Some(provider),
                role_providers,
                workflow: Some(template),
                ..
            }) if prompt == "ship it"
                && provider == "claude"
                && template == "pair"
                && role_providers == [uniterm_proto::RoleProviderSelection {
                    role: "verifier".into(),
                    provider: "codex".into(),
                }]
        ));
    }

    #[test]
    fn tab_rename_prefills_the_explicit_name_without_rendering_embedded_controls() {
        let manual_name = "build\x1b[4m";
        let (input, target) = rename_tab_input(Some((uniterm_core::PaneId(8), manual_name.into())));
        assert!(matches!(
            target,
            RenameTarget::Window(Some(uniterm_core::PaneId(8)))
        ));
        assert_eq!(input.buf, manual_name);
        let frame = String::from_utf8(input.overlay().render(80, 24)).unwrap();
        assert!(frame.contains("build [4m"));
        assert!(!frame.contains(manual_name));

        let (input, target) = rename_tab_input(None);
        assert!(matches!(target, RenameTarget::Window(None)));
        assert!(input.buf.is_empty());
    }

    #[test]
    fn tab_menu_close_uses_the_tab_confirmation_setting() {
        let mut out = Vec::new();
        let mut tasks_pending = false;
        let mut agents_pending = false;
        assert!(matches!(
            run_menu_action(
                MenuAction::CloseTab,
                None,
                true,
                true,
                &mut out,
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::Confirm(message)
                if matches!(*message, ClientMessage::Command(Command::KillWindow))
        ));
        assert!(out.is_empty());

        assert!(matches!(
            run_menu_action(
                MenuAction::CloseTab,
                None,
                true,
                false,
                &mut out,
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::None
        ));
        assert!(matches!(
            decode_inputs(&out).as_slice(),
            [ClientMessage::Command(Command::KillWindow)]
        ));
    }

    #[test]
    fn workspace_sidebar_menu_action_sends_toggle_command() {
        let mut out = Vec::new();
        let mut tasks_pending = false;
        let mut agents_pending = false;
        assert!(matches!(
            run_menu_action(
                MenuAction::Sidebar,
                None,
                false,
                false,
                &mut out,
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::None
        ));
        assert!(matches!(
            decode_inputs(&out).as_slice(),
            [ClientMessage::Command(Command::SidebarToggle)]
        ));
    }

    #[test]
    fn workspace_observatory_menu_action_sends_toggle_command() {
        let mut out = Vec::new();
        let mut tasks_pending = false;
        let mut agents_pending = false;
        assert!(matches!(
            run_menu_action(
                MenuAction::Observatory,
                None,
                false,
                false,
                &mut out,
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::None
        ));
        assert!(matches!(
            decode_inputs(&out).as_slice(),
            [ClientMessage::Command(Command::Observatory)]
        ));
    }

    #[test]
    fn workspace_settings_menu_action_requests_settings() {
        let mut out = Vec::new();
        let mut tasks_pending = false;
        let mut agents_pending = false;
        assert!(matches!(
            run_menu_action(
                MenuAction::Settings,
                None,
                false,
                false,
                &mut out,
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::Settings
        ));
        assert!(matches!(
            decode_inputs(&out).as_slice(),
            [ClientMessage::Settings]
        ));
    }

    #[test]
    fn workspace_about_menu_action_opens_client_surface_without_server_work() {
        let mut out = Vec::new();
        let mut tasks_pending = false;
        let mut agents_pending = false;
        assert!(matches!(
            run_menu_action(
                MenuAction::About,
                None,
                false,
                false,
                &mut out,
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::About
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn project_context_actions_keep_the_resolved_project_target() {
        let mut out = Vec::new();
        let mut tasks_pending = false;
        let mut agents_pending = false;
        assert!(matches!(
            run_menu_action(
                MenuAction::MoveProjectDown,
                Some(uniterm_core::ProjectId(7)),
                false,
                false,
                &mut out,
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::None
        ));
        assert!(matches!(
            decode_inputs(&out).as_slice(),
            [ClientMessage::ProjectMove {
                project: uniterm_core::ProjectId(7),
                direction: uniterm_proto::ProjectMoveDirection::Down,
            }]
        ));

        assert!(matches!(
            run_menu_action(
                MenuAction::RenameProject,
                Some(uniterm_core::ProjectId(7)),
                false,
                false,
                &mut Vec::new(),
                &mut tasks_pending,
                &mut agents_pending,
            ),
            Surface::RenameProject(uniterm_core::ProjectId(7))
        ));
    }

    #[test]
    fn new_project_submit_waits_for_the_authoritative_workspace_reply() {
        let mut view = Some(NewProjectView::new());
        let mut create_pending = false;
        let mut out = Vec::new();
        apply_new_project_action(
            NewProjectAction::Submit {
                name: "Added".into(),
                root: "/tmp".into(),
            },
            &mut view,
            &mut None,
            &mut create_pending,
            &mut out,
            80,
            24,
        );
        assert!(view.is_some());
        assert!(create_pending);
        assert!(matches!(
            decode_inputs(&out).as_slice(),
            [ClientMessage::ProjectCreate { name, root }]
                if name == "Added" && root == "/tmp"
        ));
    }

    #[test]
    fn desktop_url_handoff_accepts_only_single_http_urls() {
        assert!(is_safe_http_url("http://localhost:5173/path"));
        assert!(is_safe_http_url("https://example.com"));
        assert!(!is_safe_http_url("file:///tmp/private"));
        assert!(!is_safe_http_url("https://example.com\n--flag"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
    }

    fn client_frames(out: &[u8]) -> Vec<ClientMessage> {
        let mut decoder = uniterm_proto::FrameDecoder::new();
        decoder.push(out);
        std::iter::from_fn(|| decoder.decode_client().unwrap()).collect()
    }

    #[test]
    fn agent_settings_request_is_read_only_coalesced_and_cancellable() {
        let mut dialog = Some(AgentsView::new(Vec::new()));
        let mut pending = None;
        let mut output = Vec::new();
        for action in [
            AgentsAction::OpenSettings,
            AgentsAction::OpenSettings,
            AgentsAction::InstallAllConnectors,
        ] {
            apply_agents_action(action, &mut dialog, &mut pending, &mut output, 80, 24);
        }
        assert!(matches!(pending, Some(SettingsTarget::Agents)));
        assert!(matches!(
            &client_frames(&output)[..],
            [ClientMessage::Settings]
        ));
        output.clear();
        apply_agents_action(
            AgentsAction::Close,
            &mut dialog,
            &mut pending,
            &mut output,
            80,
            24,
        );
        assert!(dialog.is_none() && pending.is_none());
        assert!(matches!(
            &client_frames(&output)[..],
            [ClientMessage::Refresh]
        ));
    }

    #[test]
    fn a_running_clone_is_hidden_and_resumed_instead_of_starting_a_second_create() {
        let (mut view, mut parked, mut pending) = (None, None, false);
        let mut out = Vec::new();
        // Unknown capability: the Settings exchange an older host already
        // understands is asked first, and no clone request is sent.
        open_project_flow(&mut view, &mut parked, true, true, None, &mut out);
        assert!(matches!(client_frames(&out)[..], [ClientMessage::Settings]));
        let dialog = view.as_mut().unwrap();
        dialog.set_clone_support(true);
        dialog.handle(b"https://forge.example/team/api.git\r");
        dialog.handle(b"\r");
        let action = dialog.handle(b"\r");
        out.clear();
        apply_new_project_action(
            action,
            &mut view,
            &mut parked,
            &mut pending,
            &mut out,
            80,
            24,
        );
        assert!(!pending, "a clone must not arm the ordinary create receipt");
        assert!(matches!(
            &client_frames(&out)[..],
            [ClientMessage::ProjectClone { name, root, url }]
                if name == "api" && root == "~/api" && url == "https://forge.example/team/api.git"
        ));
        // Escape hides it; the reply is still owed.
        let action = view.as_mut().unwrap().handle(b"\x1b");
        apply_new_project_action(
            action,
            &mut view,
            &mut parked,
            &mut pending,
            &mut out,
            80,
            24,
        );
        assert!(view.is_none() && parked.is_some());
        // Asking for either Project flow returns to the same clone.
        out.clear();
        open_project_flow(&mut view, &mut parked, true, false, Some(true), &mut out);
        assert!(out.is_empty() && parked.is_none());
        assert!(view.as_ref().unwrap().is_cloning());
    }

    fn cloning() -> NewProjectView {
        let mut view = NewProjectView::clone_repository(true, Some(true));
        view.handle(b"https://forge.example/team/api.git\r");
        view.handle(b"\r");
        assert!(matches!(view.handle(b"\r"), NewProjectAction::Clone { .. }));
        view
    }

    fn creating() -> NewProjectView {
        let mut view = NewProjectView::for_remote();
        view.handle(b"srv\r");
        assert!(matches!(
            view.handle(b"\r"),
            NewProjectAction::Submit { .. }
        ));
        view
    }

    #[test]
    fn a_hidden_clones_receipt_never_touches_what_is_on_screen() {
        // A directory edit is open while the hidden clone fails, then while
        // another succeeds: the edit survives both.
        let editing = || {
            Some(NewProjectView::change_directory(
                uniterm_core::ProjectId(7),
                "/srv".into(),
                true,
            ))
        };
        let (mut shown, mut parked) = (editing(), Some(cloning()));
        assert_eq!(
            finish_project_clone(Some("no such repository".into()), &mut shown, &mut parked),
            CreateReceipt::Hidden
        );
        assert_eq!(
            shown.as_ref().unwrap().directory_project(),
            Some(uniterm_core::ProjectId(7))
        );
        // The failure waits, editable, for the next time the flow is opened,
        // and a repeated receipt does not disturb it.
        assert_eq!(
            finish_project_clone(None, &mut shown, &mut parked),
            CreateReceipt::Hidden
        );
        let kept = parked.as_ref().unwrap();
        assert!(!kept.is_cloning());
        assert!(kept
            .overlay()
            .lines
            .join("\n")
            .contains("no such repository"));
        let (mut out, mut reopened) = (Vec::new(), None);
        open_project_flow(
            &mut reopened,
            &mut parked,
            true,
            false,
            Some(true),
            &mut out,
        );
        assert!(reopened.unwrap().is_clone() && out.is_empty());

        let (mut shown, mut parked) = (editing(), Some(cloning()));
        assert_eq!(
            finish_project_clone(None, &mut shown, &mut parked),
            CreateReceipt::Hidden
        );
        assert!(parked.is_none() && shown.is_some());
        // Neither receipt, arriving with nothing owed, closes a directory edit.
        assert_eq!(
            finish_project_clone(None, &mut shown, &mut parked),
            CreateReceipt::Hidden
        );
        assert_eq!(
            finish_project_create(None, &mut shown),
            CreateReceipt::Hidden
        );
        assert!(shown.is_some());
    }

    #[test]
    fn create_and_clone_receipts_only_answer_their_own_request() {
        // A late ordinary receipt cannot close or reject a clone, visible or
        // parked.
        let (mut shown, mut parked) = (Some(cloning()), Some(cloning()));
        for error in [None, Some("late".to_string())] {
            assert_eq!(
                finish_project_create(error, &mut shown),
                CreateReceipt::Hidden
            );
        }
        assert!(shown.as_ref().unwrap().is_cloning() && parked.as_ref().unwrap().is_cloning());
        // A clone receipt cannot close or reject an ordinary create.
        let (mut shown, mut none) = (Some(creating()), None);
        for error in [None, Some("late".to_string())] {
            assert_eq!(
                finish_project_clone(error, &mut shown, &mut none),
                CreateReceipt::Hidden
            );
        }
        assert!(shown.as_ref().unwrap().is_creating());
        // Each receipt settles the visible dialog that asked for it.
        assert_eq!(
            finish_project_create(Some("refused".into()), &mut shown),
            CreateReceipt::Rejected
        );
        assert!(!shown.as_ref().unwrap().is_creating());
        let mut shown = Some(creating());
        assert_eq!(
            finish_project_create(None, &mut shown),
            CreateReceipt::Opened
        );
        assert!(shown.is_none());
        let mut shown = Some(cloning());
        assert_eq!(
            finish_project_clone(Some("refused".into()), &mut shown, &mut parked),
            CreateReceipt::Hidden,
            "the parked clone is owed the receipt before the visible one"
        );
        parked = None;
        assert_eq!(
            finish_project_clone(Some("refused".into()), &mut shown, &mut parked),
            CreateReceipt::Rejected
        );
        assert!(!shown.as_ref().unwrap().is_cloning());
        let mut shown = Some(cloning());
        assert_eq!(
            finish_project_clone(None, &mut shown, &mut parked),
            CreateReceipt::Opened
        );
        assert!(shown.is_none());
    }
}
