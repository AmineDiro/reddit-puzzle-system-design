//! Simulates thousands of players: one io_uring thread per process.

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused))]

use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

mod engine;
mod metrics;
mod pending;
mod schedule;
mod tls;
#[cfg(target_os = "linux")]
mod uring;
mod workload;

use metrics::LoadMetrics;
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
    #[arg(long, default_value_t = 10000)]
    max_conn_jitter: u64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// UDP sockets. Each source port hashes to one server worker, so use many
    /// more endpoints than server workers.
    #[arg(long, default_value_t = 64)]
    endpoints: usize,
    /// Reconnect after a failed or lost connection.
    #[arg(long)]
    reconnect: bool,
    /// Ignore this share of the received packets, like a bad network.
    #[arg(long, default_value_t = 0.0)]
    loss_percent: f64,
    /// Every user is a random distance away: packets to the server, such as
    /// acknowledgements and paints, leave this many milliseconds later. Two
    /// numbers, the shortest and the longest delay.
    #[arg(long, num_args = 2, default_values_t = [0, 0])]
    delay_ms: Vec<u64>,
    /// Clients that decode every broadcast, to measure updates and
    /// paint-to-visible latency. The others only count datagrams and bytes,
    /// after full QUIC processing.
    #[arg(long, default_value_t = 256)]
    validate_clients: usize,
    #[command(flatten)]
    workload: WorkloadArgs,
    #[arg(long, default_value = "/metrics")]
    metrics_dir: String,
}

/// What the simulated users have in common.
struct Shared {
    args: Args,
    addr: SocketAddr,
    metrics: Arc<LoadMetrics>,
    started: Instant,
}

impl Shared {
    fn new(args: Args) -> Self {
        // Older scripts pass a URL.
        let addr = args.target.rsplit('/').next().unwrap();
        Self {
            addr: addr.parse().expect("--target must be IP:PORT"),
            metrics: Arc::default(),
            started: Instant::now(),
            args,
        }
    }

    fn us_since_start(&self, now: Instant) -> u64 {
        (now - self.started).as_micros() as u64
    }
}

fn main() {
    let shared = Shared::new(Args::parse());
    println!("Starting with {:?}", shared.args);
    metrics::spawn_csv_exporter(
        shared.metrics.clone(),
        &shared.args.id,
        &shared.args.metrics_dir,
    );
    #[cfg(target_os = "linux")]
    uring::run(shared);
    #[cfg(not(target_os = "linux"))]
    panic!("the load generator needs Linux (io_uring)");
}
