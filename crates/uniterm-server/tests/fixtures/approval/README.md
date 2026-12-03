# Approval fixtures

The native captures use PTYs inside disposable Bubblewrap containers.
Claude consent has independent 120-column captures at 40 and 80 rows.
They contain no credentials, real project contents, or model-generated responses.
The original captures were made on 2026-10-22.

| Fixture | Origin | Validation |
| --- | --- | --- |
| `codex-live.ansi` | Codex 0.163.0, offline local provider, fresh git directory | Real folder trust dialog; standalone harness verifies the saved trust decision |
| `codex-acc-live.ansi` | Codex 0.171.0, captured offline on 2026-11-20 | Agent Command Center startup picker and saved Project trust; a separate tall-Pane regression replays the 40-row capture and parks the cursor near the bottom |
| `codex-command-folded.ansi`, `codex-command-tall.ansi`, `codex-command-quoted.ansi` | Codex 0.171.0 in an offline PTY on 2026-11-20, with a loopback Responses fixture | Captures an 80-by-24 clipped chooser, a 120-by-90 command, and quoted selection markers in an 80-by-24 here-document; the real CLI returned the tool result after a single Enter |
| `codex-command-wrapped-redirection.ansi`, `codex-command-scroll.ansi` | Native 130-by-32 and 130-by-18 Codex 0.171.0 capture reproducing the reported release-command screenshot | Wrapped justification, `>` at the beginning of a command continuation, three physical lines for the persistent choice, and the footer below the visible denial or a short-viewport scroll hint |
| `codex-command-dismissed.ansi` | Native Codex 0.171.0 bytes following the 80-by-24 folded picker capture | First complete synchronized frame showing the one-time approval receipt and focused composer with the normal shortcuts footer |
| `codex-command-dismissed-compact.ansi` | Native Codex 0.171.0 in the default detached 56-by-23 Pane geometry | Receipt and visible composer with a shortened agents footer and warning indicator |
| `codex-receipt-56.ansi`, `codex-receipt-80.ansi` | Codex 0.171.0, the reported release command with an offline command stub at 56 columns and a long harmless printf at 80 columns | Native return to composer with a three-row or two-row approval receipt |
| `codex-trust.txt` | Transcription of the supplied screenshot | Preserves the Agent Command Center cancellation variant |
| `claude-trust.ansi` | Claude Code 2.1.302, fresh configuration and temporary credential copy | Real startup trust dialog with No selected initially; container check verifies saved trust after staged navigation |
| `claude-consent-40.ansi`, `claude-consent-80.ansi` | Claude Code 2.1.329, offline on 2026-11-20, one capture at each terminal size | A canceled loopback request leaves a draft below the consent modal; the hidden cursor rests on the selected choice |
| `claude-consent-to-scope.ansi` | Remaining PTY bytes after pressing Enter on the 40-row Claude consent | Replaying the transition opens the scope picker and reports a question |
| `opencode-live.ansi` | OpenCode 2.0.32, offline permission API | Real two-button dialog; harness verifies the pending request disappears after Enter |
| `cursor-command.txt`, `cursor-command-wrapped.txt` | Cursor Agent 2026.11.22-e9042b2 as `agent`, 80-column live Uniterm Pane | Visible command panel for a scratch shell script with the one-time shortcut highlighted |
| `grok-command-1.0.92.txt`, `grok-command-wrapped.txt` | Grok Build 1.0.92, 80-column live Uniterm Pane | Framed request with the global grant last and exact-pattern editor |
| `opencode-command-2.4.ansi`, `opencode-command-clipped.ansi` | OpenCode 2.4.2, 80-column Uniterm observer stream, cropped to the modal | Actual two- and three-button panels with matching text colors and different backgrounds, including the clipped confirmation hint |
| `cursor-neon-queue.ansi` | Cursor 2026.12.02-5c6ebdc, Gemini 4 Neon High | The active panel of a real 64-column queued Git request, retaining cell text and bold selection from the Uniterm attachment |
| `grok-command-1.0.98-narrow.ansi` | Grok 1.0.98, local fake model | The active 60-column panel for a harmless print command, retaining cell text and bold selection from the attachment |
| `grok-live.ansi` | Grok 1.0.62, offline deterministic fake model | Real numbered radio dialog; harness verifies a tool result arrives only after Enter |
| `grok-trust.txt` | Transcription of the supplied Grok startup screenshot | The Grok provider sends the advertised `y` shortcut; incomplete warnings, missing choices, policy denials, and newer prompts are rejected |
| `grok-trust-live.ansi` | Grok 1.0.67, offline startup with a harmless personal SessionStart hook | The hook marker is absent before `y` and appears afterward; no paid model call |
| `opencode-command.ansi` | Three-button layout from the local OpenCode permission component | Regression for explicit Allow once styling and rejection of missing/ambiguous styling |
| `kimi-command.ansi` | Kimi CLI 1.52.0 native approval renderer at 80 columns with a disposable request | The native handler accepted key `1` as Approve once with the session-wide option selected; Uniterm replays the panel and rejects the feedback editor |
| `kimi-idle-composer.ansi` | Kimi CLI 1.52.0 native prompt session in an 80-by-32 disposable PTY, offline | Normal input header, empty focused composer and native toolbar after the prompt session starts |
| `kimi-composer-{yolo,afk,plan,all}.ansi` | Kimi CLI 1.52.0 native prompt session at 80 columns, with each status flag and with all three enabled | Ordered toolbar prefixes and the dashed plan-mode input header |
| Other `.txt` files | Explicit dialog contracts, including the local Pi trust-selector source | Positive, incomplete, policy-denial, and question-screen regression cases |

Binary discovery resolves Grok and Cursor aliases to the owning provider before approval.
The native Grok and Cursor frames preserve bold selection styles.
The cropped composer excerpts exercise identical requests while status remains Working.
The startup screenshot is a separate contract from the numbered command dialog.
Its shortcut is exercised through the actual Uniterm PTY path, including duplicate suppression and the live-grid latency budget.
The native startup fixture installs a harmless personal hook to trigger Grok's folder-trust requirement; an empty home without hooks can skip this dialog.
Pi and Gemini coverage is fixture-based, not a live authenticated session claim.
Other bundled providers use the shared complete-dialog contract; unfamiliar dialogs remain waiting.

From the repository root, regenerate and validate the offline captures with:

```sh
python3 scripts/test-agent-approval-containers.py codex
# Also validate two identical native one-time command approvals through an isolated Uniterm Workspace.
python3 scripts/test-agent-approval-containers.py codex --uniterm target/debug/uniterm
python3 scripts/test-agent-approval-containers.py opencode
python3 scripts/test-agent-approval-containers.py grok
python3 scripts/test-agent-approval-containers.py claude-consent --executable /path/to/native/claude
# Optional authenticated startup only; no model prompt is submitted.
python3 scripts/test-agent-approval-containers.py claude --authenticated-startup
```

The harness requires Linux user namespaces, Bubblewrap, Python 3.11+, and the installed CLI.
It mounts only system libraries, the selected executable, this harness, and an output directory.
The offline checks isolate networking and contain no host credentials, preventing paid API calls.
The Claude consent harness seeds a disposable home with five or more prior launches and auto-mode denials, which make that provider offer eligible.
It cancels a refused loopback connection and verifies that confirming the resulting native consent opens the scope picker.
The explicit Claude startup option shares networking for its connectivity check and copies only `.claude/.credentials.json` into its disposable home.
It accepts folder trust, verifies Claude's saved trust flag, and exits without submitting a model prompt.
The standalone Codex trust check uses no model turn; its optional Uniterm check uses two identical loopback-generated `pwd` requests in one invocation.
OpenCode queues a permission through its local API, and Grok receives a hard-coded harmless Python print command from a capped local server.
For Grok 1.0.98, add `--uniterm /absolute/path/to/uniterm` to run the installed CLI in a 60-column Uniterm pane.
The loopback model receives the submitted prompt, waits for the native tool picker, and verifies the print result after Auto-approve is enabled.
The standalone harness verifies the native UI action; the Rust replay and real-PTY tests separately verify Uniterm recognition and delivery.

Run the Rust regressions with:

```sh
cargo test -p uniterm-server --lib providers::approval -- --nocapture
cargo test -p uniterm-server --test auto_approval -- --nocapture
cargo test -p uniterm-core approval
```

The optimized `live_grid_approval_budget_includes_negative_screens` test includes extracting the actual grid and checks a five-millisecond p95 bound.
The integration matrix starts with Working status, proving delivery does not depend on Permission dwell.
Navigation sends one arrow, waits for an observed selection change, and only then submits Enter.
An unchanged repaint cannot resend either step, and a submitted dialog remains consumed until progress or a new invocation.

For repeated identical commands without a status transition, `native_picker_rearms_only_after_positive_dismissal_without_status_dwell` replays the captured Codex and Kimi pickers, their native composer evidence, and a second copy of the same picker.
Codex requires its one-time approval receipt, active composer and agents footer, including its compact form.
Kimi requires its empty focused input and normal footer.
Both searches cover at most the bottom 48 rows.
A blank grid, cursor movement, and an open synchronized repaint preserve the prior delivery.
