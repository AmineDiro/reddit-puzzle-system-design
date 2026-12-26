# Load generator results

The load generator simulates thousands of players. It has to be cheap: CPU time
it burns is CPU time the server cannot use in a test. This page lists what we
tried and what each change did.

**Result: the load generator needs 30% less CPU and 31% less memory than the first
version, for the same traffic. The code was then made simpler, and that did not
make it slower.**

![Before and after](client_campaign/total.svg)

## How we measured

- Server and load generator run in Docker on one Mac, in a Linux VM with 6 CPUs.
  Three CPUs each.
- The server is always the same build (`c68c4e9`). Only the client changes.
- Each change is compared with the commit just before it, in 3 runs each. The
  runs alternate, so a slow moment of the machine hits both sides.
- A run is 5 s to connect, 8 s to settle and 20 s of measuring.
- A run counts only if all clients are connected, at least 99% of the planned
  paints were sent, and neither side ran out of CPU.
- "No gain" means the difference is under 2%, or the runs overlap.

These numbers compare commits with each other. They do not say how fast the
program is on a real server.

Two workloads:

- **Many clients**: 10,000 clients paint every 20 s and receive everything. The
  client receives about 99,000 datagrams (UDP packets) per second.
- **Many paints**: 1,000 clients send 25,000 paints per second.

## What each change did

CPU change per datagram against the previous commit. A minus is good.

| Commit | Change | Many clients | Many paints | Now |
|---|---|---:|---:|---|
| `410352a` | Share the TLS settings, cut paints from one block | no gain | +5% | sharing kept, blocks removed |
| `4c24112` | One process with several threads instead of several processes | no gain | not run | removed |
| `daf4523` | Counters without atomic operations | no gain | not run | removed |
| `dd7a13a` | One timer list instead of one timer per client | no gain | -5% | kept |
| `3029f75` | Only some clients decode what they receive | -3% | not run | kept |
| `43968e5` | Newer version of the Quinn library | +34% | no gain | reverted |
| `2ea70c0` | Our own io_uring loop instead of Tokio and Quinn | -33% | -18% | kept |
| `f013949` | Send many packets with one system call | unclear | no gain | removed |
| `16bbcff` | Hand receive buffers back through shared memory | -2% | no gain | removed, 200 lines for too little |

![Each step](client_campaign/steps.svg)

io_uring is a Linux interface that lets a program hand many network operations
to the kernel at once. Tokio wakes a task for every connection. Our loop only
touches the connections that have something to do.

## All numbers

From the first version (`c68c4e9`) to `16bbcff`, measured directly against each
other:

| Workload | Clients | CPU cores | Memory | Sent/s | Received/s | Planned paints sent | 99% of paints late by at most | Speedup |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Many clients | 10,000 | 0.51 | 422 MB | 487 | 99,173 | 100% | 10 ms | 1.43x (1.42 to 1.45) |
| Many paints | 1,000 | 0.14 | 57 MB | 24,997 | 158 | 100% | 5 ms | 1.38x (1.32 to 1.54) |

Raw values of every run are in [client_campaign/results.csv](client_campaign/results.csv).

## Highest load

One run per step, so read these as rough values.

- **Paints, one CPU**: 167,000 per second work, 220,000 do not. At that point
  the server is full as well.
- **CPU at 170,000 paints/s**: 0.48 cores, against 0.73 with Quinn.
- **Connections, two processes**: 20,000 clients need 0.94 cores, against 1.39
  with Quinn. The server was the limit.
- **All 10,000 clients connect at once**: all succeed, at 25 KB each. With Quinn
  9,759 succeed, at 46 KB each.

## Settings to use

- One process per CPU, started side by side.
- `--endpoints 64`, the default. An endpoint is one UDP socket. With 8 of them
  the kernel dropped 461,000 packets, with 32 it dropped 950, with 64 none. 256
  cost 10% more CPU.

## The simple version

After these measurements we took out everything without a clear gain, and all
code that used the Quinn library. The message format also changed. We compared
the client before and after this clean-up, against the same server, 3 runs each:

| Workload | CPU per datagram | Memory |
|---|---:|---:|
| Many clients | 4.27 to 4.24 us (-0.7%, no change) | 421 to 396 MB (-6%) |
| Many paints | 3.82 to 3.96 us (+3.6%, runs overlap) | 57 to 56 MB (-2.5%) |

These numbers cannot be compared with the table above: the server is a newer one
and the machine was quieter.

## Run it again

See [bench/README.md](../bench/README.md). To compare two versions of the client:

```bash
python3 bench/campaign.py --vary client HEAD~1 HEAD
```

The table above was made with older scripts and the Quinn client. Both are in
the history at `16bbcff`.
