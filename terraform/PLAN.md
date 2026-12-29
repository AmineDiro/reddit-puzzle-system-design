# Plan: measure the server on real machines

**Goal:** know exactly how many players one worker, and one whole machine, can serve.

Two rented machines, one for the server and one for the players. Each has 2 Intel
E5-2670 v3 CPUs (24 cores together) and a 10 Gbit/s network. Both together cost
€1.81 per hour plus VAT. We need about 90 minutes and stop after 2 hours.

## Before renting

- [x] The benchmark runs on two machines (`bench/remote.py`), tested with containers
- [x] The API key and the project number work
- [ ] Add the missing profiling: waiting for RAM, misses by function, shared memory, network card
- [ ] Add switches for the tunings we compare
- [ ] One command for steps 2 to 6
- [ ] Repeat the full test with containers
- [ ] Credit in the Cherry Servers account

## Steps

| | What we do | Minutes |
|---|---|---|
| 1 | `terraform apply`, wait for `/root/ready`, compile | 15 |
| 2 | Check the network speed (`iperf3`), the CPU counters and a run with 4,000 players | 10 |
| 3 | Find the limit for 1, 2, 4 and 11 workers, adding players step by step | 25 |
| 4 | Compare tunings, one at a time | 15 |
| 5 | Profile | 10 |
| 6 | Repeat the best limit 3 times, then send twice as many players as allowed | 10 |
| 7 | Check that the results are on the laptop, then `terraform destroy` | 5 |

If step 2 shows a problem that we can't fix in 30 minutes, we delete the machines
and fix it on the laptop.

11 workers and the master fill the 12 cores of one CPU. More workers would use the
second CPU, whose access to the first one's memory is slower.

## When does a limit count?

- 99% of paints are visible within 200 ms.
- At least 99% of the players are up to date.
- The players' machine is not the bottleneck.

We test two speeds, because the traffic depends on how often people paint:

- **One paint every 20 seconds:** heavy use. By our estimate, 10 Gbit/s is full at
  about 78,000 players.
- **One paint every 5 minutes:** much less traffic, so it should show the limit of the CPU.

## Tuning

`setup.sh` always does this:

- big socket buffers
- no firewall tracking of game packets
- full CPU speed

`remote.py` gives each worker its own core, on the CPU next to the network card.

We compare these with the same number of players, twice each. We keep only what
clearly helps:

1. Network interrupts on cores without a worker
2. Fewer, larger interrupts
3. Huge memory pages

## Profiling

Profiling slows the server down, so these are separate runs.

| Question | Tool |
|---|---|
| Where does the CPU time go? | `perf record`, shown as a flamegraph |
| How many cache misses and wrong branch guesses? | `perf stat` |
| Does the CPU wait for RAM? Is it the RAM of the other CPU? | `perf stat` with Intel's own counters |
| Which function causes the misses? | `perf record` on cache misses |
| Do the master and the workers fight over the same memory? | `perf c2c` |
| Does the network card drop packets? | `ethtool -S` |

Our laptop can't count cache misses. So step 2 checks these counters first.

## Data

After each run its files are copied to a folder in `bench_results/` on the laptop.
If something breaks, we lose at most one run.

| File | What is in it |
|---|---|
| `run.json` | commit, settings, results and problems |
| `loadgen-*_data.csv` | what the players saw: delays, connections, updates |
| `workers.csv` | counters of each worker |
| `server_system.jsonl`, `loadgen_system.jsonl` | CPU, memory, traffic and lost packets, every second |
| `perf.txt` | cache misses and branch guesses |
| `perf.script.gz` | data for the flamegraph |

The new profiling will add its own files. Afterwards the charts go into the report.

## At the end

`terraform destroy` stops the billing. Check in the Cherry Servers portal that no
machine is left. If the laptop fails, delete them there by hand.
