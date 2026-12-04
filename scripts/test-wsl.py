"""Exercise installed Windows and Linux clients against two same-named servers."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import shutil
import time
import uuid


def run(*cmd, **kwargs):
    return subprocess.check_output(cmd, text=True, timeout=30, **kwargs)


def from_linux(name):
    import pty
    import select
    import signal

    # The function runs in the test distro in an isolated namespace.
    exe = str(Path(os.environ["XDG_STATE_HOME"]).parent / "home/.local/bin/ut")
    deadline = time.monotonic() + 10
    while True:
        pane = json.loads(run(exe, "pane", "read", "1", "--json", "-w", name))
        if "LINUX_SIDE_42" in pane["text"]:
            break
        assert time.monotonic() < deadline, pane
        time.sleep(.1)
    run(exe, "machine", "add", "Windows", "wsl://windows", name)
    servers = json.loads(run(exe, "machine", "sessions", "Windows", "--json"))
    assert any(w["name"] == name for w in servers["workspaces"]), servers
    pid, tty = pty.fork()
    if pid == 0:
        os.execl(exe, exe, "remote", "wsl://windows", name)
    try:
        # Wait for the native shell output via the WSL client's actual attach.
        deadline = time.monotonic() + 20
        data = bytearray()
        while b"WINDOWS_SIDE_42" not in data:
            remaining = deadline - time.monotonic()
            assert remaining > 0 and select.select([tty], [], [], remaining)[0], bytes(data[-1024:])
            data.extend(os.read(tty, 65536))
        os.write(tty, b"[Console]::WriteLine('FROM_WSL_' + (6*7))\r")
        while b"FROM_WSL_42" not in data:
            remaining = deadline - time.monotonic()
            assert remaining > 0 and select.select([tty], [], [], remaining)[0], bytes(data[-1024:])
            data.extend(os.read(tty, 65536))
    finally:
        os.close(tty)
        try:
            os.kill(pid, signal.SIGHUP)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)


def from_windows(exe, distro, artifact, native_runtime):
    exe = str(Path(exe).resolve())
    name = "test-" + uuid.uuid4().hex[:12]
    root = "/tmp/" + name
    distro_exec = ["wsl.exe", "--distribution", distro, "--exec"]
    # Copy the CI Linux binary into a fixture-owned home before any
    # command can install connectors or write settings. Each call, including
    # the one routed through the Windows executable, receives this namespace.
    fixture_exe = run(*distro_exec, "wslpath", "-u", str(Path(artifact).resolve())).strip()
    run(*distro_exec, "sh", "-c", r'''set -eu
dst=$1
install -d -m 700 "$dst" "$dst/run" "$dst/cfg/uniterm" "$dst/home/.local/bin"
install -m 755 "$2" "$dst/home/.local/bin/ut"
printf '%s\n' 'auto-install-connectors = false' 'auto-update-connectors = false' > "$dst/cfg/uniterm/uniterm.conf"''', "ut", root, fixture_exe)
    env = dict(os.environ)
    for key in ["UNITERM_SOCKET", "UNITERM_PANE_ID", "UNITERM_WINDOWS_WORKSPACE", "UNITERM_INBOX_IDENTITY"]:
        env.pop(key, None)
    isolated = dict(HOME=root + "/home", XDG_RUNTIME_DIR=root + "/run",
                    UNITERM_WINDOWS_RUNTIME_DIR=native_runtime,
                    XDG_CONFIG_HOME=root + "/cfg", XDG_STATE_HOME=root + "/state",
                    CODEX_HOME=root + "/home/.codex", GROK_HOME=root + "/home/.grok",
                    CLAUDE_CONFIG_DIR=root + "/home/.claude", PI_CODING_AGENT_DIR=root + "/home/.pi/agent")
    env.update(isolated)
    env["WSLENV"] = ":".join(isolated)
    # WSL initializes HOME from the distro account. Supply the Linux client
    # on the inherited PATH too, without modifying an existing distro install.
    tools = Path(native_runtime) / "test-bin"
    tools.mkdir()
    shutil.copyfile(artifact, tools / "ut")
    env["PATH"] = os.pathsep.join((str(tools), str(Path(exe).parent), env["PATH"]))
    distro_cli = [exe, "wsl", "--distribution", distro]
    script = run(*distro_exec, "wslpath", "-u", str(Path(__file__).resolve()), env=env).strip()
    hosts = []
    try:
        run(*distro_exec, "sh", "-ec",
            'test -x "$1/home/.local/bin/ut" && test "$XDG_STATE_HOME" = "$1/state"'
            ' && command -v ut && command -v ut.exe || {'
            ' printf "WSL fixture unavailable: home=%s state=%s path=%s\\n" "$HOME" "$XDG_STATE_HOME" "$PATH" >&2; exit 1; }',
            "sh", root, env=env)
        for front in [[exe], distro_cli]:
            run(*front, "new", "-d", name, env=env)
            hosts.append(front)
        run(exe, "pane", "send", "1", "[Console]::WriteLine('WINDOWS_SIDE_' + (6*7))", "-w", name, env=env)
        run(exe, "pane", "submit", "1", "-w", name, env=env)
        run(*distro_cli, "pane", "send", "1", "printf 'LINUX_SIDE_%s\\n' 42", "-w", name, env=env)
        run(*distro_cli, "pane", "submit", "1", "-w", name, env=env)
        run(*distro_exec, "python3", script, name, env=env)
        native = json.loads(run(exe, "pane", "read", "1", "--json", "-w", name, env=env))
        assert "FROM_WSL_42" in native["text"], native
    finally:
        for front in reversed(hosts):
            subprocess.run([*front, "kill", name], env=env, timeout=20, check=False)
        run(*distro_exec, "rm", "-r", "--", root, env=env)


if __name__ == "__main__":
    if os.name == "nt":
        with tempfile.TemporaryDirectory(prefix="uniterm-wsl-") as runtime:
            from_windows(*sys.argv[1:], native_runtime=runtime)
    else:
        from_linux(*sys.argv[1:])
