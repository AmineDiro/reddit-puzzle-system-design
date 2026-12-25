# Bare Metal Canvas

![Load Report](./figures/load_report_175kc.png)
*Result: Handled 150k concurrent clients/connections with just 5 worker threads... and the 10-year-old CPU wasn't even sweating.*

System design might be fake. I just wanted to see the absolute limits of a 10-year-old Ryzen 3600X chip using `io_uring` to tackle the Reddit r/place challenge.

### What we are doing
Building an ultra-high-throughput, low-overhead UDP/QUIC server to handle tens of thousands of concurrent client connections and pixel updates on a shared 1000x1000 canvas.

### Architecture

![Architecture](./figures/architecture.png)

One process, `N` network workers, one canvas writer. Blue is the ingress path (pixels in), green is the egress path (canvas updates out), purple is the master thread.

- **`SO_REUSEPORT` sockets**: every worker binds its own UDP socket on port 4433, and the kernel distributes flows between them.
  - *Why*: no shared accept/receive path. A flow hashes to the same socket, so a connection's QUIC state can live on a single worker without locks.
- **`io_uring` per worker**: the worker fills the submission queue (`RecvMsgMulti`, `SendMsg`, `ProvideBuffers`) and drains the completion queue. Both rings are shared with the kernel.
  - *Why*: one `submit_and_wait` covers a whole batch of packets instead of one syscall per packet, and a single multishot receive keeps producing completions.
- **Pinned network workers**: each worker runs one event loop: drain the CQ, let `quiche` handle TLS + QUIC, then fill the SQ. Connections, buffers and cooldowns are private to the worker.
  - *Why*: a shared-nothing design avoids lock contention and cache-line bouncing, and pinning keeps caches warm.
- **Preallocated worker memory**: a 32 MiB RX slab, 65,536 TX slots, the cooldown bitmap and the timing wheel are all allocated at startup.
  - *Why*: the server's own packet buffers never hit the allocator on the hot path, and their memory cost is known upfront.
- **Pixel admission**: a pixel is a 5-byte datagram (`x`, `y`, `color`). The worker checks the connection's 300 s cooldown before forwarding it.
  - *Why*: rejecting early and locally means the master only sees accepted writes. The check is a single bit lookup.
- **300-bucket timing wheel**: one bucket per second; expiring a bucket clears its users from the cooldown bitmap with a bitwise `AND NOT`. The event loop sleeps until I/O arrives, so on wakeup it advances the wheel by *every* second elapsed, capped at one full revolution.
  - *Why*: no per-user timers. The catch-up is needed because an I/O-driven loop is not a periodic timer: ticking once per wakeup would stretch cooldowns on a quiet worker.
- **One SPSC ring per worker**: accepted pixels go to the master through a 65,536-entry lock-free queue, drained up to 4,096 writes at a time.
  - *Why*: with exactly one producer and one consumer, no locks or CAS loops are needed. The drain cap stops a busy worker from starving the others.
- **Single-writer master**: one pinned thread owns the 1000 x 1000 canvas (1 byte per pixel) and applies all writes.
  - *Why*: a single writer removes write races, so the canvas needs no locks or per-pixel atomics.
- **Snapshot pool**: every 100 ms the master copies the canvas into the next of 16 slots, RLE-compresses it, then atomically publishes the slot's index.
  - *Why*: workers read a published snapshot while the master keeps writing elsewhere, and compression is done once rather than once per worker.
- **Broadcast**: each worker diffs the new snapshot against the last one it sent and queues only the changed pixels, in chunks of at most 1,200 bytes. Every 60th broadcast is a full RLE canvas instead.
  - *Why*: diffs keep egress small. Datagrams are unreliable, so the periodic full canvas lets clients recover from lost diffs. 1,200 bytes leaves headroom to fit in one packet.

### Optimizations Done
- **Preallocation**: Before Quic starts allocating any inner stream buffers for connections, each worker thread stakes out roughly ~245 MB of RAM globally (plus 64 MB unpinned socket kernel memory):
    - Buffer Slab for iouring Rx: 65,535 * 2048 = ~134.2 MB
    - Transmit Pool for Tx: 65,536 elements * ~1588 bytes (struct size) = ~104.1 MB
    - Quic Connection HashMaps: At 100k capacity, these structures take ~2 MB - 4 MB empty.
    - Last Sent Canvas: 1 million bytes = ~1 MB
    - Free Tx Indices & CQE cache: ~1.5 MB
    - Kernel Socket Buffers: Technically kernel-space, but you allocated a huge buffer constraint: 32MB send / 32MB receive = 64 MB.
- **`io_uring` & Massive UDP Opti**: Maximized throughput using `RecvMsgMulti`/`SendMsg` batching in `io_uring`. Combined with `32MB` kernel buffers, `SO_REUSEPORT` for lockless thread load balancing, and `ProvideBuffers` for zero-copy buffer replenishment to entirely eliminate syscall overheads userspace <-> kernel.
- **Lock-Free Master/Worker Architecture**: Designed a master tick process to handle global active canvas bounds, preventing heavy lock contention in worker hot loops. Workers only handle pixel updates and broadcasting. Master communicates with workers via SPSC lockfree channel.
- **Delta State Broadcasting**: Implemented a system where workers maintain local canvas copies and broadcast only the diffs of changed cells to clients, significantly reducing CPU spikes and connection drops.
- **Fast RLE Compression**: Developed sub-millisecond Run-Length Encoding leveraging SIMD to compress full canvas snapshots prior to transmission.
- **Zero-Allocation Datagram Unpacking**: Refactored QUIC payload operations to build `PixelDatagram` records directly from raw receive buffers.
- **SIMD Timing Wheel for Cooldowns**: Built a custom tick-based timing wheel backed by raw Bitmaps for pixel cooldowns. Evictions happen via massive `O(1)` bitwise `AND NOT` operations instead of tracking individualized user timeouts or iterating HashMaps.
