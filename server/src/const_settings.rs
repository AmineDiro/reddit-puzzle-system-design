// =============================================================================
// const_settings.rs — Single source of truth for all server constants
// =============================================================================
//
// ┌─────────────────────────────────────────────────────────────────────────────┐
// │  TUNING GUIDE                                                              │
// │                                                                            │
// │  1. Set MAX_CONNECTIONS_PER_WORKER to desired connection ceiling.           │
// │  2. The cooldown constants auto-derive from it.                            │
// │  3. Set CANVAS_WIDTH/HEIGHT for your canvas dimensions.                    │
// │  4. Everything else adapts. Check MEMORY BUDGET at the bottom.             │
// └─────────────────────────────────────────────────────────────────────────────┘

use std::time::Duration;

// ---------------------------------------------------------------------------
// Network & Transport  (BASE)
// ---------------------------------------------------------------------------

/// Default server listening port (QUIC / UDP).
pub const SERVER_PORT: u16 = 4433;

/// Maximum payload size when sending datagrams to clients.
/// Sized for standard Ethernet MTU (1500).
pub const DGRAM_MAX_SEND_SIZE: usize = 1500;

// ---------------------------------------------------------------------------
// Per-Worker Connection Limits  (BASE — most things derive from this)
// ---------------------------------------------------------------------------

/// Maximum number of concurrent QUIC connections a single worker can hold.
/// This is the **primary tuning knob**: cooldown bitset size and timing
/// wheel width derive from it.
///
/// Must be a multiple of 64 so the cooldown bitset packs evenly into u64s.
pub const MAX_CONNECTIONS_PER_WORKER: usize = 65_536;

// ---------------------------------------------------------------------------
// Broadcasting
// ---------------------------------------------------------------------------

/// Maximum chunk size when broadcasting canvas data to clients.
///
/// Heuristic: must fit in one UDP packet after all headers.
///   quiche sends UDP payloads of at most 1200 bytes, the size every QUIC path
///   supports, and rejects datagrams that do not fit in one. Headers and the
///   AEAD tag take up to 45 bytes with the longest connection id.
pub const BROADCAST_CHUNK_SIZE: usize = 1150;

/// How often the master publishes what changed, unless the command line says
/// otherwise (milliseconds).
pub const BROADCAST_INTERVAL_MS: u64 = 100;

/// How often the master saves the canvas, if it changed. A crash loses the
/// paints since.
pub const SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// Updates that can wait for a worker. If it is stuck for longer, it misses some
/// and its clients get a snapshot. A power of two.
pub const UPDATE_QUEUE_LEN: usize = 1024;

/// When nothing changes, clients get a heartbeat with the number of the next
/// delta, so that they notice if the last one was lost: once after the first
/// time, then regularly (milliseconds).
pub const FIRST_HEARTBEAT_MS: u64 = 1_000;
pub const HEARTBEAT_INTERVAL_MS: u64 = 5_000;

/// Snapshot bytes a worker starts to send per update. Everybody else waits for
/// the next update. Without a limit, an overloaded server loses packets, which
/// makes clients ask for snapshots, which overload it more.
pub const MAX_SNAPSHOT_BYTES_PER_UPDATE: usize = 2_000_000;

/// The same limit for the merged updates of clients that missed some.
pub const MAX_CATCH_UP_BYTES_PER_UPDATE: usize = 2_000_000;

// ---------------------------------------------------------------------------
// Cooldown Bitset  (derived from MAX_CONNECTIONS_PER_WORKER)
// ---------------------------------------------------------------------------

/// Number of u64 chunks in the cooldown bitset.
/// Each u64 tracks BITS_PER_COOLDOWN_CHUNK connections.
/// Bits per chunk in the cooldown bitset (= 64 for u64).
const BITS_PER_COOLDOWN_CHUNK: usize = std::mem::size_of::<u64>() * 8;
pub const COOLDOWN_ARRAY_LEN: usize = MAX_CONNECTIONS_PER_WORKER / BITS_PER_COOLDOWN_CHUNK;

// ---------------------------------------------------------------------------
// Timing Wheel
// ---------------------------------------------------------------------------

/// Number of ticks in the timing wheel (1 tick = 1 second).
/// Determines how long a user stays on cooldown before being evicted.
/// 300 ticks = 5 minutes.
pub const TIMING_WHEEL_TICKS: usize = 300;

// ---------------------------------------------------------------------------
// Network card (AF_XDP)
// ---------------------------------------------------------------------------

/// Frames of 2 KB for receiving, and as many again for sending. A power of
/// two. A worker with 2,300 players gets 23 packets per millisecond, so it can
/// be away for 170 ms. An update needs one frame per player; if there are more
/// players than frames, the rest waits until the first packets are out.
pub const NIC_FRAMES: u32 = 4096;

/// Tell the card about new packets after this many. Where Linux copies, it
/// sends at most 32 per system call.
pub const NIC_KICK_EVERY: usize = 32;

/// A worker that is late sends an update to this many players, then receives,
/// and so on. The answers of all players would not fit into the frames.
pub const WORKER_SEND_AT_ONCE: u32 = 256;

/// A worker sleeps after a round with fewer packets than this.
pub const WORKER_WAIT_FOR: usize = 32;

/// How long it sleeps. Every packet can wait this long.
pub const WORKER_MAX_WAIT: Duration = Duration::from_millis(1);

// ---------------------------------------------------------------------------
// Canvas
// ---------------------------------------------------------------------------

/// Canvas width in pixels.
pub const CANVAS_WIDTH: usize = 1000;

/// Canvas height in pixels.
pub const CANVAS_HEIGHT: usize = 1000;

/// Total number of pixels in the canvas (1 byte per pixel).
pub const CANVAS_SIZE: usize = CANVAS_WIDTH * CANVAS_HEIGHT;

// ---------------------------------------------------------------------------
// SPSC Ring Buffer  (worker → master pixel queue)
// ---------------------------------------------------------------------------

/// Capacity of each per-worker SPSC ring buffer. Must be a power of two.
pub const SPSC_CAPACITY: usize = 65_536;

/// Maximum number of pixel writes the master drains from each worker queue
/// per iteration of its hot loop.
pub const MASTER_BATCH_DRAIN: usize = 4096;

// ---------------------------------------------------------------------------
// QUIC / quiche Configuration
// ---------------------------------------------------------------------------

/// Close a connection after this long without a packet from its client
/// (milliseconds). Clients must send keep-alives more often than this.
pub const QUIC_IDLE_TIMEOUT_MS: u64 = 60_000;

/// Initial QUIC max data (connection-level flow control window).
pub const QUIC_INITIAL_MAX_DATA: u64 = 10_000_000;

/// Initial max stream data for locally-initiated bidirectional streams.
pub const QUIC_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL: u64 = 1_000_000;

/// Initial max stream data for remotely-initiated bidirectional streams.
pub const QUIC_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE: u64 = 1_000_000;

/// Initial max stream data for unidirectional streams.
pub const QUIC_INITIAL_MAX_STREAM_DATA_UNI: u64 = 1_000_000;

/// Maximum number of concurrent bidirectional streams.
pub const QUIC_INITIAL_MAX_STREAMS_BIDI: u64 = 100;

/// Maximum number of concurrent unidirectional streams.
pub const QUIC_INITIAL_MAX_STREAMS_UNI: u64 = 100;

/// Datagram send and receive queue depth inside quiche.
///
/// Heuristic: must hold all chunks of one broadcast round per connection.
///   A round is typically 1-5 datagrams. dgram_send is best-effort: if a
///   client cannot keep up, the overflow is dropped, the client sees the gap
///   and asks for it later. The limit bounds the memory of a slow client to
///   about 150 KB.
pub const QUIC_DGRAM_QUEUE_LEN: usize = 128;

// ---------------------------------------------------------------------------
// Connection Maintenance
// ---------------------------------------------------------------------------

/// How often a worker looks for expired connection timers.
pub const TIMER_CHECK_INTERVAL: Duration = Duration::from_millis(20);

// =============================================================================
// MEMORY BUDGET PER WORKER  (compile-time computed, for documentation)
// =============================================================================
//
// These are not used at runtime — they exist so you can see the memory impact
// of your tuning choices at compile time (e.g., via a const assertion or
// printing them in a build script).

/// Frames shared with the network card.
pub const MEM_NIC: usize = 2 * NIC_FRAMES as usize * 2048;

/// Cooldown bitset: one per worker.
pub const MEM_COOLDOWN: usize = COOLDOWN_ARRAY_LEN * std::mem::size_of::<u64>();

/// Timing wheel: TIMING_WHEEL_TICKS copies of the cooldown bitset.
pub const MEM_TIMING_WHEEL: usize = TIMING_WHEEL_TICKS * MEM_COOLDOWN;

/// Total estimated heap memory per worker (bytes).
pub const MEM_PER_WORKER: usize = MEM_NIC + MEM_COOLDOWN + MEM_TIMING_WHEEL;

/// The master's canvas, the copy it compares with, and room for the worst-case
/// compressed canvas. Published updates come on top; they are small.
pub const MEM_CANVAS: usize = 4 * CANVAS_SIZE;

/// Pretty-print the pre-calculated memory budget to stdout.
pub fn print_mem_footprint(num_workers: usize) {
    let to_mb = |bytes: usize| bytes as f64 / 1024.0 / 1024.0;

    println!("+----------------------------------------------------------------------------+");
    println!("|  MEMORY FOOTPRINT REPORT                                                  |");
    println!("+----------------------------------------------------------------------------+");
    println!("  Per-Worker Heap Usage:");
    println!("    - Network Frames:     {:>8.2} MB", to_mb(MEM_NIC));
    println!("    - Cooldown Bitset:    {:>8.2} MB", to_mb(MEM_COOLDOWN));
    println!(
        "    - Timing Wheel:       {:>8.2} MB ({} ticks)",
        to_mb(MEM_TIMING_WHEEL),
        TIMING_WHEEL_TICKS
    );
    println!("    ----------------------------------");
    println!(
        "    TOTAL PER WORKER:     {:>8.2} MB",
        to_mb(MEM_PER_WORKER)
    );
    println!();
    println!("  Global Shared Memory:");
    println!("    - Canvas:             {:>8.2} MB", to_mb(MEM_CANVAS));
    println!("    ----------------------------------");

    let total_est = (MEM_PER_WORKER * num_workers) + MEM_CANVAS;
    println!(
        "  ESTIMATED TOTAL RSS:    {:>8.2} MB (for {} workers)",
        to_mb(total_est),
        num_workers
    );
    println!("+----------------------------------------------------------------------------+");
}
