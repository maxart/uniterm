# Configuring Uniterm

The config file, the bundled themes, and the provider detection manifests.
The Settings modal (`Ctrl-A g`, see [USAGE.md](USAGE.md)) edits the same file and preserves anything it does not own.

Uniterm reads a Ghostty-style `key = value` config from `~/.config/uniterm/uniterm.conf`.
Unknown keys are ignored, so it is forgiving.

```ini
# ~/.config/uniterm/uniterm.conf
prefix = C-a               # the prefix key (e.g. C-a, C-b)
status = on                # show the status line
status-position = top      # top | bottom
inbox-retention = 24h # 24h | 7d | 30d | forever
tab-min-width = 8           # 4 to 80 terminal cells for main Project Tabs
sub-tab-min-width = 8       # 4 to 80 terminal cells for stack tabs
tab-label-alignment = center # left | center | right; main Project Tabs and stack tabs
scrollback-limit = 10000
theme = uniterm-dark       # select any bundled semantic theme
follow-omarchy-theme = false # opt in only on an Omarchy Workspace host
sidebar = true
sidebar-width = 24         # 16..40; responsive at runtime
combined-projects = false  # list Projects of visited and refreshed saved Servers in the rail
file-sidebar = true        # legacy name: show the right Observatory rail
file-sidebar-width = 36    # Observatory/Files/Web/Overwatch width, 22..52; drag its left border
notification-delivery = uniterm  # off | uniterm | terminal | system
notify-completion = false  # also notify when an agent becomes idle
notification-sound = bell  # off | bell | chime | file
notification-sound-file =  # audio file used when notification-sound = file
focus-follows-mouse = false
freeze-on-select = false   # hold the screen still while selecting; a drag selects even in apps that take the mouse
copy-on-select = true      # copy a drag selection to the clipboard on release
confirm-close = true
restore = true             # resurrect a saved Workspace on start (alias: autosave)
auto-trust-projects = true # accept only trust dialogs showing the exact owning Project root
persist-auto-approve = false # opt in to keeping each Workspace's last ON/OFF choice
```

On Omarchy hosts, `follow-omarchy-theme = true` follows the active OS palette through native filesystem events.
Settings > Theme exposes the switch below the existing preview only when `/etc/os-release` identifies Omarchy; it has no effect on other hosts.
The manual theme remains the saved fallback, explicit status-color overrides still apply, and selecting a manual theme disables following.
Remote clients inherit the Omarchy host's palette.
A source error keeps the last valid palette and appears in Settings.
See [Omarchy theme following](33-omarchy-theme-following.md) for paths, failure handling and performance evidence.

Bundled semantic themes are Uniterm dark/light, Catppuccin, Tokyo Night, Dracula, Nord, Gruvbox dark/light, Solarized dark/light, Kanagawa, and Rose Pine.
The same Settings control also includes 178 [Omarchy palettes](../themes/omarchy/README.md): all 22 upstream themes, 145 of 146 community gallery themes, and 11 local additions captured on 2026-10-01.
Use `omarchy-*`, `omarchy-community-*`, or `omarchy-local-*` names from the [full catalog](../themes/omarchy/CATALOG.md), for example `theme = omarchy-local-minimal` for the user's Felix-derived Minimal theme.
Gruvu and the local Aether theme are intentionally excluded; theme selection uses bundled data without network access or desktop configuration changes.
Theme roles style the top bar, Tabs, borders, and client dialogs, including a surface-blended secondary accent for buttons that keeps the active Tab and Project visually dominant.
The sidebar and application canvas retain terminal-native colours, and child application colours are never dimmed or recoloured for focus.

Local agent providers can be added or overridden without rebuilding, and a valid atomic replacement hot-reloads on the Tokio runtime:

```json
{
  "schema_version": 1,
  "manifest_version": "my-team-1",
  "providers": [{
    "id": "my-agent",
    "executable_aliases": ["my-agent"],
    "capabilities": ["process", "screen"],
    "rules": [{
      "id": "screen.permission",
      "evidence": "screen",
      "status": "permission",
      "pattern": "approval required",
      "confidence": 95,
      "dwell_ms": 5000
    }]
  }]
}
```

Save that document as `$XDG_CONFIG_HOME/uniterm/providers.json` (normally `~/.config/uniterm/providers.json`).
Validate it offline with `ut agent manifests validate PATH`.
The complete schema, source precedence, verified cache, last-known-good, and reload contract is in [`22-provider-detection-manifests.md`](22-provider-detection-manifests.md).

## Delegated answering

`ut delegate arm PANE` adds per-invocation scope to the existing [Auto-approve pipeline](28-permission-automation.md).
The arm captures this budget at authorization time:

```ini
delegation-max-answers-per-hour = 30 # 1..240, default 30
```

Only accepted submissions count; navigation and failed writes do not.
The final allowed submission revokes the arm, and explicit re-arm is required to resume it.
Workspace Auto-approve does not bypass a Pane arm's budget or an explicit Pane disarm.
Selecting Auto-approve **off** clears all arms, including when the Workspace switch was already off.
Pane arms never persist across restart.
Workspace mode resets unless the explicit Remember auto-approve preference is enabled.
The unreleased `delegation-auto-arm` and retired `delegation-allow` keys are diagnosed as unknown keys and cannot enable automation.

### Runs

`run-graph = false` hides the optional workflow and relay evidence view by default.
Timeline and Flow always show ordinary agents and recorded child relationships.
Enable **Runs** in Workspace Settings or set `run-graph = true` to use Today > Runs, prefix-G or `ut run graph`.
The view refreshes on Workspace changes and requests historical evidence when its inspector opens.

### Project Tab widths

Under **Settings > Tabs**, set **Tab minimum width** for main Project Tabs and **Sub-tab minimum width** for the second row of a stack.
Each accepts 4 through 80 terminal cells and defaults to 8.
For example, `tab-min-width = 24` shows longer main Tab names before horizontal scrolling begins.
A single Tab fills the available space even on a terminal narrower than its minimum.

### Project Tab label alignment

Choose **Left**, **Center**, or **Right** under **Settings > Tabs > Tab label alignment**.
`tab-label-alignment = center` is the default for the main center-area Project Tabs and their stack/sub-tabs.
The choice is saved in the same config file and applies immediately to attached clients.
Labels use terminal display-cell widths, preserve whole graphemes, and end clipped text with an ellipsis.
Each main Tab and sub-tab at least five cells wide leaves one cell clear on both sides of the label.
Adjacent long titles therefore have a two-cell gap, even when clipped.
Tab sizes, click targets, and plus buttons stay fixed.
Local/Servers, Observatory and Today selector labels, and the Workspace button keep their existing presentation.

### Tab names and Find Tabs and Agents

**Auto-name Tabs** is on by default (`auto-tab-names = true`) and follows an agent's observed task summary, or the directory and foreground command of a regular terminal.
A custom Tab name always takes precedence; clearing it resumes automatic naming.
**Find Tabs and Agents** is also on by default (`switcher-enabled = true`).
Open it from the Workspace menu, with prefix-S, or with `ut switcher`.
You can turn them off independently under **Settings > Tabs > Auto-name Tabs** and **Settings > Workspace > Find Tabs and Agents**.
The configurable binding action is `switcher`.
Neither option starts a periodic process or filesystem scan.

## Auto-approve restart preference

**Workspace > Settings > Agents > Remember auto-approve** saves `persist-auto-approve` in the machine configuration.
It is off by default, so each Workspace resets Auto-approve to OFF when its server restarts.
With this preference on, each Workspace restores its own last ON or OFF choice from its durable event log, including clean restarts, crashes, and history compaction.
ON stays on until explicitly turned off; OFF stays off.
Changing this preference does not enable or disable the current mode.
Turning the preference off restores the default OFF behavior at the next restart.
It is independent of `restore`, which controls terminal session recovery.
The preference is machine-wide; authorization is Workspace-specific and is never copied to a new or different Workspace.
`ut agent auto-approve status` reports both the current Workspace mode and restart behavior.

### Automatic direct Tasks

`auto-track-tasks = true` enables capture of accepted direct agent prompts in Tasks; it is ON by default and appears under Settings > Agents.
Follow-ups join unfinished work, and explicit response-end observations finish a Task without asserting verified success.
Idle never finishes work; manual status edits take precedence.
Prompt capture is bounded and uses the existing Workspace event log.
Turn this off to stop capture and automatic status changes while keeping existing records.
See [direct work in Tasks](31-workspace-navigation-and-overwatch.md#direct-work-in-tasks) for discovery and retention limits.

### Project directory trust

**Workspace > Settings > Agents > Auto-trust Projects** controls `auto-trust-projects`, default `true`.
This is independent of tool Auto-approve, its restart preference, and Pane delegation.
It accepts only complete bundled-provider trust dialogs showing the exact absolute owning Project root.
Missing, ambiguous, parent, unrelated, truncated, relative, or differently spelled paths remain manual.
Turning it OFF blocks automatic trust even while Auto-approve is ON; explicit waiting approval remains available.
The preference is saved in machine configuration and takes effect immediately for all clients attached to the current Workspace.
Other running Workspace servers load their own preference at startup.
