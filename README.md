# Bare Metal Canvas

![Load Report](./docs/figures/load_report_175kc.png)
*Result: Handled 150k concurrent clients/connections with just 5 worker threads... and the 10-year-old CPU wasn't even sweating.*

System design might be fake. I just wanted to see the absolute limits of a 10-year-old Ryzen 3600X chip using `io_uring` to tackle the Reddit r/place challenge.

### What we are doing
Building an ultra-high-throughput, low-overhead UDP/QUIC server to handle tens of thousands of concurrent client connections and pixel updates on a shared 1000x1000 canvas.

### Repository layout

| Path | What it is |
|---|---|
| `server/` | The canvas server: quiche + io_uring, Linux only |
| `client/` | The load generator, with a Quinn and an io_uring backend |
| `buffer_ring/` | io_uring receive buffers, shared by both |
| `protocol/` | The wire format and loss recovery, shared by both |
| `bench/` | Benchmark harness and reports, see [bench/README.md](bench/README.md) |
| `docker/` | Image, compose files and seccomp profile |
| `ansible/` | Setup and benchmarks on real machines, see [ansible/README.md](ansible/README.md) |
| `scripts/` | Host kernel tuning: `run_optimized.sh` applies it, `restore_defaults.sh` reverts it |
| `docs/` | Guides, reports and figures, see [docs/README.md](docs/README.md) |

### Run it

Server and one load generator in Docker, on a Linux host with at least 12 CPU threads:

```bash
docker compose -f docker/compose.yml up --build
```

Without Docker, on Linux with cmake and clang installed:

```bash
cargo run --release -p server -- --workers 2
cargo run --release -p client -- --target 127.0.0.1:4433 --clients 1000 --id test --backend uring
```

A local benchmark, on Linux or macOS with Docker (OrbStack):

```bash
python3 bench/client_bench.py --preflight
python3 bench/client_bench.py --scenario realistic
```

### Architecture

![Architecture](./docs/figures/architecture.png)

One process, `N` network workers, one canvas writer. Blue is the ingress path (pixels in), green is the egress path (canvas updates out), purple is the master thread.

- **`SO_REUSEPORT` sockets**: every worker binds its own UDP socket on port 4433, and the kernel distributes flows between them.
  - *Why*: no shared accept/receive path. A flow hashes to the same socket, so a connection's QUIC state can live on a single worker without locks.
- **`io_uring` per worker**: the worker fills the submission queue (`RecvMsgMulti`, `SendMsg`) and drains the completion queue. Both rings are shared with the kernel.
  - *Why*: one `submit_and_wait` covers a whole batch of packets instead of one syscall per packet, and a single multishot receive keeps producing completions. Receive buffers go back through a buffer ring, memory shared with the kernel, instead of one submission each. Packets are still copied from the socket into these buffers.
- **Pinned network workers**: each worker runs one event loop: drain the CQ, let `quiche` handle TLS + QUIC, then fill the SQ. A broadcast serves every connection; between broadcasts only those in a ready queue are visited, because they received a packet or a timer fired. QUIC timers sit in one heap per worker, so only those that are due cost anything, and the worker sleeps no longer than the next one. Connections, buffers and cooldowns are private to the worker.
  - *Why*: a shared-nothing design avoids lock contention and cache-line bouncing, and pinning keeps caches warm.
- **Preallocated worker memory**: about 140 MB per worker is allocated at startup: a 32 MiB RX slab (16,384 x 2 KiB), 65,536 TX slots (about 104 MB), the timing wheel (2.4 MB) and the connection tables. The kernel socket buffers, up to 32 MiB each way, come on top.
  - *Why*: the server's own packet buffers never hit the allocator on the hot path, and their memory cost is known upfront.
- **Pixel admission**: a pixel is a 5-byte datagram (`x`, `y`, `color`). The worker checks the connection's 300 s cooldown before forwarding it.
  - *Why*: rejecting early and locally means the master only sees accepted writes. The check is a single bit lookup, and pixels are read from the datagram into a reused buffer without allocating.
- **300-bucket timing wheel**: one bucket per second; expiring a bucket clears its users from the cooldown bitmap with a bitwise `AND NOT`. The event loop sleeps until I/O arrives, for at most 10 ms, and on wakeup advances the wheel by *every* second elapsed, capped at one full revolution.
  - *Why*: no per-user timers, and one pass over 8 KiB of bitmap evicts any number of users. The catch-up is needed because an I/O-driven loop is not a periodic timer: ticking once per wakeup would stretch cooldowns on a quiet worker.
- **One SPSC ring per worker**: accepted pixels go to the master through a 65,536-entry lock-free queue, drained up to 4,096 writes at a time.
  - *Why*: with exactly one producer and one consumer, no locks or CAS loops are needed. The drain cap stops a busy worker from starving the others.
- **Single-writer master**: one pinned thread owns the 1000 x 1000 canvas (1 byte per pixel) and applies all writes.
  - *Why*: a single writer removes write races, so the canvas needs no locks or per-pixel atomics.
- **Updates**: the master notes which pixels change. Every 100 ms (`--broadcast-interval-ms`) it encodes them once into numbered datagrams of at most 1,150 bytes and publishes these to all workers, which share them and never copy the canvas. A changed pixel takes 4 bytes: a 24-bit index and an 8-bit color (`--encoding wide` and `palette16` use 5 and 3).
  - *Why*: finding and encoding changes happens once rather than once per worker, and costs what changed rather than a pass over a million pixels. A chunk plus QUIC overhead fits the 1,200-byte UDP payload every QUIC path supports.
- **Snapshots on demand**: a client gets the whole canvas, RLE-compressed on a reliable QUIC stream, when it joins and when it reports a gap in the numbers. The snapshot says which updates it already contains. Workers that need one ask the master, which encodes at most one per update for all of them. After a second without changes a heartbeat carries the next number.
  - *Why*: datagrams are unreliable, but only clients that lost one need the whole canvas. A heartbeat reveals the loss of the very last update. Run detection uses AVX2 or SSE2 on x86-64.
