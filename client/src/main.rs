use clap::Parser;
use core_affinity::CoreId;
use quinn::Endpoint;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{Instant, sleep, sleep_until};

mod metrics;
mod schedule;
mod socket;
mod tls;
mod wire;
mod workload;

use metrics::LoadMetrics;
use schedule::Schedule;
use socket::BufferArgs;
use wire::PaintEncoder;
use workload::{Workload, WorkloadArgs};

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
    #[command(flatten)]
    workload: WorkloadArgs,
    #[command(flatten)]
    buffers: BufferArgs,
    #[arg(long, default_value = "/metrics")]
    metrics_dir: String,
}

/// Stop waiting for an own paint to show up after this long.
const PAINT_VISIBLE_TIMEOUT: Duration = Duration::from_secs(10);

/// An own paint that has not been broadcast back yet.
struct PendingPaint {
    index: u32,
    color: u8,
    sent: Instant,
}

/// Clients whose QUIC receive queue is checked for silent drops.
const QUEUE_SAMPLE_CLIENTS: usize = 32;

enum Outcome {
    /// The churn lifetime expired.
    Expired,
    Lost,
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Everything the simulated users of one worker have in common.
struct Shared {
    args: Args,
    addr: SocketAddr,
    paint_after: Instant,
    metrics: Arc<LoadMetrics>,
    encoder: Mutex<PaintEncoder>,
}

async fn simulate_user(endpoint: Endpoint, shared: Arc<Shared>, client: usize) {
    let args = &shared.args;
    let metrics = &shared.metrics;
    let mut workload = Workload::new(args.workload, args.seed, &args.id, client);
    sleep(workload.random_ms(0, args.max_conn_jitter)).await;

    // Kept across reconnects: a returning user is still in the same cycle.
    let first_paint = workload
        .first_wait(unix_ms())
        .map(|wait| shared.paint_after.max(Instant::now()) + wait);
    let mut schedule = Schedule::new(first_paint);
    let sampled = client < QUEUE_SAMPLE_CLIENTS;

    loop {
        let connected = match endpoint.connect(shared.addr, "localhost") {
            Ok(connecting) => connecting.await.ok(),
            Err(_) => None,
        };
        let expired = match connected {
            Some(conn) => {
                metrics.connected_total.add(1);
                metrics.active.add(1);
                let lifetime = (args.churn_lifetime_ms > 0)
                    .then(|| Instant::now() + workload.random_ms(1, 2 * args.churn_lifetime_ms));
                let outcome = run_session(
                    &conn,
                    &shared,
                    &mut workload,
                    &mut schedule,
                    lifetime,
                    sampled,
                )
                .await;
                metrics.active.sub(1);
                match outcome {
                    Outcome::Expired => conn.close(0u32.into(), b""),
                    Outcome::Lost => metrics.dropped_total.add(1),
                }
                matches!(outcome, Outcome::Expired)
            }
            None => {
                metrics.failed.add(1);
                false
            }
        };
        if !expired {
            if !args.reconnect {
                return;
            }
            sleep(workload.random_ms(1000, 3000)).await;
        }
    }
}

async fn run_session(
    conn: &quinn::Connection,
    shared: &Shared,
    workload: &mut Workload,
    schedule: &mut Schedule,
    lifetime: Option<Instant>,
    sampled: bool,
) -> Outcome {
    let metrics = &shared.metrics;
    let mut pending: Option<PendingPaint> = None;
    // One timer, reset in place, serves both painting and churn.
    let far = Instant::now() + Duration::from_secs(365 * 86400);
    let wake_at = |paint: Option<Instant>| paint.into_iter().chain(lifetime).min().unwrap_or(far);
    let timer = sleep_until(wake_at(schedule.next()));
    tokio::pin!(timer);
    let mut quic_datagrams = 0;

    loop {
        tokio::select! {
            datagram = conn.read_datagram() => {
                let Ok(datagram) = datagram else { return Outcome::Lost };
                metrics.rx_datagrams.add(1);
                metrics.rx_bytes.add(datagram.len() as u64);
                if sampled {
                    let total = conn.stats().frame_rx.datagram;
                    metrics.sampled_quic_datagrams.add(total - quic_datagrams);
                    metrics.sampled_read_datagrams.add(1);
                    quic_datagrams = total;
                }
                if let Some(entries) = wire::delta_entries(&datagram) {
                    metrics.rx_updates.add((datagram.len() / 5) as u64);
                    if let Some(paint) = &pending {
                        let own = (paint.index, paint.color);
                        if entries.into_iter().any(|entry| entry == own) {
                            metrics.record_latency(paint.sent.elapsed());
                            pending = None;
                        }
                    }
                }
            }
            _ = &mut timer => {
                let now = Instant::now();
                if lifetime.is_some_and(|end| end <= now) {
                    return Outcome::Expired;
                }
                let due = schedule.take_due(now, workload);
                timer.as_mut().reset(wake_at(schedule.next()));
                let Some(due) = due else { continue };
                metrics.scheduled.add(1 + due.missed);
                metrics.missed.add(due.missed);
                metrics.record_lateness(due.lateness);

                let pixel = workload.pixel();
                let paint = shared.encoder.lock().unwrap().encode(pixel);
                // Quinn makes room by dropping the oldest unsent datagram.
                let overflow = conn.datagram_send_buffer_space() < paint.len();
                if conn.send_datagram(paint).is_err() {
                    return Outcome::Lost;
                }
                if overflow {
                    metrics.enqueue_errors.add(1);
                } else {
                    metrics.tx_pixels.add(1);
                }
                // Track one paint at a time. At high paint rates most paints
                // are skipped, which samples latency instead of biasing it.
                if pending.as_ref().is_some_and(|p| p.sent.elapsed() > PAINT_VISIBLE_TIMEOUT) {
                    metrics.paints_unseen.add(1);
                    pending = None;
                }
                pending.get_or_insert(PendingPaint {
                    index: wire::pixel_index(pixel),
                    color: pixel.2,
                    sent: now,
                });
            }
        }
    }
}

/// One shard: a thread with its own runtime, sockets, connections and metrics.
/// Nothing on the hot path is shared with other shards.
fn run_worker(worker: usize, core: Option<CoreId>, shared: Shared) {
    if let Some(core) = core {
        core_affinity::set_for_current(core);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to start the runtime");
    runtime.block_on(async move {
        let buffers = &shared.args.buffers;
        let config = tls::build_optimized_config(buffers);
        let endpoints: Vec<Endpoint> = (0..shared.args.endpoints.max(1))
            .map(|i| {
                let (endpoint, effective) =
                    socket::client_endpoint(buffers, config.clone()).expect("no UDP socket");
                if i == 0 {
                    println!("worker {worker}: UDP buffers per endpoint: {effective:?}");
                }
                endpoint
            })
            .collect();
        let shared = Arc::new(shared);
        // Clients keep their index, and so their random stream, whatever the
        // number of workers.
        let clients = (worker..shared.args.clients).step_by(shared.args.workers);
        for (i, client) in clients.enumerate() {
            let endpoint = endpoints[i % endpoints.len()].clone();
            tokio::spawn(simulate_user(endpoint, shared.clone(), client));
        }
        std::future::pending::<()>().await;
    });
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
    println!("Starting {} with {args:?}", args.id);

    // Only cores this process may use, so a container CPU set is respected.
    let cores = core_affinity::get_core_ids().unwrap_or_default();
    let paint_after = Instant::now() + Duration::from_millis(args.warmup_ms);
    let mut metrics = Vec::new();
    let mut threads = Vec::new();
    for worker in 0..args.workers {
        let shared = Shared {
            args: args.clone(),
            addr,
            paint_after,
            metrics: Arc::default(),
            encoder: Mutex::default(),
        };
        metrics.push(shared.metrics.clone());
        // Several processes on one machine would all pin to the first cores.
        let pin = args.workers > 1 && args.workers <= cores.len();
        let core = pin.then(|| cores[worker]);
        let thread = std::thread::Builder::new()
            .name(format!("shard-{worker}"))
            .spawn(move || run_worker(worker, core, shared))
            .expect("failed to start a worker");
        threads.push(thread);
    }
    metrics::spawn_csv_exporter(metrics, &args.id, &args.metrics_dir);
    for thread in threads {
        thread.join().expect("a worker panicked");
    }
}
