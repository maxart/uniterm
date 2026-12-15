#!/usr/bin/env python3
"""Check the published comparison against the raw, rotated PTY runs."""

import hashlib
import json
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parents[1]
ARCHIVE = ROOT / "docs/benchmarks/2026-12-14"
METRICS = {
    "server_startup_ready": "Startup ready",
    "control_command_latency": "Control command",
    "daemon_idle_cohort_cpu": "Detached idle CPU (one core)",
    "daemon_idle_cohort_rss": "Detached cohort RSS",
    "foreground_idle_cohort_cpu": "Attached idle CPU (one core)",
    "foreground_idle_cohort_rss": "Attached cohort RSS",
    "terminal_input_to_visible": "Input to visible output",
    "terminal_output_completion": "50,000-line burst",
    "client_render_output": "Client render output per burst",
}


def display(unit, value):
    if unit == "ms":
        return f"{value:.3f} ms"
    if unit == "% core":
        return f"{value:.3f}%"
    if unit == "KiB":
        return f"{value / 1024:.2f} MiB"
    if unit == "bytes":
        return f"{value / 1024:.2f} KiB"
    raise ValueError(f"Unexpected measurement unit {unit}")


def table(archive):
    metadata = json.loads((archive / "provenance.json").read_text())
    stats = json.loads((archive / "statistics.json").read_text())
    ids = list(metadata["products"])
    assert len(ids) == 3
    trials = []
    for index in range(3):
        run = json.loads((archive / f"marketing-{index + 1}.json").read_text())
        profile = run["profile"]
        assert profile == stats["profile"] and profile["name"] == "marketing"
        assert profile["idle_seconds"] == 300 and profile["output_lines"] == 50_000
        assert run["fairness"]["run_order"] == ids[index:] + ids[:index]
        assert [item["id"] for item in run["contenders"]] == ids
        trial = {}
        for item in run["contenders"]:
            name = item["id"]
            build = metadata["products"][name]
            assert not item["errors"] and item["binary"]["sha256"] == build["binary_sha256"]
            assert item["source"]["commit"] == build["commit"]
            metrics = {m["name"]: m for m in item["benchmarks"]}
            assert len(metrics) == 36 and all(m["status"] == "measured" for m in metrics.values())
            assert len(metrics["client_render_output"]["samples"]) == profile["output_iterations"]
            trial[name] = metrics
        trials.append(trial)
    for key, label in METRICS.items():
        cells = [label]
        metric = stats["metrics"][key]
        for name in ids:
            records = [trial[name][key] for trial in trials]
            assert all(r["unit"] == metric["unit"] for r in records)
            value = median(median(r["samples"]) for r in records)
            assert value == metric["contenders"][name]["median"], (key, name)
            cells.append(display(metric["unit"], value))
        yield "| " + " | ".join(cells) + " |"


def main():
    for line in (ARCHIVE / "SHA256SUMS").read_text().splitlines():
        digest, filename = line.split(maxsplit=1)
        assert hashlib.sha256((ARCHIVE / filename).read_bytes()).hexdigest() == digest, filename
    expected = "\n".join(table(ARCHIVE))
    for page in ["README.md", "docs/BENCHMARKS.md"]:
        assert expected in (ROOT / page).read_text(), f"{page} comparison drifted from raw runs"
    print("Comparison tables match three complete, rotated trials.")


if __name__ == "__main__":
    main()
