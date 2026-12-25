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
instead of 0.028. That is too little for the extra code. To bring it back,
revert `12b1423`.

## The price of simple code

We removed the changes without a gain and compared before (`9c47eec`) and after
(`9b4d142`), 3 runs each. CPU per update rose by 2.6%, from 0.113 to 0.116 us.
Memory fell by 6%. We accept that: the code is shorter and has less `unsafe`.

Later, `4bee13e` removed counters that nothing reads. It was not measured on its
own.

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
- Only 10,000 clients on 2 workers were measured.

## Run it again

The table comes from the scripts and the load generator of that time, because
the message format changed in between:

```bash
git checkout 9c47eec
python3 bench/campaign.py --client 28b09da --baseline 28b09da --head c7f0443 \
    --repetitions 2 --ramp-secs 3 --warmup-secs 5 --measure-secs 12
```

For newer commits, see [bench/README.md](../bench/README.md).
