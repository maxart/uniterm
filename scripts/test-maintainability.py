#!/usr/bin/env python3
"""Keep split dispatchers small and route new work into the domain modules.

These are review thresholds on rustfmt output, not a Rust parser. Test modules
at the end of a source file do not count against its implementation budget.
"""

from pathlib import Path
import re
import sys

CRATES = Path(__file__).resolve().parents[1] / "crates"
# Narrow scope is deliberate. Generated data, wire enums and unrelated tests
# do not need the same budget as a handler on the Workspace event loop.
FILES = {
    "cli/src/lib.rs": 500,
    "cli/src/agent.rs": 650,
    "cli/src/pane.rs": 550,
    "proto/src/lib.rs": 120,
    "client/src/menu_dispatch.rs": 300,
    "server/src/server.rs": 3000,
    "server/src/server/control.rs": 700,
    "server/src/server/settings.rs": 650,
    "server/src/server/transport.rs": 230,
    "server/src/renderer/viewport.rs": 200,
}
# A single exhaustive match over the wire protocol grows with the number
# of commands. Its validation and individual handlers stay much shorter.
LIMITS = {
    "dispatch_control": 320,
    "on_control_request": 65,
    "apply_settings": 75,
    "render_live_pane": 100,
    "present": 130,
}
FUNCTION = re.compile(
    r"^( *)(?:pub(?:\([^)]*\))? )?fn (\w+)\b.*?^\1\}$", re.MULTILINE | re.DOTALL
)


def check(path, limit):
    source = path.read_text().split("#[cfg(test)]\nmod tests", 1)[0]
    label = path.relative_to(CRATES)
    if len(source.splitlines()) > limit:
        yield f"{label} exceeded {limit} implementation lines"
    if label.as_posix() == "uniterm-server/src/server.rs":
        return  # Keep the remaining server bootstrap under its own file budget.
    for match in FUNCTION.finditer(source):
        name = match[2]
        budget = LIMITS.get(name, 110)
        size = len(match[0].splitlines())
        if size > budget:
            yield f"{label} {name} has {size} lines (budget {budget})"


def main():
    failures = []
    for filename, limit in FILES.items():
        failures.extend(check(CRATES / f"uniterm-{filename}", limit))
    for domain in sorted((CRATES / "uniterm-server/src/server/control").glob("*.rs")):
        failures.extend(check(domain, 400))
    for failure in failures:
        print(failure, file=sys.stderr)
    if failures:
        print("Extract a focused helper or domain module before expanding the dispatcher.", file=sys.stderr)
    return int(bool(failures))


if __name__ == "__main__":
    sys.exit(main())
