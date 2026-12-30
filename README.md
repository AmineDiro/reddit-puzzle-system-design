# Bare Metal Canvas

![Load Report](./docs/figures/load_report_175kc.png)
*Result: Handled 150k concurrent clients/connections with just 5 worker threads... and the 10-year-old CPU wasn't even sweating.*

System design might be fake. I just wanted to see the absolute limits of a 10-year-old Ryzen 3600X chip using `io_uring` to tackle the Reddit r/place challenge.

### What we are doing
Building an ultra-high-throughput, low-overhead UDP/QUIC server to handle tens of thousands of concurrent client connections and pixel updates on a shared 1000x1000 canvas.

### Known limits

![Limits](./docs/figures/limits.svg)

On a laptop (Apple M4 Pro, Linux VM), 2 workers serve 22,000 players who each
paint every 20 seconds: 99% of paints are visible within 200 ms. Above that,
the CPU is the limit. Measure your own machine, then set `--max-clients` and the
server refuses everybody above it.

More numbers: [docs/server_benchmarks.md](docs/server_benchmarks.md).

### Repository layout

| Path | What it is |
|---|---|
| `server/` | The canvas server: quiche + AF_XDP, Linux only |
| `xdp-filter/` | The eBPF program that hands game packets to the server, see [docs/AF_XDP.md](docs/AF_XDP.md) |
| `client/` | The load generator: simulates thousands of players, Linux only |
| `protocol/` | The message format, used by both |
| `bench/` | Benchmarks: how to run them, see [bench/README.md](bench/README.md) |
| `docker/` | Image, compose files and seccomp profile |
| `ansible/` | Setup and benchmarks on real machines, see [ansible/README.md](ansible/README.md) |
| `scripts/` | Host kernel tuning: `run_optimized.sh` applies it, `restore_defaults.sh` reverts it |
| `docs/` | Guides, reports and figures, see [docs/README.md](docs/README.md) |

### Run it

This branch needs Linux and root, because the server takes packets directly from
the network card. Compile with cmake and clang installed, and name the card:

```bash
cargo build --release -p server -p client
sudo ./target/release/server --interface eth0 --workers 2
```

The server gives the card one queue per worker. The players must be on another
machine: packets to yourself never reach the card. To try it on one machine,
also on a Mac with [OrbStack](https://orbstack.dev), use the test with a virtual
cable: `bench/xdp/compare.sh terraform af-xdp`. The Docker files are for the
version with io_uring.

To measure the speed or compare two commits, follow [bench/README.md](bench/README.md).

### Architecture

![Architecture](./docs/figures/architecture.png)

One process with several network threads (workers) and one thread that owns the
canvas (the master). In the picture, blue is pixels coming in, green is updates
going out, purple is the master.

- **One queue of the network card per worker.** The card sends each client to one queue.
  - *Why*: a connection lives on one worker, so workers share nothing and need no locks.
- **AF_XDP.** A small eBPF program in the network driver puts game packets straight into the worker's memory. The worker writes answers there too, with all headers. See [docs/AF_XDP.md](docs/AF_XDP.md).
  - *Why*: the network code of Linux costs more than anything else we do.
- **Work only where needed.** A worker touches a connection only when a packet arrives, a timer fires or there is an update to send. Every 20 ms it checks the timers.
  - *Why*: 10,000 quiet connections cost almost nothing.
- **Cooldown at the door.** A player may paint once every 300 seconds. The worker checks this with one bit per player.
  - *Why*: refused paints never reach the master.
- **Timing wheel.** Cooldowns end in 300 buckets, one per second. Each second one bucket is cleared.
  - *Why*: no timer per player.
- **One queue per worker.** Accepted pixels travel to the master through a queue with one writer and one reader.
  - *Why*: such a queue needs no lock.
- **One writer.** Only the master changes the 1000 x 1000 canvas.
  - *Why*: no two threads ever write the same pixel.
- **Updates.** Every 100 ms the master packs the changed pixels, 4 bytes each, into numbered datagrams. It puts a pointer to them into a queue for each worker, and all workers send the same bytes.
  - *Why*: the work is done once, not once per worker or per client. And no worker waits for another: there is no lock.
- **Catching up.** A client that sees a gap in the numbers says what it has. The server merges everything since then into one list with the latest color of each pixel. It keeps the last 600 updates, one minute.
  - *Why*: datagrams can get lost, and 1 or 2 KB usually repair that.
- **Full canvas on demand.** A client gets the whole canvas when it joins, when it misses more than that minute, or when the merged list would be bigger.
  - *Why*: it is often a hundred times bigger than a merged list.
- **Repairs have a limit.** Per update, a worker starts at most 2 MB of full canvases and 2 MB of merged lists. The others wait for the next one.
  - *Why*: an overloaded server loses packets. Without a limit, repairing them would overload it more.
- **A maximum number of clients.** `--max-clients N` sets how many each worker accepts. The server ignores everybody above that.
  - *Why*: a full server should turn new players away, not slow down everybody.
