use clap::{Parser, ValueEnum};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod buffer_ring;
#[cfg(any(target_os = "linux", test))]
mod engine;
mod metrics;
mod pending;
mod quinn_backend;
mod schedule;
mod socket;
mod tls;
mod tx;
#[cfg(target_os = "linux")]
mod uring_backend;
mod wire;
mod workload;

use metrics::LoadMetrics;
use socket::BufferArgs;
use workload::WorkloadArgs;

/// Load generator. The defaults reproduce the original fixed-pixel workload.
#[derive(Parser, Debug, Clone)]
struct Args {
    #[arg(long)]
    target: String,
    #[arg(long)]
    clients: usize,
    /// Unique name of this process: names the metrics file and seeds the RNG.
    #[arg(long)]
    id: String,
    /// Connections are opened at random times within this window.
    #[arg(long, alias = "ramp-ms", default_value_t = 10000)]
    max_conn_jitter: u64,
    /// Nobody paints before this long after process start.
    #[arg(long, default_value_t = 0)]
    warmup_ms: u64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    #[arg(long, value_enum, default_value = "quinn")]
    backend: Backend,
    /// Wire format the server speaks. v2 needs the io_uring backend.
    #[arg(long, value_enum, default_value = "v1")]
    wire: Wire,
    /// Independent threads to spread the clients over. With more than one,
    /// each is pinned to its own core.
    #[arg(long, default_value_t = 1)]
    workers: usize,
    /// UDP sockets per worker. Each source port hashes to one server worker,
    /// so use many more endpoints than server workers.
    #[arg(long, alias = "endpoints-per-worker", default_value_t = 64)]
    endpoints: usize,
    /// Reconnect after a failed or lost connection.
    #[arg(long)]
    reconnect: bool,
    /// Close each connection after a random lifetime up to twice this value,
    /// then reconnect. 0 disables churn.
    #[arg(long, default_value_t = 0)]
    churn_lifetime_ms: u64,
    /// Clients that decode every broadcast, to measure updates and
    /// paint-to-visible latency. The others only count datagrams and bytes,
    /// after full QUIC processing.
    #[arg(long, default_value_t = 256)]
    validate_clients: usize,
    #[command(flatten)]
    workload: WorkloadArgs,
    #[command(flatten)]
    buffers: BufferArgs,
    #[arg(long, default_value = "/metrics")]
    metrics_dir: String,
}

/// Everything the simulated users of one worker have in common.
struct Shared {
    args: Args,
    addr: SocketAddr,
    paint_after: Instant,
    metrics: Arc<LoadMetrics>,
    started: Instant,
}

impl Shared {
    fn us_since_start(&self, now: Instant) -> u64 {
        (now - self.started).as_micros() as u64
    }

    /// Clients keep their index, and so their random stream, whatever the
    /// number of workers.
    fn clients_of(&self, worker: usize) -> impl Iterator<Item = usize> + use<> {
        (worker..self.args.clients).step_by(self.args.workers)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
enum Wire {
    /// The original untagged datagrams.
    V1,
    /// Numbered deltas and snapshots on streams, see the `protocol` crate.
    V2,
}

/// How a worker drives its connections.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Backend {
    /// Quinn on Tokio: the reference implementation.
    Quinn,
    /// quinn-proto in a plain io_uring loop. Linux only.
    Uring,
}

fn main() {
    let args = Args::parse();
    let addr = args
        .target
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .parse()
        .expect("--target must be IP:PORT");
    assert!(args.workers > 0, "--workers must be at least 1");
    let supported = args.wire == Wire::V1 || matches!(args.backend, Backend::Uring);
    assert!(supported, "--wire v2 needs --backend uring");
    println!("Starting {} with {args:?}", args.id);

    // Only cores this process may use, so a container CPU set is respected.
    let cores = core_affinity::get_core_ids().unwrap_or_default();
    let started = Instant::now();
    let paint_after = started + Duration::from_millis(args.warmup_ms);
    let mut metrics = Vec::new();
    let mut threads = Vec::new();
    for worker in 0..args.workers {
        let worker_metrics = Arc::new(LoadMetrics::default());
        let shared = Shared {
            args: args.clone(),
            addr,
            paint_after,
            started,
            metrics: worker_metrics.clone(),
        };
        metrics.push(worker_metrics);
        // Several processes on one machine would all pin to the first cores.
        let pin = args.workers > 1 && args.workers <= cores.len();
        let core = pin.then(|| cores[worker]);
        let thread = std::thread::Builder::new()
            .name(format!("shard-{worker}"))
            .spawn(move || {
                if let Some(core) = core {
                    core_affinity::set_for_current(core);
                }
                match shared.args.backend {
                    Backend::Quinn => quinn_backend::run(worker, shared),
                    #[cfg(target_os = "linux")]
                    Backend::Uring => uring_backend::run(worker, shared),
                    #[cfg(not(target_os = "linux"))]
                    Backend::Uring => panic!("--backend uring needs Linux"),
                }
            })
            .expect("failed to start a worker");
        threads.push(thread);
    }
    metrics::spawn_csv_exporter(metrics, &args.id, &args.metrics_dir);
    for thread in threads {
        thread.join().expect("a worker panicked");
    }
}
