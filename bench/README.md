# Benchmarks

## Current harness

Runs any commit in Docker, server and load generator on separate CPUs of one
machine. Needs Python 3 and Docker, nothing else. Raw files go to
`bench_results/`, which is not committed.

| Script | Purpose |
|---|---|
| `client_bench.py` | One run of one scenario; `--preflight` checks Docker, kernel and io_uring |
| `compare.py` | Two load generator versions in alternating runs, with a verdict per metric |
| `sweep.py` | One version over several values of an option |
| `saturate.py` | The highest load one version sustains |
| `client_report.py` | Tables and plots of the load generator campaign, from the list in `client_campaign.json` |

They share `harness.py` (build and run a commit), `analyze.py` (raw files to
metrics), `scenarios.json` (workloads and machine profiles), and, inside the
containers, `loadgen.sh` and `sampler.py`.

## Older scripts

For results collected by `ansible/benchmark.yml` or by hand:

| Script | Purpose |
|---|---|
| `plot_results.py` | Six-panel report from one results directory |
| `visualize_load.py` | Load report from early load generator CSV files; it expects a `tx_pixels_s` column that current versions no longer write |

`requirements.txt` lists their Python packages.
