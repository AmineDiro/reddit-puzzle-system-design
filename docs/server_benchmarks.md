# Server results

This page lists what we changed in the server and what each change did.

**Result: for the same traffic, the server needs 60% less CPU, sends 70% fewer
bytes and uses 41% less memory than the version with all bugs fixed.**

Baseline (`28b09da`) against the final version (`9b4d142`), 3 runs each:

| | Before | After | Change |
|---|---:|---:|---:|
| CPU per update delivered to a client | 0.290 us | 0.116 us | -60% |
| Bytes per update delivered to a client | 15.5 | 4.66 | -70% |
| CPU cores used by the 2 workers | 1.41 | 0.58 | -59% |
| Memory | 1,098 MB | 646 MB | -41% |
| 99% of paints are visible within | 300 ms | 125 ms | -58% |

## How we measured

- Server and load generator run in Docker on one Mac, in a Linux VM with 6 CPUs.
  Three CPUs each. The server has 2 workers.
- 10,000 clients. Each paints a random pixel every 20 seconds, and everybody
  receives every change. That is about 4.9 million pixel updates per second.
- The load generator is always the same build (`28b09da`).
- Each commit has 2 runs, in mixed order: 3 s to connect, 5 s to settle, 12 s of
  measuring.
- With 2 runs, differences under about 5% may be chance.

These numbers compare commits with each other. They do not say how fast the
server is on real hardware.

## Optimizations

Change against the previous commit. A minus is good.

| # | Commit | Change | CPU per update | Bytes per update | Memory | Now |
|---|---|---|---:|---:|---:|---|
| 1 | `86f8cfb` | Find a connection without allocating memory | +0.9% | -0.3% | -0.2% | removed, no gain |
| 2 | `c6038ca` | Keep connections in one table | **-6.6%** | +0.2% | **-13%** | kept |
| 3 | `034091b` | Give receive buffers back through shared memory | -0.9% | +0.2% | +0.1% | removed, no gain |
| 4 | `b0742ce` | 4 bytes per changed pixel instead of 5 | +1.1% | **-6.1%** | -0.4% | kept |
| 5 | `6345744` | Compute changes once, not once per worker | -2.6% | -1.2% | +0.8% | kept, 6 and 7 need it |
| 6 | `c07534b` | Send the full canvas only to clients that need it | -0.8% | **-68%** | **-33%** | kept |
| 7 | `32d2042` | Serve only connections with something to do | **-58%** | +0.2% | +0.1% | kept |
| 8 | `c7f0443` | Visit a connection when its timer is due | +1.0% | -0.2% | +6.9% | removed |
| 9 | `9c47eec` | `--broadcast-interval-ms`, the time between updates | - | - | - | an option, see below |

Number 6 also cut the time until 99% of paints are visible from 300 ms to 138 ms.

Number 8 does help when nobody paints: 10,000 idle clients cost 0.012 CPUs
instead of 0.028. That is too little for the extra code. The code
is in `c7f0443`.

## The price of simple code

We removed the changes without a gain and compared before (`9c47eec`) and after
(`9b4d142`), 3 runs each. CPU per update rose by 2.6%, from 0.113 to 0.116 us.
Memory fell by 6%. We accept that: the code is shorter and has less `unsafe`.

Later, `4bee13e` removed counters that nothing reads. It was not measured on its
own.

## Known limits

We raised the number of players until the server broke. Same setup as above, but
with up to 30,000 players and 10 s to settle.

![Limits](figures/limits.svg)

**With 2 workers, 22,000 players work well**: 99% are up to date and 99% of
paints are visible within 200 ms. Above that, the workers run out of CPU.

Before (`cbf4526`), an overloaded server lost updates, answered with full
canvases, and that overloaded it more. After (`8f94bb8`), it holds 2,000 more
players. Far above the limit, it is still as bad as before.

| Commit | Change |
|---|---|
| `fd57720` | Each update, a worker sends only a limited amount of full canvases. |
| `0ac85f5` | A client that missed updates gets these again, not the full canvas. |
| `8f94bb8` | All missed updates are merged into one list with the latest colors. |
| `63a5525` | `--max-clients` refuses players above a chosen number. |

- **Refusing works:** 40,000 players tried to join a server with room for 20,000.
  Exactly 20,000 got in, and they still saw 99% of paints within 200 ms.
- **Merging is fast:** 5 us for 4 missed updates, 155 us for a whole minute.

To choose `--max-clients`, measure the limit on your own machine and stay a bit
below it.

## Less CPU for 20,000 players

A profile showed that the workers wait for RAM about a quarter of the time: the
data of 20,000 players does not fit into the CPU cache. So we load it less often.

![CPU](figures/cpu.svg)

Each commit against the version before it, 3 runs each:

| Commit | Change | Worker CPU |
|---|---|---:|
| `c48ed70` | Read the clock once per timer check, not once per player | -2.6% |
| `5d64ead` | Keep all timers in one small list | -3.8% |
| `f5af64f` | Remove the clock thread and unused code | +1.6%, but simpler |
| `dfd8044` | Queue and send an update in one visit per player | -3.7% |
| `0d547a7` | Read the clock once per round of the worker loop | no change, but simpler |

Together the workers went from 1.49 to 1.36 cores, **9% less**. The picture shows
one recording of each version, so its numbers differ a little.

## The master alone

`server/examples/master_bench.rs` runs the real master without a network. On an
Apple M4 Pro it takes at least 17 million paints per second and stays on time
with the queues of 200 workers. One million players who paint every 5 minutes
need 3,300 per second. **The master is not the bottleneck.**

It needs Linux:

```bash
cargo run --release -p server --example master_bench -- 100 50000
```

## From the master to the workers

The master puts a pointer to each update into one queue per worker. Before, all workers
took it from one list behind a `Mutex`, all at the same moment. Alone, without a server,
on an Apple M4 Pro (median of 1,500 updates, the middle one of 3 runs):

| Workers | Mutex: a worker has the update after | Queues |
|---:|---:|---:|
| 1 | 0.7 us | 0.3 us |
| 2 | 5.4 us | 0.3 us |
| 4 | 14 us | 0.5 us |
| 8 | 19 us | 1.5 us |

With 192 threads on its 14 cores, the master needs 31 us per update instead of 0.8 us,
ten times per second. A worker needs 0.3 us instead of 9 us, and no system call: a busy
`Mutex` calls `futex`. Players do not notice either, an update takes 150 ms to be visible.

## Saving the canvas

`--canvas-file PATH` keeps the canvas in a file. Once per second, if something changed,
the master hands all 1,000,000 pixels to the disk with one io_uring request and goes on.
It never waits (`server/src/disk.rs`).

**Why no log, as in a database?** Each pixel is one byte. If a write stops halfway, a
pixel has its old or its new color, and both are fine. A crash loses the paints of about
the last second.

On the laptop, 12,000 players 2 to 100 ms away, 2 workers, 2 runs each:

| | In memory only | Saved every second |
|---|---|---|
| CPU cores used by the workers | 0.440 and 0.438 | 0.424 and 0.434 |
| 50% / 99% of paints visible within | 150 / 300 ms | 150 / 300 ms |

- **The master** needs 0.27 ms per save (median). About half of that is comparing the
  canvas with the last saved one.
- **System calls of the master:** one `io_uring_enter` per second.
- **The disk** has the canvas safely after 1.7 ms (99%: 7 ms).
- **After `kill -9`** the server continued with 1,083 painted pixels of 1,091 accepted paints.

This was a virtual disk with btrfs, not yet a real server. Writing 1 MB per second is at
most 87 GB per day, which matters for the life of a small SSD.

## Idea: fewer confirmations

Our simulated players confirm every update. In a quick test they confirmed only
every 4th, and the workers needed 28% less CPU (1.37 to 0.99 cores, 2 runs each).
26,000 players then worked well, 30,000 did not.

This is not in the code. The browser decides how often it confirms, so the
server would have to ask for it, and we found no support for that in quiche.

## Broadcast interval

How often clients get updates is the strongest setting. 2 runs each:

| Interval | CPU per update | Bytes per update | Half of the paints visible within | 99% within |
|---:|---:|---:|---:|---:|
| 50 ms | 0.228 us | 5.34 | 50 ms | 100 ms |
| 100 ms (default) | 0.114 us | 4.67 | 75 ms | 138 ms |
| 200 ms | 0.059 us | 4.34 | 125 ms | 300 ms |
| 500 ms | 0.028 us | 4.15 | 300 ms | 750 ms |
| 750 ms | 0.028 us | 5.39 | 500 ms | 1,000 ms |

Twice the interval costs half the CPU, up to 500 ms. Beyond that there is no
gain, and bytes go up again. We did not look into why.

## Fixes

These came first. They make the server correct, not fast. All are tested on
Linux.

| Commit | Before | Now |
|---|---|---|
| `6178f54` | Changing the system clock could stall timers. | Timers use a clock that only moves forward. |
| `6c94502` | A worker without traffic slept through its timers. | It wakes at least every 10 ms. |
| `5495855` | Some finished network operations were dropped. | All are handled. |
| `1883c26` | A refused paint started the cooldown. | Only an accepted paint does. |
| `779c13f` | A new client could inherit the cooldown of an old one. | It starts without one. |
| `0418835` | Clients that vanished were never removed. | They are removed after 60 seconds. |
| `8932c4a` | Some errors lost receive buffers. | Every buffer goes back. |
| `873e783` | Parts of the full canvas were too big to send. | All parts fit. |
| `e16241e` | A snapshot could be overwritten while a worker read it. | It cannot. |

Together they did not change the CPU cost beyond the noise. `873e783` made
traffic grow from 5.8 to 19.2 bytes per update and memory by 87%, because the
full canvas now really arrives. Optimization 6 removed that cost again.

## Not tested yet

- Nothing has run on real servers. The Ansible playbook for it exists but has
  never been used.
- Only 2 workers were measured, on one laptop.
- Above 22,000 players the load generator lost packets too, because it used too
  few sockets. With `--endpoints 256` it loses none up to 26,000 players. The
  limit stays at about 22,000.

## Run it again

The table comes from the scripts and the load generator of that time, because
the message format changed in between:

```bash
git checkout 9c47eec
python3 bench/campaign.py --client 28b09da --baseline 28b09da --head c7f0443 \
    --repetitions 2 --ramp-secs 3 --warmup-secs 5 --measure-secs 12
```

For newer commits, see [bench/README.md](../bench/README.md).
