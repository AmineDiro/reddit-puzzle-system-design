use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Upper bounds (ms) of the latency buckets; one more bucket catches the rest.
pub const LATENCY_BOUNDS_MS: [u64; 20] = [
    1, 2, 5, 10, 20, 35, 50, 75, 100, 125, 150, 200, 300, 500, 750, 1000, 1500, 2000, 5000, 10000,
];

/// Upper bounds (us) of the scheduling lateness buckets.
pub const LATENESS_BOUNDS_US: [u64; 13] = [
    100, 250, 500, 1000, 1500, 2000, 3000, 5000, 10_000, 20_000, 50_000, 100_000, 1_000_000,
];

/// A counter with one writer, the worker thread that owns it, and any number of
/// readers. That makes an update a plain load and store instead of an atomic
/// read-modify-write, while the exporter still sees every total.
#[derive(Default)]
pub struct Counter(AtomicU64);

impl Counter {
    #[inline(always)]
    pub fn add(&self, n: u64) {
        self.0.store(self.get().wrapping_add(n), Ordering::Relaxed);
    }
    #[inline(always)]
    pub fn sub(&self, n: u64) {
        self.0.store(self.get().wrapping_sub(n), Ordering::Relaxed);
    }
    #[inline(always)]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Totals for one worker.
#[derive(Default)]
pub struct LoadMetrics {
    /// Established connections right now.
    pub active: Counter,
    /// Of those, the ones that decode what they receive.
    pub validated_active: Counter,
    pub failed: Counter,
    pub connected_total: Counter,
    /// Established connections lost without the client asking for it.
    pub dropped_total: Counter,
    /// Paints whose deadline has passed: the load we are supposed to offer.
    pub scheduled: Counter,
    /// Deadlines skipped because the generator was too far behind.
    pub missed: Counter,
    /// Offered load: paint requests accepted by the QUIC send queue.
    pub tx_pixels: Counter,
    /// Paints that overflowed the QUIC send queue, which drops silently.
    pub enqueue_errors: Counter,
    /// Delay between a deadline and the actual send.
    pub lateness: [Counter; LATENESS_BOUNDS_US.len() + 1],
    pub rx_datagrams: Counter,
    pub rx_bytes: Counter,
    /// Pixel updates received by validating clients.
    pub rx_updates: Counter,
    /// Own paints seen in a broadcast, by paint-to-visible latency.
    pub latency: [Counter; LATENCY_BOUNDS_MS.len() + 1],
    /// Own paints never seen back: rejected, lost, or already that color.
    pub paints_unseen: Counter,
    /// For a sample of clients: datagrams that reached the QUIC connection...
    pub sampled_quic_datagrams: Counter,
    /// ...and how many of them the application got to read. The difference was
    /// dropped by a full QUIC receive buffer.
    pub sampled_read_datagrams: Counter,
    /// Wire v2: clients that miss nothing as far as they know.
    pub synced: Counter,
    /// Snapshots received completely, and their size.
    pub snapshots: Counter,
    pub snapshot_bytes: Counter,
    /// Snapshots asked for because of a lost delta.
    pub resyncs: Counter,
}

impl LoadMetrics {
    pub fn record_latency(&self, latency: Duration) {
        let ms = latency.as_millis() as u64;
        let bucket = LATENCY_BOUNDS_MS.partition_point(|&bound| bound < ms);
        self.latency[bucket].add(1);
    }

    pub fn record_lateness(&self, lateness: Duration) {
        let us = lateness.as_micros() as u64;
        let bucket = LATENESS_BOUNDS_US.partition_point(|&bound| bound < us);
        self.lateness[bucket].add(1);
    }

    /// Every counter, in a fixed order, to aggregate workers field by field.
    fn counters(&self) -> impl Iterator<Item = &Counter> {
        [
            &self.active,
            &self.validated_active,
            &self.failed,
            &self.connected_total,
            &self.dropped_total,
            &self.scheduled,
            &self.missed,
            &self.tx_pixels,
            &self.enqueue_errors,
            &self.rx_datagrams,
            &self.rx_bytes,
            &self.rx_updates,
            &self.paints_unseen,
            &self.sampled_quic_datagrams,
            &self.sampled_read_datagrams,
            &self.synced,
            &self.snapshots,
            &self.snapshot_bytes,
            &self.resyncs,
        ]
        .into_iter()
        .chain(&self.latency)
        .chain(&self.lateness)
    }

    fn set_to_sum(&self, workers: &[Arc<LoadMetrics>]) {
        for (i, total) in self.counters().enumerate() {
            let sum = workers.iter().filter_map(|w| w.counters().nth(i));
            total
                .0
                .store(sum.map(Counter::get).sum(), Ordering::Relaxed);
        }
    }

    fn header() -> String {
        // The first seven columns are what bench/plot_results.py reads.
        let mut header = String::from(
            "timestamp,active,failed,tx_pixels,tx_pps,rx_dgram_s,rx_mbps,\
             connected_total,dropped_total,rx_datagrams,rx_bytes,rx_updates,paints_unseen,\
             timestamp_ms,scheduled,missed,enqueue_errors,\
             sampled_quic_datagrams,sampled_read_datagrams,validated_active,\
             synced,snapshots,snapshot_bytes,resyncs",
        );
        for bound in LATENCY_BOUNDS_MS {
            header.push_str(&format!(",latency_le_{bound}ms"));
        }
        header.push_str(",latency_gt");
        for bound in LATENESS_BOUNDS_US {
            header.push_str(&format!(",lateness_le_{bound}us"));
        }
        header.push_str(",lateness_gt");
        header
    }

    fn row(&self, last: &mut [u64; 3]) -> String {
        let now = [
            self.tx_pixels.get(),
            self.rx_datagrams.get(),
            self.rx_bytes.get(),
        ];
        let rates = [now[0] - last[0], now[1] - last[1], now[2] - last[2]];
        *last = now;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let mut row = format!(
            "{},{},{},{},{},{},{:.3},{},{},{},{},{},{},{timestamp},{},{},{},{},{},{},{},{},{},{}",
            timestamp / 1000,
            self.active.get(),
            self.failed.get(),
            now[0],
            rates[0],
            rates[1],
            rates[2] as f64 * 8.0 / 1e6,
            self.connected_total.get(),
            self.dropped_total.get(),
            now[1],
            now[2],
            self.rx_updates.get(),
            self.paints_unseen.get(),
            self.scheduled.get(),
            self.missed.get(),
            self.enqueue_errors.get(),
            self.sampled_quic_datagrams.get(),
            self.sampled_read_datagrams.get(),
            self.validated_active.get(),
            self.synced.get(),
            self.snapshots.get(),
            self.snapshot_bytes.get(),
            self.resyncs.get(),
        );
        for bucket in self.latency.iter().chain(&self.lateness) {
            row.push_str(&format!(",{}", bucket.get()));
        }
        row
    }
}

/// Write one row of cumulative values per second to `<dir>/<id>_data.csv`.
///
/// Runs on its own thread, so rows keep coming even if the load generator is
/// saturated; a stall would otherwise hide in the very metric that shows it.
pub fn spawn_csv_exporter(workers: Vec<Arc<LoadMetrics>>, id: &str, dir: &str) {
    let name = format!("{id}_data.csv");
    let file =
        std::fs::File::create(Path::new(dir).join(&name)).or_else(|_| std::fs::File::create(&name));
    let mut file = match file {
        Ok(file) => file,
        Err(e) => {
            eprintln!("Metrics disabled, cannot write {name} in {dir} or here: {e}");
            return;
        }
    };
    std::thread::spawn(move || {
        let mut last = [0; 3];
        let metrics = LoadMetrics::default();
        let _ = writeln!(file, "{}", LoadMetrics::header());
        loop {
            std::thread::sleep(Duration::from_secs(1));
            metrics.set_to_sum(&workers);
            if writeln!(file, "{}", metrics.row(&mut last)).is_err() {
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_match_the_header() {
        let metrics = LoadMetrics::default();
        let columns = LoadMetrics::header().split(',').count();
        assert_eq!(metrics.row(&mut [0; 3]).split(',').count(), columns);
    }

    #[test]
    fn workers_are_summed() {
        let workers = [Arc::new(LoadMetrics::default()), Arc::default()];
        workers[0].rx_bytes.add(3);
        workers[1].rx_bytes.add(4);
        workers[1].record_lateness(Duration::from_secs(9));
        let total = LoadMetrics::default();
        total.set_to_sum(&workers);
        assert_eq!(total.rx_bytes.get(), 7);
        assert_eq!(total.lateness.last().unwrap().get(), 1);
        // Catches a field that was added to the struct but not to `counters`.
        let fields = std::mem::size_of::<LoadMetrics>() / std::mem::size_of::<Counter>();
        assert_eq!(total.counters().count(), fields);
    }

    #[test]
    fn latency_lands_in_the_right_bucket() {
        let metrics = LoadMetrics::default();
        for ms in [0, 1, 2, 100, 101, 60_000] {
            metrics.record_latency(Duration::from_millis(ms));
        }
        let counts: Vec<u64> = metrics.latency.iter().map(Counter::get).collect();
        assert_eq!(counts[0], 2); // <= 1 ms
        assert_eq!(counts[1], 1); // <= 2 ms
        assert_eq!(counts[8], 1); // <= 100 ms
        assert_eq!(counts[9], 1); // <= 125 ms
        assert_eq!(*counts.last().unwrap(), 1);
    }
}
