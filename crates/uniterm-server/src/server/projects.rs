//! Project, Tab, and Workspace hierarchy management.
//!
//! Splitting, window and tab wiring, project switching, and Desktop import all
//! stay workspace-scoped, so a bulk action never reaches unrelated work.

use super::*;
use crate::context_menu::{ContextAction, ContextItem};

/// What detaching a Pane did to its source Tab.
enum Detached {
    TabKept,
    TabClosed,
}

/// The live signals for one Tab or Project. A Project can show both at once.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct AgentAttention {
    pub(super) waiting: u32,
    pub(super) completed: bool,
}

impl AgentAttention {
    fn include(&mut self, other: Self) {
        self.waiting += other.waiting;
        self.completed |= other.completed;
    }

    fn tab_marker(self) -> Option<TabMarker> {
        if self.waiting > 0 {
            Some(TabMarker::Waiting)
        } else if self.completed {
            Some(TabMarker::Completed)
        } else {
            None
        }
    }
}

/// A root can represent several Tabs. Human input takes precedence over a finished turn.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum TabMarker {
    Completed,
    Waiting,
}

impl TabMarker {
    pub(super) fn glyph(self) -> char {
        match self {
            Self::Completed => '●',
            Self::Waiting => '!',
        }
    }
}

/// Sparse live projection shared by the Project cards and both Tab rows.
#[derive(Default, PartialEq)]
pub(super) struct ChromeAttention {
    pub(super) projects: HashMap<ProjectId, AgentAttention>,
    has_unseen: bool,
    pub(super) tabs: HashMap<usize, TabMarker>,
    pub(super) stacks: HashMap<usize, TabMarker>,
}

impl Server {
    fn tab_attention(&self, layout: &LayoutNode) -> AgentAttention {
        match layout {
            LayoutNode::Leaf(pane) => self
                .panes
                .get(pane)
                .and_then(|p| p.agent.as_ref())
                .map_or_else(AgentAttention::default, PaneAgent::attention),
            LayoutNode::Split { first, second, .. } => {
                let mut attention = self.tab_attention(first);
                attention.include(self.tab_attention(second));
                attention
            }
        }
    }

    /// Agent transitions and structural changes invalidate markers. Ordinary
    /// chrome paints and additional viewers reuse the same projection.
    pub(super) fn sync_attention(&mut self, view_changed: bool) -> bool {
        if !(self.attention_dirty || view_changed && self.attention.has_unseen) {
            return false;
        }
        if !self.acknowledge_visible_completions() && !self.attention_dirty {
            return false;
        }
        self.attention_dirty = false;
        let mut attention = ChromeAttention::default();
        let mut marked_child = false;
        for (window, tab) in self.windows.iter().enumerate() {
            let signals = self.tab_attention(&tab.layout);
            let Some(marker) = signals.tab_marker() else {
                continue;
            };
            attention.has_unseen |= signals.completed;
            attention
                .projects
                .entry(tab.project)
                .or_default()
                .include(signals);
            attention.tabs.insert(window, marker);
            marked_child |= tab.stack_parent.is_some();
        }
        if marked_child {
            // Resolve stack anchors once, without allocating a Pane list per Tab.
            fn index(layout: &LayoutNode, window: usize, owners: &mut HashMap<PaneId, usize>) {
                match layout {
                    LayoutNode::Leaf(pane) => {
                        owners.insert(*pane, window);
                    }
                    LayoutNode::Split { first, second, .. } => {
                        index(first, window, owners);
                        index(second, window, owners);
                    }
                }
            }
            let mut owners = HashMap::new();
            for (window, tab) in self.windows.iter().enumerate() {
                index(&tab.layout, window, &mut owners);
            }
            for (&window, &marker) in &attention.tabs {
                let mut parent = self.windows[window].stack_parent;
                while let Some(&index) = parent.and_then(|pane| owners.get(&pane)) {
                    if self.windows[index].project != self.windows[window].project
                        || attention
                            .stacks
                            .get(&index)
                            .is_some_and(|current| *current >= marker)
                    {
                        break;
                    }
                    attention.stacks.insert(index, marker);
                    parent = self.windows[index].stack_parent;
                }
            }
        }
        let changed = self.attention != attention;
        self.attention = attention;
        changed
    }

    /// Wire a freshly spawned pane in as a new window (tab) and switch to it.
    pub(super) fn push_window(&mut self, new_id: PaneId) {
        self.windows.push(Win {
            stack_expanded: false,
            stack_parent: None,
            layout_scroll: 0,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            project: self.active_project,
            layout: LayoutNode::Leaf(new_id),
            active: new_id,
            zoomed: None,
            name: None,
        });
        self.active_window = self.windows.len() - 1;
        self.tab_scroll_follow_active = true;
    }

    /// Resolve a Tab ordinal without changing any selection or scroll position.
    pub(super) fn tab_target(&self, project: ProjectId, tab: u32) -> Option<usize> {
        self.windows
            .iter()
            .enumerate()
            .filter(|(_, window)| window.project == project)
            .nth(tab.checked_sub(1)? as usize)
            .map(|(index, _)| index)
    }

    /// All interactive and control renames save the same explicit Tab label.
    /// Clearing it lets automatic naming follow the Tab's current context again.
    pub(super) fn rename_tab(&mut self, reg: &Registry, window: usize, name: &str) {
        let trimmed = name.trim();
        let name = (!trimmed.is_empty()).then_some(trimmed);
        if self.windows[window].name.as_deref() == name {
            return;
        }
        self.append_event(crate::eventlog::LogEvent::WindowRenamed {
            window: window as u64,
            name: trimmed.to_owned(),
        });
        self.windows[window].name = name.map(str::to_owned);
        if self.overview.is_some() {
            // The overview also paints names inside its tiles.
            self.full_repaint_all(reg);
        } else {
            self.repaint_chrome_all(reg);
        }
        self.persist();
    }

    /// Create in the target Project directly; background work never activates it.
    pub(super) fn create_tab(
        &mut self,
        reg: &Registry,
        project: ProjectId,
        background: bool,
    ) -> Option<PaneId> {
        self.try_create_tab(reg, project, background)
            .map_err(|reason| self.report_creation_failure(reg, "New Tab", &reason, background))
            .ok()
    }

    /// `create_tab` with the reason a shell could not start, for callers that
    /// answer a request. A descriptor shortage is not a failure: the Tab is
    /// created around a pending shell that starts when capacity returns.
    pub(super) fn try_create_tab(
        &mut self,
        reg: &Registry,
        project: ProjectId,
        background: bool,
    ) -> Result<PaneId, String> {
        let root = self
            .projects
            .iter()
            .find(|item| item.id == project)
            .map(|item| PathBuf::from(&item.root))
            .ok_or_else(|| "The Project no longer exists".to_string())?;
        let pane = self.spawn_plain_shell(reg, project, &root)?;
        self.insert_tab(reg, pane, project, background);
        self.finish_targeted_creation(reg, background, false);
        Ok(pane)
    }

    /// Start the plain shell of a new Tab or split. With no descriptor to
    /// spare, even after raising the soft limit, the shell is installed as a
    /// pending Pane that owns none, so the action the user took is visible and
    /// durable instead of vanishing. Any other failure returns its reason.
    fn spawn_plain_shell(
        &mut self,
        reg: &Registry,
        project: ProjectId,
        root: &Path,
    ) -> Result<PaneId, String> {
        let size = Rect::new(0, 0, self.cols, self.rows);
        let id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;
        let mut result = if self.ensure_interactive_headroom() {
            self.spawn_pane_with_id_at_size(reg, id, &[], Some(root), size)
        } else {
            Err(self.descriptor_shortage())
        };
        // The estimate cannot see every descriptor. When the kernel itself
        // refuses, grow once more and try again before giving up.
        if result
            .as_ref()
            .is_err_and(cold_restore::is_descriptor_shortage)
            && self.grow_descriptor_limit()
        {
            result = self.spawn_pane_with_id_at_size(reg, id, &[], Some(root), size);
        }
        self.note_restore_spawn(id, &result);
        let error = match result {
            Ok(()) => return Ok(id),
            Err(error) => error,
        };
        if !cold_restore::is_descriptor_shortage(&error) {
            return Err(format!(
                "Cannot start a shell in {}: {error}",
                root.display()
            ));
        }
        let pty = PtyProcess::unavailable(size.w.max(1), size.h.max(1));
        self.insert_pane_at_size(reg, id, &[], Some(root), pty, size)
            .map_err(|error| format!("Cannot keep a pending shell: {error}"))?;
        let pane = self.panes.get_mut(&id).expect("inserted pending shell");
        pane.recovery = Some(PaneRecovery {
            diagnostic: cold_restore::unavailable_diagnostic(&error, false),
            // A plain shell with no agent profile: nothing claims an agent
            // runs here, and a checkpoint restores it as an ordinary shell.
            saved: crate::persist::PaneSnap {
                id,
                cwd: Some(root.to_string_lossy().into_owned()),
                content: Default::default(),
                metadata: Vec::new(),
                launch_args: Vec::new(),
                agent_launch: None,
            },
            retry: false,
            project: Some(project),
        });
        pane.paint_recovery_diagnostic();
        self.cold_restore.note_capacity_blocked(id);
        // The log learns of the Pane now. Its later start is a restore spawn
        // and appends nothing, so the Pane is recorded exactly once.
        self.append_event(crate::eventlog::LogEvent::PaneLaunchProfile {
            pane: id.0,
            args: Vec::new(),
        });
        self.append_event(crate::eventlog::LogEvent::PaneSpawned { pane: id.0 });
        Ok(id)
    }

    /// Tell the person who asked why nothing was created. A background
    /// request has no one at the screen; its caller reports the reason.
    fn report_creation_failure(
        &mut self,
        reg: &Registry,
        action: &str,
        reason: &str,
        background: bool,
    ) {
        let body = sanitize_chrome_text(reason, 200);
        eprintln!("uniterm: {action} failed: {body}");
        if background {
            return;
        }
        let Some(pane) = self.windows.get(self.active_window).map(|tab| tab.active) else {
            return;
        };
        self.notification = Some(AgentToast {
            pane,
            title: format!("{action} failed"),
            body,
            expires: std::time::Instant::now() + std::time::Duration::from_secs(8),
        });
        self.full_repaint_all(reg);
    }

    /// Attach a new shell to its owner without changing unrelated remembered selections.
    pub(super) fn insert_tab(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        project: ProjectId,
        background: bool,
    ) {
        self.windows.push(Win {
            stack_expanded: false,
            stack_parent: None,
            layout_scroll: 0,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            project,
            layout: LayoutNode::Leaf(pane),
            active: pane,
            zoomed: None,
            name: None,
        });
        if !background {
            self.activate_window(reg, self.windows.len() - 1);
        }
    }

    /// Targeted splits share the interactive path and inherit their Project root.
    pub(super) fn split_pane(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        axis: SplitAxis,
        background: bool,
    ) -> Option<PaneId> {
        self.try_split_pane(reg, pane, axis, background)
            .map_err(|reason| self.report_creation_failure(reg, "Split", &reason, background))
            .ok()
    }

    /// `split_pane` with the reason a shell could not start. A descriptor
    /// shortage still splits, around a pending shell, as a new Tab does.
    pub(super) fn try_split_pane(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        axis: SplitAxis,
        background: bool,
    ) -> Result<PaneId, String> {
        let window = self
            .windows
            .iter()
            .position(|tab| tab.layout.contains_pane(pane))
            .ok_or_else(|| "The Pane no longer exists".to_string())?;
        let project = self.windows[window].project;
        let root = self
            .projects
            .iter()
            .find(|item| item.id == project)
            .map(|item| PathBuf::from(&item.root))
            .ok_or_else(|| "The Project no longer exists".to_string())?;
        let new_id = self.spawn_plain_shell(reg, project, &root)?;
        let dir = match axis {
            SplitAxis::LeftRight => SplitDir::Horizontal,
            SplitAxis::TopBottom => SplitDir::Vertical,
        };
        self.insert_split(reg, window, pane, new_id, dir, background);
        self.finish_targeted_creation(reg, background, window == self.active_window);
        Ok(new_id)
    }

    /// Background splits retain the selected Pane and existing zoom.
    pub(super) fn insert_split(
        &mut self,
        reg: &Registry,
        window: usize,
        anchor: PaneId,
        pane: PaneId,
        dir: SplitDir,
        background: bool,
    ) {
        self.windows[window].layout.split(anchor, dir, pane);
        if !background {
            self.last_active_pane = Some(self.windows[window].active);
            self.windows[window].active = pane;
            self.windows[window].zoomed = None;
            self.activate_window(reg, window);
        }
    }

    /// Hidden creation updates chrome only; visible layout changes resize once.
    pub(super) fn finish_targeted_creation(
        &mut self,
        reg: &Registry,
        background: bool,
        visible: bool,
    ) {
        if !background || visible {
            self.relayout();
            self.full_repaint_all(reg);
        } else {
            self.repaint_chrome_all(reg);
        }
        self.persist();
    }

    /// Targeted and interactive Tab closure use the same process teardown.
    pub(super) fn close_tab(&mut self, reg: &Registry, window: usize) {
        let panes = self.windows[window].layout.pane_ids();
        self.terminate_panes(&panes);
        for pane in panes {
            self.close_pane(reg, pane);
            if !self.running {
                return;
            }
        }
    }

    /// Destinations for the "Move to tab..." list of a Pane's context menu:
    /// every other Tab of the same Project, numbered as the Tab bar numbers
    /// them, and a fresh Tab when the Pane is not already alone in its own.
    /// Each Tab is pinned to its active Pane so the choice survives another
    /// Tab closing while the menu is open.
    pub(super) fn pane_move_destinations(&self, pane: PaneId) -> Vec<ContextItem> {
        let Some(source) = self
            .windows
            .iter()
            .position(|tab| tab.layout.contains_pane(pane))
        else {
            return Vec::new();
        };
        let project = self.windows[source].project;
        let mut items = Vec::new();
        for (ordinal, index) in self.project_window_indices(project).into_iter().enumerate() {
            if index == source {
                continue;
            }
            let label = match &self.windows[index].name {
                Some(name) => format!("Tab {}: {name}", ordinal + 1),
                None => format!("Tab {}", ordinal + 1),
            };
            items.push(
                ContextItem::dynamic(label, ContextAction::MoveToTab(index))
                    .anchored(self.windows[index].active),
            );
        }
        if self.windows[source].layout.pane_ids().len() > 1 {
            items.push(ContextItem::dynamic(
                "New tab".into(),
                ContextAction::MoveToNewTab,
            ));
        }
        items
    }

    /// The Tab a menu destination means now. `target` is the position the
    /// Tab had when the menu opened and `anchor` a Pane that lived in it; if
    /// another Tab closed in between, the position is stale and the anchor
    /// finds the Tab again. A destination whose anchor is gone resolves to
    /// nothing rather than to whichever Tab took its place.
    pub(super) fn resolve_move_target(
        &self,
        target: usize,
        anchor: Option<PaneId>,
    ) -> Option<usize> {
        let Some(anchor) = anchor else {
            return (target < self.windows.len()).then_some(target);
        };
        if self
            .windows
            .get(target)
            .is_some_and(|tab| tab.layout.contains_pane(anchor))
        {
            return Some(target);
        }
        self.windows
            .iter()
            .position(|tab| tab.layout.contains_pane(anchor))
    }

    /// Re-home `pane` beside the active Pane of Tab `target`, splitting along
    /// that Pane's longer side. A source Tab left empty closes, exactly as it
    /// would when its last Pane exits, but the Pane and its process live on.
    pub(super) fn move_pane_to_window(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        target: usize,
    ) -> bool {
        let Some(source) = self
            .windows
            .iter()
            .position(|tab| tab.layout.contains_pane(pane))
        else {
            return false;
        };
        if source == target
            || target >= self.windows.len()
            || self.windows[target].project != self.windows[source].project
        {
            return false;
        }
        let target = match self.detach_pane(source, pane) {
            Detached::TabKept => target,
            Detached::TabClosed if source < target => target - 1,
            Detached::TabClosed => target,
        };
        let (area, _) = self.chrome_area();
        let anchor = self.windows[target].active;
        let anchor_rect = self.windows[target]
            .layout
            .compute(area)
            .rect_of(anchor)
            .unwrap_or(area);
        // Prefer the split that leaves both Panes closest to square.
        let dir = if usize::from(anchor_rect.w) >= usize::from(anchor_rect.h) * 2 {
            SplitDir::Horizontal
        } else {
            SplitDir::Vertical
        };
        let tab = &mut self.windows[target];
        tab.layout.split(anchor, dir, pane);
        tab.zoomed = None;
        tab.active = pane;
        self.finish_pane_move(reg, target);
        true
    }

    /// Re-home `pane` as the only Pane of a new Tab right after its current
    /// one. A Pane already alone in its Tab has nothing to move.
    pub(super) fn move_pane_to_new_window(&mut self, reg: &Registry, pane: PaneId) -> bool {
        let Some(source) = self
            .windows
            .iter()
            .position(|tab| tab.layout.contains_pane(pane))
        else {
            return false;
        };
        if self.windows[source].layout.pane_ids().len() < 2 {
            return false;
        }
        let project = self.windows[source].project;
        // The Tab keeps at least one other Pane (checked above), so the source
        // survives. The detach must run in every build: a `debug_assert!`
        // around it once compiled the call away in release and left the Pane
        // owned by two Tabs.
        let detached = self.detach_pane(source, pane);
        debug_assert!(matches!(detached, Detached::TabKept));
        let target = source + 1;
        self.windows.insert(
            target,
            Win {
                stack_expanded: false,
                stack_parent: None,
                layout_scroll: 0,
                layout_mode: uniterm_core::layout::PaneLayout::default(),
                project,
                layout: LayoutNode::Leaf(pane),
                active: pane,
                zoomed: None,
                name: None,
            },
        );
        self.finish_pane_move(reg, target);
        true
    }

    fn detach_pane(&mut self, source: usize, pane: PaneId) -> Detached {
        // Moving the anchor can close its Tab. Even if the Pane later ends
        // up alone again, a pending menu must never follow it to a new Tab.
        self.invalidate_tab_menus(&[pane]);
        self.repair_stack_anchor(pane);
        match self.windows[source].layout.without(pane) {
            Some(layout) => {
                let tab = &mut self.windows[source];
                if tab.active == pane {
                    tab.active = layout.first_pane();
                }
                if tab.zoomed == Some(pane) {
                    tab.zoomed = None;
                }
                tab.layout = layout;
                Detached::TabKept
            }
            None => {
                self.windows.remove(source);
                if self.active_window > source {
                    self.active_window -= 1;
                } else if self.active_window == source {
                    self.active_window = source.min(self.windows.len().saturating_sub(1));
                }
                Detached::TabClosed
            }
        }
    }

    /// Every client must see the new Tab bar, the moved Pane, and no menu, so
    /// the move ends with a full repaint rather than relying on later damage.
    fn finish_pane_move(&mut self, reg: &Registry, target: usize) {
        // A control-API move can relocate the anchor of a currently open destination list.
        self.context_menu = None;
        self.last_active_pane = None;
        self.activate_window(reg, target);
        self.tab_scroll_follow_active = true;
        self.relayout();
        self.full_repaint_all(reg);
        self.persist();
    }

    pub(super) fn project_window_indices(&self, project: ProjectId) -> Vec<usize> {
        self.windows
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| (tab.project == project).then_some(index))
            .collect()
    }

    pub(super) fn activate_window(&mut self, reg: &Registry, index: usize) -> bool {
        if let Some(current) = self.windows.get(self.active_window) {
            if let Some(project) = self
                .projects
                .iter_mut()
                .find(|project| project.id == current.project)
            {
                project.active_pane = Some(current.active);
            }
        }
        let Some(tab) = self.windows.get(index) else {
            return false;
        };
        let project = tab.project;
        let project_changed = self.active_project != project;
        let changed = self.active_window != index || self.active_project != project;
        let root_changed = changed
            && (project_changed || self.stack_root(index) != self.stack_root(self.active_window));
        self.active_window = index;
        self.active_project = project;
        if root_changed {
            self.tab_scroll_follow_active = true;
            self.stack_scroll = 0;
        } else if changed {
            self.stack_scroll = self.stack_tab_layout(true).scroll;
        }
        if project_changed {
            self.tab_scroll = 0;
            self.project_scroll = self
                .projects
                .iter()
                .position(|item| item.id == project)
                .unwrap_or(0);
            // Every activation path (click, key binding, CLI, automation)
            // keeps the selected card visible in each attachment's own rail.
            self.follow_active_project_in_combined_rails();
        }
        if let Some(project) = self.projects.iter_mut().find(|item| item.id == project) {
            project.active_pane = Some(self.windows[index].active);
        }
        self.promote_window_now(reg, index);
        if project_changed && self.file_manager_visible() {
            let keep_focus = self.files.focused;
            self.sync_file_manager(keep_focus);
        }
        changed
    }

    /// Reorder the active Tab within its Project. The durable event is
    /// appended before the in-memory projection changes so a failed append
    /// never leaves an unrecorded ordering behind.
    pub(super) fn move_active_tab(&mut self, direction: TabMoveDirection) -> bool {
        self.move_tab(self.active_window, direction)
    }

    /// Reordering must keep the same selected Tab even when its neighbor moves.
    pub(super) fn move_tab(&mut self, window: usize, direction: TabMoveDirection) -> bool {
        let project = self.windows[window].project;
        let tabs = self.project_window_indices(project);
        if tabs.len() < 2 {
            return false;
        }
        let Some(from) = tabs.iter().position(|index| *index == window) else {
            return false;
        };
        let Some(to) = tab_move_target(tabs.len(), from, direction) else {
            return false;
        };
        self.move_tab_to(window, to)
    }

    /// Move a Tab to a Project-relative position, retaining every other Tab's
    /// order and the selected Pane. Mouse and directional controls share this path.
    pub(super) fn move_tab_to(&mut self, window: usize, to: usize) -> bool {
        let Some(tab) = self.windows.get(window) else {
            return false;
        };
        let project = tab.project;
        let tabs = self.project_window_indices(project);
        let Some(from) = tabs.iter().position(|index| *index == window) else {
            return false;
        };
        if from == to || to >= tabs.len() {
            return false;
        }
        self.append_event(crate::eventlog::LogEvent::TabMoved {
            project: project.0,
            from: from as u32,
            to: to as u32,
        });
        let steps: Vec<_> = if from < to {
            (from..to).map(|i| (i, i + 1)).collect()
        } else {
            (to..from).rev().map(|i| (i + 1, i)).collect()
        };
        self.attention_dirty |= !self.attention.tabs.is_empty();
        for (a, b) in steps {
            self.windows.swap(tabs[a], tabs[b]);
            if self.active_window == tabs[a] {
                self.active_window = tabs[b];
            } else if self.active_window == tabs[b] {
                self.active_window = tabs[a];
            }
        }
        if project == self.active_project {
            self.tab_scroll_follow_active = true;
        }
        // The event log records the move, but restore reads the snapshot, so
        // persist on every real move regardless of the caller (key binding,
        // CLI, automation).
        self.persist();
        true
    }

    pub(super) fn switch_project(&mut self, reg: &Registry, project: ProjectId) {
        if self.close_today() {
            self.full_repaint_all(reg);
        }
        if project == self.active_project {
            return;
        }
        let preferred = self
            .projects
            .iter()
            .find(|item| item.id == project)
            .and_then(|item| item.active_pane);
        let Some(index) = self
            .project_window_indices(project)
            .into_iter()
            .find(|index| {
                preferred.is_some_and(|pane| self.windows[*index].layout.contains_pane(pane))
            })
            .or_else(|| self.project_window_indices(project).into_iter().next())
        else {
            return;
        };
        self.append_event(crate::eventlog::LogEvent::ProjectSelected { project: project.0 });
        self.activate_window(reg, index);
        self.overview = None;
        self.relayout();
        self.full_repaint_all(reg);
        self.persist();
    }

    pub(super) fn start_project_clone(
        &mut self,
        reg: &Registry,
        token: Token,
        name: String,
        root: String,
        url: String,
    ) {
        let reason = if self.pending_project_clones.contains_key(&token) {
            Some("A clone is already running for this attachment")
        } else if name.trim().is_empty() || name.len() > 1024 || name.chars().any(char::is_control)
        {
            Some("Enter a Project name of 1 to 1024 bytes without control characters")
        } else if root.is_empty() || root.len() > 4096 || root.chars().any(char::is_control) {
            Some("Choose a destination folder of 1 to 4096 bytes without control characters")
        } else if let Err(error) = uniterm_proto::validate_clone_url(&url) {
            Some(error)
        } else if self.storage_error().is_some() {
            Some("Cannot create a Project while Workspace storage is unavailable")
        } else {
            None
        };
        if let Some(reason) = reason {
            self.reply_to_project_dialog(
                reg,
                token,
                ServerMessage::ProjectCloned {
                    error: Some(reason.into()),
                },
            );
            return;
        }
        self.pending_project_clones
            .insert(token, (self.active_project, name));
        self.agents
            .send(uniterm_proto::CoreToAgent::CloneRepository {
                request: token.0,
                root,
                url,
            });
    }

    pub(super) fn finish_project_clone(
        &mut self,
        reg: &Registry,
        token: Token,
        result: Result<String, String>,
    ) {
        let Some((origin, name)) = self.pending_project_clones.remove(&token) else {
            return;
        };
        let background = !self.clients.contains_key(&token) || self.active_project != origin;
        let result = result.and_then(|root| {
            if self.storage_error().is_some() {
                return Err(format!(
                    "Cloned to {root}. Open that folder after Workspace storage is available."
                ));
            }
            self.create_project_with_focus(reg, &name, &root, background)
                .map_err(|e| format!("Cloned to {root}, but the Project could not open: {e}"))
        });
        self.reply_to_project_dialog(
            reg,
            token,
            ServerMessage::ProjectCloned {
                error: result.err(),
            },
        );
    }

    pub(super) fn reply_to_project_dialog(
        &mut self,
        reg: &Registry,
        token: Token,
        receipt: ServerMessage,
    ) {
        if let Some(client) = self.clients.get_mut(&token) {
            client.queue(&encode_frame(&receipt));
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    pub(super) fn create_project(
        &mut self,
        reg: &Registry,
        name: &str,
        root: &str,
    ) -> Result<(), String> {
        self.create_project_with_focus(reg, name, root.trim(), false)
    }

    /// Background Project creation leaves the human's view and file manager intact.
    pub(super) fn create_project_with_focus(
        &mut self,
        reg: &Registry,
        name: &str,
        root: &str,
        background: bool,
    ) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || root.is_empty() {
            return Err("Project name and folder are required".into());
        }
        let root = if root == "~" {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| "The host has no HOME folder".to_string())?
        } else if let Some(rest) = root.strip_prefix("~/") {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| "The host has no HOME folder".to_string())?
                .join(rest)
        } else {
            PathBuf::from(root)
        };
        let stored_root = root.to_string_lossy().into_owned();
        let id = ProjectId(self.next_project_id);
        let pane = self
            .spawn_pane_at(reg, &[], Some(&root))
            .map_err(|error| format!("Could not open {}: {error}", root.display()))?;
        self.next_project_id += 1;
        self.append_event(crate::eventlog::LogEvent::ProjectCreated {
            project: id.0,
            name: name.to_string(),
            root: stored_root.clone(),
        });
        self.projects.push(Project {
            id,
            name: name.to_string(),
            root: stored_root,
            active_pane: Some(pane),
            metadata: HashMap::new(),
        });
        self.windows.push(Win {
            stack_expanded: false,
            stack_parent: None,
            layout_scroll: 0,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            project: id,
            layout: LayoutNode::Leaf(pane),
            active: pane,
            zoomed: None,
            name: None,
        });
        if background {
            self.repaint_chrome_all(reg);
        } else {
            self.activate_window(reg, self.windows.len() - 1);
            self.relayout();
            self.full_repaint_all(reg);
        }
        self.notify_inbox_rail(reg);
        self.persist();
        Ok(())
    }

    /// Apply a hierarchy-only Desktop import. All PTYs are staged before the
    /// Project and Tab projection changes, so a spawn failure leaves the
    /// existing Workspace untouched.
    pub(super) fn import_workspace(
        &mut self,
        reg: &Registry,
        workspace: &uniterm_proto::ImportedWorkspace,
        mode: uniterm_proto::WorkspaceImportMode,
    ) -> Result<(u32, u32, u32), String> {
        const MAX_PROJECTS: usize = 256;
        const MAX_TABS_PER_PROJECT: usize = 256;
        if workspace.projects.is_empty() {
            return Err("the imported Workspace has no usable Projects".into());
        }
        if workspace.projects.len() > MAX_PROJECTS {
            return Err(format!(
                "the imported Workspace exceeds {MAX_PROJECTS} Projects"
            ));
        }
        for project in &workspace.projects {
            if project.name.trim().is_empty() || project.name.len() > 256 {
                return Err("an imported Project has an invalid name".into());
            }
            if project.root.len() > 4096 || !Path::new(&project.root).is_dir() {
                return Err(format!("Project path is unavailable: {}", project.root));
            }
            if project.tabs.is_empty() || project.tabs.len() > MAX_TABS_PER_PROJECT {
                return Err(format!(
                    "Project '{}' has an invalid Tab count",
                    project.name
                ));
            }
            if project
                .tabs
                .iter()
                .filter_map(|tab| tab.name.as_ref())
                .any(|name| name.len() > 256)
            {
                return Err(format!(
                    "Project '{}' has an invalid Tab name",
                    project.name
                ));
            }
        }
        match mode {
            uniterm_proto::WorkspaceImportMode::Fresh => {
                self.import_fresh_workspace(reg, workspace)
            }
            uniterm_proto::WorkspaceImportMode::Merge => {
                self.merge_imported_workspace(reg, workspace)
            }
        }
    }

    pub(super) fn import_fresh_workspace(
        &mut self,
        reg: &Registry,
        workspace: &uniterm_proto::ImportedWorkspace,
    ) -> Result<(u32, u32, u32), String> {
        if self.projects.len() != 1 || self.windows.len() != 1 || self.panes.len() != 1 {
            return Err("fresh import requires a newly-created Workspace".into());
        }
        let first = &workspace.projects[0];
        if self.projects[0].root != first.root {
            return Err("fresh Workspace was not started at the first Project path".into());
        }

        let mut staged = Vec::new();
        for (project_index, project) in workspace.projects.iter().enumerate() {
            let first_tab = usize::from(project_index == 0);
            for tab_index in first_tab..project.tabs.len() {
                match self.spawn_pane_at(reg, &[], Some(Path::new(&project.root))) {
                    Ok(pane) => staged.push((project_index, tab_index, pane)),
                    Err(error) => {
                        let panes: Vec<_> = staged.iter().map(|(_, _, pane)| *pane).collect();
                        self.discard_staged_panes(reg, &panes);
                        return Err(format!(
                            "could not create a Tab for '{}': {error}",
                            project.name
                        ));
                    }
                }
            }
        }

        self.append_event(crate::eventlog::LogEvent::ProjectRenamed {
            project: 1,
            name: first.name.clone(),
        });
        self.append_event(crate::eventlog::LogEvent::ProjectMetadataSet {
            project: 1,
            key: "desktop.source_id".into(),
            value: first.source_id.clone(),
        });
        self.projects[0].name = first.name.clone();
        self.projects[0]
            .metadata
            .insert("desktop.source_id".into(), first.source_id.clone());
        self.windows[0].name = first.tabs[0].name.clone();
        if let Some(name) = &self.windows[0].name {
            self.append_event(crate::eventlog::LogEvent::WindowRenamed {
                window: 0,
                name: name.clone(),
            });
        }

        let mut project_ids = vec![ProjectId(1)];
        for project in workspace.projects.iter().skip(1) {
            let id = ProjectId(self.next_project_id);
            self.next_project_id += 1;
            self.append_event(crate::eventlog::LogEvent::ProjectCreated {
                project: id.0,
                name: project.name.clone(),
                root: project.root.clone(),
            });
            self.append_event(crate::eventlog::LogEvent::ProjectMetadataSet {
                project: id.0,
                key: "desktop.source_id".into(),
                value: project.source_id.clone(),
            });
            self.projects.push(Project {
                id,
                name: project.name.clone(),
                root: project.root.clone(),
                active_pane: None,
                metadata: HashMap::from([("desktop.source_id".into(), project.source_id.clone())]),
            });
            project_ids.push(id);
        }

        for (project_index, tab_index, pane) in staged {
            let project = project_ids[project_index];
            let name = workspace.projects[project_index].tabs[tab_index]
                .name
                .clone();
            let window = self.windows.len() as u64;
            self.append_event(crate::eventlog::LogEvent::WindowNew);
            if let Some(name) = &name {
                self.append_event(crate::eventlog::LogEvent::WindowRenamed {
                    window,
                    name: name.clone(),
                });
            }
            self.windows.push(Win {
                stack_expanded: false,
                stack_parent: None,
                layout_scroll: 0,
                layout_mode: uniterm_core::layout::PaneLayout::default(),
                project,
                layout: LayoutNode::Leaf(pane),
                active: pane,
                zoomed: None,
                name,
            });
            if let Some(project) = self.projects.iter_mut().find(|item| item.id == project) {
                project.active_pane.get_or_insert(pane);
            }
        }
        self.active_window = 0;
        self.active_project = ProjectId(1);
        self.projects[0].active_pane = Some(self.windows[0].active);
        self.files
            .reset(ProjectId(1), first.root.clone(), self.files.focused);
        self.relayout();
        self.full_repaint_all(reg);
        self.persist();
        self.notify_inbox_rail(reg);
        Ok((
            workspace.projects.len() as u32,
            workspace
                .projects
                .iter()
                .map(|project| project.tabs.len() as u32)
                .sum(),
            0,
        ))
    }

    pub(super) fn merge_imported_workspace(
        &mut self,
        reg: &Registry,
        workspace: &uniterm_proto::ImportedWorkspace,
    ) -> Result<(u32, u32, u32), String> {
        struct PendingTab {
            source_project: usize,
            project: Option<ProjectId>,
            tab: usize,
            pane: PaneId,
        }

        let mut staged: Vec<PendingTab> = Vec::new();
        let mut merged = 0u32;
        for (source_project, project) in workspace.projects.iter().enumerate() {
            let existing = self
                .projects
                .iter()
                .find(|item| item.root == project.root)
                .map(|item| item.id);
            let have = existing.map_or(0, |id| self.project_window_indices(id).len());
            if existing.is_some() {
                merged += 1;
            }
            for tab in have..project.tabs.len() {
                match self.spawn_pane_at(reg, &[], Some(Path::new(&project.root))) {
                    Ok(pane) => staged.push(PendingTab {
                        source_project,
                        project: existing,
                        tab,
                        pane,
                    }),
                    Err(error) => {
                        let panes: Vec<_> = staged.iter().map(|pending| pending.pane).collect();
                        self.discard_staged_panes(reg, &panes);
                        return Err(format!(
                            "could not create a Tab for '{}': {error}",
                            project.name
                        ));
                    }
                }
            }
        }

        let mut added_projects = 0u32;
        let mut added_tabs = 0u32;
        for source_project in 0..workspace.projects.len() {
            let source = &workspace.projects[source_project];
            let existing = self
                .projects
                .iter()
                .find(|item| item.root == source.root)
                .map(|item| item.id);
            let project = if let Some(project) = existing {
                project
            } else {
                let id = ProjectId(self.next_project_id);
                self.next_project_id += 1;
                self.append_event(crate::eventlog::LogEvent::ProjectCreated {
                    project: id.0,
                    name: source.name.clone(),
                    root: source.root.clone(),
                });
                self.append_event(crate::eventlog::LogEvent::ProjectMetadataSet {
                    project: id.0,
                    key: "desktop.source_id".into(),
                    value: source.source_id.clone(),
                });
                self.projects.push(Project {
                    id,
                    name: source.name.clone(),
                    root: source.root.clone(),
                    active_pane: None,
                    metadata: HashMap::from([(
                        "desktop.source_id".into(),
                        source.source_id.clone(),
                    )]),
                });
                added_projects += 1;
                id
            };
            for pending in staged
                .iter_mut()
                .filter(|pending| pending.source_project == source_project)
            {
                pending.project = Some(project);
            }
        }

        for pending in staged {
            let project = pending.project.expect("import Project was assigned");
            let name = workspace.projects[pending.source_project].tabs[pending.tab]
                .name
                .clone();
            let window = self.windows.len() as u64;
            self.append_event(crate::eventlog::LogEvent::WindowNew);
            if let Some(name) = &name {
                self.append_event(crate::eventlog::LogEvent::WindowRenamed {
                    window,
                    name: name.clone(),
                });
            }
            self.windows.push(Win {
                stack_expanded: false,
                stack_parent: None,
                layout_scroll: 0,
                layout_mode: uniterm_core::layout::PaneLayout::default(),
                project,
                layout: LayoutNode::Leaf(pending.pane),
                active: pending.pane,
                zoomed: None,
                name,
            });
            if let Some(project) = self.projects.iter_mut().find(|item| item.id == project) {
                project.active_pane.get_or_insert(pending.pane);
            }
            added_tabs += 1;
        }
        if added_projects > 0 || added_tabs > 0 {
            self.relayout();
            self.full_repaint_all(reg);
            self.persist();
        }
        if added_projects > 0 {
            self.notify_inbox_rail(reg);
        }
        Ok((added_projects, added_tabs, merged))
    }

    pub(super) fn discard_staged_panes(&mut self, reg: &Registry, panes: &[PaneId]) {
        self.terminate_panes(panes);
        for pane in panes {
            if let Some(staged) = self.panes.remove(pane) {
                let _ = reg.deregister(&mut SourceFd(&staged.pty.raw_fd()));
                self.pane_tokens.remove(&staged.token);
                self.retire_pty(reg, staged.pty);
                self.append_event(crate::eventlog::LogEvent::PaneClosed { pane: pane.0 });
            }
        }
    }

    pub(super) fn rename_project(&mut self, reg: &Registry, project: ProjectId, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let Some(index) = self.projects.iter().position(|item| item.id == project) else {
            return;
        };
        if self.projects[index].name == name {
            return;
        }
        self.append_event(crate::eventlog::LogEvent::ProjectRenamed {
            project: project.0,
            name: name.to_string(),
        });
        self.projects[index].name = name.to_string();
        self.notify_inbox_rail(reg);
        self.full_repaint_all(reg);
        self.persist();
    }

    pub(super) fn move_project(
        &mut self,
        reg: &Registry,
        project: ProjectId,
        direction: uniterm_proto::ProjectMoveDirection,
    ) {
        let Some(from) = self.projects.iter().position(|item| item.id == project) else {
            return;
        };
        let to = match direction {
            uniterm_proto::ProjectMoveDirection::Up => from.checked_sub(1),
            uniterm_proto::ProjectMoveDirection::Down => {
                (from + 1 < self.projects.len()).then_some(from + 1)
            }
            uniterm_proto::ProjectMoveDirection::Top => (from > 0).then_some(0),
            uniterm_proto::ProjectMoveDirection::Bottom => {
                (from + 1 < self.projects.len()).then_some(self.projects.len() - 1)
            }
        };
        let Some(to) = to else {
            return;
        };
        let mut order: Vec<u64> = self.projects.iter().map(|item| item.id.0).collect();
        let moved = order.remove(from);
        order.insert(to, moved);
        self.append_event(crate::eventlog::LogEvent::ProjectReordered { projects: order });
        let moved = self.projects.remove(from);
        self.projects.insert(to, moved);
        self.notify_inbox_rail(reg);
        self.full_repaint_all(reg);
        self.persist();
    }

    /// New readers update the rail independently of their current page or conversation.
    fn notify_inbox_rail(&mut self, reg: &Registry) {
        let readers: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| c.inbox_reader && !c.direct_only)
            .map(|(token, c)| (*token, c.inbox_request))
            .collect();
        for (token, request) in readers {
            let marker = uniterm_proto::INBOX_LIVE_REQUEST;
            self.send_inbox_projects(
                reg,
                token,
                if request & marker == 0 {
                    request
                } else {
                    marker
                },
            );
        }
    }

    /// Every structural deletion retires the Project from open Inbox readers immediately.
    pub(super) fn erase_project_record(&mut self, reg: &Registry, project: ProjectId) {
        self.append_event(crate::eventlog::LogEvent::ProjectRemoved { project: project.0 });
        self.projects.retain(|item| item.id != project);
        let frame = encode_frame(&ServerMessage::InboxProjectRemoved { project });
        for (token, client) in &mut self.clients {
            if client.inbox_reader && !client.direct_only {
                if client
                    .inbox_page
                    .as_ref()
                    .is_some_and(|page| page.project == project)
                {
                    client.inbox_page = None;
                }
                client.queue(&frame);
                client.flush();
                let _ = set_interest(reg, client, *token);
            }
        }
    }

    pub(super) fn remove_project(&mut self, reg: &Registry, project: ProjectId) {
        if self.projects.len() <= 1 || !self.projects.iter().any(|item| item.id == project) {
            return;
        }
        let panes: Vec<PaneId> = self
            .windows
            .iter()
            .filter(|tab| tab.project == project)
            .flat_map(|tab| tab.layout.pane_ids())
            .collect();
        self.erase_project_record(reg, project);
        self.sync_artifact_watches();
        if self.active_project == project {
            let replacement = self.projects[0].id;
            if let Some(index) = self.project_window_indices(replacement).into_iter().next() {
                self.activate_window(reg, index);
            }
        }
        self.terminate_panes(&panes);
        for pane in panes {
            self.close_pane(reg, pane);
            if !self.running {
                return;
            }
        }
        self.persist();
    }

    pub(super) fn workspace_snapshot(&self) -> Vec<uniterm_proto::ProjectInfo> {
        self.projects
            .iter()
            .map(|project| {
                let tabs: Vec<&Win> = self
                    .windows
                    .iter()
                    .filter(|tab| tab.project == project.id)
                    .collect();
                let panes = tabs.iter().map(|tab| tab.layout.pane_count() as u32).sum();
                let attention = tabs
                    .iter()
                    .map(|tab| self.tab_attention(&tab.layout).waiting)
                    .sum();
                uniterm_proto::ProjectInfo {
                    id: project.id,
                    name: project.name.clone(),
                    root: project.root.clone(),
                    tabs: tabs.len() as u32,
                    panes,
                    active: project.id == self.active_project,
                    attention,
                    worktree: Self::worktree_registration(project),
                }
            })
            .collect()
    }

    pub(super) fn reply_workspace(&mut self, reg: &Registry, token: Token) {
        let msg = ServerMessage::Workspace {
            name: self.name.clone(),
            active_project: self.active_project,
            projects: self.workspace_snapshot(),
        };
        if let Some(client) = self.clients.get_mut(&token) {
            client.queue(&encode_frame(&msg));
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    /// Actual Workspace Project names for the New Task selector.
    pub(super) fn project_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.projects.iter().map(|p| p.name.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    pub(super) fn project_root_for_pane(&self, pane: PaneId) -> Option<String> {
        let project = self
            .windows
            .iter()
            .find(|window| window.layout.contains_pane(pane))?
            .project;
        self.projects
            .iter()
            .find(|item| item.id == project)
            .map(|item| item.root.clone())
    }
}

/// Remove volatile Pane identities from a live layout before it enters the
/// lightweight Workspace catalog. Ratios are quantized far more finely than
/// the interactive five-percent resize step.
pub(super) fn workspace_layout_definition(
    layout: &LayoutNode,
) -> uniterm_proto::WorkspaceLayoutDefinition {
    match layout {
        LayoutNode::Leaf(_) => uniterm_proto::WorkspaceLayoutDefinition::Pane,
        LayoutNode::Split {
            dir,
            ratio,
            first,
            second,
        } => {
            let ratio = if ratio.is_finite() {
                ratio.clamp(0.0001, 0.9999)
            } else {
                0.5
            };
            uniterm_proto::WorkspaceLayoutDefinition::Split {
                dir: *dir,
                first_ratio: (ratio * 10_000.0).round() as u16,
                first: Box::new(workspace_layout_definition(first)),
                second: Box::new(workspace_layout_definition(second)),
            }
        }
    }
}

/// Assign fresh Pane identities to an anonymous catalog layout.
pub(super) fn workspace_layout_with_panes(
    definition: &uniterm_proto::WorkspaceLayoutDefinition,
    panes: &mut impl Iterator<Item = PaneId>,
) -> Option<LayoutNode> {
    match definition {
        uniterm_proto::WorkspaceLayoutDefinition::Pane => Some(LayoutNode::Leaf(panes.next()?)),
        uniterm_proto::WorkspaceLayoutDefinition::Split {
            dir,
            first_ratio,
            first,
            second,
        } => Some(LayoutNode::Split {
            dir: *dir,
            ratio: (f32::from(*first_ratio) / 10_000.0).clamp(0.0001, 0.9999),
            first: Box::new(workspace_layout_with_panes(first, panes)?),
            second: Box::new(workspace_layout_with_panes(second, panes)?),
        }),
    }
}

pub(super) fn tab_move_target(
    count: usize,
    current: usize,
    direction: TabMoveDirection,
) -> Option<usize> {
    if count < 2 || current >= count {
        return None;
    }
    Some(match direction {
        TabMoveDirection::Previous => (current + count - 1) % count,
        TabMoveDirection::Next => (current + 1) % count,
    })
}

impl Server {
    /// One semantic layout change for menus, CLI, and automation.
    pub(super) fn set_pane_layout(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        mode: uniterm_core::layout::PaneLayout,
    ) -> bool {
        let Some(window) = self
            .windows
            .iter()
            .position(|w| w.layout.contains_pane(pane))
        else {
            return false;
        };
        if self.windows[window].layout_mode == mode {
            return true;
        }
        self.append_event(crate::eventlog::LogEvent::TabConfigured {
            pane,
            layout_mode: mode,
            stack_expanded: self.windows[window].stack_expanded,
            stack_parent: self.windows[window].stack_parent,
        });
        self.windows[window].layout_mode = mode;
        self.windows[window].layout_scroll = 0;
        self.divider_drag = None;
        self.persist();
        if window == self.active_window {
            self.relayout();
            self.full_repaint_all(reg);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::reaper::common;
    use super::*;

    fn project_fixture(event_writes_enabled: bool) -> (Server, Poll) {
        common::isolate_state();
        let name = common::unique_workspace_name();
        let dir = common::socket_root().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        Server::bind_internal(
            &dir.join(format!("{name}.sock")),
            "/bin/sh",
            &[],
            120,
            24,
            event_writes_enabled,
        )
        .unwrap()
    }

    #[test]
    fn a_pending_clone_blocks_handoff_and_cannot_register_after_storage_fails() {
        let (mut server, poll) = project_fixture(true);
        let token = Token(991);
        let focus = server.active_project;
        let count = server.projects.len();
        server
            .pending_project_clones
            .insert(token, (focus, "checkout".into()));
        let refused = super::super::handoff::WorkspaceModel::capture(&server)
            .err()
            .unwrap();
        assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
        assert!(
            refused.to_string().contains("repository clone"),
            "{refused}"
        );
        server.durability_error = Some("write failed".into());
        server.finish_project_clone(poll.registry(), token, Ok("/".into()));
        assert_eq!(server.projects.len(), count);
        assert_eq!(server.active_project, focus);
        assert!(server.pending_project_clones.is_empty());
    }

    #[test]
    fn a_move_destination_follows_its_tab_when_another_closes_under_the_menu() {
        let (mut server, poll) = project_fixture(false);
        let reg = poll.registry();
        server.handle_command(reg, Command::NewWindow);
        server.handle_command(reg, Command::NewWindow);
        assert_eq!(server.windows.len(), 3);
        let first = server.windows[0].active;
        let second = server.windows[1].active;
        let pane = server.windows[2].active;

        // The menu opened on Tab 3's only Pane lists the other two Tabs,
        // each pinned to a Pane living in it, and no fresh Tab.
        let rect = server.current_layout.rect_of(pane).unwrap();
        server.on_mouse(
            reg,
            Token(999),
            rect.x + 2,
            rect.y + 2,
            MouseKind::RightClick,
        );
        let menu = server.context_menu.clone().unwrap();
        assert_eq!(
            server
                .pane_move_destinations(pane)
                .iter()
                .map(|item| (item.label.to_string(), item.action, item.anchor))
                .collect::<Vec<_>>(),
            [
                (
                    "Tab 1".to_string(),
                    ContextAction::MoveToTab(0),
                    Some(first)
                ),
                (
                    "Tab 2".to_string(),
                    ContextAction::MoveToTab(1),
                    Some(second)
                ),
            ]
        );
        assert_eq!(menu.anchor_for(ContextAction::MoveToTab(1)), Some(second));

        // Tab 1 closes while the menu is open: every later position shifts.
        server.close_tab(reg, 0);
        assert_eq!(server.windows.len(), 2);
        assert_eq!(server.resolve_move_target(0, Some(first)), None);
        assert_eq!(server.resolve_move_target(1, Some(second)), Some(0));
        assert_eq!(server.resolve_move_target(1, None), Some(1));
        assert_eq!(server.resolve_move_target(2, None), None);

        // Choosing the closed Tab moves nothing, although its old position
        // now names a live Tab.
        server.run_context_action(reg, Token(999), menu.clone(), ContextAction::MoveToTab(0));
        assert_eq!(server.windows.len(), 2);
        assert!(server.windows[1].layout.contains_pane(pane));
        // Choosing Tab 2 still reaches Tab 2, now at the first position.
        server.run_context_action(reg, Token(999), menu, ContextAction::MoveToTab(1));
        assert_eq!(server.windows.len(), 1);
        assert!(server.windows[0].layout.contains_pane(pane));
        assert!(server.windows[0].layout.contains_pane(second));
    }

    #[test]
    fn move_menu_over_chrome_owns_the_gesture_and_survives_a_destination_pane_exit() {
        let (mut server, poll) = project_fixture(false);
        let reg = poll.registry();
        let _peer = std::os::unix::net::UnixStream::connect(&server.sock_path).unwrap();
        server.on_accept(reg);
        let client = Token(server.next_token - 1);
        server.handle_msg(
            reg,
            client,
            ClientMessage::Attach {
                term: "xterm".into(),
                cols: 120,
                rows: 24,
            },
            &mut false,
        );
        server.config.sidebar = false;
        server.config.file_sidebar = true;
        server.config.file_sidebar_width = 36;
        server.observatory_tab = ObservatoryTab::Overwatch;
        let survivor = server.windows[0].active;
        server.handle_command(reg, Command::Split(SplitAxis::LeftRight));
        let exiting = server.windows[0].active;
        server.handle_command(reg, Command::NewWindow);
        let source = server.windows[1].active;
        server.on_mouse(reg, client, 66, 6, MouseKind::RightClick);
        server.handle_context_input(reg, client, b"jjjjjjl");
        let sub = server
            .context_menu
            .as_ref()
            .unwrap()
            .submenu_rect(120, 24)
            .unwrap();
        let (x, y) = (sub.x + 2, sub.y + 3);
        assert!(server.right_panel_layout(2).content.contains(x - 1, y - 1));
        server.close_pane(reg, exiting);
        assert_eq!(
            server
                .context_menu
                .as_ref()
                .unwrap()
                .anchor_for(ContextAction::MoveToTab(0)),
            Some(survivor)
        );
        server.on_mouse(reg, client, x, y, MouseKind::Click);
        assert!(server.context_menu.is_none());
        assert_eq!(server.windows.len(), 1);
        assert!(server.windows[0].layout.contains_pane(source));
        assert!(!server.overwatch_focused);

        // A gesture that started on the menu cannot release over a replacement
        // menu's first action. A subsequent release-only click still works.
        server.open_context_menu(reg, 20, 4);
        server.on_mouse(reg, client, 22, 6, MouseKind::Release);
        assert!(server.context_menu.is_some());
        assert_eq!(server.windows[0].layout.pane_count(), 2);
        server.on_mouse(reg, client, 22, 6, MouseKind::Release);
        assert_eq!(server.windows[0].layout.pane_count(), 3);
        assert!(server.context_menu.is_none());

        // An outside click on another surface dismisses without focusing it.
        server.open_context_menu(reg, 20, 4);
        server.on_mouse(reg, client, x, y, MouseKind::Click);
        assert!(server.context_menu.is_none());
        assert!(!server.overwatch_focused);
        server.on_mouse(reg, client, x, y, MouseKind::Release);
        assert!(!server.clients[&client].context_mouse_pressed);

        // On a short terminal the menu's lower scroll border overlaps the
        // status bar. Its click must scroll the menu exactly once.
        server.config.status_position = StatusPosition::Bottom;
        server.handle_msg(
            reg,
            client,
            ClientMessage::Resize { cols: 120, rows: 8 },
            &mut false,
        );
        server.open_context_menu(reg, 20, 3);
        let menu = server.context_menu.as_ref().unwrap();
        let box_rect = menu.rect(120, 8);
        let cell = (box_rect.x + 1, box_rect.y + 1);
        assert_eq!(
            menu.action_at(120, 8, cell.0, cell.1),
            Some(ContextAction::SplitRight)
        );
        assert_eq!(Some(box_rect.bottom() - 1), server.chrome_area().1);
        for event in [MouseKind::Click, MouseKind::Release] {
            server.on_mouse(reg, client, box_rect.right() - 1, box_rect.bottom(), event);
        }
        assert_eq!(
            server
                .context_menu
                .as_ref()
                .unwrap()
                .action_at(120, 8, cell.0, cell.1),
            Some(ContextAction::SplitDown)
        );
    }

    #[test]
    fn tab_move_target_is_a_no_op_for_one_tab_and_wraps() {
        assert_eq!(tab_move_target(1, 0, TabMoveDirection::Next), None);
        assert_eq!(tab_move_target(3, 0, TabMoveDirection::Previous), Some(2));
        assert_eq!(tab_move_target(3, 2, TabMoveDirection::Next), Some(0));
    }

    #[test]
    fn workspace_layout_round_trip_replaces_only_pane_identities() {
        let layout = LayoutNode::Split {
            dir: SplitDir::Horizontal,
            ratio: 0.55,
            first: Box::new(LayoutNode::Leaf(PaneId(1))),
            second: Box::new(LayoutNode::Split {
                dir: SplitDir::Vertical,
                ratio: 0.35,
                first: Box::new(LayoutNode::Leaf(PaneId(2))),
                second: Box::new(LayoutNode::Leaf(PaneId(3))),
            }),
        };
        let definition = workspace_layout_definition(&layout);
        assert_eq!(definition.pane_count(), Some(3));

        let mut panes = [PaneId(10), PaneId(11), PaneId(12)].into_iter();
        let restored = workspace_layout_with_panes(&definition, &mut panes).unwrap();
        assert_eq!(panes.next(), None);
        let geometry = restored.compute(Rect::new(0, 0, 101, 101));
        assert_eq!(geometry.rect_of(PaneId(10)).unwrap().w, 55);
        assert_eq!(geometry.rect_of(PaneId(11)).unwrap().h, 35);
        assert_eq!(geometry.rect_of(PaneId(12)).unwrap().h, 65);
        assert!(!restored.contains_pane(PaneId(1)));
    }
}
