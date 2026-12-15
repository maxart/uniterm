# Large Workspace recovery investigation, December 7, 2026

## Evidence from the Mac

The December 4 Activity Monitor screenshots show the original dev server at 793.1 MB real memory, 755.3 MB private memory and 3.08 to 4.88 percent CPU.
The 415.56 GB virtual address space, cumulative faults and context switches do not establish physical consumption or idle rates.
Repeated PTY masters are expected with live terminals.
The screenshots show one server process, three days before either exit.

On December 7 both server lifetimes ended just after recording a Workspace projection.
The replacement resumed 31 distinct agent Panes before it disappeared.
The surviving checkpoint and final projection contained 28 Projects, 229 Tabs and 286 Panes.
The snapshot had 51,656 rows and 3,181,461 saved cells, including 21,532 empty rows.
The surviving snapshot was 23 journal records behind the final projection.
The user subsequently reported many Panes displaying an openpty error with errno 24 and no visible progress on Enter.
That establishes descriptor exhaustion during recovery.
The December 7 Today screenshot also confirms the current server refused a checkpoint after an unrecorded journal sequence.
The screenshot shows the consequence of an earlier write failure and does not include its underlying OS error.
Neither process left an exit status or a fatal diagnostic, so attributing either historical exit to a particular failure remains an inference.

## Issues and fixes

| Issue | Change and evidence |
|---|---|
| A checkpoint alone could stop the Workspace | The published v1.2.33 source at a2df71a rejected a synthetic 286-Pane capture charged at 187,940,952 bytes with zero messages pending. Server checkpoint admission now reserves transport capacity for the journal projection and the full capture. A slow writer leaves one dirty flag. A successful or failed write releases the flight. See `slow_checkpoint_coalesces_future_saves_and_captures_current_cells_after_ack` and `a_checkpoint_larger_than_the_event_budget_follows_its_journal_prefix`. |
| Blank viewport area inflated capture memory | `Grid::capture_lines` reserves the exact trimmed cell count. Recovered Panes share immutable history across repeated saves. An off-screen deferred Pane starts with a one-cell terminal and retains its eventual PTY geometry independently. Current-format recovery decodes and compacts one Pane at a time, including when journal replay updates the hierarchy. Plaintext snapshots stream to a buffered private temporary file, then sync and rename. Protected snapshots use the existing authenticated format. |
| Wide saved history was clipped on narrower startup | `Grid::load_scrollback` reflows saved logical lines before applying the configured history limit. `wide_checkpoint_reflows_without_losing_the_right_edge_after_a_second_restore` covers widths 1, 20, 80, 375, 640 and 1,024 with text at the right edge and a wide glyph. |
| One exhausted descriptor table affected many Panes | Cold restore reserves descriptor capacity and defers background launches when capacity is scarce. Recovery placeholders need no PTY master, slave or readiness registration. Saved identities, profiles and scrollback remain available. See `low_descriptor_limit_keeps_excess_panes_whole_and_resumes_on_release`. |
| Enter could appear ineffective | The old fallback attempted a second openpty and could fail again at the same limit. The replacement path retains the Pane while it waits and retries on capacity release. Each running process with a controlling terminal still needs a real OS PTY. |
| New Tab and split could silently do nothing | The creation path discarded shell allocation errors. It now raises the soft descriptor limit when possible and otherwise creates a pending shell in the requested layout. Non-capacity errors reach the caller. See `new_tab_and_split_without_descriptors_become_pending_shells_that_resume` and `new_tab_grows_the_soft_limit_when_the_hard_limit_allows`. |
| Today showed a skipped save and `! dev` | The marker denotes a durability failure. The ordered writer keeps its journal descriptor, follows compaction and uses the existing descriptor for sync. Today retains the first append error. A later successful checkpoint or catalog save clears only its own warning. An uncommitted journal prefix keeps the previous checkpoint even on clean stop. See `journal_appends_and_syncs_at_emfile_and_follows_inode_replacement` and `clean_stop_keeps_the_last_checkpoint_after_an_event_gap`. |
| Detached failures lacked a reason | An ordinary recovery or event-loop error after binding writes one private `NAME.last-exit.json` in the state directory with a stage, PID, event cursor, last acknowledged write when known, queue counts, Pane counts and OS error information. The file contains no terminal contents. A signal or abrupt process kill can prevent this write. |
| Today, Flow and Graph appeared blank for minutes | The old day index rebuilt lifetime history after an ordinary journal compaction, parsed repeated whole-Workspace projections, and reread a day's pointer file for each query. The current surface shows live state and can show recent records before the complete result. A bounded page cache, incremental reads and lazy run projection keep navigation independent of repeated scans. See `dense_day_first_content_and_tab_latency` and [Today history](27-today-timeline.md). |

## Qualification

The release-only `mac_incident_fleet_survives_checkpoints_and_a_second_interruption` fixture uses disposable directories, inert provider executables and synthetic output.
It matches the incident counts for Projects, Tabs, Panes, saved rows, blank rows and cells.
It exercises attach, focus, input, repeated checkpoints, 31 native session resumes, abrupt interruption and a second start at a different viewport size.
The two attaches use 640 by 180 and 80 by 24 terminal cells.
The viewport sizes are measured in terminal cells.
Monitor resolution in pixels also depends on display scaling, font size and window geometry.

The incident journal, provider data and original snapshot stay on the Mac.
Linux exercises real PTYs, the ordered writer and process resource limits.
The complete debug and optimized release workspace suites passed, as did the build, formatting and warning-free all-targets Clippy checks.
The release suite used LTO disabled.
The incident double restart, PTY latency, Tasks latency and four five-minute surface budgets also passed when run explicitly.
The Apple Silicon workspace and its tests passed cross-target compilation on Linux.
Native Apple Silicon behavior and the actual December 7 process exit statuses remain unverified.

## Performance measurements

A Linux release build with 21 shell Panes ran detached and attached for 300 seconds each.
Across two runs, detached server CPU averaged 0.0033 to 0.0067 percent with 12,300 to 12,736 KiB resident.
Attached at 320 by 82 cells, the server wrote zero terminal bytes while idle with 12,976 to 13,296 KiB resident.
Attached CPU was 0.0100 percent in the first run and below the measurement resolution in the final run.
Input echo p95 was 0.96 and 1.02 ms across 40 samples per run.
The release Tasks fixture measured 8.58 ms p95 with two renderers, two subscriptions and 128 saved 256 KiB prompts.
In 200 launches per condition, PTY spawn p95 was 1.95 ms with no extra inherited descriptors and 2.17 ms with 64.
These are server-process figures for a synthetic shell workload.
Separate five-minute release checks of Today Relationships, Flow, the navigation graph and Overwatch all emitted zero idle bytes.
Their CPU averages ranged from 0.0053 to 0.0061 percent.

In two successive lifetimes of the 286-Pane fixture, the original reader in the repair branch reached 304.6 and 282.3 MiB peak server RSS.
With per-Pane compact decoding two runs measured 192.1 and 219.4 MiB on first launch, then 156.7 and 148.1 MiB on relaunch.
The measurements use the server's Linux VmHWM and exclude the fixture generator and shell children.

For 45 Panes with 1,500 short history rows each, transient compact-capture memory fell from 42.30 to 33.62 MiB.
For 20 Panes it fell from 18.80 to 14.94 MiB.

### Today time to content

The Linux release comparison used a real attached 320 by 82 cell terminal and a disposable 80,000-record day.
The baseline was the recovery candidate immediately before the Today changes.
Each value is the median of three runs per binary with alternating run order.
Timing starts when the attached client opens Today or sends the tab key and ends when it decodes the matching content on screen.

| Visible result | Before | After |
|---|---:|---:|
| First recorded observation on cold open | 352.49 ms | 4.67 ms |
| Complete indexed page on cold open | 352.87 ms | 176.95 ms |
| Flow with agent content | 2.86 ms | 2.56 ms |
| First Graph Agents view with agent content | 48.13 ms | 4.84 ms |
| Runs with its recorded title | 1.68 ms | 2.06 ms |
| Return from Runs to Agents | 2.19 ms | 2.63 ms |
| Return from Graph to recorded Activity | 2.96 ms | 5.02 ms |
| Reopen Today to a recorded observation | 90.42 ms | 5.31 ms |

On a separate 1,211,400-record day, initial server startup and terminal attach took 7.04 seconds.
Opening Today showed Workspace state in 2.75 ms, a recorded observation in 3.94 ms, and the complete indexed page in 13.07 seconds.
Switching to populated Flow, Agents and Runs views took 2.91 to 6.74 ms and reopening Activity took 5.47 ms.
This fixture started with a single 243 MB journal, triggering ordinary maintenance as well as a first index build.
An independent bounded reader let the terminal show recent committed observations while both proceeded.
The same fixture on a debug server showed the first recorded observation in 25.73 ms and completed indexing in 140.92 seconds.
The test is `dense_day_first_content_and_tab_latency` in `crates/uniterm-cli/tests/timeline_cli.rs`.
The Mac incident history was unavailable for this timing comparison.
On this candidate the four five-minute idle checks for Activity, Flow, Graph and Overwatch produced zero idle terminal bytes, with 0.0099 to 0.0102 percent server CPU.
The complete debug and release workspace suites, warning-free Clippy, formatting, workspace build, Apple Silicon cross-target test compilation and the 286-Pane double restart passed.

## Mac rollout

1. Preserve the existing private incident copies of the snapshot and journal.
   While the affected server is open, save irreplaceable output from live Panes separately because it has reported an unrecorded event.
2. On Apple Silicon, qualify a candidate with a disposable copy of the Workspace and provider stand-ins before starting the original Workspace on that build.
   Check Project, Tab and Pane identities, scrollback, new Tab and split, Enter and independent recovery of the storage warning.
3. Attach at the normal large display size, resize to a small window, wait for an acknowledged checkpoint, interrupt the disposable server and repeat at the other size.
   Successful coverage on Linux and a cross-target compile are recorded separately from this native check.

## Live upgrade from 1.2.33

A later Mac report recorded a successful v1.2.35 installation and four successful Workspace activations.
Two 1.2.33 servers declined live activation, one with EMFILE and one with EMSGSIZE.
Cold restore and live update use different code paths.
The console output does not identify the failing syscall.
The older source creates a private socketpair, verifies the installation and prepares listeners before the candidate receives the Workspace.
On Darwin the source can also fill a Unix-stream queue immediately before sending a terminal handle.
The private handoff tests and the pinned v1.2.33 executable in the CI updater test cover these cases separately from the cold-restart fixture.

### Descriptor exhaustion and doctor

The Apple Silicon macOS 15 and Linux x86-64 qualification uses the checksum-pinned public v1.2.33 executable, 229 Tabs, 286 live shell Panes and enough attached test clients to make a live update return OS error 24.
The independent doctor reads the inventory while the old server is saturated.
The test detaches 12 synthetic clients, uses doctor to close 12 explicitly selected Panes, and activates a verified replacement.
It checks the PID of every one of the 274 surviving shells, the existing client connection, Overwatch restoration, and shell input in a new Tab and split.
The client count needed for headroom depends on the server's open files.

The fixed-limit test starts a server with descriptor reserves, fills its descriptor table to a hard limit of 96, and exercises live inventory, targeted close and update.
On Linux the sender can also hit the user's in-flight descriptor limit during concurrent transfers.
`linux_inflight_rights_resume_after_another_socket_drains` checks that a blocked transfer honors its deadline and delivers the original handle once capacity returns.
The reserve must already exist in the serving process to help when its table is full.
When a catalog save or checkpoint fails under descriptor pressure, doctor lends capacity to the storage worker and waits for an acknowledgment before reporting success.
`doctor_repairs_prior_and_racing_catalog_failures_at_hard_limit` exercises the failure both before and during a repair request.
An old process can need capacity from an existing connection before it can serve a new request, and an earlier durability error latched by v1.2.33 can continue to block a live transfer after capacity returns.
See the [doctor commands and interpretation of the inventory](USAGE.md#recovering-a-workspace-that-reports-too-many-open-files).
