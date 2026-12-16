# Saved SSH Servers

The left sidebar has Local and Servers tabs at its bottom.
They share the Observatory tab strip, including theme colors, centered labels, truncation and hit rectangles.
Local is highlighted for a local attachment, and Servers is highlighted while viewing an SSH Workspace.
The Project hierarchy above the controls belongs to the Workspace on screen.
Selecting Servers replaces the Project cards with saved profiles in the same sidebar.
Use the arrows or wheel to choose a profile and Enter to connect, or click an enabled card directly.
Clicking a disabled card opens its management dialog.
With the picker open, click **Local** to return to the local Workspace or press Escape to show the current host's Projects.
**Add** (`a`) opens the profile form and **Manage** (`m`) opens the full Servers dialog.
Servers stays selected behind the editor, the manager and any connection error.
Canceling Add or closing the manager returns to the picker.
Saving a profile opens the manager with that profile selected.
The action buttons sit above the selector and share the Observatory's styling.
**Connect** appears when the sidebar has room and becomes available for an enabled profile.
The Workspace menu and `ut servers` open the full dialog directly.
Resizing the terminal while picking a Server opens the full dialog so stale sidebar positions cannot select a host.
Older clients and servers also use the dialog.
Its header identifies the connected host and Workspace while the selection moves through saved profiles.
Opening Servers on a saved connection selects that profile when its identity can be resolved.

## Saved profiles and discovery

A saved Server contains a stable numeric identity, an editable label, an SSH target, a default remote Workspace, and an enabled flag.
Authentication, keys, ports, jump hosts, and host trust remain OpenSSH responsibilities.
No credentials are stored in Uniterm's catalog.

Press `a` to add a Server, `n` to edit its details, `e` to toggle its enabled state, or `d` and then `y` to forget its profile.
In the profile form, click a field or use Tab and Shift-Tab to move between the label, SSH target, Workspace, icon and color.
A single displayable symbol or emoji identifies the Server alongside its label.
Color accepts blue, green, amber, red, purple, cyan, pink, orange, or an RGB hex value.
An empty icon or color selects the automatic badge.
Enter saves the form and Esc discards the draft.
An invalid save focuses the field that needs attention and preserves the other entries.
Removing or disabling a profile does not stop remote Workspaces or agents.
Arrow keys select a profile.
Press `r` to query its remote Workspaces, including running/stopped state and Project, Tab, and Pane counts.
The result is labelled a snapshot, because it is an observation from that explicit query rather than an ongoing online guarantee.
`Tab` selects a discovered Workspace and `Enter` connects; without discovery, Enter connects to the saved default Workspace.

Discovery runs outside the server core loop, wakes the client on completion, and has a 20-second deadline and a 1 MiB reply limit.
It uses noninteractive SSH and strict host-key verification.
Discovery and connection resolve Uniterm on the same remote search path, including directories added by interactive shell initialization.
Closing the dialog, selecting another Server, or returning Local cancels its discovery child.
Authentication failures and protocol incompatibilities appear as Attention messages.
During a switch, OpenSSH handles authentication and host verification through a private terminal.
Uniterm shows its prompts inside the current Workspace and discards unrelated keystrokes while the connection is pending.

## Switching and recovery

Selecting a Server connects through the existing SSH stdio bridge.
The remote server continues to own its terminals, agents, persistence, and Workspace state.
Remote IDs never become local IDs, and a command issued from a Pane retains that Pane's original Workspace scope.
The Servers dialog always reads the client machine's saved catalog, including while viewing a remote Workspace.

Click the highlighted Servers tab to reopen the navigator without disconnecting.
Select Local in the sidebar or press `l` in Servers to return to the original local Workspace.
A failed or cancelled connection keeps the current Workspace attached and displays the reason in Servers.
An interrupted active SSH connection returns a client that started locally to its original local Workspace and reopens Servers with the error.
Enter reconnects explicitly; no failed mutation or agent prompt is automatically repeated.
Remote sessions remain running when the client switches away.
Only the selected machine has an attached screen connection; the feature does not claim a background federated fleet or cross-machine notifications.
There are no idle discovery timers, filesystem scans, or background authentication attempts.

## Combined Projects rail

`combined-projects = true`, or **Settings > Sidebars > Combined Projects**, lets the left rail list Projects from the other hosts this terminal has visited beside the Projects of the Workspace on screen.
It is off by default.
When enabled, the rail gives the Local/Servers row to the Project list even before another host has supplied cards.
Use the Workspace menu or `ut servers` to manage connections, including `l` to return to Local.

Every card names its host twice: a one-symbol badge in the host's color beside the Project name, and the host label at the start of the detail row (`Build · /srv/kernel`).
The label is always present, so two hosts stay distinguishable on a monochrome terminal and when two colors are close.
Local uses `●` in the muted theme color.
A saved Server uses its own icon and color, and a profile that never chose them gets a stable pair derived from its identity, so uncustomized Servers differ from each other.
A Workspace other than the profile's default is labelled `Label/workspace`.
Hosts keep one order whichever of them is on screen: Local first, then saved Servers in catalog order, the profile's default Workspace before its others.
The attached server's own Projects take that host's place in the order and remain the only cards that can be selected with the keyboard, reordered, or opened with a right-click menu.

### Which hosts appear

A host's Projects are known only from something the user did in this terminal session.
There are exactly three sources.

- Attaching to a Workspace. The client asks that server for its hierarchy once on arrival and once more on the connection it is leaving, so the rail shows the list as it was when the user left.
- Pressing `r` in Servers. One discovery reply lists the Projects of every running Workspace on that host, through the optional `workspaces[].project_list` array of the `machine-catalog` helper. A stopped Workspace has no list. A peer that predates the field sends none, which the client treats as unknown: it keeps what an earlier connection saw and never reads the absence as an empty host.
- `ut machine connect` or Enter in Servers, which is the first case reached through a saved profile.

Nothing else adds a host.
Enabling the setting connects to nothing, there is no background refresh, and a card is never updated while its host is off screen.
A remote card is therefore a snapshot and can be out of date; reconnecting or pressing `r` is how it is brought up to date.

Only saved, enabled Servers are listed.
An ad hoc `ut remote user@host` connection has no saved identity to return to, so its Projects are never offered as cards on another host.
While such a connection is on screen it still shows the other hosts' cards, labels its own Projects with the SSH target, and leads back to Local or to a saved Server.
Disabling or removing a profile, or pointing it at another SSH target, removes its cards at once; a retargeted profile never inherits the Projects its previous host reported.

### The session cache

The snapshots live in the attach client's memory and nowhere else.
They are not written to disk, are not shared between terminals, and end with the `ut attach` or `ut remote` process, so a new terminal starts with an ordinary rail until its first refresh or connection.
The cache holds at most 512 Projects per Workspace, 64 remote Workspaces and 4096 remote cards in total, forgetting the least recently reported Workspace first.
The attached server shows at most 512 cards from other hosts.
When either bound leaves Projects out, the final card's detail row says `+N more not shown`, counted from what the hosts actually reported.

### Selecting a Project on another host

Clicking a card for another host switches to that host through the same path as Servers, including OpenSSH prompts, cancellation and the return to the current Workspace on failure, then focuses that exact Project.
Project ids are scoped to their Workspace and every host numbers its own from one, so an id is never applied to a different host than the card named.

The same Projects are reachable from the keyboard through Quick actions (prefix then `/`), as `Go to project: NAME (Host)` entries beside the attached Workspace's own `Go to project: NAME`.
The host label is part of the entry and of its search text, so two hosts that both have a `docs` are separate entries and typing the host narrows to one.
The entries come from the session cache when the palette's Project list arrives; opening or searching the palette contacts no host, and with the setting off there are none.
Choosing one is a local keypress, so no server takes part in deciding where to go: the client requires the setting to be on and the entry to be one the session still offers against the saved catalog as it is at that moment, then applies the same profile checks and the same destination check as a card.
`ut project switch` and the control API act on one Workspace and cannot name a Project on another host.

A click on a card is checked three times.
The attached server reports it only to the attachment that clicked, and that attachment's rail is the only place the card's host and id come from.
The client acts on the report only when all of these hold: this terminal forwarded a mouse click to the server within the last five seconds, the setting is still on, the server advertised the rail, and the reported host and Project are a card in the rail this connection last sent.
A report with no recent click, or for a card that was not offered, is ignored before the saved catalog is read and opens no connection.
The click is recorded as "a click was forwarded", not as a click on a particular card, and one click admits one report.
An attached server that misbehaves can therefore, in the five seconds after any click the user makes in that Workspace, answer with a different card than the one under the pointer, but only one of the cards already offered, and the destination check below still applies.
It cannot start a switch on its own, repeat one, or name a host or Project outside the offered rail.
On arrival the client asks the destination for its hierarchy and focuses the Project only if the id still carries the name and root the card showed.
A Workspace that was removed and recreated reuses ids, and in that case nothing is focused: the destination keeps its own selection, the list is refreshed, and Servers opens with the reason.

### Whose setting applies

The setting belongs to the machine the terminal runs on.
A local attachment follows its Workspace's `combined-projects` value live, and turning it off clears the rail immediately.
An SSH attachment keeps the preference of the machine it came from across every switch, whatever the remote host's own setting is; changing the setting in Settings while viewing a remote Workspace changes that host's value for its own local attachments.
The rail is one attachment's projection.
A second client attached to the same Workspace keeps its own rail, scroll position and repaints, and an unchanged projection sends and draws nothing.
A server that predates the feature is never sent the rail; its Projects still appear as cards on other hosts and can be selected.

## Durable machine catalog

Machine profiles are machine-scoped, rather than part of one Workspace.
Their ground truth is a separate append-only event stream at `$XDG_STATE_HOME/uniterm/machines.jsonl`, falling back to `~/.local/state/uniterm/machines.jsonl`.
Each versioned record has a monotonic sequence and a saved/removed profile event.
Writers acquire an advisory sidecar lock, replay and validate the latest stream, append and sync the event, then expose success.
Read-only listing never creates a catalog.
The catalog and lock are created with mode `0600`.
An unreadable, invalid, or torn catalog produces an error and is preserved rather than silently replaced.
A maximum of 128 profiles and a 16 MiB stream bound prevent an unbounded management projection.

## Commands

```sh
ut servers
ut machine list --json
ut machine add "Build server" user@build agents
ut machine rename 1 "Build server west"
ut machine edit 1 --icon "◆" --color "#62a0ea"
ut machine disable 1
ut machine enable 1
ut machine sessions 1 --json
ut machine status 1 --json
ut machine connect 1
ut machine reconnect 1
ut machine remove 1
```

`status` and `sessions` perform one fresh discovery request.
`connect` and `reconnect` use the same interactive attach path.
The control API `servers_open` opens the client-local dialog; machine profile CRUD is deliberately performed on the machine running the client through the CLI or dialog, rather than on a selected remote server.
The hidden `machine-catalog` helper reports protocol version and bounded host Workspace metadata for discovery.
It never starts a stopped Workspace.

## Verification

`ssh_bridge_and_catalog_keep_provider_path_and_isolate_login_output` verifies that interactive provider paths reach both operations while startup messages stay out of their data.
`machine_catalog_appends_replays_and_preserves_invalid_history` covers no-op reads, event replay and invalid-history preservation.
`saved_machines_crud_is_event_backed_and_reads_do_no_work` covers isolated CLI metadata, file permissions and identity stability across removal.
`saved_machine_discovery_reports_remote_sessions_without_starting_them` covers SSH discovery, running/stopped sessions and visible authentication errors using a fake SSH executable.
`server_switch_keeps_one_terminal_and_returns_to_the_original_shell` exercises two real Workspace servers through a fixture SSH command, including a refused host, a dropped bridge after its ready marker, cancellation, and the original shell PID on return.
`workspace_probe_accepts_legacy_replies_and_checks_the_reported_identity` covers older helpers and a mismatched Workspace reply.

`servers_native_pty_add_edit_disable_local_and_idle` exercises add, edit, disable, remove, Local return, and zero idle bytes through a real attach PTY.
`shared_navigation_tabs_match_observatory_styles_and_route_without_network` checks first attach and exact click targets in compact and narrow sidebars.
`refresh_and_connect_detect_a_changed_or_removed_profile_before_starting_ssh` checks that a changed or removed selection is reviewed locally before any SSH process starts.
`machine_footer_tracks_each_connection_from_first_frame_and_routes_its_own_keys` checks simultaneous local and SSH attachments to the same Workspace, shared repaints and keyboard targeting.
`discovery_drains_verbose_stderr_and_cancels_with_open_writers_before_retry` checks cancellation with inherited descriptors and the final SSH diagnostic after a verbose retry.
`cancelling_discovery_reaps_its_process_group_and_joins_readers` checks cancellation cleanup without process polling.

`combined_rail_switches_hosts_and_focuses_the_exact_project` drives two real servers that both own Projects 1 and 2 through one PTY: an ordinary rail and no SSH before discovery, one catalog request for the refresh, zero idle bytes, local to remote and remote to local focus of the exact Project, a stale card that focuses nothing, and a disabled Server leaving the rail.
`one_attachments_rail_is_isolated_actionable_and_free_when_unchanged` checks host order, badge icon and color cells, the divider column, a silent identical projection, click and right-click routing, and that a second attachment receives nothing.
`scrolling_and_unicode_hosts_keep_item_geometry_per_attachment` checks wide icons and labels, per-attachment scrolling and clicks through the scrolled rectangles.
`the_local_setting_gates_local_attachments_and_ssh_clients_bring_their_own` covers the setting for local and SSH attachments.
`combined_rail_switches_hosts_and_focuses_the_exact_project` also selects a remote and a local Project from Quick actions when both hosts have a `docs` with the same id, and checks that the palette opened no connection and the selection opened one attach bridge and no discovery.
`quick_actions_offer_no_other_host_while_the_setting_is_off` checks the palette with a saved Server and the setting off.
`other_hosts_projects_are_labelled_by_host_and_keep_their_own_target` and `quick_actions_offer_each_hosts_project_and_choose_validates_locally` cover the entry labels, targets and local validation.
The `combined::tests` unit tests in `uniterm-client` cover hosts sharing Project ids, the stale and recreated Workspace check, unsolicited and late select requests, removed, disabled and retargeted profiles, legacy discovery replies, change-only synchronization, and the cache bounds with their overflow count.
`combined_rail_survives_handoff_and_older_headers_omit_it` covers a live server upgrade.
