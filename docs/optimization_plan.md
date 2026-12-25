# Optimization campaign plan

Goal: establish realistic performance for Bare Metal Canvas, then measure each
optimization in isolation. The architecture stays the same: one process, one
pinned thread per network worker, one canvas writer, no async runtime in the
server.

## Order of work

1. **Benchmark baseline**: worker-local server counters, realistic load
   scenarios, client-side metrics. No server behaviour change.
2. **Campaign tooling**: build, deploy, run and compare any commit range from
   macOS through the existing Ansible inventory.
3. **Correctness fixes**: one commit each. The last one is the
   *correctness-fixed baseline* that every optimization is compared against.
4. **Optimizations 1-9**: one commit each.

## Findings from reading the code

| # | Finding | Where | Kind |
|---|---|---|---|
| 1 | The load generator always paints `(100, 200, 255)`, so after the first write every delta is empty | client | benchmark |
| 2 | Full 1200-byte chunks exceed quiche's writable datagram size (1200-byte UDP payload minus QUIC overhead). `dgram_send` fails and the error is discarded | worker | correctness |
| 3 | The worker sleeps in `submit_and_wait(1)`; ticks, broadcasts and timeouts wait for unrelated I/O | worker | correctness |
| 4 | Scheduling uses the wall clock | time | correctness |
| 5 | A reused connection id inherits the previous connection's cooldown | transport | correctness |
| 6 | Invalid coordinates and a full SPSC queue consume the cooldown | worker | correctness |
| 7 | Snapshot slots are recycled without checking for readers; comparing slot indices misses an exact lap | canvas | correctness |
| 8 | Half-open connections have no idle timeout, so they hold an id forever | transport | correctness |
| 9 | CQEs past 65,535 per wakeup are dropped, leaking buffers; `EINTR`/`EBUSY` panic the worker | worker | correctness |
| 10 | Every worker diffs the full canvas and every connection is visited on every wakeup | worker | performance |

## The network budget comes first

At 500 accepted updates/s, a client must receive every update. With 4-byte
entries that is 2 kB/s of payload plus roughly 10 packets/s x 80 B of headers:

    150,000 clients x 2.8 kB/s x 8 = 3.4 Gbit/s

This does not fit a 1 Gbit/s NIC no matter how efficient the server is. With
5-byte entries, and before periodic full snapshots, it is about 4 Gbit/s. The
realistic scenario at 150k connections therefore needs a 10 Gbit/s path. On
1 Gbit/s hardware, scale the client count down (about 40k) and say so.

## Validation levels

Each commit is reported at one of these levels:

- **macOS**: unit tests and lints of platform-independent code.
- **Linux VM**: tests and a small client/server run on a local Linux kernel.
  This proves function, not performance.
- **Bare metal**: the campaign. Performance claims require this level.
