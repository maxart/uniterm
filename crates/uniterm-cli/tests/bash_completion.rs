//! Exercise Bash's actual completion function through both installed binary names.
#![cfg(unix)]
mod common;
use std::fs;
use std::os::unix::net::UnixListener;
use std::process::Command;

#[test]
fn bash_completes_names_and_grammar_without_contacting_servers() {
    common::isolate_state();
    let root = common::temp_dir("bash");
    let runtime = root.join("run/uniterm");
    let state = root.join("state/uniterm");
    let catalog = state.join(uniterm_proto::WORKSPACE_CATALOG_DIR);
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&catalog).unwrap();
    let live = common::unique_workspace_name();
    let socket = UnixListener::bind(runtime.join(format!("{live}.sock"))).unwrap();
    socket.set_nonblocking(true).unwrap();
    fs::write(runtime.join(format!("{live}.lock")), []).unwrap();
    let _control = UnixListener::bind(runtime.join(format!("{live}.control.sock"))).unwrap();
    let _fake = fs::File::create(runtime.join("not-a-socket.sock")).unwrap();
    let entry = catalog.join(format!(
        "{}.jsonl",
        uniterm_proto::workspace_catalog_key("stored.name")
    ));
    fs::write(&entry, "unchanged fixture").unwrap();
    fs::write(state.join("recovery.snap"), []).unwrap();
    fs::write(state.join("ws.snap"), []).unwrap();
    fs::write(state.join("-draft.snap"), []).unwrap();
    fs::write(state.join("invalid name.log"), []).unwrap();

    let legacy = root.join("legacy-ut");
    fs::write(
        &legacy,
        "#!/bin/sh\nprintf 'USAGE:\\nold-help-line\\n\'\nexit 2\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = Command::new("bash");
    command
        .args([
            "--noprofile",
            "--norc",
            "-c",
            r#"
set -eu
trap 'echo "completion check failed at Bash line $LINENO" >&2' ERR
eval "$("$UT" --completions bash)"
complete -p ut uniterm
matches() {
    COMP_WORDS=("$@")
    COMP_CWORD=$(($#-1))
    _uniterm_complete
    if (( ${#COMPREPLY[@]} )); then printf '%s\n' "${COMPREPLY[@]}"; fi
}
"$UT" machine add "Build server" build-host demo >/dev/null
[[ $(matches ./legacy-ut old-) == "" ]]
for cmd in "$UT" "$UNITERM"; do
    [[ $(matches "$cmd" machines connect '') == 1 ]]
    [[ $(matches "$cmd" sto) == stored.name ]]
    [[ $(matches "$cmd" workspace sw) == switch ]]
    [[ $(matches "$cmd" ws rename stored.name '') == '' ]]
    [[ $(matches "$cmd" workspace switch rec) == recovery ]]
    [[ $(matches "$cmd" ws) == "" && $(matches "$cmd" -dr) == "" ]]
    [[ $(matches "$cmd" workspace switch ws) == ws ]]
    [[ $(matches "$cmd" workspace switch -dr) == -draft ]]
    [[ $(matches "$cmd" a '') == "$LIVE" ]]
    [[ $(matches "$cmd" project -w '') == "$LIVE" ]]
    [[ $(matches "$cmd" project -w "$LIVE" worktree op) == open ]]
    [[ $(matches "$cmd" ws forget sto) == stored.name ]]
    [[ $(matches "$cmd" update --status --j) == --json ]]
    [[ $(matches "$cmd" pane list --j) == --json ]]
    [[ $(matches "$cmd" workspace new '') == '' ]]
    [[ $(matches "$cmd" config check 'file with') == 'file with spaces' ]]
    [[ $(matches "$cmd" '') != *'invalid name'* ]]
done
# Git Bash registers the native grammar, using the same safe name reader.
COMP_WORDS=("$UT" pane '')
COMP_CWORD=2
_uniterm_complete_windows
[[ "${COMPREPLY[*]}" == 'read send submit' ]]
COMP_WORDS=("$UT" attach '')
_uniterm_complete_windows
[[ "${COMPREPLY[*]}" == "$LIVE" ]]
"#,
        ])
        .env("UT", env!("CARGO_BIN_EXE_ut"))
        .env("UNITERM", env!("CARGO_BIN_EXE_uniterm"))
        .env("LIVE", &live)
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", root.join("cfg"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env_remove("BASH_ENV")
        .current_dir(&root);
    fs::write(root.join("file with spaces"), []).unwrap();
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read_to_string(&entry).unwrap(), "unchanged fixture");
    assert!(!root.join("cfg").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn readline_tab_completes_workspace_for_both_binary_names() {
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};
    use uniterm_server::pty::PtyProcess;

    common::isolate_state();
    let root = common::temp_dir("bash-pty");
    let state = root.join("uniterm");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("retained.demo.snap"), []).unwrap();
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_ut"))
        .parent()
        .unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let rc = root.join("bashrc");
    fs::write(
        &rc,
        r#"
set -o emacs
eval "$(ut --completions bash)"
bind 'set show-all-if-ambiguous on'
PS1='READY> '
"#,
    )
    .unwrap();
    let home = root.to_str().unwrap();
    let mut bash = PtyProcess::spawn(
        "bash",
        &["--noprofile", "--rcfile", rc.to_str().unwrap(), "-i"],
        130,
        25,
        Some(&root),
        &[
            ("HOME", home),
            ("XDG_RUNTIME_DIR", home),
            ("XDG_STATE_HOME", home),
            ("XDG_CONFIG_HOME", home),
            ("PATH", &path),
            ("INPUTRC", "/dev/null"),
            ("HISTFILE", "/dev/null"),
            ("TERM", "dumb"),
        ],
    )
    .unwrap();
    bash.set_nonblocking().unwrap();
    let read_until = |bash: &mut PtyProcess, needles: &[&str]| {
        let mut out = Vec::new();
        let mut buf = [0; 4096];
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            match bash.read(&mut buf) {
                Ok(0) => panic!("Bash exited"),
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("{e}"),
            }
            let text = String::from_utf8_lossy(&out);
            if needles.iter().all(|needle| text.contains(needle)) {
                break;
            }
            assert!(Instant::now() < limit, "missing {needles:?} in {text:?}");
        }
    };
    read_until(&mut bash, &["READY> "]);
    // Do not execute the suggested command. Readline displays the candidates
    // and its completed input, then Ctrl-U clears the editable line.
    bash.write_some(b"ut \t").unwrap();
    read_until(&mut bash, &["retained.demo", "workspace"]);
    bash.write_some(b"\x15uniterm ws switch ret\t").unwrap();
    read_until(&mut bash, &["retained.demo"]);
    bash.write_some(b"\x15exit\r").unwrap();
    fs::remove_dir_all(&root).unwrap();
}
