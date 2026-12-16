//! Command reference and searchable help.

pub(super) fn print_help() {
    println!(
        "uniterm {} - a terminal multiplexer built for agentic engineering\n\
         \n\
         USAGE:\n\
         \x20 uniterm --completions bash       print Bash completion for ut and uniterm\n\
         \x20 uniterm [name]                    attach to a Workspace, creating it if needed\n\
         \x20 uniterm attach [name]             attach to an existing Workspace (aliases: att, a)\n\
         \x20 uniterm workspace list            list running and stopped Workspaces\n\
         \x20 uniterm workspace default [NAME]  show or set the default Workspace\n\
         \x20 uniterm workspace new [-d] NAME   create a Workspace\n\
         \x20 uniterm workspace switch NAME     attach to a Workspace\n\
         \x20 uniterm workspace rename OLD NEW  rename a Workspace\n\
         \x20 uniterm workspace stop NAME|--all stop one or all running Workspaces\n\
         \x20 uniterm workspace forget NAME|--all permanently forget stopped Workspaces\n\
         \x20 uniterm project list [-w NAME]    list Projects\n\
         \x20 uniterm project add NAME PATH     add a Project and first Tab\n\
         \x20 uniterm project directory NAME PATH change the directory for new launches\n\
         \x20 uniterm project switch NAME       switch Project\n\
         \x20 uniterm project move NAME up|down|top|bottom reorder a Project\n\
         \x20 uniterm project worktree ...     create, list, open, remove, or clean worktrees\n\
         \x20 uniterm migrate from-desktop     import Desktop Workspaces, Projects, and Tabs\n\
         \x20 uniterm agent list [--json]       every running agent with status and Pane\n\
         \x20 uniterm switcher                 find Tabs and agents in this Workspace\n\
         \x20 uniterm today [list|note|watch|manager|resume|prompt] local day history\n\
         \x20 uniterm inbox discover|post|read|reply   Project discussion threads (ut inbox help for all actions)\n\
         \x20 uniterm privacy keygen|protect|status ... optional state protection\n\
         \x20 uniterm agent start|prompt|wait|watch ... control agents by stable Pane id\n\
         \x20 uniterm agent attach PANE [--observe|--takeover] direct Pane stream\n\
         \x20 uniterm agent explain [PANE] [--json] explain detection and hook details\n\
         \x20 uniterm agent manifests validate PATH validate provider data offline\n\
         \x20 uniterm instruction add PANE TEXT queue direction for an agent\n\
         \x20 uniterm instruction list|replace|cancel|send-now ... manage direction\n\
         \x20 uniterm run list [--active]      inspect native agent run relationships\n\
         \x20 uniterm run fork RUN NAME PATH   launch an isolated child Run\n\
         \x20 uniterm artifact list [--run ID] inspect durable produced artifacts\n\
         \x20 uniterm waiting list|answer ...   handle the human-attention queue\n\
         \x20 uniterm pane list [--json]        list live Panes and stable ids\n\
         \x20 uniterm pane focus PANE           focus a Pane by stable id\n\
         \x20 uniterm pane paste|prompt|submit ... paste text or press Enter\n\
         \x20 uniterm tab focus PROJECT TAB     focus a Tab by name or ordinal\n\
         \x20 uniterm tab new [PROJECT] [--background] create a Tab\n\
         \x20 uniterm tab rename PROJECT TAB NAME name a Tab\n\
         \x20 uniterm tab move [PROJECT TAB] left|right reorder Tabs\n\
         \x20 uniterm pane focus PROJECT TAB PANE focus by hierarchy ordinals\n\
         \x20 uniterm pane metadata ...         publish sidebar metadata\n\
         \x20 uniterm config check [PATH]       validate every config line\n\
         \x20 uniterm servers                   open saved SSH Servers\n\
         \x20 uniterm machine list|add|status|connect saved SSH profiles\n\
         \x20 uniterm remote HOST [NAME] [--pane ID] attach over SSH\n\
         \x20 uniterm doctor [repair|inventory|close] [-w NAME] diagnose or recover a local Workspace\n\
         \x20 uniterm update [--check] [--version VERSION] update binaries and running local Workspaces\n\
         \x20 uniterm update --status [--workspace NAME] show the live server version\n\
         \x20 uniterm update --activate-server [--workspace NAME] apply the installed release to a live Workspace\n\
         \x20 uniterm --version\n\
         \x20 uniterm --skill                   print agent-driving instructions\n\
         \x20 uniterm help QUERY                search command help\n\
         \n\
         While attached, the prefix is Ctrl-A:\n\
         \x20 d detach   %% split L/R   \" split T/B   h/j/k/l focus   z zoom\n\
         \x20 x kill pane   c new Tab   n/p next/prev Tab   </> move Tab   ; last Pane\n\
         \x20 1-9 select Tab (0 = 10)   [ copy-mode with w/b/e big-word motion\n\
         \x20 P Projects   g Settings   s Workspaces\n\
         \n\
         See docs/ for the design and current build status.",
        env!("CARGO_PKG_VERSION")
    );
}

pub(super) fn print_help_search(query: &str) -> i32 {
    let query = query.to_ascii_lowercase();
    let topics = [
        ("doctor recovery open files repair inventory old panes", "ut doctor [-w NAME] [--json]; ut doctor repair [-w NAME] [--json]; ut doctor inventory [--offline] [--oldest] [-w NAME] [--json]; ut doctor close PANE... -w NAME --confirm [--allow-legacy-close] [--json]"),
        ("bash completion autocomplete shell", "ut --completions bash; in Bash run eval \"$(ut --completions bash)\" to complete ut and uniterm arguments"),
        ("servers machines ssh remote connect reconnect", "ut servers; ut machine list [--json]; ut machine add LABEL SSH_TARGET [WORKSPACE] [--icon GLYPH] [--color COLOR]; edit ID [--label LABEL] [--target TARGET] [--workspace NAME] [--icon GLYPH] [--color COLOR]; rename ID LABEL; enable|disable|remove ID; status|sessions ID [--json]; connect|reconnect ID. Local/Servers in the sidebar switches machines without stopping remote sessions."),
        (
            "files sort name recency recent modified ordering",
            "ut files sort name|recency [--workspace NAME]; Files header toggles ordering, folders first",
        ),
        (
            "update upgrade release version install check",
            "ut update [--version VERSION] [--stop-dev-servers] [--json] updates the local installation and running Workspaces (also About > Update and Settings > Update Uniterm). Use --check to check only, --status [--workspace NAME] for live versions, or --activate-server [--workspace NAME] for a targeted handoff.",
        ),
        (
            "inbox board collaborate communicate plan proposal critique feedback claim thread discover post read reply comment mention reference ref",
            "ut inbox discover; ut inbox read MESSAGE --epoch EPOCH; ut inbox reply MESSAGE --epoch EPOCH --key KEY TEXT; ut inbox comment; cite thread:ID or --ref ID. ut inbox help; ut --skill monitoring. Project-scoped threads kept for the Workspace's Inbox retention, acknowledgements, atomic claims and event-driven watch. Prefer this over pane transcripts for collaboration; use pane prompts for steering and terminal interaction.",
        ),
        (
            "agent auto-approve automatic permission approval yolo",
            "ut agent auto-approve on|off|status [-w Workspace]; ut waiting approve ID. Off by default; on explicitly authorizes recognized permission choices across the Workspace. Resets on restart unless persist-auto-approve is opted in; then the last ON/OFF choice survives until changed. Questions and unknown dialogs remain waiting.",
        ),
        (
            "agent connector setup install remove hook notification",
            "ut agent connector status [AGENT] [--json]; ut agent connector install|remove AGENT; ut agent connector install all; ut agent connector auto-update; ut agent hook AGENT < hook-input.json",
        ),
        (
            "agent watch monitor notifications loop permission status wait",
            "ut agent watch PANE [--after SEQUENCE]; ut agent wait PANE --event notification|permission|loop-stopped [--timeout SECONDS]",
        ),
        (
            "workspace attach att a",
            "ut attach [NAME] (aliases: att, a); attach to an existing Workspace",
        ),
        (
            "pane automation read output send keys wait split move close",
            "ut pane list|read|send-keys|paste|prompt|submit|wait-output ...; ut pane split PANE [--vertical] [--background]; ut pane close PANE; ut pane move PANE PROJECT TAB | PANE --new-tab",
        ),
        (
            "agent automation start prompt read wait attach",
            "ut agent list|start|prompt|send-keys|read|wait|attach|explain ...",
        ),
        (
            "waiting queue human attention answer dismiss stop resume",
            "ut waiting list|focus|answer|approve|dismiss|stop|resume|rollback ...",
        ),
        (
            "delegation arm auto-answer permission policy budget explain",
            "ut delegate arm|disarm PANE; ut delegate status [PANE] [--json]; ut delegate explain PANE [--json]",
        ),
        (
            "instruction queue steer direction follow-up replace cancel send now",
            "ut instruction list|add|replace|cancel|send-now ...",
        ),
        (
            "run graph roles parent child lifecycle automation",
            "ut run list [-w Workspace] [--project ID] [--active] [--json]; ut run fork PARENT NAME PATH [BASE]",
        ),
        (
            "artifact ledger evidence plan patch report digest produced files",
            "ut artifact list [-w Workspace] [--project ID] [--run ID] [--all] [--json]",
        ),
        (
            "tab focus reorder move create close",
            "ut tab focus PROJECT TAB | ut tab new [PROJECT] [--background] | ut tab rename PROJECT TAB NAME | ut tab move [PROJECT TAB] left|right | ut tab close PROJECT TAB",
        ),
        (
            "config validate bindings",
            "ut config check [PATH]; bind.KEY = semantic-action",
        ),
        (
            "worktree isolation git project",
            "ut project worktree list|add|open|remove|cleanup ...",
        ),
        (
            "background automation create project tab pane agent start",
            "Use --background with: ut project add NAME ROOT; ut tab new [PROJECT]; ut pane split PANE; ut agent start NAME --pane PANE [--tab|--stack]. Explicit targets preserve the human's selection. Read and send never need focus. See ut --skill.",
        ),
        (
            "prompt paste submit enter return send text pane tab agent stdin multiline",
            "ut agent prompt PANE TEXT|--stdin; ut pane prompt PANE TEXT|--stdin; ut tab prompt PROJECT TAB TEXT|--stdin. These paste then press Enter (CR) outside bracketed paste. Use pane/tab paste for text only, pane submit PANE or tab submit PROJECT TAB for Enter only. Never type the word Enter or append a newline to submit. Wait for readiness, then verify output; acceptance means queued, not completed. See ut --skill.",
        ),
        ("skill agents integration monitoring stacks", "ut --skill [monitoring|manage-uniterm]; ut agent start NAME --pane PANE --stack --background; ut pane stack PANE PARENT|none; ut pane layout PANE split|dwindle|scrolling"),
        (
            "workspace session",
            "ut workspace list|new|switch|rename|stop|forget ...",
        ),
    ];
    let mut found = false;
    for (keywords, usage) in topics {
        if keywords.contains(&query) || query.split_whitespace().all(|word| keywords.contains(word))
        {
            println!("{usage}");
            found = true;
        }
    }
    if !found {
        eprintln!("uniterm help: no topic matching '{query}'");
    }
    i32::from(!found)
}
