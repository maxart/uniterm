# Using Uniterm

Everything you can do inside a Workspace and from the `ut` command line.
Install first with the [README](../README.md) quick start or [INSTALL.md](INSTALL.md); configuration lives in [CONFIGURATION.md](CONFIGURATION.md).

## Bash command completion

Type `ut ` or `uniterm ` with a trailing space, then press Tab to complete a command or a local Workspace name.
With multiple matches, Bash normally lists them on the second Tab.
Use `ut workspace switch <Tab>` for remembered and running Workspaces, `ut attach <Tab>` for local socket names, and `ut machine connect <Tab>` for saved Server IDs.
Suggestions also follow common subcommands and options, including `-w` for commands scoped to a Workspace.
Completion reads local state on demand.
A socket left behind after a crash can still appear in attach suggestions until it is cleaned up.
See [Bash completion setup](INSTALL.md#bash-completion).

## Today and local history

Choose **Workspace > Today / Timeline**, press **prefix D**, or run `ut today`.
The left sidebar is reserved for Projects.
Today occupies the main area, hides Project tabs, and leaves the Observatory available.
The date and timezone above the tabs apply to both views.
Start in **Timeline** (`1` or `a`).
Read down the left side for agent families, Projects, Tabs and Panes, and across the row for time of day.
A dot marks a recorded observation and a heavy segment marks multiple observations in the same time bucket.
The scale covers the local day, including daylight saving changes.
Gaps are unobserved time.
Select a row to highlight its ancestors and see the work, location and session below.
Press Enter or `v` to read its history, including the complete note or retained prompt when available.

Branches come from explicit Uniterm launches or provider-reported parent sessions, including child sessions sharing a Pane.
A diamond marks a child session and `?` marks missing or ambiguous ancestry.
A shared directory never establishes parenthood.
Children without their own recorded resume profile cannot resume the parent's session.
Still-open invocations and their observed descendants last seen before today appear as carried over, with their original observation timestamps; they are not counted as new activity or continuous work, and child liveness remains unknown.
The first page also carries known relationships omitted by a busy day's observation limit, so unrelated activity cannot silently hide them.
The JSON day response exposes these separately in `active_agents` and reports `active_agents_truncated` when capped.

Switch to **Flow** (`2`) to see the same agents as cards, with provider colors, branches and a path from each agent to its work.
Wider terminals show how observations are distributed across the day.
Pulses briefly trace the paths when you open Flow or new observations arrive.
Animation stops when hidden or settled.
A pulse does not prove that an agent is still running or has finished.
Use arrows or the wheel to move through the cards and click a card to select it.
Press Tab to switch between Timeline and Flow while keeping the selected agent.
The optional [Runs](#runs) button opens workflow and relay evidence directly.

Use `[` / `]` for adjacent local days, `t` for today, `d` for a YYYY-MM-DD date, `/` to filter Project/path/branch/provider/session, and `j` / `k` to select rows.
`o` pages older observations without changing the selected day.
The Project count covers the whole day; the rows are a bounded page.
The view refreshes on events and interaction, including a midnight rollover when following today, without a ticking clock.

`n` records a breadcrumb now, using the selected historical Project context.
`g` visits an existing matching Project or live invocation; stale Pane IDs never silently navigate to another agent.
`c` copies the reported session ID through the terminal clipboard.
`r` asks you to type `resume` before opening a new background Tab, and requires a recorded, trusted provider resume profile and an available, unchanged worktree.
`Esc` returns to your remembered terminal selection.

```sh
ut today list --json
ut today list 2026-09-22 --filter frontend --json
ut today list --before 500 --json  # exclusive next_before cursor
ut today note 3 'Next: inspect retry test'
ut today focus 12 401             # Pane id + invocation start event
ut today resume 450               # recorded observation, new background Tab
ut today watch --after 500        # NDJSON subscription; reconnect after last sequence
ut today manager codex 3 --background
```

`m` starts a provider manager in a background Tab after you enter its provider name.
Starting a manager explicitly shares Project paths, provider/session IDs, and activity metadata with the chosen provider, including a cloud provider when applicable.
Its inherited API endpoint is read only and excludes notes, prompts, terminal text, and launch arguments.
The endpoint rejects mutations on the server, and that scope follows native resume and crash recovery.
`ut today manager PROVIDER PROJECT_ID --manage` explicitly grants the normal Workspace API, including private content access; destructive and bulk confirmations still apply.
This is an API boundary, not an OS sandbox against an agent with the same user privileges.

## History privacy and recovery

History stays in the local Workspace event stream and survives clean stops and crashes.
As new events accumulate, Uniterm automatically checkpoints recovery state and archives the original events so startup need not replay the entire history.
Timeline and subscription queries still include archived events.
Archives continue using disk space; this maintenance does not delete old history.
The new timeline adds metadata and deliberate notes, not terminal keystroke or transcript capture.
Existing snapshots and event records can already contain sensitive content.
Files use private directory/file permissions; they are unencrypted unless you enable protection.

Protection is an explicit migration of a **stopped** Workspace and covers its event stream and immutable archives, snapshot, catalog, timeline indexes, and recovery copies.
Store the key outside the Uniterm state directory and keep a separate safe backup; losing it makes protected state unreadable.
For example, after choosing a key location and stopping the intended Workspace:

```sh
ut privacy keygen /path/outside-uniterm-state/work.key
ut privacy protect work /path/outside-uniterm-state/work.key
UNITERM_STATE_KEY_FILE=/path/outside-uniterm-state/work.key ut workspace new -d work
ut privacy status work
```

Supply `UNITERM_STATE_KEY_FILE` when starting the server, including after a machine restart.
A missing or incorrect key locks startup; Uniterm does not interpret ciphertext as corruption or fall back to plaintext.
An interrupted migration must be retried with the same key before startup.
Protection uses authenticated XChaCha20-Poly1305 through RustCrypto; it does not protect an unlocked process, provider-side copies, or against another process with equivalent filesystem access.
Workspace names and file sizes remain visible.

Optional prompt retention is explicit **for each submission**, rather than a persistent Project switch that could capture a later sensitive prompt unexpectedly:

```sh
ut today prompt 12 --stdin --retain < prompt.txt
```

This sends a semantic prompt to a live agent and records it only in a healthy, unlocked, protected Workspace.
The limit is 4096 UTF-8 bytes.
Ordinary typing and `ut agent prompt` do not opt into timeline prompt retention.
The inspector identifies missing content as not captured; read-only managers cannot read retained prompts.
An accepted mutation is queued; a subsequent successful timeline query through its event sequence observes the synced note/prompt.
Durability failures appear in the view and reject further explicit retention.

History is retained until explicit Workspace deletion; there is no automatic expiration or silent pruning of recovery evidence.
`ut workspace forget NAME` removes a stopped Workspace's logs and archives, snapshot, catalog, local recovery copies, and derived timeline cache; it retains your external key.
Copies in backups, filesystem snapshots, exports, and provider storage are outside that deletion, and deletion is not a claim of physical secure erasure.
`ut today list --json > chosen-file.json` is an explicit plaintext export of one page, including any retained prompts/notes visible to that caller; follow `next_before` for earlier pages and protect exported files yourself.

## The command line

```sh
ut                                  # attach to or create the "default" Workspace
ut work                             # attach to or create the "work" Workspace
ut att work                         # attach to an existing Workspace (alias for attach)
ut workspace list                  # list running Workspaces
ut workspace new -d work           # create a detached Workspace
ut project add frontend ~/src/web  # add a Project and its first Tab
ut project list -w work            # list Projects in a Workspace
ut pane list -w work --json        # list live Panes with stable ids
ut pane focus 3 -w work            # focus Pane 3 from another process
ut tab focus frontend 2 -w work    # focus Project frontend's second Tab
ut pane focus frontend 2 1 -w work # focus its first Pane by hierarchy
ut agent explain                   # explain the active Pane's detection state
ut run list -w work --json         # inspect durable Run, Role, Pane, and parent links
ut migrate from-desktop --dry-run  # preview a hierarchy import from Desktop
ut remote workbox                  # attach to the remote default Workspace over SSH
ut remote workbox agents           # attach to the remote "agents" Workspace
ut --remote workbox agents         # equivalent flag spelling
```

`ut attach [NAME]`, `ut att [NAME]`, and `ut a [NAME]` are equivalent.
Omitting `NAME` selects the configured default Workspace; unlike a bare `ut NAME`, these commands do not create a missing Workspace.

## Updating Uniterm

Run `ut update` on the host to install the latest stable release and update its running local Workspaces.
An ASCII spinner shows the current step in an interactive terminal, including downloads, verification, and live handoff.
If an older engine blocks a handoff on development servers, the updater lists the affected Workspaces, Panes, ports and listening processes and asks once whether to stop all listed listeners.
Enter or `n` keeps them running.
Enter `y` to stop them and retry the live update while other jobs stay in their Panes.
Engines through 1.2.33 clear exited listeners while **Web** is selected in the right sidebar; select it in each listed Workspace before confirming.
The updater waits for the entries to clear and retries in the same command.
For an explicitly authorized unattended run, use `ut update --stop-dev-servers --json`.
Each Workspace reports its serving version or the reason it could not switch.
Shells and attached clients keep their connections during a successful handoff.
If a server needs updating and Overwatch is on, the updater stops its chat first and turns it back on afterward with the same configuration, including when the server refuses the handoff.
Running `ut update` again catches up stale servers even when the binaries are already current.
Use `ut update --check` for a read-only release check, `--version v1.2.1` to select a stable release, or `--json` for per-Workspace results.
About > Update and Settings > Update Uniterm ask before applying the same update and reattach with a compatible client.
`ut update --status --workspace NAME` remains available for offline diagnostics, and `--activate-server --workspace NAME` applies an installed release to one Workspace.
See [installation and updates](INSTALL.md#update-an-existing-installation).

## Recovering a Workspace that reports too many open files

Run the following on the host that owns the Workspace, using a CLI that includes `doctor`.

```sh
ut doctor -w dev --json
ut doctor inventory -w dev --offline --oldest --json
ut doctor repair -w dev --json
```

The first command reports the doctor CLI and serving builds, the durable lock owner's PID and its observed descriptor count when available.
Engines with doctor support also report their own soft and hard descriptor limits, pending Panes and storage errors.
Repair asks a capable engine to prepare capacity and retry blocked work, then attempts to activate the installed release in that Workspace.
The serving engine verifies the replacement through the normal updater.
If the storage writer is still working when the command returns, the JSON report sets `storage_repair_pending` and doctor exits with a nonzero status.
Run doctor again to see the result.
A separately downloaded doctor can target the public binary pair already installed beside the old server with `ut doctor repair -w dev --version X.Y.Z`.
Use the version reported by that installation's `ut --version`.

Inventory tries the live Workspace by default.
`--offline` skips both sockets, including when an old server repeatedly disconnects.
The result identifies its source and any limits on coverage.
A saved agent binding or old event describes recorded history.
A kernel observation reports a current PTY session leader and foreground group when the operating system can verify them.
`--oldest` sorts by the last timestamped observation and puts unknown times last.
On Unix engines with input tracking, `last_terminal_input.minute_start_unix_ms` identifies the UTC minute when Uniterm most recently accepted nonempty keyboard, paste or automation input for the Pane.
Only the first accepted input per running Pane in each UTC minute produces an observation.
Live handoff preserves that limit, and a fresh shell starts a new observation period.
The input record contains the Pane ID and time, with no keys, commands or pasted text.
Focus changes, terminal-generated replies, pointer reports and background output do not update this time.
A Pane with no verified input observation shows an unknown input time, including Panes used only on older engines.
Input observed before the most recent Workspace start is marked as historical.
A stopped Workspace may have only its named Tabs and anonymous layout slots left in the catalog.

After choosing specific Panes, use `ut doctor close PANE... -w dev --confirm --json`.
The command checks current IDs on the same control connection before closing and reports acknowledged, unknown and remaining IDs.
The engine checks again before each close and refuses to close the last Pane even if a different shell has exited since the inventory.
On older engines the command refuses by default.
Update first, or use `--allow-legacy-close` only if you accept that a concurrent exit could cause the Workspace to stop.
An unknown result requires inspecting the live inventory before another close.
Closing a Pane ends the shell or job it owns.

A running 1.2.33 engine can exhaust its descriptors before accepting a new connection or writing the event for a Pane close.
If doctor reports insufficient capacity, detach surplus clients or use an existing attachment to exit a shell you have chosen to retire.
Run doctor again after those resources are released.
A 1.2.33 process that has already frozen its event stream can refuse handoff for the rest of its lifetime.
Keep that process available for live work and preserve irreplaceable output through an existing attachment.

## Monitoring an agent

`ut agent watch PANE` prints a current snapshot followed by NDJSON events from the Workspace event log.
Each line carries its event sequence, session identity, current status, last notification, pending permission, loop state, and waiting id when available.
The stream survives an agent restart in the same Pane; a new invocation or session clears old details.
`ut agent explain PANE --json` and `ut agent list --json` expose the same current details.

```sh
ut agent watch 9
ut agent watch 9 --after 1234
ut agent wait 9 permission --timeout 120
ut agent wait 9 --event loop-stopped --timeout 3600
ut agent wait 9 --event notification --after 1234 --timeout 120
ut waiting answer 17 yes
```

A notification is an event, not a permission request or proof that the task finished.
Idle includes pauses between loop iterations.
A `loop-stopped` event means the provider reported a successful explicit loop-stop tool call.
Event waits observe new events; `--after` also replays events following that cursor.
Reconnect silently rebuilds context from the retained log before emitting events after the cursor, with memory bounded to the watched Pane.
Only answer a current waiting id after reviewing the permission detail; `waiting answer` remains guarded terminal input.
Upgrade the Claude connector with `ut agent connector install claude` and start a new Claude session to load the updated hooks.
Claude reports explicit permission requests, questions, failed turns, and tool completion, while child-agent lifecycle hooks cannot mark the parent busy or idle.
Gemini reports typed tool-permission notifications, Grok distinguishes permission notifications from idle reminders and task completion, and Kiro installs both its V2 profile hooks and V3 global hooks.
Claude and Cursor hooks stay silent when Grok imports them; Grok uses its own connector to preserve provider identity.
Connectors install and update automatically by default at startup and after upgrading Uniterm.
Use `ut agent connector install all` for an immediate manual refresh, then restart the affected agent sessions.
OpenCode registers `./uniterm-notify` in its effective global `plugin` list, preserving user entries, and installs a separate local v2 TUI hook.
Ordinary setup supports both majors without a CLI version probe; immutable configs retain version-specific setup, refreshed when the config or executable changes.
OpenCode 2 status comes from the local TUI's selected session and pending prompts, including blocked children, because its shared server does not own the Pane terminal.

Today session identity comes from provider metadata, never from a guessed working-directory match.
Refresh an existing integration with `ut agent connector install AGENT`, then start or resume the harness to load its updated hooks.
Hooks normally report through the Pane's terminal; detached hooks without a controlling terminal use the inherited Workspace socket instead.
The socket fallback checks the reporting process's ancestry and the current Pane invocation, uses a bounded deadline, and cannot write through a read-only manager endpoint.
Codex runs command hooks without a controlling terminal, so its session reporting requires a running Uniterm server with the `agent.hook.report` capability as well as the updated helper binary.
Codex also requires its non-managed hooks to be trusted in `/hooks`; installing a connector does not bypass that review.
Codex permission hooks run before native automatic review, so they preserve identity without claiming a human wait; its visible approval prompt supplies the permission status.
The Claude, Codex, Gemini, Cursor, Grok, and Kiro helpers preserve session IDs when their hook payload reports one; Pi and OpenCode extensions report their native identities too.
Codex also discovers explicit parent/child relationships from native transcript metadata after the owning session is identified, including children that share the same Pane.
Linux can recover Codex, Pi, and OMP identity from an exact native transcript writer without hooks.
Providers without an exposed identity remain explicitly unidentified; Uniterm never assigns another session merely because it shares a Project.

## Remote Workspaces over SSH

Install the same Uniterm build on the local and remote machines, make sure `uniterm` or `ut` is available on the remote SSH or interactive login `PATH`, then run `ut remote HOST [Workspace]`.
Use `~/.ssh/config` for ports, identities, jump hosts, and stable aliases.
Uniterm verifies wire compatibility before entering raw terminal mode, reuses the authenticated OpenSSH connection, enables keepalives, and connects the normal thin client through a private local proxy.
The remote server auto-starts when needed and survives detach, SSH loss, or closing the local terminal.

Remote attach uses local keybindings and client-side overlays, while remote Projects, Panes, persistence, and agent integrations remain owned by the remote server.
Detach and run another `ut remote HOST NAME` command to change remote Workspaces.
See [`14-ssh-remote-sessions.md`](14-ssh-remote-sessions.md) for the transport, failure, and security design.


## Keyboard

Inside a Workspace, commands are triggered with a prefix key, `Ctrl-A` by default (configurable).
Pressing the prefix opens a floating Quick actions window immediately.
Existing prefix shortcuts still run directly; press Space or `/` to enter fuzzy search instead, then type part of an action or Project name, select with Up/Down or Tab/Shift-Tab, and press Enter.
Project results are labeled `Go to project: <name>` and switch directly to that Project in the current Workspace.
Ctrl-N/Ctrl-P and the mouse wheel also move the selection; click an action to run it.
Escape or Ctrl-C dismisses the window, and repeating the prefix sends its literal byte to the Pane.
Configured bindings take precedence over the search keys, and the outer picker in a nested Uniterm uses the doubled prefix.
The picker shares commands and close confirmations with the existing menus, and does no work while idle.
About > Docs opens <https://uniterm.dev/docs>.

Shift+Enter is preserved as a distinct key for TUIs, including Codex, that enable Kitty keyboard disambiguation.
The outer terminal must support that protocol and deliver the modified key; Uniterm cannot recover Shift once a terminal has encoded both Enter and Shift+Enter as the same carriage return.
Uniterm requests disambiguation while attached, restores the host keyboard mode on detach, and keeps separate bounded negotiation stacks for each Pane's main and alternate screens.
Legacy shells and Uniterm menus receive their usual control keys, including Ctrl-C and Escape.
Only the disambiguation flag is supported; key-release events, alternate-key reports, and reporting all keys as escape sequences are not advertised.
The TUI decides what Shift+Enter does; Uniterm preserves the modifier instead of assigning a universal newline binding.

| Keys | Action |
| --- | --- |
| `Ctrl-A` then `d` | detach (the Workspace keeps running) |
| `Ctrl-A` then `%` | split left/right |
| `Ctrl-A` then `"` | split top/bottom |
| `Ctrl-A` then `h` `j` `k` `l` | move focus between panes |
| `Ctrl-A` then `Shift-H/J/K/L` | resize the focused pane |
| `Ctrl-A` then `z` | zoom in on the focused pane (toggle); directional focus to another Pane restores the split view |
| `Ctrl-A` then `w` | zoom out: every Tab in the Project as a live miniature |
| `Ctrl-A` then `x` | close the focused pane |
| `Ctrl-A` then `c` | new Tab in the active Project |
| `Ctrl-A` then `,` | rename the current Tab |
| `Ctrl-A` then `&` | close the current Tab and all its Panes |
| `Ctrl-A` then `n` / `p` | next / previous Tab in the Project |
| `Ctrl-A` then `0`..`9` | select Tab by number |
| `Ctrl-A` then `[` | enter copy-mode (scroll, select, search) |
| `Ctrl-A` then `m` | open the command menu |
| `Ctrl-A` then `A` | choose a folder with **Open Project** |
| `Ctrl-A` then `P` | Manage Projects (find, switch, add, rename, remove) |
| `Ctrl-A` then `b` | toggle the left-hand Workspace sidebar |
| `Ctrl-A` then `g` | Settings (theme, sidebar, behavior, restore) |
| `Ctrl-A` then `f` | reveal and focus the Observatory file manager |
| `Ctrl-A` then `s` | Manage Workspaces (find, switch, close) |
| `Ctrl-A` then `W` | create a Workspace on the attached host |
| `Ctrl-A` then `V` | browse saved Servers |
| `Ctrl-A` then `I` | open the active Project's Inbox |
| `Ctrl-A` then `?` | About Uniterm |
| `Ctrl-A` then `$` | rename the current Workspace |
| `Ctrl-A` then `Q` | close this Workspace and all its Panes |
| `Ctrl-A` then `N` | New Task (floating prompt) |
| `Ctrl-A` then `o` | toggle the right-hand Observatory |
| `Ctrl-A` then `t` | task manager (status lanes, details and editing) |
| `Ctrl-A` then `Ctrl-A` | send a literal `Ctrl-A` |

In the New Task window you can type a plain prompt (it spawns a pane and runs it) or an inline slash-command: `/relay`, `/workflow <name>`, `/project <name>`, or `/save <title>`.
The window autocompletes as you type: an empty input lists every slash command with what it does, `/workflow ` suggests the bundled templates (`solo`, `pair`, `triad`) with their role lineups, `/project ` suggests actual Projects in this Workspace, and an `@` word suggests the installed providers.
Arrows move the selection, `Tab` completes.

Press `Ctrl-O` for launch options: Project, agent, single-agent/workflow/relay/save mode, pane/tab placement, and per-role provider choices.
Use up/down or Tab to select an option and left/right to change it; type into supported model/profile fields.
Enter or Escape returns to the prompt, and Enter there submits.
The displayed directory is the actual launch root, including registered worktree Projects.
Workflow and relay launches create their own Tab with role Panes; model/profile overrides are currently single-agent options, and unset options preserve the agent's native defaults.
OpenCode uses the prompt flag shared by versions 1 and 2; model/agent TUI flags removed in OpenCode 2 are deliberately not offered.
Unavailable agents and invalid Projects leave the draft open with an error and create no Task or Pane.

`Ctrl-J` inserts a newline; bracketed paste preserves multiline text without submitting it.
When options are open, paste targets Model or Profile / agent and ignores noneditable choices; line breaks remain exclusive to the prompt.
Whitespace and file mentions such as `@README.md` remain prompt text.
Use `-- ` before literal text that looks like Uniterm launch syntax, for example `-- /workflow is a directory name`.
Opening options separates recognized inline choices from the prompt, so subsequent edits are literal.
Quote Project names containing spaces, for example `/project "Project B" fix the tests`.

Tasks updates while open from Workspace events, including changes made by other clients and completed runs.
Use `f` for all/active/planned/completed, `p` for workspace/project scope, `r` for status/recency order, and `/` to search titles, notes, prompts, and saved provider names.
Tasks loads 32 summaries at a time.
Use `j` and `k` to move in query order and load the next or previous page at either end.
Filtering searches the entire retained history.
Selected details load on demand, preserving full notes and prompts for editing and launch drafts.
A native provider restart keeps the Task attached to its resumed invocation; unrelated reuse of the same Pane does not capture old Tasks.
Enter goes to the selected Task's waiting request or active agent Pane.
`l` opens a launch draft from the selected Task; launching creates a new attempt linked to its source and preserves earlier outcomes.
`e` edits the title, `n` edits notes, Space changes manual progress, and `x` twice deletes the Task record without stopping its agents or run.
`a` answers an existing waiting request and `u` requests resume through the same waiting controls as the Observatory; the server validates whether each action is applicable.
Use Page Up/Page Down to read longer execution details, outcomes, and artifact summaries.
Manual progress, native run outcome, and live agent activity are separate facts: idle never automatically completes a Task.

Pick the global provider with an `@` word anywhere in the line: `@claude fix the tests` launches Claude Code in a new Pane with that prompt (with no `@` word the first installed provider is used).
For a workflow or relay, add explicit role overrides such as `/workflow pair @claude @verifier=codex Ship the feature` or `/relay @builder=codex @reviewer=claude Audit the parser`.

`/workflow <template> [@provider] [@role=provider ...] <goal>` runs a real multi-agent workflow: a new Tab opens with one Pane per role, each role's selected provider receives a ported role prompt with the goal and a per-turn completion token, and the run advances when a role finishes with `uniterm workflow submit <token>` (the injected prompt spells out the exact command).
The verifier alone passes verdict: `--verdict approved` completes the run (the Tab title flips to `wf:<template>: done`), `--verdict fix --summary "..."` loops the findings back to the builder, with iteration caps and stall detection so runs cannot loop forever.
Inspect the Workspace-native relationships with `ut run list [--project ID] [--active] [--json]`.
The same `run_list` projection and provider-neutral `orchestration_start` launch are available on the local control API, and the Observatory shows the active Run and Role for each live turn.

Queue a follow-up for a busy agent with `ut instruction add PANE TEXT`.
The direction is bound to that exact invocation and reaches it one item at a time only when the agent emits a cooperative ready event.
Use `ut instruction list`, `replace`, or `cancel` to manage the queue, and `ut instruction send-now ID` for an explicit urgent bypass.
Heuristic idle detection never injects queued text.

Create an isolated Project with `ut project worktree add NAME REPO PATH [BASE]`.
Use `ut project worktree list` or `open PROJECT` to inspect and enter registered worktrees.
Removal is clean-only by default; a dirty worktree requires the separately confirmed `remove PROJECT --force --yes`, while `cleanup PROJECT` only forgets a path Git proves is already absent or prunable.
The same lifecycle is available through the local control API and survives Workspace restart.

## Context and command menus

Uniterm keeps its status line focused on navigation instead of permanent menu titles.
Right-click a Pane or Tab to open the menu for that exact target, click the coloured Workspace or Agents button for its anchored menu, or press `Ctrl-A m` to open the command menu.
The right side shows default shortcuts unless you have rebound them.
While a menu is open: arrows (or `h j k l`) navigate, `Enter` or a click runs the item, `Esc`/`q` or a click elsewhere closes.
The Workspace menu starts with Open, New, Rename and Servers, followed by Project management, navigation and agent tools, then visibility toggles and Settings.
About has its own section above Detach and Close.
The new bindings use the action names `new-workspace`, `servers`, `inbox` and `about`.

Right-click a Project to act on that Project even when another one is active.
In this menu only, use the displayed keys directly without a prefix.
Press `K` or `J` to move up or down one place, or `T` or `B` to move to the top or bottom.
Lowercase `j` and `k` still navigate the menu.
Press `o` to open, `n` for a new Tab, `r` to rename or `c` to change directory.
Use `A` to open another Project or `P` to manage Projects.
Close Project and Panes sits in a separate section and requires confirmation.

## Mouse

Mouse support is on while attached; selection and scrolling work out of the box, no toggles.

- **Select text by dragging**, exactly like a plain terminal: the selection highlights as you drag and is copied to your system clipboard on release (via OSC 52).
  Apps that ask for mouse tracking (vim with `mouse=a`, htop) receive the mouse instead and handle selection themselves; `Shift`+drag always gives you the terminal's native selection.
  Turn on `Freeze on select` in Settings (`freeze-on-select = true`) and the Pane's screen holds still from the first drag until release, so an agent that keeps printing or repainting cannot move the text you are selecting.
  The same switch makes a plain drag uniterm's selection even in apps that take the mouse, such as an agent UI on the alternate screen or vim with `mouse=a`; those apps still receive clicks, the wheel, and pointer motion, but never a left-button drag.
  `Copy on select` (`copy-on-select`, on by default) copies the selection on release and resumes live output; turned off, the selection stays highlighted until `y` or `Enter` copies it, or `Esc`, `q`, or a plain click dismisses it.
- **Scroll wheel just works**: it scrolls back through a pane's history, moves either sidebar vertically, and moves an overflowing Tab bar horizontally.
  Full-screen apps get wheel-as-arrow-keys, and apps that ask for mouse tracking get the real events.
- Click a Pane to focus it. Optional focus-follows-mouse can be enabled in Settings.
- Click any part of a printed HTTP or HTTPS link to open it, including a merge-request URL that wraps across several terminal rows. This also works when scrolling back through shell output.
  Finish or dismiss an active text selection before clicking a link.
- Right-click a Pane for split right/down, zoom, overview, copy-mode, new Tab, "Move to tab N" for every other Tab of the same Project, "Move to new tab", and close.
- Drag a Tab onto another Tab to reorder it within its Project, or use the Tab menu's Move tab left/right actions and `Ctrl-A <` / `Ctrl-A >`.
  Reordering keeps the selected Tab and Pane and persists the new order.
  Agents can use `ut tab move PROJECT TAB left|right --background` to reorder another Project without selecting it; targeted moves also preserve focus when the flag is omitted.
- Press on a divider and drag: the divider follows the pointer and the new split ratio persists with the layout.
- Drag the right edge of the Project sidebar or the left edge of the Observatory/Files/Web/Overwatch panel to resize it.
  The panel follows the pointer across content boundaries and saves its width when you release; the same widths appear in Settings.
  Project widths range from 16 to 40 cells and right-panel widths from 22 to 52, with responsive limits that leave room for the central panes and Today.
- Right-click a Tab or sub-tab and choose **Rename tab** to edit its custom name.
  Press Enter to save or Escape to cancel.
  The edit follows the clicked Tab if another attachment changes focus or reorders Tabs.
  Clearing the field restores automatic naming.
  The Project ordinal stays in the label, as in `2:build`.
  Both the client and Workspace server need support for this feature.
  With an older peer the field starts empty and saving renames the active Tab.
- Click the always-visible `+` button to create a Tab immediately to its left.
- Right-click a file-manager row for open/expand, absolute or Project-relative path copy, create, rename, delete, and refresh actions.
- Clicks and drags are forwarded to apps that asked for mouse tracking, translated to pane coordinates.
- Click a Tab in the status line to switch to it; overflow arrows keep every Tab reachable.
- Click a Project in the left sidebar or an agent in the right Observatory to jump to it.
- Click the Workspace and Agents buttons to open their anchored menus.
- Switch the Observatory among Agents, File manager, and Web servers from its top tabs; click a detected server to open its URL.
- Click a tile in the zoom-out overview to switch Tabs.
  Each overview tile is a true miniature of its Tab: the real split layout scaled down, every Pane's content sampled into place with its colours, the selected tile at full brightness.
- Click outside an open overlay to dismiss it.

## The task manager

`Ctrl-A t` groups the current page into planned, running, blocked and finished lanes.
Each heading counts tasks on this page, and the title shows the page range when more tasks are available.
On narrow screens the selected lane fills the board and all four headings stay visible.
Use Left and Right to switch between nonempty lanes, or click a heading.
Use Up and Down to move within a lane, or select a card by clicking its title or second line.
The wheel follows the lane or details under the pointer.
`PgUp` and `PgDn` scroll the selected task's details below the board.

Press `e` to edit the title, `n` to edit notes or `Space` to cycle the status.
The selected card follows the task into its new lane when the server returns it on the refreshed page.
Press `x` twice to delete the record.
`Esc` cancels an edit or closes the board.

## The Observatory

The right-hand Observatory is a persistent dock with Agents, File manager, and Web servers tabs.
Agents and Servers default to the whole active Workspace; use each scope control to switch to the active Project.
Saved scope selections are restored when reopening a Workspace.
The Agents tab groups live agents by Project and start time; click a card to jump to its exact Pane.
Right-click an agent for `Go to agent pane`, `Copy working path`, or `Stop agent`.
Stopping an agent closes its Pane, just like `ut agent stop`; a menu for an invocation that has ended cannot stop its replacement.
The Web servers tab lists event-driven, loopback-verified server detections and opens a server's URL on click.
Click **Refresh** at the bottom to discover silent HTTP listeners in the selected Project or Workspace scope.
Repeated clicks coalesce while discovery is running; refreshing adds no recurring timer.
Right-click a server for `Open in browser`, `Go to source pane`, or `Kill server`.
Source navigation focuses its exact Project, Tab, and Pane; killing targets the selected port's listeners in that Pane's process session and preserves other servers and the shell.
Uniterm reports a stop error if it cannot verify ownership or confirm that the port closed.
Each Observatory tab keeps an independent vertical scroll position.

## The file manager

Click **By name** in the FILES header to switch to **By recency**, with the newest modification times first.
Both orders keep folders above files; name order is the default, and the Workspace remembers your choice across restarts.
The equivalent command is `ut files sort name|recency [--workspace NAME]`; custom bindings can use `files-by-name` and `files-by-recency`.

`Ctrl-A f` reveals the Observatory's File manager tab and gives it keyboard focus.
It uses a Midnight Commander-style tree and reserves terminal geometry instead of painting over child applications.
Use arrows or `h j k l` to browse, `Enter` to expand a folder or open a file in its configured editor, `n` for a file, `N` for a folder, `R` to rename, `d` twice to delete, `y` to copy the absolute path, `Y` to copy the Project-relative path, `.` to show hidden entries, and `r` to refresh.
A single click expands a folder or opens a file, including a row that was not previously selected.
Opening a file again focuses its existing terminal editor Pane in the same Project, including when reached through a symlink.
After the editor exits or its Pane closes, opening the file starts a fresh editor Tab.
External editor launchers such as `code` retain their own file and window behavior and never create a Uniterm Tab.
Git summary discovery runs independently so that slow repositories do not delay file opening.
File watches ignore read notifications so directory listings do not continually refresh themselves.
Right-click any file or folder for the same actions in a context menu; right-click empty file-manager space to create at the Project root or copy its path.
Choose **Open in file manager** to open a folder in the host computer's default file manager, or a file's containing folder.
The same action on empty space opens the Project root.
It uses `open` on macOS and `xdg-open` (or `gio open` when unavailable) on Linux; remote Workspaces use the server host's desktop session.
Press `Esc` to return keyboard focus to the terminal while leaving the tree visible.
Directory reads, file mutations, and non-recursive OS watches run outside the terminal hot path, and every operation is sandboxed to the active Project root.

## Workspaces and Projects

Click the Workspace name and choose **Open Workspace...** to visit an existing Workspace.
Choose **New Workspace...**, enter an unused name, and press `Enter` to create it on the attached host and switch this terminal to it.
A name accepts up to 64 ASCII letters, digits, periods, hyphens or underscores, with `.` and `..` reserved.
The previous Workspace keeps running.
An error leaves the name field open for correction, and `Esc` cancels the dialog.

`Ctrl-A s` opens Manage Workspaces: type any part of a Workspace name to narrow the list instantly.
Use the arrows to select a match and `Enter` or a click to attach to it in place.
`Ctrl-G x` stops the selected Workspace.
`Ctrl-A $` renames the current Workspace in a prefilled input; the socket, snapshot, and status line follow.

`Ctrl-A P` opens Manage Projects for the active Workspace.
Use `Ctrl-A A` for **Open Project**.
Confirm the folder to start working in the Project's first Tab.
To clone a repository as a Project, right-click the empty part of the Project sidebar and choose **Clone Repository...**, or press `Shift-Tab` in **Open Project**.
Enter an HTTPS, SSH or Git address, an SSH `host:path`, or a repository path on the Workspace host.
Uniterm suggests `~/<repository name>` for the new folder.
You can choose another destination inside an existing folder and edit the suggested Project name.
Press `Enter` to clone with the Workspace host's Git credentials and SSH keys.
For a private repository, configure credentials on the Workspace host.
Uniterm rejects web URLs with embedded credentials, a query string or a fragment.
On success, Uniterm opens the checkout in its first Tab.
If you switch Projects or disconnect before the clone finishes, Uniterm adds the Project in the background.

Press `Esc` or click outside the dialog to hide a running clone.
Open the dialog again to see its progress or an error.
Use `Shift-Tab` to correct the folder or address before retrying.
The host stops Git after 30 minutes without reported progress or six hours in total.
It preserves files left in a nonempty destination.
Choose a fresh folder to retry an interrupted checkout.

`Ctrl-A b` toggles the left sidebar.
Projects have stable ids, names, roots, last-focused Tabs and Panes, and durable metadata.
Type any part of a Project name or folder to narrow the list, then press `Enter` to switch.
Matching is case-insensitive; Project-name matches take precedence over root-folder and full-path matches, so a shared parent folder does not swamp a name search.
Use `Ctrl-G` followed by `n` to add, `r` to rename, `K`/`J` to move the selected Project up/down, or `X` twice to remove.
Reordering updates the modal and left sidebar immediately and persists with the Workspace.
Right-click a Project in the left sidebar and choose **Change Directory...** to edit its root with the existing folder-completion modal.
The modal starts with the current directory and keeps host validation errors editable.
`ut project directory <project> <absolute-path|~/path> [-w workspace]` performs the same operation by name or id.
The host validates and canonicalizes the directory; remote paths belong to the Workspace host.
New Tabs, splits, and agent launches use the new root, while running Panes retain their working directories and the selected Project stays selected.
Registered worktree roots remain Git-managed, and active workflows or relays must finish or stop before their Project root can change.

The CLI exposes the same model through `ut project list|add|switch|rename|directory|move|remove|metadata`, plus `ut pane list [--json]`, `ut agent list [--json]`, `ut tab focus <project> <tab>`, `ut tab new [project]`, `ut tab rename <project> <tab> <name>`, and both stable-id and hierarchy forms of `ut pane focus`.
Project selectors accept a stable id or case-insensitive name, Tab selectors accept a 1-based ordinal or case-insensitive name, and hierarchy Pane selectors use the 1-based ordinal reported by `ut pane list --json`.

The left sidebar is the persistent Project overview for this hierarchy.
It begins directly with Projects, uses the host terminal's default foreground and background, and gives every Project two rows of context.
It displays Project attention counts, supports clicks and vertical scrolling, uses a compact width on medium terminals, and disappears below the safe content threshold.
Project roots are abbreviated like a shell prompt, with `~` for home and compact parent folders.
Agents keep their provider colours in the right Observatory rail, where they stay grouped by Project and start time, can be scoped to the active Project or whole Workspace, and show the Git branch when their Project is a worktree.
Manage Workspaces and Manage Projects lay their rows out in aligned columns (name, state, counts) and Manage Workspaces probes sibling servers in parallel, so it opens in one round trip.

### Finding agents that need attention

A `!` on a Tab means an agent needs permission or an answer.
Visiting the Tab leaves the request visible until the agent moves on.
A `●` means a live agent finished a turn while its Pane was out of view.
The dot clears for everyone when a focused Workspace attachment shows that Pane.
An overview thumbnail or a Pane behind a dialog leaves the turn unread.

A stack's root Tab gives requests priority over completions.
The sub-tab row shows which Tab to open.
A Project can show both, so `Services !1 ●` means one agent needs input and there is an unseen completion.
These markers work with notifications turned off.
In Combined Projects, only the attached host reports live completion dots.

## Settings and themes

On Omarchy-hosted Workspaces, Settings > Theme includes **Follow Omarchy theme** below the existing preview, off by default.
Enable it to follow OS palette changes, including in remote attachments.
Click its on/off choices or press `f` while Theme is selected.
Choosing a manual theme disables following; turning following off restores your saved manual theme.
Other Workspace hosts keep their existing theme behavior.

`Ctrl-A g` opens Settings with Theme selected.
The Settings rail groups controls under Appearance, Sidebars, Tabs, Workspace, Terminal, Editors, Notifications, Inbox, Agents, Guardrails, and Tools.
The detail pane shows the selected value, its control and help text.
Click a setting name to view its details.
To change a switch with the mouse, click **on** or **off** in the detail pane.
Theme opens a dedicated browser with a visible search field, readable names and source labels, a scrollable list with a position count and clickable scrollbar, and a separate color preview.
Type to filter by name or collection; use the mouse wheel, arrows, Tab/Shift-Tab, Page Up/Down, or Home/End to browse.
Clicking a theme previews it; Enter or the Apply button saves it, and Escape returns to Settings without applying.
Search and preview stay separate from the list viewport, so short terminals can browse the entire catalog.
The currently applied theme is marked with an asterisk and is scrolled into view when the browser opens.
Changes apply immediately and are saved atomically through the background runtime.
The `Import Uniterm Desktop` button opens the same interactive hierarchy importer as `ut migrate from-desktop` after restoring normal terminal mode.
After success, Uniterm attaches to an imported Workspace and opens the Workspace picker when several were imported.
It imports only Workspaces, Projects with canonical paths, and Tabs, and it never silently overwrites an existing CLI Workspace.
The writer changes only Settings-owned keys, preserving comments and advanced hand-written options.
The default editor accepts a command such as `nano`, `vim`, or `nvim --clean`; optional file-type rules use entries such as `md=glow; rs=nvim` and take precedence for matching extensions.
Uniterm validates each executable on the runtime's `PATH` before saving the setting or opening a file, and reports an error in the Settings or Files surface when it cannot be resolved.
When `confirm-close` is enabled, closing a Pane or Tab opens a shared confirmation surface before terminating its process.
Agent attention notifications wait for a stable status before delivery and are canceled if the agent moves on first.
The `system` channel prefers `terminal-notifier` and falls back to built-in AppleScript on macOS; on Linux it uses `notify-send` when a graphical session and the helper are available.
Per-pane approval uses `ut delegate arm PANE` and the existing Auto-approve pipeline, with a captured hourly budget.
`ut delegate disarm PANE` excludes that invocation from automatic approval, even when Workspace Auto-approve is on.
Selecting Auto-approve **off** clears every Pane arm; Pane delegation always resets on restart.
Workspace Auto-approve also resets unless Remember auto-approve is explicitly enabled.
Use `ut delegate status --json` and `ut delegate explain PANE` to inspect scope and withheld requests.
Each notice can also be heard: `notification-sound` is the terminal bell by default, `chime` plays a short two-tone clip that Uniterm synthesizes in code (no audio file to find or ship), and `file` plays your own audio file named by `notification-sound-file`.
The sound is chosen by the Workspace but played by the attached client, so a Workspace on a remote host chimes on the machine you are sitting at.
Attention always sounds; a completion stays quiet when the agent's Pane is the one you are already looking at in a focused terminal.

## Connector overview and automatic permissions

Open **Workspace > Settings > Agents > Connectors**, **Agents > Config...**, or the Agents rail's **Config** button to see connector status for each provider.
The Settings page includes an **Install all connectors** button.
Press `I` or click **install all** to install or refresh connectors for installed CLIs.
The existing **Global files** tab still previews and edits agent configuration files.

Select **Auto-install connectors** or **Auto-update connectors** under **Settings > Agents**.
From **Observatory > Agents > Config**, click **Agent settings…** below the providers or press `g` to open that section.
Each page has its own **on / off** selector, separated from its description and config details.
Both machine-wide preferences default to **on**; explicit `false` settings remain respected independently.
The equivalent settings in `$XDG_CONFIG_HOME/uniterm/uniterm.conf` (normally `~/.config/uniterm/uniterm.conf`) is:

```ini
auto-update-connectors = true
auto-install-connectors = true
```

After `ut update`, the new binary installs missing connectors and refreshes outdated connectors once, according to the two preferences.
Starting or attaching Uniterm also checks once, covering package-manager and manual binary replacements.
Current connectors are not rewritten, and missing agent CLIs are skipped.
Turn off **Auto-install connectors** if you want a manually removed connector to stay removed; auto-update alone does not reinstall it.
Only Uniterm-managed hooks are replaced, and failures are reported and retried at the next startup.
There is no background polling, and already-running agents load changed hooks when they next start.
`ut agent connector auto-update` runs the same check and honors both saved preferences.
**Install all connectors** remains available for an immediate manual install or refresh.

**Settings > Agents > Auto-trust Projects** defaults ON (`auto-trust-projects = true`).
It accepts complete recognized trust dialogs only when the displayed absolute directory exactly matches the owning Project root.
Missing, ambiguous, parent, unrelated, truncated or differently spelled paths stay manual.
Every attached client shares this independent setting; disabling it prevents automatic directory trust even when Auto-approve is ON.
Ordinary permission automation is off by default.
Open **Settings > Agents > Auto-approve**.
The page places an explicit **on / off** selector above a separate explanation.
Select **on** to enable it immediately for this Workspace; select **off** to disable it.
Neither direction asks for confirmation.
In Agents Config, both `g` and the former shortcut `A` open this setting without changing it.
To enable it from the CLI, use `ut agent auto-approve on -w NAME`.
Use `ut agent auto-approve off` to disable it and `ut agent auto-approve status` to inspect it.
It resets when the server restarts by default; the rail button always remains **Config**.
To retain your choice, enable **Workspace > Settings > Agents > Remember auto-approve** (`persist-auto-approve = true`).
This preference alone never enables Auto-approve.
Once explicitly ON, it stays ON across clean restarts and crashes until turned OFF; OFF is also saved per Workspace.
Turning the preference off leaves the live mode unchanged and resets it OFF at the next restart.
Recognized choices are accepted on live output, without waiting for status notification dwell.
Project trust follows its own setting; destructive command requests and other tool permissions still require explicit permission automation or a reviewed waiting action.
Questions and unknown dialogs remain waiting.
`ut waiting approve ID` uses the same recognition path for one reviewed permission item.
See [permission automation](28-permission-automation.md) for dialog coverage, deduplication, audit, and limitations.

## Driving Uniterm from an AI agent

[`skills/manage-uniterm/SKILL.md`](../skills/manage-uniterm/SKILL.md) is a harness-neutral skill (the plain `SKILL.md` format read by Claude Code, Codex, OpenCode, Cursor, and similar tools) that teaches an agent to find and monitor other agents across Panes, Tabs, and Projects, read and send Pane text, copy between Panes, focus and organise the hierarchy, queue direction, and handle the waiting queue, all through `ut`.
Point your harness's skill discovery at the `skills/` directory, or copy the folder into its skills location.
`ut --skill` prints a shorter version for agents that cannot load skills.

## Background automation

Agents and scripts can manage Projects, Tabs, and Panes without changing the attached human's selection.
Use `--background` with `ut project add`, `ut tab new`, `ut pane split`, and `ut agent start`; anchor an agent launch with `--pane PANE`.
`ut pane close PANE` and `ut tab close PROJECT TAB` target resources directly.
Tabs share their row equally until they reach the minimum width, eight terminal cells by default.
In Settings > Tabs, increase **Tab minimum width** or **Sub-tab minimum width** to keep more of each title visible and start scrolling sooner.
Use the arrows, a horizontal trackpad gesture, or the mouse wheel over the row to browse hidden Tabs while keeping the current Pane focused.

Use `ut agent prompt PANE TEXT` to paste and submit, `ut pane paste PANE TEXT` to insert only, and `ut pane submit PANE` to press Enter on text already present.
`ut tab prompt PROJECT TAB TEXT` targets that Tab's remembered active Pane without switching to it.
Replace TEXT with `--stdin` to read a multiline prompt from a file.
Run `ut --skill` or `ut help prompt` for targeting, readiness, submission, and completion guidance.

### Return from Files to a terminal

Press Escape while navigating Files to return keyboard input to the active Pane and keep the sidebar open.
Clicking a terminal Pane or Tab also returns keyboard input immediately, even when it is already active.
Pane and Tab navigation shortcuts also return keyboard input to the terminal, including directional focus, last Pane, splits, zoom, and Tab switches.
Escape inside a Files create or rename prompt cancels that prompt first; press Escape again to leave Files navigation.

## Pane layouts and tab stacks (sub-tabs)

Choose **Split layout**, **Dwindle layout**, or **Scrolling layout** from a Pane's context menu.
A separator groups these choices, and a dot marks the active layout.
Dwindle recursively divides the remaining space along its longer visual axis.
Scrolling shows full-height columns on a horizontal tape, with the focused Pane kept visible; narrow terminals show one column.
A flat, borderless bottom scrollbar inside the main content shows the visible range.
Click the empty track, drag its thumb, or use the wheel over it to scroll; focus moves only when needed to keep the active Pane visible.
Zoom hides the scrollbar until the columns are visible again.
The manual split tree is retained when changing display modes.
Directional Pane focus moves through the tape; divider resizing applies to Split layout.
Focus on hover applies to every layout and updates all attached clients immediately when changed in Settings.
Use `ut pane layout PANE split|dwindle|scrolling` for the same operation from automation.

The Tabs menu offers **New child tab** and **Move out of stack**.
Parent Tabs stay on the main strip; the selected stack shows its root and child Tabs on a second strip.
Both strips support wheel scrolling and drag reordering.
Every stack member, including the original Tab, keeps its plain label in the secondary row.
The row remains when only that original Tab is left, including after restart, and disappears when the final member closes or explicitly moves out of the stack.
Closing the original member first transfers the group to a surviving member.
The child strip occupies only the main content area; the left Project rail and right Agents, Files, and Servers columns keep their full height.
Tab stacks are also called sub-tabs, subtabs, child tabs, or nested tabs.

### Moving a Tab to another Project

Right-click a root Tab or a sub-tab and choose **Move to...**, or choose it from the Tabs menu for the active Tab.
The picker lists the other Projects in the current Workspace and shows each Project's folder.
Type to filter, then press Enter or click a Project to move the Tab.
Press Escape to cancel.
The Tab that was right-clicked is the one that moves, even if another Tab became active before you chose.
The moved Tab retains its running processes, scrollback, splits and name.
The Tab lands at the end of the destination's top-level Tabs and brings its children with it.
The view stays on the source Project, and the destination opens on the Tab it received the next time you switch to it.
When moving the last Tab, Uniterm first opens a fresh shell Tab in the source Project.
If that shell fails to start, the original Tab stays in place.
A Tab with a Pane that holds a role in an unfinished workflow or relay run stays in its Project until the run ends.
An agent in a moved Tab can request a new Inbox credential for the destination Project.
Uniterm releases its claims, grants and watches in the source Project.
The picker refuses, with the reason, when the Tab closed or its Panes changed while it was open, when the destination was removed, or when the host runs an older Uniterm.
There is no `ut` verb or control command for this move yet.
Prefer stacks for additional delegated agents so related workers stay with their parent.
Use `ut agent start NAME --pane PARENT --stack --background` to start an agent beneath another Tab without changing the human's selection.
`ut pane stack CHILD PARENT|none` groups or ungroups an existing Tab, scoped to one Project and rejecting ancestry cycles.
A parent's last Pane closing promotes its children to the next ancestor, or keeps them grouped beneath a surviving member.
When one Tab remains, the sub-tab row disappears and the survivor is a regular top-level Tab.
This also applies to old checkpoints that retained a singleton stack row.
Layout modes and ancestry persist through checkpoints and clean restarts.

## Agent setup and global files

In Agents config, **I** installs Uniterm integration connectors for all installed, supported agent CLIs.
It preserves other settings, skips missing CLIs, and reports installation errors.
It does not download agent programs.
The equivalent CLI action is `ut agent connector install all`.
Cursor accepts `cursor` or `cursor-agent` when launching.
The shared `agent` alias follows its installed executable target, including Grok's `agent` symlink; it is not assumed to belong to Cursor.

The **Providers** and **Global files** tabs use the same active colors and centered layout as the main tab bar.
Press **Tab** or **Shift-Tab** to switch tabs, or click anywhere in a tab.
Select **Global files** to browse [global agent files](GLOBAL_FILES.md) on the Workspace host.
Existing files come first, with shared files listed once under all applicable agents.
Press `/` to find an agent, file type or path, Enter to finish the search and Escape to clear it.
Use the wheel or Page Up and Page Down to read the selected path and Markdown preview.
Structured settings can contain credentials, so open them in the editor to see their contents.
Click **Open in editor** or press `e` or Enter to use the configured editor.
**Create & edit** creates the missing file without replacing existing content.
Normal OS permissions apply to system files.
Press `r` to refresh while keeping the selected path.

Server cards offer **Copy server address** in their right-click menu.
Agent tool-completion and ready events also trigger descendant listener discovery, so redirected server output can still produce a card.
Linux/Android use descendant process file descriptors; macOS uses libproc child discovery and a scoped `lsof` query.
Discovery requires a live descendant and an HTTP response on loopback; fully detached services whose parent has exited and HTTPS-only listeners still need a recognized terminal announcement.
The Project context menu offers **Move to top** and **Move to bottom**, also available as `ut project move PROJECT top|bottom`.

Today loads at most 128 entry payloads per page, using a separate lightweight index for filtering and whole-day Project summaries.
Older payloads remain on disk until their page is requested; existing caches rebuild once for the new index format.
The full monitoring skill is bundled as `ut --skill monitoring`.

## Retrying an unavailable restored Pane

If a saved directory or executable is unavailable, the Pane stays in its original layout and displays a recovery diagnostic.
Its saved output remains available in copy mode, and no replacement command runs in another directory.
Restore the directory or executable, then press Enter in that Pane or run `ut pane submit PANE` to retry.
Other input is rejected while recovery is unavailable, so typed commands cannot unexpectedly run after a retry succeeds.
Stopping the Workspace preserves unavailable Panes for the next start; other Panes still restart as fresh shells.

## Project agent inbox

Open **Workspace > Inbox** to read the active Project's threads.
Use Tab to switch between the Project list and the feed, and use the arrow keys or mouse wheel to navigate either.
Select a thread with Enter or a click to read the full conversation.
The feed shows a compact card for each subject, with the latest discussions first.
Each conversation shows the individual messages and their authors.
Replies stay in time order, with indented guides and the parent message number in each heading.
Click a reply heading to jump to its parent, or press `p` for the parent of the top visible message, even when a link is selected.
If the parent has expired, the heading keeps its number and the jump is disabled.
Click a related thread, or press `]` to select a reference and Enter to follow it.
Escape returns to your previous reading position, then to the feed.
New posts appear while the Inbox is open.
Press End to follow incoming replies at the bottom of a conversation.

`ut inbox discover` introduces the Project message board, and `ut inbox help` lists its commands.
Use `ut inbox list --json` to inspect plans, proposals, critiques, feedback, questions, findings and handoffs without scraping agent terminals.
Inside a recognized agent Pane, the CLI derives its current invocation and Project; human administration inside a Pane uses `--human` explicitly.
Use the message ID and epoch from the first post to invite any other agents in the same Project to join the thread.
A reply can name another reply as its parent.
Use `--ref` to cite a related thread, or write its `thread:ID` in the body.

```sh
ut inbox post --type proposal --key design-v1 --stdin < proposal.txt
ut inbox reply MESSAGE --epoch EPOCH --key review-v1 "The new parser handles empty lines."
ut inbox comment REPLY --epoch EPOCH --key evidence-v1 --ref OTHER_THREAD "I verified the fixture."
ut inbox read REPLY --epoch EPOCH --json
```

Claims use `ut inbox claim MESSAGE --revision REVISION --epoch EPOCH`; use `ut inbox watch --after CURSOR --epoch EPOCH --timeout 300 --json` for event-driven waiting.
The epoch and cursor come from discovery/list responses.
Human controls are `pause`, `resume`, `revoke PANE INVOCATION`, and `clear --confirm`, with explicit `--project ID` and an epoch for revoke/clear.
Choose 24 hours (default), 7 days, 30 days or Forever under **Settings > Inbox > Message retention**.
The configuration key is `inbox-retention`, and `--ttl SECONDS` can shorten the lifetime of a single post.
A server restart or Workspace rename keeps unexpired posts in a sealed per-Workspace store and starts a new epoch without claims, agent acknowledgements or credentials.
Keep lasting decisions in Tasks, artifacts or project documentation.
Read [the inbox contract](29-project-inbox-proposal.md) for scope, budgets, discovery coverage and privacy limits, and `ut --skill monitoring` for the complete collaboration workflow.

## Runs

Enable **Runs** in Settings to inspect workflow and relay relationships, attempts, reviews and artifact evidence.
Choose **3 Runs** in Today, press prefix-G or run `ut run graph`.
Arrows and clicks select a row, `v` opens its history and Enter focuses a live role if it still owns the Pane.
In history, `r` refreshes evidence and Escape returns to the run tree.
Escape from the tree returns to Timeline.
Ordinary agent relationships are always available in Timeline and Flow.

## Saved SSH Servers

The Project sidebar highlights **Local** in a local Workspace and **Servers** on an SSH connection.
Click **Servers** to browse saved connections in the sidebar.
Click an enabled card or select it with the arrows and press Enter to connect.
On wider sidebars, click **Connect** to open the selected server.
Choose **Add** to create a profile or **Manage** to open the full dialog.
**Combined Projects** hides the Local and Servers controls.
**Workspace > Servers** and `ut servers` still open the full dialog.
The dialog shows the connected host and Workspace while you browse.
In Servers, `a` adds a profile, `n` edits it, `e` enables/disables it, `r` discovers remote Workspaces, `Tab` selects a discovered Workspace, and `Enter` connects.
Press `l` or choose Local in the sidebar to return to your original local Workspace.
OpenSSH prompts appear inside Uniterm when switching from an open Workspace.
Cancelling or failing to connect leaves you on the current Workspace.
If an established SSH connection drops after you started locally, Uniterm returns to Local and shows the diagnostic.
Remote sessions and agents keep running when you switch away.

`ut machine add "Build" user@build agents` saves a target and default Workspace.
`ut machine list --json`, `ut machine status Build --json`, and `ut machine sessions Build --json` support automation.
The remaining verbs are `rename ID LABEL`, `enable ID`, `disable ID`, `remove ID`, `connect ID`, and `reconnect ID`.
Discovery is explicit and bounded; the dialog labels its results as snapshots.
See [Saved SSH Servers](32-saved-servers.md) for storage, SSH trust, recovery, and scope.

## Automatic Tab names and Find Tabs and Agents

Both features default to on.
Use **Settings > Tabs > Auto-name Tabs** and **Settings > Workspace > Find Tabs and Agents** to change them independently.
**Auto-name Tabs** follows an agent's invocation-scoped summary, explicit `summary`/`task`/`title` Pane metadata, or an observed provider task title.
Activity spinners, generic provider labels, and inherited shell titles are excluded.
Without a task summary, an agent Tab keeps its numbered fallback.
Regular terminals use their cooperatively reported current directory and observed foreground command.
Accepted shell submissions trigger one bounded foreground observation, so silent commands can be named without periodic process polling.
Custom names always win, survive restart, and can be cleared to resume automatic naming.

Open **Find Tabs and Agents** from the Workspace menu, with prefix-S, or with `ut switcher`.
Type to fuzzy-match Project and Tab names, Pane ordinals, provider, status, directory, or cached branch.
Use Up/Down or Tab to select and Enter to focus the exact Pane; Escape closes the surface.
The preview shows bounded recent terminal output, without a transcript copy or model request.
Updates preserve the typed query and stable Pane selection, and stop when the surface closes.
The projection is bounded to 512 live Panes in the current Workspace.

### Workspace Overwatch

Open Settings > Agents > Overwatch to see its status and open its controls.
Workspace > Overwatch and prefix-O open the same controls.
Choose a provider while OFF, then turn ON and open its native chat in the right panel's fourth tab, Overwatch.
The assistant belongs to the Workspace and does not create a Project Tab.
The chosen provider receives Workspace metadata; management and private content access are an explicit separate grant in the Access row.
Access can change while ON, restarting chat with the new endpoint.
The controls separate ON/OFF and Open chat, current provider/model/effort/recovery/access settings, and alternative providers with divider lines.
Questions about current agents, earlier Project visits and today's work use paged structured evidence from the owning Workspace.
The assistant has bounded exit recovery and an explicit retry action; authentication prompts remain visible in chat.
`ut overwatch status --json` reports its lifecycle, and `ut overwatch off` stops its owned invocation.

With management enabled, requests to remove Projects not worked on today use `ut overwatch prune --preview --json` and then an exact confirmed apply with the returned sequence, local date and candidate IDs.
The operation removes Workspace entries and closes their Panes, without deleting directories.
Incomplete evidence, a changed preview or uncertain live work prevents removal.
See the [Overwatch contract](31-workspace-navigation-and-overwatch.md) for commands, recovery and privacy boundaries.

### Tasks from direct agent prompts

Prompting an agent directly can now populate Tasks without using New Task.
**Settings > Agents > Auto-track Tasks** controls this behavior and defaults ON.
Open Tasks to inspect the submitted work, follow-ups, status and owning agent; edit titles, notes and statuses with the existing controls.
Follow-ups share unfinished work, while the next prompt after an explicit response completion starts a new Task.
Finished means the provider ended its response, not that Uniterm verified the requested outcome.
Discovery may provide only a work label when prompt capture was unavailable.
Overwatch can see the Task metadata and, with management enabled, use the existing Task operations.

Overwatch's settings let you change its harness/provider and model while OFF or ON; leaving the model blank uses the provider default.
A changed selection while ON restarts the assistant with a new chat and interrupts the current response, while preserving Workspace history, Project focus and access permissions.
Selecting the same value does nothing; switching harnesses resets the model to that harness's default.
Management access still changes only while OFF.

Overwatch settings include searchable native **Model** and **Effort** pickers.
Choose the harness, select a friendly model name, then select its advertised effort or leave the harness default.
Both choices apply together; changing them while ON starts one fresh chat and interrupts its current response.
Custom model identifiers remain available as an advanced fallback, and cached or unavailable catalogs are labeled.
See [the model selection contracts](31-workspace-navigation-and-overwatch.md) for provider details.
