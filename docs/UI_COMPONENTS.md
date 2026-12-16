# UI components: instructions for agents

Read this guide before changing any Uniterm UI, alongside [AGENTS.md](../AGENTS.md).
Choose an existing component before editing a view.
Extend that component when a new host needs another capability, and update all affected hosts and their tests in the same change.
Do not copy a view's painting code and adjust its colors, spacing, or labels to create another implementation of the same component.
Keep this inventory current whenever a component or its reuse contract changes.
The code owns the implementation; [STATUS.md](STATUS.md) owns capability status and validation results.

Use the shared `LineInput` for Workspace creation and renaming.
When editing shrinks the centered dialog, composite the new bounds over a fresh background frame so the previous border and footer disappear together.
For creation, retain the entered name on validation or startup failure and show the bounded error beneath it.
Only switch attachments once the chosen host reports the new Workspace ready.

## Choose the right host

| Surface being changed | Owner | Required approach |
|---|---|---|
| Pane content, main tabs, sidebars, native context menus, Today and Runs | `uniterm-server` | Synchronous native cells/ANSI, shared geometry, damage-driven output |
| Settings, command palettes, client menus and floating dialogs | `uniterm-client` | Existing modal, palette, menu and Settings components |
| Menu definitions, settings values and domain state | `uniterm-core` | Pure data and logic; no renderer, toolkit, async runtime or I/O |
| Settings, commands and snapshots crossing client/server or runtime boundaries | `uniterm-proto` | Existing typed vocabulary and compatibility discipline |

Do not introduce ratatui into server-rendered surfaces.
Client UI abstractions stay in the client; a server view must not import a client widget to get its appearance.
Use shared semantic theme values and the appropriate native rendering component instead.

When an attach client opens a menu, compose it after the complete batch of underlying terminal updates.
A mouse press uses the current terminal dimensions even if a resize notification is still in transit.

## Component inventory

Paths below are repository-relative.
The two files named `chrome.rs` have different responsibilities: `uniterm-server/src/chrome.rs` owns reusable geometry and small rendering primitives; `uniterm-server/src/server/chrome.rs` connects them to Workspace state and shared panel painting.

| Need | Component and source | Reuse contract |
|---|---|---|
| Main Project Tab bar, overflow and plus button | `TabBarLayout`, `tab_bar_layout` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs); `Server::tab_bar_layout`, `draw_status` in [Workspace chrome](../crates/uniterm-server/src/server/chrome.rs) | Paint and click the same `TabSlot` rectangles; preserve scroll controls, stable Tab targets and the plus slot |
| Root and stack/sub-tab label alignment | `project_tab_label` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs); [stack tabs](../crates/uniterm-server/src/server/tab_stacks.rs) | Both use `Config::tab_label_alignment`; Center is the default; fitting changes text placement inside the existing rectangle |
| View selectors: Local/Servers, right-panel tabs, Timeline/Flow | `tab_strip_slots`, `tab_strip_cell`, `tab_strip_style`, `tab_strip_label`, `render_tab_strip` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs) | One geometry and style vocabulary; ANSI hosts use the renderer, Grid hosts use its cell styles and label fitting; selectors keep centered labels independently of Project Tab alignment |
| Finite marquee for a clipped selector label | `TabLabelReveal` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs); attachment host in [sidebar labels](../crates/uniterm-server/src/server/sidebar_labels.rs) | Reuse `new`, `deadline`, `advance`, `offset`, `text` and `finish`; hosts supply identity, unchanged rectangles, attention, cancellation and damage delivery, never a second timer policy |
| Right-panel frame, heading and content bounds | `RightPanelLayout` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs); `RightPanelChrome` and `Server::right_panel_layout` in [Workspace chrome](../crates/uniterm-server/src/server/chrome.rs) | Agents, Files, Web and Overwatch share blank/header/blank spacing, heading style and vertical border; footer height determines the content rectangle |
| Right-panel footer divider and buttons | `RightPanelLayout::footer_buttons`, `RightPanelChrome::footer_divider`, `footer_button` | Reuse footer rectangles for both rendering and clicks; use the existing centered button fitting, foreground, background and bold attributes |
| Resizable Project and right-panel edges | `sidebar_divider`, `RightPanelLayout::divider` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs); [sidebar resize capture](../crates/uniterm-server/src/server/sidebar_resize.rs) | Paint and hit-test the same one-cell edge; capture the initiating attachment across content boundaries, apply Settings width semantics, and save once on release or cancellation |
| Saved Servers picker | `machine_navigation_click` in [Workspace chrome](../crates/uniterm-server/src/server/chrome.rs), `MachinesView` in [client rail](../crates/uniterm-client/src/machines/rail.rs) | The host supplies the selected native tab strip, Local hit rectangle, complete `machine_cards` text rectangles and footer controls in a `MachineNavigation` trailer. The client keeps the catalog and connection actions local and falls back to the full dialog on resize. |
| Combined Projects rail (opt-in) | `Rail`, `CombinedProjectsState`, `ResolvedBadge`, `sidebar_project_item`, `client_project_slots`, `draw_sidebar_for` in [Workspace chrome](../crates/uniterm-server/src/server/chrome.rs); the client projection in [combined.rs](../crates/uniterm-client/src/combined.rs) | Same `project_card_slots` geometry as ordinary cards, per attachment; badge styles are resolved when a rail or the theme changes, never per repaint; every card carries a text host label; external cards are click-only and never a local Project target |
| Project cards and fractional vertical padding | `project_card_slots`, `CardSlot`, `card_at` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs); `draw_sidebar` in [Workspace chrome](../crates/uniterm-server/src/server/chrome.rs) | Item padding participates in scrolling and hits, including the final item; preserve half-block glyphs and effective background fills |
| Agent and Web list cards | `card_slots`, `CardSlot`, `card_at`; `observatory_agent_slots`, `observatory_web_slots` | Layout from the shared panel content bounds; never recalculate item row numbers in mouse handlers |
| Scrolling-layout indicator | `ScrollbarLayout` in [server chrome primitives](../crates/uniterm-server/src/chrome.rs) | Rendering, dragging and content reservation use the same track/thumb rectangles |
| Timeline, Flow and Runs content | `row_text`, `put`, `panel`, `detail_lines`, `apply_grid` in [Today](../crates/uniterm-server/src/server/today.rs) | Shared sanitized, display-cell-aware composition and grid comparison; unchanged content produces no damage |
| Today loading content | `LoadingDay::paint` in [Today](../crates/uniterm-server/src/server/today.rs) | Keep the shared selectors visible during reads, clip live and recent rows to the content rectangle, and enable historical row actions when the authoritative page arrives |
| Compact tree rows and selected-item dock | `regions`, `TraceRow`, `trace_row`, `Inspector`, `inspector` in [Graph presentation](../crates/uniterm-server/src/server/today/graph/presentation.rs) | Timeline and Runs share density, ancestry rails, state markers, clipping, selected-path styling and fixed inspector anchors |
| Workspace-owned terminal in a panel | `overwatch_rect`, `visible_pane_rect`, `input_pane`, `resize_overwatch` in [Overwatch](../crates/uniterm-server/src/server/overwatch.rs) | Use the shared panel content rectangle for PTY size, output, cursor, copy and mouse; the service Pane has no fabricated Project or Tab |
| Command dropdowns and their sections | `Menu`, `MenuItem`, `MenuAction`, `Menu::rows` in [core menus](../crates/uniterm-core/src/menu.rs); `MenuState` in [client menus](../crates/uniterm-client/src/menu.rs) | Sections are identified by semantic actions; height, separators, scrolling, keyboard navigation and hits consume the same row model |
| Server-owned context menus | [context menu renderer](../crates/uniterm-server/src/context_menu.rs), [agent menu integration](../crates/uniterm-server/src/server/agent_menu.rs) | Extend the existing menu model and semantic dispatch; keep anchored geometry and invocation-safe targets |
| Searchable action or entity picker | `Palette`, `MenuState::custom` in [palettes](../crates/uniterm-client/src/palette.rs) and [menus](../crates/uniterm-client/src/menu.rs) | Reuse filtering, selection, scrolling, empty states and keyboard/pointer behavior |
| Floating dialog and two-column list modal | `Overlay`, `OverlayRowStyle`, `modal_rect`, `render_list_modal`, `render_tabbed_list_modal`, `modal_hit` in [overlays](../crates/uniterm-client/src/overlay.rs) | Start each floating surface with `begin_floating_surface` so its paint hides the hardware cursor and draws the shared shadow; use shared borders, padding, semantic rows, list viewport and hit geometry |
| Tasks status lanes | `render_modal_frame` in [overlays](../crates/uniterm-client/src/overlay.rs) and [Task board](../crates/uniterm-client/src/taskview/board.rs) | Use the shared frame, card styles, `elide` and wrapped footer. The board maps status lanes to query indices for painting, clicks, wheel input and arrows. Keep page counts separate from the total and fit the detail panel below whole cards. |
| Search field, modal list and command footer | `search_composer`, `nav_list`, `footer_text`, `footer_spans` in [overlays](../crates/uniterm-client/src/overlay.rs) | Keep key hints, click spans and visible text consistent; do not embed custom ANSI in domain labels |
| Persistent user preference | `SettingsView`, `Field`, `Kind`, `SECTIONS` in [Settings](../crates/uniterm-client/src/settings.rs); [Config](../crates/uniterm-core/src/config.rs); `SettingsPatch` / `SettingsSnapshot` in [protocol](../crates/uniterm-proto/src/lib.rs); `Server::apply_settings` | Use the existing choice/toggle/input control and authoritative save/reply path; synchronize initial attach and live replies |
| Theme and semantic colors | `Theme` in [configuration](../crates/uniterm-core/src/config.rs), `ui_theme` / `OverlayRowStyle` in [overlays](../crates/uniterm-client/src/overlay.rs) | Select semantic foreground, muted, divider, surface, accent, success, warning and error roles; add a reusable semantic role if needed |

## Right-panel rules

Use `Server::right_panel_layout(footer_rows)` to derive the outer panel, content and footer rectangles.
Agents, Web and Overwatch use a two-row footer; Files reserves its existing three-row status/footer region.
Web uses one full-width Refresh button; its card viewport ends above the shared footer divider.
Use `RightPanelChrome::frame`, `heading`, `row`, `footer_divider` and `footer_button` to paint those parts.
Header controls use `heading_row()` rather than a second copy of the heading offset.
Footer actions use `footer_buttons()` rather than a separate last-row click rule.
The Overwatch tab appears only while Overwatch is ON, including startup, recovery and attention states.
Turning it OFF removes the tab and returns an active Overwatch panel to Agents; Files and Web selections stay selected.
Derive selector labels, geometry, selected position and clicks from the same visible-tab list; hidden state updates must not repaint another panel.

Paint each occupied sidebar row once, including its padding and border, so fragmented writes preserve the old contents until their replacements arrive.
`RightPanelChrome::frame` owns only unused header rows and the footer border.
Use `card_gaps` or `blank_rows` for unused content and `heading_with_control` for headings that share a row with a button.
Pane separators belong to layout painting and start with a fresh rendition.
A chrome update leaves them in place, and a dismissed notification restores only the covered divider segments.

An embedded terminal owns its content cells.
On a chrome-only update, preserve those cells and paint only the frame, heading and footer.
Do not erase the terminal and replay its whole contents merely to repaint a heading or button.
Size hidden terminal services from the same content geometry before launch so their first output is not lost to a later shrink.
Unchanged dimensions must not send another PTY resize.

Both sidebar borders are mouse drag targets over their full visible height, excluding the main tab bar.
The combined Projects rail is the same card list with other hosts' cards placed before and after the attached server's own.
Resolve an item through `sidebar_project_item` and its rectangles through `client_project_slots`, so drawing, wheel scrolling and clicks agree for each attachment; never index `self.projects` with a slot from a combined rail.
A card's first row is marker, host badge, name; its second row starts with the host label.
The badge is one grapheme of one or two cells and its width is taken from the name, never from the divider.
Scroll offset and frames belong to the attachment, so use `repaint_chrome_client` for a change only that attachment can see.
"Move to..." in the Tabs menu is the model for a context action that needs a server-resolved target and a second choice.
The server pins the right-clicked Tab (`Server::pin_tab_menu`), `MenuState::action_at` turns the item into `MoveClickedTabTo` only for a menu the server anchored, and the destination list is the shared picker (`Palette::tab_destinations`), opened at once as a cancellable pending surface (`Palette::tab_destinations_pending`) that only its own numbered offer may fill.
Do not add a second Project picker; reuse this one and its request numbering for another per-Tab destination choice.
Quick actions is the keyboard path to the same cards: `Palette::refresh_projects` takes the session's `Offer` list and labels each entry with its host, and the item's `external` host, never a bare Project id, decides where it goes.
See [Combined Projects rail](32-saved-servers.md#combined-projects-rail) for which hosts appear and how a card is selected.
`sidebar_divider` supplies the trailing Project edge and leading right-panel edge to both painters and capture.
Route captured movement before sidebar, Today, Overwatch, scrolling and central-pane mouse handling so crossing a content boundary cannot become application input.
Only the initiating attachment may move or release the capture; a shared viewport change cancels it regardless of attachment.
Focus loss, overlays, detach, input and semantic commands also end capture, keeping its last visible width.
Use `apply_sidebar_width_settings` for Settings updates and live drag previews; save only once at gesture completion.
An unchanged effective width produces no repaint, PTY resize, settings message or save, including a plain click on a responsive, capped width.
Unavailable-Pane diagnostics use the native `detail_lines` fitting through `Pane::resize_terminal`, so resizing keeps the error and final retry hint visible without changing the retained original output/profile.
An unchanged size must leave that diagnostic grid undamaged too.
Keep configured widths within 16..40 cells for Projects and 22..52 for the right panel, while reserving 40 central cells when both panels are visible or 48 without the right panel.
Responsive fitting must preserve the saved preference until the user moves the border to a different visible width.
Render padding and borders outside the terminal rectangle so terminal scrolling, cursor positioning, copying and mouse reporting cannot consume chrome cells.

Do not create a Project Tab for a Workspace service to obtain a terminal renderer.
Reuse the existing detached terminal integration and retain explicit Workspace ownership in queries and persistence.

## Tab rules

Project Tabs represent terminals and stacks; selector tabs choose views.
Keep those meanings and their settings separate.
For a context-menu rename, carry the host's Tab pin and manual name from `OpenMenu` through `MenuState` to the shared `LineInput`.
Send `RenameClickedTab` only with that target and consume the pin on the originating attachment.
Discard a stale target without substituting the active Tab.
Keep `RenameWindow` for the keyboard action and older hosts.

Use `numbered_tab_label` for both Tab rows.
The root summarizes its stack with input requests taking priority, while each sub-tab shows its own Panes.
Keep the marker and ordinal together when they fit, and reserve the Project badge width before clipping long names.
Read the same cached projection from `Server::sync_attention` for every viewer.
Changes to agent signals or Tab membership invalidate that projection.
A focused attachment can acknowledge a visible live Pane for the whole Workspace.

`tab-label-alignment` applies to root and stack Project Tabs only, with Left, Center and Right choices and Center as the default.
It must not change Local/Servers, Observatory, Today selectors, the Workspace button or footer buttons.
It must not move a Tab's hit rectangle, plus button or overflow controls.
Both rows use `project_tab_label` to reserve one inner cell per edge before clipping and alignment.
The padding inherits the full Tab style and belongs to its hit target.
Slots narrower than five cells keep the space for the ordinal and ellipsis.
Use `unpadded_label` for buttons and recovery diagnostics that own their margins.
Both Project Tab rows use `tab_bar_layout` with their own minimum width and viewport offset.
When the minimums no longer fit, `TabBarLayout::scroll_target` resolves wheel gestures and arrow clicks within the painted row.
Only complete slots share the viewport, so selecting a Tab never shifts a partial neighbor under the pointer.
On a narrow strip the arrows compact to one cell and a single visible Tab can use less than its configured minimum.

Combined Projects hides both machine tabs and their click targets, reclaiming that row for Project cards.
The local setting applies immediately while SSH attachments carry their own preference.
Otherwise the Local/Servers footer highlights the connection of the viewing attachment, including its first frame and any shared Workspace repaint.
Local and SSH viewers of the same Workspace see their own selection and their keyboard and pointer navigation goes to their own client.

Use `sidebar_content_start` for the first label in Projects, Servers and the right panel.
Servers uses `project_card_slots` to reserve the same leading and trailing half-rows as Projects.
For compatibility, `MachineRail` carries two text rows per card.
At open, extend each hit rectangle into its trailing transition if there is space before the next card or the action row.
At minimum height keep one complete card, dropping the bottom padding and then the blank above the heading as needed.
Keep the picker and selected Servers tab behind the profile editor, manager and connection errors.
Dismiss the front dialog before dismissing the picker, and discard stale geometry on an actual resize.
The saved Servers picker uses the same `footer_button_slots`, `footer_button_style` and `paint_footer_button` as the Observatory.
Keep the divider between actions and navigation, and use only the transmitted button rectangles for clicks.
At widths below 23 interior cells show Add and Manage, with Enter and enabled cards still available for connection.
Wider rails add Connect, enabled by the client only for an enabled profile.

For a new selector host, extend the shared strip's geometry or styles if necessary and exercise every existing host that uses the changed behavior.
Do not create bracketed text links, custom tab colors or independent centering arithmetic in the host.
Use the tab list's single source of truth for labels, count, ordering and pointer targets.
Selector labels reserve one display cell of padding on each side when their slot is at least three cells wide.
Truncation uses a single ellipsis inside that padded interior and never splits a grapheme.
`chrome::TabLabelReveal` owns the reusable marquee lifecycle and label fitting, independently of any panel or tab identity.
`new(label, width, now)` returns no animation for a fitting label; `deadline()` is the sole wakeup source; `advance(now)` reports a changed window; `text()` gives the padded display text; `offset()` distinguishes a reveal window from the static label; `finish()` cancels and restores the static label.
The right-panel selector uses this primitive through `server::sidebar_labels` to reveal clipped labels on hover or selection.
Each attachment gets one delayed, slow pass, a final pause, then the ordinary clipped label; movement inside the same slot does not restart it.
Only that label is repainted, using the same slot, style and fitting helpers, and normal frames preserve its current window.
Leaving, losing terminal focus, opening an overlay, detaching, resizing or hiding the selector cancels its deadline.
No deadline exists after the finite reveal completes or when the label fits.
Another selector host must retain its own target identity and attachment scope, reject stale labels or geometry, and remove the state when attention or visibility ends.
Keep a completed instance until attention leaves the target so movement within the same slot cannot rearm it.
Include its current text in ordinary repaint frames and send changed label cells through the existing supersedable render queue.
Label-only ANSI output saves and restores cursor and rendition; it must not invalidate the Pane renderer caches.
Hover reporting is independent of the focus-follows-mouse setting; the server retains that setting as the authority for changing Pane focus.

## Menu and Settings rules

Declare menu section starts by `MenuAction`, never by an item index or a count of preceding features.
Workspace About has its own section.
Detach and Close share the final session section.
Adding another feature must preserve these groups without adjusting separator offsets.
Long menus must remain reachable through the shared viewport and scrolling logic.
Group the four Project moves between the edit and management sections, with Close in its own section.
Only an anchored Project accepts bare accelerators from `MenuAction::project_key`.
The hint, key handler and pointer hit must select the same action and preserve the server-provided Project id.
Other dropdown hints include the configured prefix and hide overridden defaults.
Clip by display cells, removing the hint before shortening the label.
Route clicks and keyboard selection through `menu_dispatch::AttachUi::select` and open client surfaces through `AttachUi::present`.

Settings rail labels, arrow traversal, wheel selection and pointer hits use the field order in `SECTIONS` and skip headings and spacer rows during navigation.
Keep rail labels within 23 display cells so the marker and indentation fit.
Agents Config has one **Agent settings…** link after the providers.
Its pointer target, Enter and `g` request `SettingsTarget::Agents`, which selects Auto-approve using the fields available on the connected server.
Navigation must never submit a patch or change approval mode.
A new preference needs a default, validated input, Config parsing/serialization, a typed Settings patch/snapshot, the standard control, and a saved authoritative reply.
Choose the existing `Kind::Choice`, toggle, text or number behavior before designing a new interaction.
Reuse the shared Settings save path and update other attachments through existing messages.
For a label-only change, repaint affected chrome without resizing terminal content.
An unchanged value must not trigger new visible work.
A Settings rail click selects the field and returns focus to navigation.
Switches in the detail pane use the explicit On and Off hit regions from `approval_choice`.
Workspace Auto-approve retains its explicit Off action for revoking Pane arms.
Keep incompatible wire changes and existing enum discriminants consistent with [AGENTS.md](../AGENTS.md).

A Pane menu with move destinations shows one `Move to tab...` parent.
Use its nested menu for named Tabs, numbered Tabs, and the new Tab action.
Keyboard and pointer selection use the same destination rows, with scrolling when the list exceeds the terminal height.
A resize keeps the selected destination visible.
An attachment that presses inside the menu or clicks outside to dismiss it consumes the rest of that gesture, including when the menu covers a sidebar.

The Workspace Inbox uses the shared list modal with Project channels in the rail and a thread feed in the detail panel.
Each three-row card leads with its subject, shows the reply count and authors, and carries its thread ID, message kind and creation time in the lower border as space allows.
A visible pointer identifies the selected subject, Project or thread reference when navigating without color.
Enter or a click anywhere on a card opens the conversation.
The reader frames each post separately, preserves indentation and line breaks, wraps long lines at grapheme boundaries, and puts each distinct thread reference below the text.
The conversation header shows arrows for additional rows above or below the viewport and adds a numeric row range on wide terminals.
The reader keeps chronological order and indents replies two cells per retained parent, up to four levels, leaving at least 18 body cells before adding a guide.
The heading identifies the parent even when space forces a compact label or the parent has expired.
Only earlier messages in the open thread can be jump targets.
Click the reply heading or its elbow, or press `p` for the parent of the top visible post.
Body wrapping, footer labels and link hit testing use the same inset, so clicking a guide beside a link does nothing.
Clipped Project names in the rail end in an ellipsis.
Its lower border keeps the message kind and fits a complete UTC timestamp when space permits, shortening the date before dropping the time.
Click a reference or select it with `[` or `]` and press Enter.
Escape returns to the referring conversation at its previous scroll position.
An open Inbox updates when posts arrive or expire, keeping the selected thread and scroll position while the replacement pages load.
Escape returns to the feed, and the wheel navigates the column under the pointer.
For narrow terminals the reader supplies its fitted rectangle to the shared renderer and uses the same rectangle for hit testing.
The Inbox footer drops leading shortcuts until every displayed action fits, keeping Back or Close reachable by touch.

### Opening a folder or cloning a repository

Open Project and Clone Repository use `NewProjectView` in `crates/uniterm-client/src/projects.rs`.
The clone flow adds a repository address before the folder and Project name, retaining the same frame height, error line and footer.
At the first step, `Shift-Tab` switches between opening and cloning.
At later clone steps it returns to the previous field for correction.
The host and client validate the address with `uniterm_proto::validate_clone_url`.
Subsequent steps display the address with login details removed.
The host creates the destination inside an existing parent.
A local client also checks the chosen folder before submitting.
A remote client sends the path as typed so the host resolves `~/`.
Only opening a local folder lists directories on entry.
Clicks on the `enter`, `tab`, `shift-tab` and `esc` footer labels use `Overlay::footer_key_at` and the same handlers as keyboard input.
Arrow keys select folder suggestions.

The Settings snapshot advertises `can_clone_project`.
When the capability is unknown the client requests Settings.
An older host gets the existing open-folder workflow and the clone dialog explains the version requirement.
Use `ProjectCreated` for a normal create and `ProjectCloned` for a clone, so each reply reaches its initiating dialog.
Escape or an outside click hides an active clone, and every Project entry point can reopen it through `actions::open_project_flow`.
A hidden failure appears on reopening.
A hidden success clears the saved dialog.
The host opens the new Project in the background if the initiating terminal disconnected or another Project is active.

## Timeline, Flow and Global files

Timeline and Flow use the same day projection and `DayRow` indices.
Group each family together and highlight the selected ancestor path.
Keep source observations in the inspector and derive time marks from actual observations.
Place the shared date controls and timezone above both tabs, leaving a blank row before the strip at heights of 16 cells and up.
Use the native tab strip for Timeline and Flow and the same style and hit geometry for the optional Runs action.
The Runs tree opens directly without nested tabs.
Flow registers whole card rows for input and caches visible routes when composing the grid.
Advance only the route cells during a pulse and clear the deadline when settled or hidden.

Global files uses the Agents tab frame and the same filtered indices for keyboard navigation and pointer hits.
Keep the file's path as its identity through refresh.
Use the editor button rectangle for both its label and its click target.
Wrap paths by display width and preserve spaces.

## Text, geometry and meaning

Server/Grid `uniterm_core::Rect` coordinates are zero-based; client `overlay::Rect` coordinates are one-based.
Follow the existing mouse-coordinate conversion boundary instead of applying another offset in a widget.
Measure terminal text in display cells and preserve whole grapheme clusters.
Use the existing fitting/sanitization boundary for the host, including titles, paths, agent labels and externally supplied text.
Do not use byte length or character count as a substitute for display width.

Use terminal-default foreground/background for unfilled native regions.
Preserve explicit semantic fills in the effective background channel, including half-block padding on transparent terminals.
Do not recolor PTY output to express selection or focus; those states belong to chrome and cursor handling.

Styling must preserve the meaning of data.
An agent's idle state is not a successful outcome; an artifact's presence is not mechanical verification; a child relationship is not a task dependency.
Keep unknown, historical, missing-parent and truncated-history states visible.
Only render a folding control when it actually folds content.
Graph status and artifact information keep their reserved space at narrow widths; optional labels and context shorten first.
The selected-item dock stays fixed while the trace scrolls, and full details remain available through the existing inspector action.

Clicks, key bindings, menus, CLI actions and automation must converge on the existing semantic command path.
Do not implement a second mutation directly in a renderer or mouse handler.
Use stable identities and the owning indexes when resolving targets.

## Change and review procedure

1. Identify the host and list the existing components the change will use.
2. Read their implementations and an existing consumer, including geometry and input routing.
3. Extend a shared component when required, then migrate consumers together.
4. Test actual rendered cells and actions, including at least one existing sibling view when shared chrome changes.
5. Inspect a real Grid or terminal export at a narrow and a wide width; a hand-drawn mockup alone does not validate the implementation.
6. Update this guide when the component contract changes, and update [STATUS.md](STATUS.md) with entry points and regression tests.
7. Run the required workspace gates and the performance checks appropriate to the change.

No permission step is implied by this procedure.
Follow the user's existing authorization and complete the work.
If a genuinely different UI shape requires a new primitive, keep it in the appropriate shared component module, document why the existing primitive does not fit, and add it to this inventory.

## Regression checks

| Change | Required evidence |
|---|---|
| Shared panel or tab styling | Exact row positions, glyphs, foreground/background and attributes compared with an existing sibling host |
| Geometry, padding or scrolling | Painting and pointer actions agree at item edges, padding, final visible items, overflow controls and viewport boundaries |
| Root or stack labels | All three alignments, unchanged rectangles, clipped Unicode and combining/ZWJ sequences, plus buttons and second attach |
| Settings or menus | Keyboard and pointer behavior, persistence/authoritative replies, invalid values, long-menu reachability and semantic sections |
| Embedded terminal | First output at the correct size, unchanged-size no-op, header/footer exclusion, native mouse/cursor/copy behavior, content preserved through chrome repaint |
| Cached or event-driven view | First attach, hidden/reopened view, no-op update and zero render bytes when nothing visible changes |
| Graph | Dense and small fixtures, continuous/clipped rails, selected-path styles, dock anchors, honest status/evidence, safe focus and unchanged damage |

Use narrow and wide layouts, top and bottom status-bar positions where applicable, and a viewport where a sidebar becomes hidden.
Test state and subprocess environments must be isolated as required by AGENTS.md; never use a real Workspace as a fixture.
Useful existing starting points include [Observatory chrome tests](../crates/uniterm-server/tests/observatory_chrome.rs), [shared navigation tests](../crates/uniterm-server/tests/machines_navigation.rs), [Tab alignment tests](../crates/uniterm-server/tests/tab_label_alignment.rs), [stack tests](../crates/uniterm-server/tests/tab_stacks.rs), [Overwatch tests](../crates/uniterm-server/src/server/overwatch.rs), [Graph tests](../crates/uniterm-server/src/server/today/graph.rs), [menu tests](../crates/uniterm-core/src/menu.rs) and the [real-terminal Settings test](../crates/uniterm-cli/tests/theme_picker.rs).

The required completion gates remain:

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git diff --check
```

Also run `cargo test --workspace --release` when touching the server or CLI.
Measure new hot-path work and prove newly affected idle surfaces remain quiet; see [performance discipline](../AGENTS.md#performance-discipline) and [development checks](DEVELOPMENT.md).

## Native model and effort pickers

Overwatch model settings use `MenuState` with `Palette::custom_with_details`, sharing filtering, row previews, scrolling and pointer rectangles.
`custom_with_details` accepts a title, a source/capability notice and rows containing display text, searchable aliases, preview text and a semantic action.
Use `PalettePurpose` to identify the host explicitly rather than matching visible title text.
The picker owns its pending model/effort selection and applies one semantic `Selection` operation only after the final choice.
Explicit palette identity distinguishes settings from model and effort stages; live status broadcasts must not replace a pending picker.
Correlate metadata replies with the active request and harness, and ignore replies after cancellation or a harness change.
Render friendly labels alongside canonical identifiers; pass only identifiers to the server.
Show native supported effort choices and harness default separately, with unavailable/unsupported explanations and an explicit advanced custom fallback.
Never add per-frame discovery, a polling timer, or a second keyboard/mouse geometry implementation.

## Grouped searchable controls

`Palette::custom_grouped` assigns a semantic section to each action before filtering.
Overwatch groups lifecycle actions, current provider/model/effort/recovery/access settings, and alternative providers in that order.
`visible_rows` supplies a cached mapping of physical action and divider rows to rendering, scrolling and pointer input; keyboard selection visits only actions.
The row mapping is rebuilt only when filtering or catalog refresh changes the list, keeping scrolling and pointer lookup independent of catalog size.
Clicks on dividers and interior blank rows leave the menu open; outside clicks close it.
Filtering preserves group identity and adds one divider between surviving groups, with no leading or trailing divider.
`OverlayRowStyle::Separator` paints a full-width theme divider without embedding terminal escapes in labels.
Live refresh preserves the query and selected action, including the Access action while ON.

## Live palette updates

Settings > Theme appends Follow Omarchy theme below its existing preview only when the server snapshot reports host eligibility.
It uses the shared ON/OFF row with an optional inline label; rendering and clicks derive its row from the same preview geometry.
The `f` shortcut on Theme toggles following, while Enter still opens the existing browser.
There is no separate rail entry, and ineligible hosts retain their previous controls.
Use the full `SettingsSnapshot.effective_theme` for first attach and `ServerMessage::ThemeChanged` for subsequent palette updates.
Update the existing overlay compositor in place, preserving dialog edits, selection and cursor state.
Identical palette messages must emit no terminal bytes; with no active overlay, palette transport alone does not paint or request a full Refresh.
The real-PTY regression in `uniterm-cli/tests/theme_picker.rs` covers these contracts.

## Saved Server profile editor

Add Server and Edit Server use one compact `Overlay` with a stable minimum content width, the shared line editor and themed field, selection, and error rows.
Use `Overlay::with_wrapped_footer` for action bars that must keep complete actions reachable by touch on narrow terminals.
Use `Overlay::content_row_at` for field hits and `Overlay::footer_key_at` for actions so borders, clipped cells, and footer gaps cannot activate an input.
`Overlay::with_focused_row` keeps the selected profile, remote Workspace or diagnostic above those controls and includes its scroll offset in content hits.
The profile form maps each visible label and value row to its field for pointer focus.
When height is limited, labels and values share a row; smaller terminals show the current field, and Tab or Shift-Tab moves between all five fields.
Compact forms keep the connection and badge fields in focusable groups when they cannot fit together.
An invalid save retains the draft and focuses the relevant field.
A change in modal bounds requests a background refresh so the previous frame clears.
