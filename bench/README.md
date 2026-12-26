# How to run the benchmarks

The benchmark starts the server and a load generator (a program that simulates
thousands of players) in Docker, measures for a few seconds and prints a table.
It can do this for any commit, so you can see what a change did.

## 1. What you need

- Docker with a Linux VM. On a Mac we use [OrbStack](https://orbstack.dev).
- At least 6 CPUs and 8 GB of memory for the VM.
- Python 3. No packages.

If you have several Docker installations, choose one first:

```bash
docker context use orbstack
```

All commands run from the top folder of the repository.

## 2. Check your machine

```bash
python3 bench/campaign.py --preflight
```

This builds the server once, which takes a few minutes the first time. A good
result has only `ok` lines. The `note` is harmless:

```text
ok    io_uring setup
ok    bounded wait (EXT_ARG)
ok    RecvMsgMulti + ProvideBuffers
note  32 MiB socket buffers: clamped to 7324 KiB by net.core.rmem_max
```

## 3. First run

```bash
python3 bench/campaign.py HEAD --repetitions 1
```

One run takes about a minute, plus a few minutes if something must be compiled.
The result looks like this:

```text
| Metric | Median | Range |
|---|---:|---:|
| CPU us per delivered update | 0.117 | 0.117 to 0.117 |
| Bytes per delivered update | 4.7 | 4.7 to 4.7 |
| Worker CPU cores | 0.569 | 0.569 to 0.569 |
| Memory MB | 646 | 646 to 646 |
| Delivered updates/s | 4,844,240 | 4,844,240 to 4,844,240 |
| P50 latency ms | 75 | 75 to 75 |
| P99 latency ms | 150 | 150 to 150 |
```

Everything is saved in `bench_results/`. Git ignores this folder.

## 4. Compare two commits

```bash
python3 bench/campaign.py HEAD~1 HEAD
```

Each commit runs 3 times, in mixed order. To test changes you have not committed
yet, use `HEAD WORKTREE`.

To compare two versions of the load generator:

```bash
python3 bench/campaign.py --vary client HEAD~1 HEAD
```

## 5. Measure many commits

```bash
python3 bench/campaign.py 47be50b..HEAD --dry-run    # show the plan and the time
python3 bench/campaign.py 47be50b..HEAD              # run it
```

This takes every commit of the range that changes the server. The report path is
the last line. If you stop it, run the same command again: it continues where it
stopped.

The message format changed at `47be50b`. Start the range there or later. For the
older commits, see [docs/server_benchmarks.md](../docs/server_benchmarks.md#run-it-again).

Useful options: `--repetitions 2`, `--clients 5000`, `--scenario tx`. The
workloads are in `scenarios.json`. `--help` lists everything.

## 6. Read the numbers

- An **update** is one changed pixel that reaches one client.
- **P50 / P99 latency**: half / 99% of the paints are visible within this time.
- Look at **CPU per delivered update** first. Lower is better.
- **Verdict** is empty when the change is under 2% or the runs overlap. Then you
  cannot say that anything changed.
- CPU numbers move by about 5% between runs. For a small change use
  `--repetitions 5`.
- Compare only runs made on the same machine on the same day.
- Do not compile or run other containers meanwhile.
- The numbers compare commits. They do not tell you how fast a real server is.

## 7. Real machines

`remote.py` runs the benchmark on two machines over SSH: one for the server, one
for the players. [terraform/README.md](../terraform/README.md) shows how to rent
two of them for a few hours.

```bash
python3 bench/remote.py --server root@1.2.3.4 --client root@1.2.3.5 \
    --address 10.0.0.1 --workers 1 --clients 4000 6000 8000
```

It also counts the cache misses of the workers (`perf.txt` in the results).

## How it works

`campaign.py` builds each commit in a container and keeps the binaries in a
Docker volume. For each run it starts `docker/compose.bench.yml`. Do not start
that file by hand: it needs values that the script fills in.

| Container | CPUs | Job |
|---|---|---|
| server | 0-2 | the server |
| loadgen | 3-5 | the simulated players |
| monitor | 3-5 | notes CPU, memory and network use once per second |

Files: `harness.py` builds and runs, `analyze.py` turns raw files into numbers,
`scenarios.json` holds the workloads, `loadgen.sh` and `sampler.py` run inside
the containers. `plot_results.py` and `visualize_load.py` are older scripts for
results of `ansible/benchmark.yml`; `requirements.txt` lists what they need.

## Problems

| You see | Do this |
|---|---|
| `Operation not permitted` from io_uring | Docker blocked io_uring. The benchmark uses `docker/seccomp-io-uring.json` to allow it; use the same file if you start containers yourself. |
| `a server worker is saturated` | The server has no CPU left. Use fewer `--clients`. |
| `other containers share this VM` | Stop them, or expect noisy numbers. |

## Clean up

```bash
docker volume rm canvas-bench-artifacts canvas-bench-cache
docker image rm canvas-bench-builder
rm -r bench_results
```
