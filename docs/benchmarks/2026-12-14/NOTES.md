# December 2026 comparison

The candidate is the Uniterm working tree based on `67300bebae93a2f8438ad3b1df1d2d663a8c2cc4`.
It reports 1.2.38 because the version has not been incremented.
The release at that tag predates these changes.
Use the source containing this archive for reproduction.
[Provenance](provenance.json) records the input digest before public export, the measured executable hashes and the harness revision.
The raw reports flag Uniterm's working tree as dirty.

## Setup

The host ran Omarchy Linux x86_64 with kernel 7.3.6-17-omarchy on an AMD Ryzen AI MAX+ 395 with 32 logical CPUs.
The CPU governor reported `powersave` at setup.
No power policy or processor affinity was changed.
The desktop was active, so these measurements include normal scheduling variation.

- Uniterm used Rust 1.96.0 and the unchanged workspace release profile.
  Build with `cargo build --locked --release --workspace` and use `target/release/ut`.
- Herdr used the official [0.9.5 Linux x86_64 release](https://github.com/herdrdev/herdr/releases/tag/v0.9.5).
  The executable matched the published SHA-256.
  The matching source tag supplied metadata only.
- tmux used the [3.8a release tarball](https://github.com/tmux/tmux/releases/tag/3.8a).
  The download matched the published SHA-256 and all 208 C and header files matched the clean source tag.
  Build with `./configure` and `make` using GCC 16.2.1, system libevent 2.1.13 and ncurses 6.6.
  Only the installation prefix was set at configure time.

The release versions were checked against both upstream latest-release endpoints on December 14.
The harness was built with locked dependencies from [ut-compare 0.3.0](https://github.com/maxart/uniterm-benchmark/tree/76026d6233515d1e568ba60f5837bbb529e626cb).
Use its unmodified marketing profile with each binary under a `release` directory.
Set the six paths in [comparison.toml](comparison.toml) for your machine.

## Method

Each run uses an isolated HOME and XDG tree, a 160 by 50 cell PTY, `/bin/sh`, default retention and identical workloads.
The harness disables Herdr network checks during measurement.
Each trial includes 20 startups, 50 control calls, 100 input samples, ten 50,000-line output bursts, 16 panes, 40 resizes and a three-client session.
Idle windows last five minutes.
Seeds 0, 1 and 2 rotate suite order.
The harness checks the last ten lines above each burst marker for completeness and order.
Client render output counts bytes at the outer PTY.
The numbered rows use a common body within each burst and the body changes between bursts.
This favors suppressing repeated cells and does not predict savings on random text, images or heavily styled output.

Run medians get equal weight.
Ranges are the extremes of the three medians.
The polling interval for visible output is about 2 ms, so small differences near that floor are inconclusive.
Measured zero CPU is bounded by the process counters' resolution.
Memory includes shells and descendants, with different history and recovery features enabled in each product.
The performance index uses eight core metrics, a CPU floor of 0.1% of one core, one-percent ties and geometric averaging.
Render bytes are reported separately.
The comparison does not evaluate security, privacy or feature breadth.

## Reproduction

Run the following commands from this directory with the benchmark executable on PATH.

```sh
ut-compare doctor --config comparison.toml
for seed in 0 1 2; do
  trial=$((seed + 1))
  ut-compare run --config comparison.toml --profile marketing --seed "$seed" \
    --output "marketing-$trial.json" --markdown "marketing-$trial.md"
done
ut-compare report --output report.md marketing-1.json marketing-2.json marketing-3.json
python3 ../2026-11-12-recovery/summarize.py marketing-1.json marketing-2.json marketing-3.json
```

Verify the archived files before rerunning with `sha256sum -c SHA256SUMS`.
Independent builds and fresh measurements will have different hashes.
The source input digest in provenance uses tracked build inputs sorted by path in the original working tree.

```sh
git ls-files -z Cargo.toml Cargo.lock crates vendor completions skills/manage-uniterm docs/uniterm-skill.md \
  | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum
```

## Validation

The three sequential trials ran from 04:51 to 08:06 UTC with no overlapping builds or other benchmark runs by the operator.
The digest of the source inputs matched at both ends of the campaign.
All 324 measurements completed without errors or warnings.
The screen checks verified the latency marker, absence of the previous marker and the ordered output tail for each product.
The [merged report](report.md) preserves the per-trial rankings.
[Statistics](statistics.json) includes every run median and p95, with a compact [CSV](statistics.csv) for analysis.
Run `python3 scripts/test-benchmark-evidence.py` from the repository root to check the archive and the comparison tables.

Public exports replace machine-local benchmark paths with `/path/to/uniterm-benchmark`; SHA256SUMS describes this sanitized copy.
