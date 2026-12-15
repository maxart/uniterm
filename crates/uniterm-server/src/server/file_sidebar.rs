//! File sidebar navigation, watch lifetime and actions on the Workspace loop.

use super::*;

impl Server {
    pub(super) fn sync_file_manager(&mut self, focus: bool) {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.id == self.active_project)
        else {
            return;
        };
        if self.files.project != project.id || self.files.root != project.root {
            if !self.files.root.is_empty() {
                self.agents.send(uniterm_proto::CoreToAgent::FileWatchSet {
                    project: self.files.project,
                    root: self.files.root.clone(),
                    directories: Vec::new(),
                });
                self.agents
                    .send(uniterm_proto::CoreToAgent::GitChangeWatchSet {
                        project: self.files.project,
                        root: None,
                    });
            }
            self.files.reset(project.id, project.root.clone(), focus);
        } else if focus {
            self.files.focused = true;
        }
        let root = self.files.root.clone();
        self.request_file_listing(root);
        self.sync_file_watches();
        self.sync_git_change_watch();
    }

    /// Start file work only when a client can see the File manager, and tear
    /// it down when geometry or attachment state makes that view inactive.
    pub(super) fn reconcile_file_manager_runtime(&mut self, was_visible: bool, had_clients: bool) {
        let has_clients = self
            .clients
            .values()
            .any(|client| client.attached && !client.dead);
        let visible = self.file_manager_visible();
        if visible && has_clients {
            if !was_visible || !had_clients {
                self.sync_file_manager(false);
            }
        } else {
            self.files.focused = false;
            self.stop_file_watches();
        }
    }

    pub(super) fn request_file_listing(&mut self, directory: String) {
        if !self.file_manager_visible()
            || !self
                .clients
                .values()
                .any(|client| client.attached && !client.dead)
            || !self.files.request(&directory)
        {
            return;
        }
        self.agents.send(uniterm_proto::CoreToAgent::FileList {
            project: self.files.project,
            root: self.files.root.clone(),
            directory,
        });
    }

    pub(super) fn sync_file_watches(&self) {
        if !self.file_manager_visible()
            || !self
                .clients
                .values()
                .any(|client| client.attached && !client.dead)
        {
            return;
        }
        self.agents.send(uniterm_proto::CoreToAgent::FileWatchSet {
            project: self.files.project,
            root: self.files.root.clone(),
            directories: self.files.watched_directories(),
        });
    }

    pub(super) fn sync_git_change_watch(&self) {
        if !self.file_manager_visible()
            || !self
                .clients
                .values()
                .any(|client| client.attached && !client.dead)
        {
            return;
        }
        self.agents
            .send(uniterm_proto::CoreToAgent::GitChangeWatchSet {
                project: self.files.project,
                root: Some(self.files.root.clone()),
            });
    }

    pub(super) fn stop_file_watches(&self) {
        self.agents.send(uniterm_proto::CoreToAgent::FileWatchSet {
            project: self.files.project,
            root: self.files.root.clone(),
            directories: Vec::new(),
        });
        self.agents
            .send(uniterm_proto::CoreToAgent::GitChangeWatchSet {
                project: self.files.project,
                root: None,
            });
    }

    pub(super) fn handle_file_action(&mut self, reg: &Registry, action: FileAction) {
        match action {
            FileAction::None => return,
            FileAction::Redraw | FileAction::Blur => self.full_repaint_all(reg),
            FileAction::Refresh(directories) => {
                for directory in directories {
                    self.request_file_listing(directory);
                }
                self.sync_file_watches();
                self.full_repaint_all(reg);
            }
            FileAction::Mutate(operation) => {
                self.agents.send(uniterm_proto::CoreToAgent::FileMutate {
                    project: self.files.project,
                    root: self.files.root.clone(),
                    operation,
                });
                self.full_repaint_all(reg);
            }
            FileAction::OpenFileManager(directory) => {
                self.files.error = None;
                self.agents
                    .send(uniterm_proto::CoreToAgent::FileManagerOpen {
                        project: self.files.project,
                        root: self.files.root.clone(),
                        directory,
                    });
                self.full_repaint_all(reg);
            }
            FileAction::Open(path) => {
                let command = self.config.editor_for_path(&path).to_string();
                self.files.error = None;
                self.agents.send(uniterm_proto::CoreToAgent::EditorOpen {
                    project: self.files.project,
                    path,
                    command,
                });
                self.full_repaint_all(reg);
            }
            FileAction::Copy(path) => {
                self.send_raw_ops(reg, &crate::copymode::osc52(&path));
                self.full_repaint_all(reg);
            }
        }
        self.sync_file_watches();
    }
}
