//! The opt-in combined Projects rail, seen from the attach client.
//!
//! One terminal visits several hosts in a session: its local Workspace and the
//! saved Servers it connects to or explicitly refreshes. This module keeps the
//! last Project list each of them reported, projects the ones that are not on
//! screen into the attached server's rail, and resolves a click on one of them
//! back to a host switch plus an exact Project focus.
//!
//! Nothing here runs on a timer or opens a connection of its own. A snapshot
//! changes only when a server answers a request the user's action caused, and
//! the rail is resent only when its projection actually differs.
//! See `docs/32-saved-servers.md`.

use uniterm_core::machine::MachineProfile;
use uniterm_core::ProjectId;
use uniterm_proto::{
    encode_frame, ClientMessage, CombinedProjectEntry, CombinedProjectSource, CombinedProjectsView,
    CombinedServerBadge, ProjectInfo,
};

/// The attached server accepts at most this many external cards. The client
/// stops one short so the final card can say how many were left out.
const MAX_EXTERNAL: usize = 512;
/// Projects remembered per host, so a hostile catalog cannot grow the session.
const MAX_HOST_PROJECTS: usize = 512;
/// Remote Workspaces remembered in one session. The oldest snapshot is
/// forgotten first; refreshing or reconnecting to its Server restores it.
const MAX_HOSTS: usize = 64;
/// Cards retained across every remote host, so many large hosts stay bounded.
const MAX_RETAINED: usize = 4096;
/// Display cells are bounded again by the server; this bounds the frame.
const MAX_TEXT: usize = 160;
/// A root is compared for identity, never drawn whole; longer ones are not kept.
const MAX_ROOT: usize = 4096;

/// Which machine this attachment is talking to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    Local,
    /// `profile` is absent for a direct `ut remote` connection.
    Remote {
        profile: Option<u64>,
        target: String,
    },
}

impl Origin {
    pub(crate) fn of(options: &crate::AttachOptions) -> Self {
        if options.remote {
            Self::Remote {
                profile: options.remote_profile,
                target: options.remote_target.clone().unwrap_or_default(),
            }
        } else {
            Self::Local
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Card {
    id: ProjectId,
    name: String,
    root: String,
    detail: String,
    attention: u32,
}

/// The retained cards of one host plus how many Projects it really reported,
/// so a truncated list can still say what it left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Cards {
    kept: Vec<Card>,
    reported: usize,
}

#[derive(Debug)]
struct LocalHost {
    workspace: String,
    cards: Cards,
}

#[derive(Debug)]
struct RemoteHost {
    profile: u64,
    /// The SSH target the list was read from. A profile later pointed at
    /// another machine must never inherit these Projects.
    target: String,
    workspace: String,
    cards: Cards,
}

/// The Project a click asked for, checked again once its host answers.
#[derive(Debug)]
struct Pending {
    source: CombinedProjectSource,
    project: ProjectId,
    name: String,
    root: String,
}

/// One other-host Project as a keyboard-reachable entry in Quick actions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub(crate) source: CombinedProjectSource,
    pub(crate) project: ProjectId,
    pub(crate) name: String,
    pub(crate) host: String,
    pub(crate) detail: String,
}

/// What a click on an external card resolves to.
#[derive(Debug)]
pub(crate) enum Choice {
    Local,
    Machine(MachineProfile),
}

/// What an authoritative Workspace reply means for a pending focus.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    None,
    Focus(ProjectId),
    Stale(String),
}

/// One explicit discovery reply: each Workspace with its optional Project list.
pub struct Discovery {
    pub(crate) profile: MachineProfile,
    pub(crate) workspaces: Vec<(uniterm_proto::WorkspaceInfo, Option<Vec<ProjectInfo>>)>,
}

/// Session-scoped host snapshots, owned by the terminal across every switch.
#[derive(Debug, Default)]
pub struct Registry {
    seeded: bool,
    enabled: bool,
    local: Option<LocalHost>,
    // Least recently reported first, which is also the eviction order.
    remotes: Vec<RemoteHost>,
    pending: Option<Pending>,
    // Advances only when the aggregate a rail is projected from changes.
    revision: u64,
}

/// Per-connection state: what this server supports and what it was last sent.
#[derive(Debug, Default)]
pub(crate) struct Link {
    /// The server advertised the rail in its settings snapshot.
    pub(crate) supported: bool,
    /// The Workspace name from the server's own projection.
    pub(crate) host: Option<String>,
    requested: bool,
    sent: Option<CombinedProjectsView>,
    // The registry revision and local facts the last projection was built from.
    revision: u64,
    stale: bool,
    // When this terminal last forwarded a real click to the server.
    click: Option<std::time::Instant>,
}

/// A select request older than this after the click that could have caused it
/// is not that click's answer.
const CLICK_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

fn text(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{7f}')
        .take(MAX_TEXT)
        .collect()
}

fn cards(projects: &[ProjectInfo], home: Option<&str>) -> Cards {
    let kept = projects
        .iter()
        .filter(|project| project.id.0 != 0 && project.root.len() <= MAX_ROOT)
        .take(MAX_HOST_PROJECTS)
        .map(|project| {
            let detail = match &project.worktree {
                Some(worktree) => text(&worktree.branch),
                None => match home.and_then(|home| project.root.strip_prefix(home)) {
                    Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                        text(&format!("~{rest}"))
                    }
                    _ => text(&project.root),
                },
            };
            Card {
                id: project.id,
                name: text(&project.name),
                root: project.root.clone(),
                detail,
                attention: project.attention,
            }
        })
        .collect();
    Cards {
        kept,
        reported: projects.len(),
    }
}

fn local_badge() -> CombinedServerBadge {
    CombinedServerBadge {
        label: "Local".into(),
        icon: None,
        color: None,
        local: true,
    }
}

fn remote_badge(profile: &MachineProfile, workspace: &str) -> CombinedServerBadge {
    let label = if workspace == profile.workspace {
        text(&profile.label)
    } else {
        text(&format!("{}/{workspace}", profile.label))
    };
    CombinedServerBadge {
        label,
        // Uncustomized Servers get a stable icon and color from their identity,
        // so two legacy profiles never share one badge.
        icon: Some(profile.display_icon().to_owned()),
        color: Some(profile.display_color().to_owned()),
        local: false,
    }
}

impl Registry {
    /// Start from this machine's saved preference. Later the local server's
    /// own snapshot is authoritative, and the value survives every SSH switch.
    pub(crate) fn seed(&mut self, enabled: bool) {
        if !self.seeded {
            self.seeded = true;
            self.enabled = enabled;
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// A failed or cancelled switch must not focus a Project somewhere else.
    pub(crate) fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// Record the settings snapshot of the server on screen.
    ///
    /// An unchanged snapshot changes nothing here, so the frequent Settings
    /// replies of an open dialog never cause another projection. The server
    /// carries an attachment's rail across its own live upgrade.
    pub(crate) fn settings(&mut self, link: &mut Link, origin: &Origin, advertised: Option<bool>) {
        if link.supported != advertised.is_some() {
            link.supported = advertised.is_some();
            link.stale = true;
        }
        if let (Origin::Local, Some(enabled)) = (origin, advertised) {
            if self.enabled != enabled {
                self.enabled = enabled;
                self.revision += 1;
                if !enabled {
                    // The server cleared this attachment's rail itself.
                    link.sent = None;
                }
            }
        }
    }

    /// Whether anything a rail is built from changed since `link` last synced.
    /// Two integer comparisons: safe to ask on every wakeup.
    pub(crate) fn needs_sync(&self, link: &Link) -> bool {
        link.supported && (link.stale || link.revision != self.revision)
    }

    /// Remember the attached host's authoritative Project list.
    pub(crate) fn store(&mut self, origin: &Origin, workspace: &str, projects: &[ProjectInfo]) {
        match origin {
            Origin::Local => {
                let home = std::env::var("HOME").ok();
                let cards = cards(projects, home.as_deref().filter(|home| home.len() > 1));
                if self
                    .local
                    .as_ref()
                    .is_some_and(|local| local.workspace == workspace && local.cards == cards)
                {
                    return;
                }
                self.revision += 1;
                self.local = Some(LocalHost {
                    workspace: workspace.to_owned(),
                    cards,
                });
            }
            Origin::Remote {
                profile: Some(profile),
                target,
            } => self.put_remote(*profile, target, workspace, cards(projects, None)),
            Origin::Remote { profile: None, .. } => {}
        }
    }

    fn retain_remotes(&mut self, keep: impl FnMut(&RemoteHost) -> bool) {
        let before = self.remotes.len();
        self.remotes.retain(keep);
        if self.remotes.len() != before {
            self.revision += 1;
        }
    }

    fn put_remote(&mut self, profile: u64, target: &str, workspace: &str, cards: Cards) {
        // A retargeted profile describes another machine: forget what the
        // previous one reported under the same identity.
        self.retain_remotes(|host| host.profile != profile || host.target == target);
        if let Some(index) = self
            .remotes
            .iter()
            .position(|host| host.profile == profile && host.workspace == workspace)
        {
            if self.remotes[index].cards == cards {
                return;
            }
            self.remotes.remove(index);
        }
        self.revision += 1;
        self.remotes.push(RemoteHost {
            profile,
            target: target.to_owned(),
            workspace: workspace.to_owned(),
            cards,
        });
        // Bound the whole session, not only each host. The snapshot just
        // reported is the newest and is always kept.
        let mut retained: usize = self.remotes.iter().map(|host| host.cards.kept.len()).sum();
        while self.remotes.len() > 1 && (self.remotes.len() > MAX_HOSTS || retained > MAX_RETAINED)
        {
            retained -= self.remotes.remove(0).cards.kept.len();
        }
    }

    /// The attached Workspace was renamed; its snapshot follows the new name.
    pub(crate) fn renamed(&mut self, origin: &Origin, old: Option<&str>, new: &str) {
        match origin {
            Origin::Local => {
                if let Some(local) = &mut self.local {
                    if local.workspace != new {
                        local.workspace = new.to_owned();
                        self.revision += 1;
                    }
                }
            }
            Origin::Remote {
                profile: Some(profile),
                ..
            } => {
                if old == Some(new) {
                    return;
                }
                let profile = *profile;
                self.retain_remotes(|host| host.profile != profile || host.workspace != new);
                if let Some(host) = self
                    .remotes
                    .iter_mut()
                    .find(|host| host.profile == profile && Some(host.workspace.as_str()) == old)
                {
                    host.workspace = new.to_owned();
                    self.revision += 1;
                }
            }
            Origin::Remote { profile: None, .. } => {}
        }
    }

    /// Fold one explicit discovery into the session. A Workspace the host no
    /// longer runs disappears; one whose peer sent no list keeps what an
    /// earlier connection saw, because a legacy peer's silence is not "empty".
    pub(crate) fn discovered(&mut self, discovery: Discovery) {
        let Discovery {
            profile,
            workspaces,
        } = discovery;
        self.retain_remotes(|host| {
            host.profile != profile.id
                || (host.target == profile.target
                    && workspaces
                        .iter()
                        .any(|(info, _)| info.name == host.workspace && info.running))
        });
        for (info, list) in workspaces {
            if let (true, Some(list)) = (info.running, list) {
                self.put_remote(profile.id, &profile.target, &info.name, cards(&list, None));
            }
        }
    }

    /// Check an authoritative Workspace reply against the Project a click chose.
    ///
    /// A Workspace removed and recreated reuses Project ids, so the id alone is
    /// never trusted: the name and root the user saw must still belong to it.
    pub(crate) fn arrive(
        &mut self,
        origin: &Origin,
        workspace: &str,
        active: ProjectId,
        projects: &[ProjectInfo],
    ) -> Arrival {
        self.store(origin, workspace, projects);
        let Some(pending) = self.pending.take() else {
            return Arrival::None;
        };
        let here = match (&pending.source, origin) {
            (CombinedProjectSource::Local, Origin::Local) => self
                .local
                .as_ref()
                .is_some_and(|local| local.workspace == workspace),
            (
                CombinedProjectSource::Remote {
                    profile_id,
                    workspace: wanted,
                },
                Origin::Remote {
                    profile: Some(profile),
                    ..
                },
            ) => profile_id == profile && wanted == workspace,
            _ => false,
        };
        if !here {
            return Arrival::Stale(format!(
                "Project '{}' was not opened: this is a different Workspace than the one it was listed on",
                pending.name
            ));
        }
        let found = projects.iter().any(|project| {
            project.id == pending.project
                && text(&project.name) == pending.name
                && project.root == pending.root
        });
        if !found {
            return Arrival::Stale(format!(
                "Project '{}' changed on this host since it was listed; the list is refreshed, select it again",
                pending.name
            ));
        }
        if active == pending.project {
            Arrival::None
        } else {
            Arrival::Focus(pending.project)
        }
    }

    /// Whether a select request from the attached server is this terminal's own
    /// click on a card it is currently showing. A server is another machine:
    /// without this, one host could make the client open an SSH connection to
    /// a different saved Server at a moment of its choosing. Checked before the
    /// catalog is read, and it consumes the click either way.
    pub(crate) fn solicited(
        &self,
        link: &mut Link,
        source: &CombinedProjectSource,
        project: ProjectId,
        now: std::time::Instant,
    ) -> bool {
        let clicked = link
            .click
            .take()
            .is_some_and(|at| now.saturating_duration_since(at) <= CLICK_WINDOW);
        clicked
            && self.enabled
            && link.supported
            && link.sent.as_ref().is_some_and(|view| {
                view.before
                    .iter()
                    .chain(&view.after)
                    .any(|entry| entry.source == *source && entry.project == project)
            })
    }

    /// The other hosts' Projects for Quick actions: exactly the rail's cards,
    /// read from the session cache. It opens no connection and asks no server,
    /// and it is empty while the setting is off or the host is not yet known.
    pub(crate) fn offers(
        &self,
        link: &Link,
        origin: &Origin,
        profiles: &[MachineProfile],
    ) -> Vec<Offer> {
        let Some(view) = self.current_view(link, origin, profiles) else {
            return Vec::new();
        };
        view.before
            .into_iter()
            .chain(view.after)
            .map(|entry| Offer {
                source: entry.source,
                project: entry.project,
                name: entry.name,
                host: entry.badge.label,
                detail: entry.detail,
            })
            .collect()
    }

    fn current_view(
        &self,
        link: &Link,
        origin: &Origin,
        profiles: &[MachineProfile],
    ) -> Option<CombinedProjectsView> {
        if !self.enabled {
            return None;
        }
        self.view(origin, link.host.as_deref()?, profiles)
    }

    /// Resolve a Quick actions entry the user chose with the keyboard or the
    /// pointer. The keypress is local, so no server takes part; the entry must
    /// still be one the session offers now, with the setting on and the saved
    /// catalog as it is at this moment, before the same checks as a card click.
    pub(crate) fn choose(
        &mut self,
        link: &Link,
        origin: &Origin,
        source: CombinedProjectSource,
        project: ProjectId,
        profiles: &[MachineProfile],
    ) -> Result<Choice, String> {
        if !self.enabled {
            return Err("Combined projects is off; that Project is on another host".into());
        }
        let offered = self
            .current_view(link, origin, profiles)
            .is_some_and(|view| {
                view.before
                    .iter()
                    .chain(&view.after)
                    .any(|entry| entry.source == source && entry.project == project)
            });
        if !offered {
            return Err(
                "That Project is no longer listed; refresh its Server and select it again".into(),
            );
        }
        self.select(origin, source, project, profiles)
    }

    /// Resolve a solicited click the server reported on one external card.
    pub(crate) fn select(
        &mut self,
        origin: &Origin,
        source: CombinedProjectSource,
        project: ProjectId,
        profiles: &[MachineProfile],
    ) -> Result<Choice, String> {
        const GONE: &str =
            "That Project is no longer listed; refresh its Server and select it again";
        let (card, choice) = match &source {
            CombinedProjectSource::Local => {
                if *origin == Origin::Local {
                    return Err(GONE.into());
                }
                let card = self
                    .local
                    .as_ref()
                    .and_then(|local| local.cards.kept.iter().find(|card| card.id == project))
                    .ok_or(GONE)?;
                (card.clone(), Choice::Local)
            }
            CombinedProjectSource::Remote {
                profile_id,
                workspace,
            } => {
                let Some(profile) = profiles.iter().find(|profile| profile.id == *profile_id)
                else {
                    let id = *profile_id;
                    self.retain_remotes(|host| host.profile != id);
                    return Err("That Server was removed; its Projects are no longer listed".into());
                };
                if !profile.enabled {
                    return Err(format!("Server '{}' is disabled", profile.label));
                }
                let host = self
                    .remotes
                    .iter()
                    .find(|host| host.profile == *profile_id && &host.workspace == workspace)
                    .ok_or(GONE)?;
                if host.target != profile.target {
                    let id = *profile_id;
                    self.retain_remotes(|host| host.profile != id);
                    return Err(format!(
                        "Server '{}' now points at another host; refresh it before selecting a Project",
                        profile.label
                    ));
                }
                let card = host
                    .cards
                    .kept
                    .iter()
                    .find(|card| card.id == project)
                    .ok_or(GONE)?
                    .clone();
                let mut profile = profile.clone();
                profile.workspace.clone_from(workspace);
                (card, Choice::Machine(profile))
            }
        };
        self.pending = Some(Pending {
            source,
            project,
            name: card.name,
            root: card.root,
        });
        Ok(choice)
    }

    /// Project every host that is not on screen around the attached one.
    /// Local servers already know the preference. Remote servers need the
    /// projection even with no external cards to hide the machine selector.
    fn view(
        &self,
        origin: &Origin,
        workspace: &str,
        profiles: &[MachineProfile],
    ) -> Option<CombinedProjectsView> {
        let mut before = Vec::new();
        let mut after = Vec::new();
        let mut current = None;
        let mut total = 0usize;
        let mut kept = 0usize;
        let mut push = |entries: &mut Vec<CombinedProjectEntry>,
                        source: &CombinedProjectSource,
                        badge: &CombinedServerBadge,
                        cards: &Cards| {
            // Count what the host reported, not what this session retained.
            total += cards.reported;
            for card in &cards.kept {
                if kept + 1 < MAX_EXTERNAL {
                    kept += 1;
                    entries.push(CombinedProjectEntry {
                        source: source.clone(),
                        project: card.id,
                        name: card.name.clone(),
                        detail: card.detail.clone(),
                        attention: card.attention,
                        badge: badge.clone(),
                    });
                }
            }
        };
        match origin {
            Origin::Local => current = Some(local_badge()),
            Origin::Remote { .. } => {
                if let Some(local) = &self.local {
                    push(
                        &mut before,
                        &CombinedProjectSource::Local,
                        &local_badge(),
                        &local.cards,
                    );
                }
            }
        }
        for profile in profiles.iter().filter(|profile| profile.enabled) {
            let mut hosts: Vec<&RemoteHost> = self
                .remotes
                .iter()
                .filter(|host| host.profile == profile.id && host.target == profile.target)
                .collect();
            hosts.sort_by(|a, b| {
                (a.workspace != profile.workspace, &a.workspace)
                    .cmp(&(b.workspace != profile.workspace, &b.workspace))
            });
            let attached = matches!(
                origin,
                Origin::Remote { profile: Some(id), target } if *id == profile.id && *target == profile.target
            );
            // The attached Workspace takes its place even before its own
            // snapshot exists, so the order stays stable across switches.
            if attached && !hosts.iter().any(|host| host.workspace == workspace) {
                current = Some(remote_badge(profile, workspace));
            }
            for host in hosts {
                let badge = remote_badge(profile, &host.workspace);
                if attached && host.workspace == workspace {
                    current = Some(badge);
                    continue;
                }
                let source = CombinedProjectSource::Remote {
                    profile_id: profile.id,
                    workspace: host.workspace.clone(),
                };
                let side = if current.is_some() {
                    &mut after
                } else {
                    &mut before
                };
                push(side, &source, &badge, &host.cards);
            }
        }
        if before.is_empty() && after.is_empty() && matches!(origin, Origin::Local) {
            return None;
        }
        // The server keeps 512 external cards and a host is remembered up to
        // 512 Projects. Past either bound, name the remainder on the final card
        // so an incomplete rail never looks complete.
        let shown = before.len() + after.len();
        if total > shown {
            let last = if after.is_empty() {
                before.last_mut()
            } else {
                after.last_mut()
            };
            if let Some(entry) = last {
                entry.detail = format!("+{} more not shown", total - shown);
            }
        }
        let current = current.unwrap_or_else(|| match origin {
            Origin::Remote { target, .. } => CombinedServerBadge {
                label: text(target),
                icon: None,
                color: None,
                local: false,
            },
            Origin::Local => local_badge(),
        });
        Some(CombinedProjectsView {
            current,
            before,
            after,
        })
    }

    /// Bring the attached server's rail in line with the session, sending only
    /// a projection that differs from the last one it accepted.
    pub(crate) fn sync(
        &self,
        link: &mut Link,
        origin: &Origin,
        profiles: &[MachineProfile],
        out: &mut Vec<u8>,
    ) {
        if !link.supported {
            return;
        }
        link.stale = false;
        link.revision = self.revision;
        let want = if self.enabled {
            let Some(host) = link.host.as_deref() else {
                if !link.requested {
                    link.requested = true;
                    out.extend(encode_frame(&ClientMessage::WorkspaceState));
                }
                return;
            };
            self.view(origin, host, profiles)
        } else {
            None
        };
        if want != link.sent {
            out.extend(encode_frame(&ClientMessage::CombinedProjects(want.clone())));
            link.sent = want;
        }
    }
}

impl Link {
    /// The attach handshake already asked for the Workspace projection.
    pub(crate) fn requested(&mut self) {
        self.requested = true;
    }

    /// The server named its Workspace; the rail is ordered around it.
    pub(crate) fn host(&mut self, name: &str) {
        if self.host.as_deref() != Some(name) {
            self.host = Some(name.to_owned());
            self.stale = true;
        }
    }

    /// The user pressed a button that this terminal forwarded to the server.
    pub(crate) fn clicked(&mut self, now: std::time::Instant) {
        self.click = Some(now);
    }

    /// Saved Servers changed on this machine, which the registry cannot see.
    pub(crate) fn touch(&mut self) {
        self.stale = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: u64, name: &str, root: &str) -> ProjectInfo {
        ProjectInfo {
            id: ProjectId(id),
            name: name.into(),
            root: root.into(),
            tabs: 1,
            panes: 1,
            active: id == 1,
            attention: 0,
            worktree: None,
        }
    }

    fn profile(id: u64, label: &str, target: &str) -> MachineProfile {
        MachineProfile {
            id,
            label: label.into(),
            target: target.into(),
            workspace: "default".into(),
            enabled: true,
            icon: None,
            color: None,
        }
    }

    fn remote(id: u64, target: &str) -> Origin {
        Origin::Remote {
            profile: Some(id),
            target: target.into(),
        }
    }

    fn session() -> (Registry, Vec<MachineProfile>) {
        let mut registry = Registry::default();
        registry.seed(true);
        let profiles = vec![profile(1, "Build", "build"), profile(2, "GPU", "gpu")];
        registry.store(&Origin::Local, "main", &[info(1, "app", "/src/app")]);
        registry.store(
            &remote(1, "build"),
            "default",
            &[
                info(1, "kernel", "/srv/kernel"),
                info(2, "docs", "/srv/docs"),
            ],
        );
        registry.store(
            &remote(2, "gpu"),
            "default",
            &[info(1, "train", "/data/train")],
        );
        (registry, profiles)
    }

    #[test]
    fn hosts_sharing_project_ids_stay_distinct_and_ordered_around_the_attached_one() {
        let (registry, profiles) = session();
        let local = registry.view(&Origin::Local, "main", &profiles).unwrap();
        assert!(local.before.is_empty());
        assert_eq!(local.current, local_badge());
        let cards: Vec<_> = local
            .after
            .iter()
            .map(|entry| {
                (
                    entry.badge.label.as_str(),
                    entry.project.0,
                    entry.name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            cards,
            [
                ("Build", 1, "kernel"),
                ("Build", 2, "docs"),
                ("GPU", 1, "train")
            ]
        );
        // Two uncustomized Servers are still told apart by icon and color.
        assert_ne!(local.after[0].badge.icon, local.after[2].badge.icon);
        assert_ne!(local.after[0].badge.color, local.after[2].badge.color);

        let build = registry
            .view(&remote(1, "build"), "default", &profiles)
            .unwrap();
        assert_eq!(build.current.label, "Build");
        assert_eq!(build.before.len(), 1);
        assert_eq!(build.before[0].source, CombinedProjectSource::Local);
        assert_eq!(build.before[0].project, ProjectId(1));
        assert_eq!(build.after.len(), 1);
        assert_eq!(build.after[0].name, "train");
    }

    #[test]
    fn a_click_is_verified_against_the_destination_before_any_focus() {
        let (mut registry, profiles) = session();
        let source = CombinedProjectSource::Remote {
            profile_id: 1,
            workspace: "default".into(),
        };
        let choice = registry
            .select(&Origin::Local, source.clone(), ProjectId(2), &profiles)
            .unwrap();
        assert!(matches!(choice, Choice::Machine(p) if p.id == 1 && p.workspace == "default"));
        let fresh = [
            info(1, "kernel", "/srv/kernel"),
            info(2, "docs", "/srv/docs"),
        ];
        assert_eq!(
            registry.arrive(&remote(1, "build"), "default", ProjectId(1), &fresh),
            Arrival::Focus(ProjectId(2))
        );
        assert!(!registry.has_pending());

        // The Workspace was recreated and id 2 now names another Project.
        registry
            .select(&Origin::Local, source.clone(), ProjectId(2), &profiles)
            .unwrap();
        let recreated = [
            info(1, "kernel", "/srv/kernel"),
            info(2, "billing", "/srv/billing"),
        ];
        assert!(matches!(
            registry.arrive(&remote(1, "build"), "default", ProjectId(1), &recreated),
            Arrival::Stale(_)
        ));
        // The refreshed list replaced the stale card.
        assert!(registry
            .select(&Origin::Local, source.clone(), ProjectId(2), &profiles)
            .is_ok());
        registry.clear_pending();

        // Arriving anywhere else never focuses a Project with the same id.
        registry
            .select(&Origin::Local, source, ProjectId(1), &profiles)
            .unwrap();
        assert!(matches!(
            registry.arrive(
                &remote(2, "gpu"),
                "default",
                ProjectId(2),
                &[info(1, "train", "/data/train")]
            ),
            Arrival::Stale(_)
        ));
    }

    #[test]
    fn remote_to_local_selection_targets_the_origin_workspace() {
        let (mut registry, profiles) = session();
        let origin = remote(2, "gpu");
        assert!(matches!(
            registry.select(
                &origin,
                CombinedProjectSource::Local,
                ProjectId(1),
                &profiles
            ),
            Ok(Choice::Local)
        ));
        assert_eq!(
            registry.arrive(
                &Origin::Local,
                "main",
                ProjectId(1),
                &[info(1, "app", "/src/app")]
            ),
            Arrival::None
        );
        // A local selection is meaningless while Local is already on screen.
        assert!(registry
            .select(
                &Origin::Local,
                CombinedProjectSource::Local,
                ProjectId(1),
                &profiles
            )
            .is_err());
    }

    #[test]
    fn removed_disabled_and_retargeted_servers_are_refused_and_leave_the_rail() {
        let (mut registry, mut profiles) = session();
        let build = CombinedProjectSource::Remote {
            profile_id: 1,
            workspace: "default".into(),
        };
        profiles[0].enabled = false;
        assert!(registry
            .select(&Origin::Local, build.clone(), ProjectId(1), &profiles)
            .is_err());
        let view = registry.view(&Origin::Local, "main", &profiles).unwrap();
        assert!(view.after.iter().all(|entry| entry.badge.label == "GPU"));

        profiles[0].enabled = true;
        profiles[0].target = "other".into();
        assert!(registry
            .view(&Origin::Local, "main", &profiles)
            .unwrap()
            .after
            .iter()
            .all(|entry| entry.badge.label == "GPU"));
        assert!(registry
            .select(&Origin::Local, build.clone(), ProjectId(1), &profiles)
            .is_err());
        assert!(!registry.has_pending());

        profiles.remove(1);
        let gpu = CombinedProjectSource::Remote {
            profile_id: 2,
            workspace: "default".into(),
        };
        assert!(registry
            .select(&Origin::Local, gpu, ProjectId(1), &profiles)
            .is_err());
        assert!(registry.view(&Origin::Local, "main", &profiles).is_none());
    }

    #[test]
    fn discovery_adds_listed_workspaces_and_keeps_a_legacy_peers_snapshot() {
        let (mut registry, profiles) = session();
        let workspace = |name: &str, running| uniterm_proto::WorkspaceInfo {
            name: name.into(),
            projects: 1,
            windows: 1,
            panes: 1,
            running,
        };
        // A legacy peer reports no project_list: the connection snapshot stays.
        registry.discovered(Discovery {
            profile: profiles[0].clone(),
            workspaces: vec![(workspace("default", true), None)],
        });
        assert_eq!(
            registry
                .view(&Origin::Local, "main", &profiles)
                .unwrap()
                .after
                .len(),
            3
        );

        registry.discovered(Discovery {
            profile: profiles[0].clone(),
            workspaces: vec![
                (
                    workspace("default", true),
                    Some(vec![info(1, "kernel", "/srv/kernel")]),
                ),
                (
                    workspace("agents", true),
                    Some(vec![info(1, "fleet", "/srv/fleet")]),
                ),
                (
                    workspace("old", false),
                    Some(vec![info(1, "gone", "/srv/gone")]),
                ),
            ],
        });
        let view = registry.view(&Origin::Local, "main", &profiles).unwrap();
        let labels: Vec<_> = view
            .after
            .iter()
            .map(|entry| (entry.badge.label.as_str(), entry.name.as_str()))
            .collect();
        assert_eq!(
            labels,
            [
                ("Build", "kernel"),
                ("Build/agents", "fleet"),
                ("GPU", "train")
            ]
        );

        // A Workspace the host stopped running leaves the rail.
        registry.discovered(Discovery {
            profile: profiles[0].clone(),
            workspaces: vec![(workspace("default", false), None)],
        });
        let view = registry.view(&Origin::Local, "main", &profiles).unwrap();
        assert!(view.after.iter().all(|entry| entry.badge.label == "GPU"));
    }

    #[test]
    fn sync_waits_for_support_sends_only_changes_and_clears_when_disabled() {
        let (mut registry, profiles) = session();
        let mut link = Link::default();
        let mut out = Vec::new();
        // A legacy server never receives the message it cannot decode.
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);
        assert!(out.is_empty());

        registry.settings(&mut link, &Origin::Local, Some(true));
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);
        assert_eq!(out, encode_frame(&ClientMessage::WorkspaceState));
        out.clear();
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);
        assert!(out.is_empty(), "one projection request per connection");

        link.host("main");
        assert!(registry.needs_sync(&link));
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);
        assert!(!out.is_empty());
        out.clear();
        assert!(
            !registry.needs_sync(&link),
            "nothing changed since the rail was sent"
        );

        // Identical Settings and Workspace replies are not aggregate changes.
        registry.settings(&mut link, &Origin::Local, Some(true));
        registry.arrive(
            &Origin::Local,
            "main",
            ProjectId(1),
            &[info(1, "app", "/src/app")],
        );
        link.host("main");
        assert!(!registry.needs_sync(&link));
        // A saved Server edit is, but an equal projection still sends nothing.
        link.touch();
        assert!(registry.needs_sync(&link));
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);
        assert!(out.is_empty(), "an unchanged rail sends nothing");
        // A real change on another host produces exactly one new rail.
        registry.store(
            &remote(2, "gpu"),
            "default",
            &[info(1, "infer", "/data/infer")],
        );
        assert!(registry.needs_sync(&link));
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);
        assert!(!out.is_empty());
        out.clear();

        // A remote server's setting never changes this machine's preference.
        let mut far = Link::default();
        registry.settings(&mut far, &remote(1, "build"), Some(false));
        assert!(registry.enabled());

        registry.settings(&mut link, &Origin::Local, Some(false));
        assert!(registry.needs_sync(&link));
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);
        assert!(out.is_empty(), "the server already cleared a disabled rail");
        assert!(!registry.enabled());
    }

    #[test]
    fn an_oversized_session_names_what_the_rail_left_out() {
        let mut registry = Registry::default();
        registry.seed(true);
        let profiles: Vec<_> = (1..=3)
            .map(|id| profile(id, &format!("S{id}"), &format!("h{id}")))
            .collect();
        let many: Vec<_> = (1..=300).map(|id| info(id, "p", "/p")).collect();
        for profile in &profiles {
            registry.store(&remote(profile.id, &profile.target), "default", &many);
        }
        let view = registry.view(&Origin::Local, "main", &profiles).unwrap();
        assert_eq!(view.after.len(), MAX_EXTERNAL - 1);
        assert_eq!(view.after.last().unwrap().detail, "+389 more not shown");

        // One host beyond the per-host bound still reports its true count.
        let mut registry = Registry::default();
        registry.seed(true);
        let huge: Vec<_> = (1..=700).map(|id| info(id, "p", "/p")).collect();
        registry.store(&remote(1, "h1"), "default", &huge);
        let view = registry.view(&Origin::Local, "main", &profiles).unwrap();
        assert_eq!(view.after.len(), MAX_EXTERNAL - 1);
        assert_eq!(view.after.last().unwrap().detail, "+189 more not shown");
    }

    #[test]
    fn a_select_must_answer_a_recent_click_on_a_card_this_connection_shows() {
        let (mut registry, profiles) = session();
        let build = CombinedProjectSource::Remote {
            profile_id: 1,
            workspace: "default".into(),
        };
        let now = std::time::Instant::now();
        let mut link = Link::default();
        let mut out = Vec::new();
        registry.settings(&mut link, &Origin::Local, Some(true));
        link.host("main");

        // Nothing was offered yet: a click cannot name a card.
        link.clicked(now);
        assert!(!registry.solicited(&mut link, &build, ProjectId(1), now));
        registry.sync(&mut link, &Origin::Local, &profiles, &mut out);

        // An unsolicited frame, with no click behind it, is ignored.
        assert!(!registry.solicited(&mut link, &build, ProjectId(1), now));
        // So is one that arrives long after the click, and a click is spent once.
        link.clicked(now);
        assert!(!registry.solicited(&mut link, &build, ProjectId(1), now + CLICK_WINDOW * 2));
        link.clicked(now);
        assert!(registry.solicited(&mut link, &build, ProjectId(1), now));
        assert!(!registry.solicited(&mut link, &build, ProjectId(1), now));
        // A cached host or Project that this rail does not show is refused.
        link.clicked(now);
        assert!(!registry.solicited(&mut link, &build, ProjectId(9), now));
        link.clicked(now);
        let hidden = CombinedProjectSource::Remote {
            profile_id: 1,
            workspace: "agents".into(),
        };
        assert!(!registry.solicited(&mut link, &hidden, ProjectId(1), now));
        link.clicked(now);
        assert!(!registry.solicited(&mut link, &CombinedProjectSource::Local, ProjectId(1), now));

        // After opting out, a late reply to an earlier click goes nowhere.
        registry.settings(&mut link, &Origin::Local, Some(false));
        link.clicked(now);
        assert!(!registry.solicited(&mut link, &build, ProjectId(1), now));
        assert!(!registry.has_pending());
    }

    #[test]
    fn quick_actions_offer_each_hosts_project_and_choose_validates_locally() {
        let (mut registry, mut profiles) = session();
        // Both remote hosts and Local own a Project called "docs" with id 2.
        registry.store(
            &Origin::Local,
            "main",
            &[info(1, "app", "/src/app"), info(2, "docs", "/src/docs")],
        );
        registry.store(
            &remote(2, "gpu"),
            "default",
            &[
                info(1, "train", "/data/train"),
                info(2, "docs", "/data/docs"),
            ],
        );
        let mut link = Link::default();
        // Before the server names its Workspace there is nothing to offer.
        assert!(registry.offers(&link, &Origin::Local, &profiles).is_empty());
        link.host("main");
        let offers = registry.offers(&link, &Origin::Local, &profiles);
        let docs: Vec<_> = offers
            .iter()
            .filter(|offer| offer.name == "docs")
            .map(|offer| (offer.host.as_str(), offer.project.0, offer.detail.as_str()))
            .collect();
        assert_eq!(docs, [("Build", 2, "/srv/docs"), ("GPU", 2, "/data/docs")]);
        // The attached host's own Projects stay ordinary entries.
        assert!(offers
            .iter()
            .all(|offer| offer.source != CombinedProjectSource::Local));

        // Same name and id, different hosts: the choice keeps its own host.
        let gpu = offers
            .iter()
            .find(|o| o.host == "GPU" && o.name == "docs")
            .unwrap();
        let choice = registry
            .choose(
                &link,
                &Origin::Local,
                gpu.source.clone(),
                gpu.project,
                &profiles,
            )
            .unwrap();
        assert!(matches!(choice, Choice::Machine(profile) if profile.id == 2));
        // Arriving on the other host that also has docs/2 focuses nothing.
        assert!(matches!(
            registry.arrive(
                &remote(1, "build"),
                "default",
                ProjectId(1),
                &[
                    info(1, "kernel", "/srv/kernel"),
                    info(2, "docs", "/srv/docs")
                ],
            ),
            Arrival::Stale(_)
        ));

        // An entry that left the offer since the palette opened is refused.
        profiles[1].enabled = false;
        assert!(registry
            .choose(
                &link,
                &Origin::Local,
                gpu.source.clone(),
                gpu.project,
                &profiles
            )
            .is_err());
        assert!(!registry.has_pending());
        profiles[1].enabled = true;

        // With the setting off there are no entries and a held one is refused.
        registry.settings(&mut link, &Origin::Local, Some(false));
        assert!(registry.offers(&link, &Origin::Local, &profiles).is_empty());
        assert!(registry
            .choose(
                &link,
                &Origin::Local,
                gpu.source.clone(),
                gpu.project,
                &profiles
            )
            .is_err());
        assert!(!registry.has_pending());
    }

    #[test]
    fn remembered_hosts_and_total_cards_are_bounded_oldest_first() {
        let mut registry = Registry::default();
        registry.seed(true);
        for id in 1..=(MAX_HOSTS as u64 + 5) {
            registry.store(&remote(id, "h"), "default", &[info(1, "p", "/p")]);
        }
        assert_eq!(registry.remotes.len(), MAX_HOSTS);
        assert_eq!(
            registry.remotes[0].profile, 6,
            "the oldest snapshots go first"
        );

        let mut registry = Registry::default();
        let many: Vec<_> = (1..=500).map(|id| info(id, "p", "/p")).collect();
        for id in 1..=10 {
            registry.store(&remote(id, "h"), "default", &many);
        }
        let retained: usize = registry.remotes.iter().map(|h| h.cards.kept.len()).sum();
        assert!(retained <= MAX_RETAINED);
        assert_eq!(registry.remotes.last().unwrap().profile, 10);

        // An over-long root is never kept, yet still counts as reported.
        let mut long = info(2, "long", "/x");
        long.root = "x".repeat(MAX_ROOT + 1);
        registry.store(&Origin::Local, "main", &[info(1, "app", "/src/app"), long]);
        let local = registry.local.as_ref().unwrap();
        assert_eq!((local.cards.kept.len(), local.cards.reported), (1, 2));
    }
}
