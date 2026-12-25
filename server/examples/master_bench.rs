//! How much can the master take? Runs the real master against any number of
//! worker queues, without any network.
//!
//!     cargo run --release -p server --example master_bench -- <workers> <paints/s>
//!
//! 0 paints/s means as many as possible.

use rand::{Rng, SeedableRng, rngs::StdRng};
use server::canvas::Canvas;
use server::master::{MasterCore, PixelWrite};
use server::spsc::SpscRingBuffer;
use server::updates::UpdateLog;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};

const INTERVAL_MS: u64 = 100;
const WARMUP: Duration = Duration::from_millis(500);
const MEASURE: Duration = Duration::from_secs(3);
/// More threads than fast cores would measure the scheduler.
const PAINTERS: usize = 8;

type Queue = Arc<SpscRingBuffer<PixelWrite>>;

fn random_paint(rng: &mut StdRng) -> PixelWrite {
    PixelWrite {
        x: rng.gen_range(0..1000),
        y: rng.gen_range(0..1000),
        color: rng.r#gen(),
    }
}

/// Fill `queues` forever, at `rate` paints per second or as fast as possible.
fn paint(queues: Vec<Queue>, rate: u64, seed: u64, pushed: &AtomicU64, full: &AtomicU64) {
    let mut rng = StdRng::seed_from_u64(seed);
    let paints: Vec<_> = (0..1 << 16).map(|_| random_paint(&mut rng)).collect();
    let start = Instant::now();
    let mut sent = 0;
    for i in 0.. {
        while rate > 0 && sent >= (start.elapsed().as_secs_f64() * rate as f64) as u64 {
            sleep(Duration::from_millis(1));
        }
        let queue = &queues[i / 64 % queues.len()];
        match queue.push(paints[i % paints.len()]) {
            Ok(()) => pushed.fetch_add(1, Relaxed),
            Err(_) => full.fetch_add(1, Relaxed),
        };
        sent += 1;
    }
}

/// Read updates like a worker. Returns how long the reads with news took.
fn read(log: &UpdateLog) -> Vec<Duration> {
    let (end, mut seen, mut times) = (Instant::now() + WARMUP + MEASURE, 0, Vec::new());
    while Instant::now() < end {
        let start = Instant::now();
        if let Some(update) = log.since(seen).last() {
            times.push(start.elapsed());
            seen = update.version;
        }
        sleep(Duration::from_micros(500));
    }
    times
}

fn percentile(times: &mut [Duration], p: f64) -> f64 {
    times.sort();
    let last = times.len() - 1;
    times[(last as f64 * p) as usize].as_secs_f64() * 1e6
}

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<u64>().unwrap());
    let (workers, rate) = (args.next().unwrap() as usize, args.next().unwrap());
    let queues: Vec<Queue> = (0..workers).map(|_| Queue::default()).collect();

    let start = Instant::now();
    for _ in 0..10_000 {
        for queue in &queues {
            std::hint::black_box(queue.pop().is_none());
        }
    }
    let empty_round = start.elapsed().as_secs_f64() * 1e9 / 1e4;

    let log = Arc::new(UpdateLog::default());
    let master = MasterCore::new(queues.clone(), Canvas::new(), log.clone(), INTERVAL_MS);
    spawn(move || master.run(0));

    let [pushed, full] = [(); 2].map(|_| &*Box::leak(Box::new(AtomicU64::new(0))));
    let painters = PAINTERS.min(workers);
    for i in 0..painters {
        let own = queues.iter().skip(i).step_by(painters).cloned().collect();
        spawn(move || paint(own, rate / painters as u64, i as u64, pushed, full));
    }
    // Flat out there is no core left for the readers.
    let readers: Vec<_> = (0..if rate > 0 { workers } else { 0 })
        .map(|_| log.clone())
        .map(|log| spawn(move || read(&log)))
        .collect();

    // What the master took: pushed and no longer queued.
    let taken = || pushed.load(Relaxed) - queues.iter().map(|q| q.len() as u64).sum::<u64>();
    sleep(WARMUP);
    let (start, before) = (Instant::now(), taken());
    let (mut version, mut published, mut gaps) = (log.since(0).len() as u64, start, Vec::new());
    while start.elapsed() < MEASURE {
        if let Some(update) = log.since(version).last() {
            version = update.version;
            gaps.push(published.elapsed());
            published = Instant::now();
        }
        sleep(Duration::from_micros(50));
    }
    let per_second = (taken() - before) as f64 / start.elapsed().as_secs_f64();
    gaps.remove(0);
    print!(
        "{workers:3} workers: {:8.3} M paints/s, {:3.0}% refused, update every {:.1} ms (worst {:.1}), empty round {empty_round:.0} ns",
        per_second / 1e6,
        100.0 * full.load(Relaxed) as f64 / (full.load(Relaxed) + pushed.load(Relaxed)) as f64,
        percentile(&mut gaps, 0.5) / 1e3,
        percentile(&mut gaps, 1.0) / 1e3,
    );
    let mut reads: Vec<_> = readers
        .into_iter()
        .flat_map(|r| r.join().unwrap())
        .collect();
    if !reads.is_empty() {
        print!(
            ", read {:.1} us (99%: {:.1})",
            percentile(&mut reads, 0.5),
            percentile(&mut reads, 0.99)
        );
    }
    println!();
}
