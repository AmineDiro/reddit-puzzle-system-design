//! Low-overhead observability.
//!
//! Every thread owns one cache-line-aligned block of counters and is its only
//! writer, so an increment is a plain load + store with no locked instruction
//! and no sharing between workers. A background thread reads all blocks once
//! per second and appends the cumulative values to CSV files. Rates are derived
//! offline, which makes a missed sample harmless.

use crate::master::PixelWrite;
use crate::spsc::SpscRingBuffer;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A counter with a single writer thread and any number of readers.
#[derive(Default)]
pub struct Counter(AtomicU64);

impl Counter {
    #[inline(always)]
    pub fn add(&self, n: u64) {
        // Not a read-modify-write: the owning thread is the only writer.
        self.0
            .store(self.0.load(Ordering::Relaxed) + n, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn inc(&self) {
        self.add(1);
    }

    #[inline(always)]
    pub fn set(&self, n: u64) {
        self.0.store(n, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn raise_to(&self, n: u64) {
        if n > self.get() {
            self.set(n);
        }
    }

    #[inline(always)]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Declares a counter block and the matching CSV header, so they cannot drift.
macro_rules! counters {
    ($(#[$meta:meta])* $name:ident { $($(#[$field_meta:meta])* $field:ident,)* }) => {
        $(#[$meta])*
        #[derive(Default)]
        #[repr(align(128))]
        pub struct $name {
            $($(#[$field_meta])* pub $field: Counter,)*
        }

        impl $name {
            pub const NAMES: &'static [&'static str] = &[$(stringify!($field)),*];

            pub fn values(&self) -> Vec<u64> {
                vec![$(self.$field.get()),*]
            }
        }
    };
}

counters! {
    /// Counters owned by one network worker. Cumulative unless marked gauge.
    WorkerStats {
        /// Gauge: connections that completed the handshake.
        established,
        /// Gauge: all tracked connections, including handshaking and draining.
        connections,
        udp_rx_packets,
        udp_rx_bytes,
        udp_tx_packets,
        udp_tx_bytes,
        /// Well-formed paint requests.
        pixels_received,
        /// Paint requests handed to the master.
        pixels_accepted,
        pixels_rejected_cooldown,
        pixels_rejected_invalid,
        /// Datagrams that are not a paint request.
        datagrams_malformed,
        /// Paint requests lost because the master queue was full.
        spsc_dropped,
        dgram_enqueued,
        dgram_enqueue_queue_full,
        dgram_enqueue_too_large,
        /// Datagram enqueue refused for any other reason (e.g. handshaking).
        dgram_enqueue_other_error,
        /// `conn.send()` calls that produced a packet.
        send_packets,
        /// `conn.send()` calls that had nothing to send.
        send_done,
        flush_visits,
        timeout_visits,
        sqes_submitted,
        cqes,
        /// Returns from the blocking io_uring wait.
        wakeups,
        /// Lifetime maximum of CQEs handled in one wakeup.
        cqes_per_wakeup_max,
        /// Receives that failed because no buffer was provided (ENOBUFS).
        rx_buffers_exhausted,
        rx_errors,
        tx_errors,
        tx_pool_exhausted,
        /// Snapshots started, one per client that needed one.
        snapshots_sent,
        snapshot_bytes_sent,
        heartbeats,
        delta_broadcasts,
        /// Size of delta broadcasts, counted once per broadcast.
        delta_broadcast_bytes,
        delta_broadcast_updates,
        /// Sum of the time between consecutive publications seen, in ms.
        broadcast_interval_ms_sum,
        /// Number of intervals in `broadcast_interval_ms_sum`.
        broadcast_intervals,
        /// Lifetime maximum interval, in ms.
        broadcast_interval_ms_max,
    }
}

counters! {
    /// Counters owned by the master thread.
    MasterStats {
        pixels_applied,
        publications,
        publication_interval_ms_sum,
        publication_interval_ms_max,
        snapshots_encoded,
        snapshot_encoded_bytes,
    }
}

/// Appends counters to `workers.csv` and `master.csv` once per second.
pub fn spawn_exporter(
    dir: &Path,
    workers: Vec<(Arc<WorkerStats>, Arc<SpscRingBuffer<PixelWrite>>)>,
    master: Arc<MasterStats>,
) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut worker_csv = BufWriter::new(File::create(dir.join("workers.csv"))?);
    let mut master_csv = BufWriter::new(File::create(dir.join("master.csv"))?);
    writeln!(
        worker_csv,
        "timestamp_ms,worker,spsc_occupancy,{}",
        WorkerStats::NAMES.join(",")
    )?;
    writeln!(master_csv, "timestamp_ms,{}", MasterStats::NAMES.join(","))?;

    std::thread::Builder::new()
        .name("stats".into())
        .spawn(move || {
            loop {
                let row = || -> io::Result<()> {
                    let now = unix_ms();
                    for (id, (stats, queue)) in workers.iter().enumerate() {
                        let values = join(&stats.values());
                        writeln!(worker_csv, "{now},{id},{},{values}", queue.len())?;
                    }
                    writeln!(master_csv, "{now},{}", join(&master.values()))?;
                    worker_csv.flush()?;
                    master_csv.flush()
                };
                if let Err(e) = { row }() {
                    eprintln!("stats exporter stopped: {e}");
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        })?;
    Ok(())
}

fn join(values: &[u64]) -> String {
    let values: Vec<String> = values.iter().map(u64::to_string).collect();
    values.join(",")
}

/// Wall-clock time, only used to line up files from different machines.
fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_line_up_with_their_names() {
        let stats = WorkerStats::default();
        stats.established.set(7);
        stats.broadcast_interval_ms_max.raise_to(9);
        stats.broadcast_interval_ms_max.raise_to(3);

        let values = stats.values();
        assert_eq!(values.len(), WorkerStats::NAMES.len());
        assert_eq!(WorkerStats::NAMES[0], "established");
        assert_eq!(values[0], 7);
        assert_eq!(*values.last().unwrap(), 9);
    }
}
