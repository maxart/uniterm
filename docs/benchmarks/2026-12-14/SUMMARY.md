# Comparative benchmark results

3 marketing trials on one host; median of run medians, with no pooled samples.
Ranges describe the spread of run medians, not confidence intervals.

| Contender | Balanced index | Run range |
| --- | ---: | ---: |
| uniterm | 88.31 | 88.06 to 88.42 |
| tmux | 83.38 | 82.35 to 83.94 |
| herdr | 39.10 | 38.69 to 39.54 |

Each cell shows the median and the minimum-to-maximum run-median range.

| Metric | Uniterm | Herdr | tmux |
| --- | ---: | ---: | ---: |
| server_startup_ready | 6.006 ms (5.520 ms to 6.010 ms) | 48.120 ms (47.830 ms to 49.158 ms) | 9.424 ms (9.368 ms to 9.494 ms) |
| control_command_latency | 0.499 ms (0.498 ms to 0.509 ms) | 0.786 ms (0.784 ms to 0.789 ms) | 0.867 ms (0.795 ms to 1.090 ms) |
| daemon_idle_cohort_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 0.160 % core (0.157 % core to 0.160 % core) | 0.000 % core (0.000 % core to 0.000 % core) |
| daemon_idle_cohort_rss | 16.02 MiB (15.96 MiB to 16.06 MiB) | 25.96 MiB (25.95 MiB to 25.98 MiB) | 9.71 MiB (9.69 MiB to 9.82 MiB) |
| foreground_idle_cohort_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 0.550 % core (0.530 % core to 0.553 % core) | 0.003 % core (0.003 % core to 0.003 % core) |
| foreground_idle_cohort_rss | 24.09 MiB (24.08 MiB to 24.11 MiB) | 41.33 MiB (41.32 MiB to 41.37 MiB) | 14.64 MiB (14.40 MiB to 14.70 MiB) |
| terminal_input_to_visible | 2.121 ms (2.120 ms to 2.122 ms) | 4.177 ms (4.144 ms to 4.177 ms) | 2.146 ms (2.117 ms to 2.457 ms) |
| terminal_output_completion | 162.447 ms (151.521 ms to 163.374 ms) | 174.264 ms (173.258 ms to 175.243 ms) | 223.539 ms (221.382 ms to 227.620 ms) |
| binary_size | 15818.47 KiB (15818.47 KiB to 15818.47 KiB) | 29575.85 KiB (29575.85 KiB to 29575.85 KiB) | 1615.30 KiB (1615.30 KiB to 1615.30 KiB) |
| client_render_output | 10.33 KiB (9.78 KiB to 10.59 KiB) | 26.79 KiB (26.76 KiB to 26.94 KiB) | 725.60 KiB (686.73 KiB to 822.94 KiB) |
| daemon_idle_root_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 0.160 % core (0.157 % core to 0.160 % core) | 0.000 % core (0.000 % core to 0.000 % core) |
| daemon_idle_root_rss | 11.74 MiB (11.62 MiB to 11.75 MiB) | 21.68 MiB (21.68 MiB to 21.69 MiB) | 5.43 MiB (5.38 MiB to 5.44 MiB) |
| foreground_idle_root_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 0.550 % core (0.530 % core to 0.553 % core) | 0.003 % core (0.003 % core to 0.003 % core) |
| foreground_idle_root_rss | 19.74 MiB (19.65 MiB to 19.75 MiB) | 36.97 MiB (36.95 MiB to 36.99 MiB) | 10.26 MiB (10.06 MiB to 10.29 MiB) |
| isolated_state_size | 1768.70 KiB (1768.70 KiB to 1768.70 KiB) | 5.42 KiB (5.42 KiB to 5.42 KiB) | 0.00 KiB (0.00 KiB to 0.00 KiB) |
| live_suite_shutdown | 31.861 ms (30.501 ms to 31.879 ms) | 306.557 ms (305.255 ms to 307.341 ms) | 14.590 ms (12.318 ms to 15.333 ms) |
| multiclient_3_idle_cohort_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 1.090 % core (1.060 % core to 1.103 % core) | 0.007 % core (0.007 % core to 0.007 % core) |
| multiclient_3_idle_cohort_rss | 37.41 MiB (37.35 MiB to 39.34 MiB) | 70.85 MiB (70.62 MiB to 71.06 MiB) | 24.28 MiB (24.11 MiB to 24.29 MiB) |
| multiclient_3_idle_root_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 1.090 % core (1.060 % core to 1.103 % core) | 0.007 % core (0.007 % core to 0.007 % core) |
| multiclient_3_idle_root_rss | 32.99 MiB (32.98 MiB to 34.96 MiB) | 66.41 MiB (66.28 MiB to 66.62 MiB) | 19.91 MiB (19.73 MiB to 19.93 MiB) |
| multiclient_3_input_to_visible | 2.119 ms (2.116 ms to 2.125 ms) | 4.177 ms (4.170 ms to 4.183 ms) | 2.163 ms (2.130 ms to 2.176 ms) |
| multipane_16_idle_cohort_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 1.160 % core (1.100 % core to 1.173 % core) | 0.003 % core (0.000 % core to 0.003 % core) |
| multipane_16_idle_cohort_rss | 91.46 MiB (91.21 MiB to 91.73 MiB) | 110.05 MiB (109.72 MiB to 110.34 MiB) | 79.60 MiB (79.40 MiB to 79.73 MiB) |
| multipane_16_idle_root_cpu | 0.000 % core (0.000 % core to 0.000 % core) | 1.160 % core (1.100 % core to 1.173 % core) | 0.003 % core (0.000 % core to 0.003 % core) |
| multipane_16_idle_root_rss | 22.23 MiB (21.99 MiB to 22.27 MiB) | 40.70 MiB (40.66 MiB to 40.71 MiB) | 10.16 MiB (10.05 MiB to 10.34 MiB) |
| multipane_process_count | 18.000 processes (18.000 processes to 18.000 processes) | 18.000 processes (18.000 processes to 18.000 processes) | 18.000 processes (18.000 processes to 18.000 processes) |
| multipane_suite_shutdown | 33.848 ms (28.438 ms to 34.848 ms) | 306.317 ms (304.510 ms to 306.483 ms) | 14.175 ms (12.926 ms to 16.379 ms) |
| pane_close_recovery | 95.972 % (95.883 % to 96.484 %) | 97.281 % (97.231 % to 97.303 %) | 99.826 % (99.826 % to 99.832 %) |
| pane_close_rss | 26.60 MiB (26.15 MiB to 26.68 MiB) | 42.69 MiB (42.64 MiB to 42.71 MiB) | 14.57 MiB (14.34 MiB to 14.69 MiB) |
| pane_memory_slope | 4594.453 KiB/pane (4586.329 KiB/pane to 4616.612 KiB/pane) | 4680.053 KiB/pane (4646.565 KiB/pane to 4685.612 KiB/pane) | 4446.112 KiB/pane (4439.612 KiB/pane to 4452.712 KiB/pane) |
| resize_storm_cpu | 20.000 ms CPU (20.000 ms CPU to 30.000 ms CPU) | 60.000 ms CPU (40.000 ms CPU to 60.000 ms CPU) | 10.000 ms CPU (10.000 ms CPU to 20.000 ms CPU) |
| resize_storm_rss | 47.98 MiB (47.93 MiB to 47.98 MiB) | 50.80 MiB (50.67 MiB to 50.90 MiB) | 15.59 MiB (15.35 MiB to 15.62 MiB) |
| resize_storm_settle | 9.091 ms (8.914 ms to 9.649 ms) | 217.513 ms (216.668 ms to 217.798 ms) | 210.321 ms (207.133 ms to 210.900 ms) |
| restart_ready | 5.700 ms (5.234 ms to 5.737 ms) | 39.628 ms (35.640 ms to 47.831 ms) | 9.716 ms (9.579 ms to 10.036 ms) |
| server_shutdown | 27.292 ms (27.184 ms to 31.386 ms) | 306.057 ms (305.111 ms to 306.923 ms) | 11.949 ms (11.681 ms to 14.898 ms) |
| terminal_output_ingest_rate | 21.136 MiB/s (21.022 MiB/s to 22.658 MiB/s) | 19.701 MiB/s (19.591 MiB/s to 19.816 MiB/s) | 15.359 MiB/s (15.084 MiB/s to 15.508 MiB/s) |

CPU scoring applies the harness 0.1%-of-one-core floor and one-percent tie rule.
Observed zero CPU is not proof of zero CPU use; the terminal observer polls at about 2 ms.
Desktop applications remained running. Claims apply to this host and workload.
The generated report, raw JSON, statistics JSON/CSV and provenance accompany this summary.
