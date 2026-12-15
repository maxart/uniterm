# Benchmarks

On December 14, 2026 we compared the Uniterm working tree based on `67300beba` with [Herdr 0.9.5](https://github.com/herdrdev/herdr/releases/tag/v0.9.5) and [tmux 3.8a](https://github.com/tmux/tmux/releases/tag/3.8a).
The candidate still reports version 1.2.38 and contains changes made after the published release.
All three products ran on the same AMD Ryzen AI MAX+ 395 host with 32 logical CPUs, Omarchy Linux x86_64 and kernel 7.3.6-17-omarchy.

| Metric | Uniterm candidate | Herdr 0.9.5 | tmux 3.8a |
| --- | ---: | ---: | ---: |
| Startup ready | 6.006 ms | 48.120 ms | 9.424 ms |
| Control command | 0.499 ms | 0.786 ms | 0.867 ms |
| Detached idle CPU (one core) | 0.000% | 0.160% | 0.000% |
| Detached cohort RSS | 16.02 MiB | 25.96 MiB | 9.71 MiB |
| Attached idle CPU (one core) | 0.000% | 0.550% | 0.003% |
| Attached cohort RSS | 24.09 MiB | 41.33 MiB | 14.64 MiB |
| Input to visible output | 2.121 ms | 4.177 ms | 2.146 ms |
| 50,000-line burst | 162.447 ms | 174.264 ms | 223.539 ms |
| Client render output per burst | 10.33 KiB | 26.79 KiB | 725.60 KiB |

## What changed on screen

The client emitted **10.33 KiB** per 50,000-line burst.
Uniterm's three run medians ranged from 9.78 to 10.59 KiB, below Herdr's 26.76 to 26.94 KiB in every trial.
That is a 61.4% reduction relative to Herdr at the median.
The burst completed in 6.8% less time than Herdr and 27.3% less time than tmux.
The harness verified that the last ten payload rows appeared intact and in order above each completion marker.

A short full-width scroll uses terminal margins.
For split panes and full viewport replacements, the Unix renderer can compare ordinary text against a bounded per-client baseline and skip identical cells.
The benchmark changes every line number but repeats a common body within each burst.
The body changes between bursts.
Expect smaller savings on random text, dense style changes and images.
See [the rendering design](04-multiplexer-core.md#the-renderer-decision-r2) for cache limits, invalidation and input priority.

## Where the results differ

Uniterm led Herdr on all eight core metrics in all three trials.
The median balanced scores were 88.31 for Uniterm, 83.38 for tmux and 39.10 for Herdr.
The harness normalizes each core metric to the best result, applies a 0.1% CPU floor and one-percent ties, then takes a geometric mean.
Client render bytes are separate from this score.

tmux had lower RSS at every tested scale and shut down faster.
With 16 panes, total RSS including shells was 91.46 MiB for Uniterm, 110.05 MiB for Herdr and 79.60 MiB for tmux.
With three clients it was 37.41 MiB, 70.85 MiB and 24.28 MiB respectively.
After the extra panes closed, Uniterm reclaimed 95.97% of the additional RSS, Herdr 97.28% and tmux 99.83%.
Uniterm also wrote more state to disk.
Default persistence differs across products, including Uniterm's checkpoints and agent history, Herdr's optional pane-screen history and tmux's lack of native disk restoration.

## Evidence and method

Three sequential `ut-compare 0.3.0` marketing trials used seeds 0, 1 and 2 to rotate the suite order.
Each product received an isolated HOME and XDG tree, a 160x50 PTY, `/bin/sh`, five-minute idle windows, 20 startups, 50 control requests, 100 input samples, ten 50,000-line bursts, 16 panes, 40 resizes and three clients.
The harness disabled Herdr update and manifest checks during timing.
All 324 measurements completed without warnings or errors.
The table uses the median of three run medians.
Ranges show observed variation across runs.
Desktop applications remained active.

CPU percentages refer to one core and the counters have finite resolution.
The input observation interval is about 2 ms, so the small difference between Uniterm and tmux cannot establish a physical display latency advantage.
Uniterm's input p95 ranged from 2.16 to 2.45 ms across runs.
These results apply to this host and workload.
The comparison did not evaluate security, privacy or feature quality.

The archive includes [all metrics and ranges](benchmarks/2026-12-14/SUMMARY.md), [the three-run report](benchmarks/2026-12-14/report.md), [reproduction steps](benchmarks/2026-12-14/NOTES.md), [statistics](benchmarks/2026-12-14/statistics.json), [builds and hashes](benchmarks/2026-12-14/provenance.json) and [checksums](benchmarks/2026-12-14/SHA256SUMS).
The raw JSON for [trial one](benchmarks/2026-12-14/marketing-1.json), [trial two](benchmarks/2026-12-14/marketing-2.json) and [trial three](benchmarks/2026-12-14/marketing-3.json) contains each sample.
CI checks the README and this page against those samples with `scripts/test-benchmark-evidence.py`.

## Earlier results and local budgets

The [November 12 campaign](benchmarks/2026-11-12-recovery/SUMMARY.md) recorded 87.06 KiB of Uniterm render output per 50,000-line burst.
The operating system, power profile and comparator builds changed, so the two campaigns cannot isolate the renderer's contribution.
The [November 11 baseline](benchmarks/2026-11-11/SUMMARY.md) retains the earlier 1.2.20 results.
The [1.0.4 comparison](BENCHMARKS-v1.0.4.md) used a different host, compiler and product versions; it cannot attribute changes to Uniterm alone.
It also retains the earlier checkpoint and renderer subsystem measurements.
[1.0.3](BENCHMARKS-v1.0.3.md) and [1.0.0](BENCHMARKS-v1.0.0.md) retain their original evidence.

The separate 10,000-line local fixture requires an ordered tail, zero full-screen clears, a five-burst median of at most 18 KiB, no individual burst over 128 KiB and silence after settling.
Both normal and delayed readers measured 5,266 bytes at the median on this host.
The two-client Tasks latency fixture measured 8.48 ms p95 for 100 samples with 128 large prompts.
These checks replay terminal operations onto a screen so a sparse update can complete a marker across multiple frames.

Run the release fixtures from the repository root.

```sh
cargo run --release --locked -p uniterm-server --example terminal_burst
cargo run --release --locked -p uniterm-server --example burst_render_budget
cargo run --release --locked -p uniterm-server --example burst_render_budget -- --slow
cargo test --release --locked -p uniterm-server --test task_launch task_history_pty_latency_budget -- --ignored --nocapture
cargo run --release --locked -p uniterm-server --example render_spike
cargo run --release --locked -p uniterm-server --example checkpoint_spike
```
