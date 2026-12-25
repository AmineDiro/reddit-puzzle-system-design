//! The reference backend: Quinn on one Tokio runtime per worker.
//!
//! One task per user receives; one task per worker sends all paints.

use crate::Shared;
use crate::pending::PendingPaint;
use crate::schedule::Schedule;
use crate::tx::TxScheduler;
use crate::workload::{Workload, unix_ms};
use crate::{socket, tls, wire};
use quinn::{Connection, Endpoint};
use std::sync::Arc;
use std::time::Instant;
use tokio::time::{sleep, timeout};

/// Clients whose QUIC receive queue is checked for silent drops.
const QUEUE_SAMPLE_CLIENTS: usize = 32;

struct Context {
    shared: Shared,
    tx: TxScheduler,
}

async fn simulate_user(endpoint: Endpoint, ctx: Arc<Context>, client: usize) {
    let shared = &ctx.shared;
    let args = &shared.args;
    let metrics = &shared.metrics;
    let mut workload = Workload::new(args.workload, args.seed, &args.id, client);
    let mut random = workload.connection_stream();
    let sampled = client < QUEUE_SAMPLE_CLIENTS;
    let validated = client < args.validate_clients;
    sleep(workload.random_ms(0, args.max_conn_jitter)).await;

    // Kept across reconnects: a returning user is still in the same cycle.
    let first_paint = workload
        .first_wait(unix_ms())
        .map(|wait| shared.paint_after.max(Instant::now()) + wait);
    let (id, pending) = ctx
        .tx
        .register(workload, Schedule::new(first_paint), validated);

    loop {
        let connected = match endpoint.connect(shared.addr, "localhost") {
            Ok(connecting) => connecting.await.ok(),
            Err(_) => None,
        };
        let expired = match connected {
            Some(conn) => {
                metrics.connected_total.add(1);
                metrics.active.add(1);
                metrics.validated_active.add(validated as u64);
                ctx.tx.connected(id, conn.clone());
                let session = receive(&conn, shared, validated.then_some(&*pending), sampled);
                let expired = if args.churn_lifetime_ms > 0 {
                    let lifetime = random.random_ms(1, 2 * args.churn_lifetime_ms);
                    timeout(lifetime, session).await.is_err()
                } else {
                    session.await;
                    false
                };
                ctx.tx.disconnected(id);
                metrics.active.sub(1);
                metrics.validated_active.sub(validated as u64);
                if expired {
                    conn.close(0u32.into(), b"");
                } else {
                    metrics.dropped_total.add(1);
                }
                expired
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
            sleep(random.random_ms(1000, 3000)).await;
        }
    }
}

/// Read datagrams until the connection is lost, decoding them only if this
/// client validates.
async fn receive(
    conn: &Connection,
    shared: &Shared,
    validate: Option<&PendingPaint>,
    sampled: bool,
) {
    let metrics = &shared.metrics;
    let mut quic_datagrams = 0;
    while let Ok(datagram) = conn.read_datagram().await {
        metrics.rx_datagrams.add(1);
        metrics.rx_bytes.add(datagram.len() as u64);
        if sampled {
            let total = conn.stats().frame_rx.datagram;
            metrics.sampled_quic_datagrams.add(total - quic_datagrams);
            metrics.sampled_read_datagrams.add(1);
            quic_datagrams = total;
        }
        let Some(pending) = validate else { continue };
        if let Some(mut entries) = wire::delta_entries(&datagram) {
            metrics.rx_updates.add((datagram.len() / 5) as u64);
            if !pending.is_none() && entries.any(|entry| pending.matches(entry)) {
                metrics.record_latency(pending.take(shared.us_since_start(Instant::now())));
            }
        }
    }
}

/// Run worker number `worker` on the current thread, forever.
pub fn run(worker: usize, shared: Shared) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to start the runtime");
    runtime.block_on(async move {
        let buffers = &shared.args.buffers;
        let config = tls::build_optimized_config(buffers, shared.args.wire);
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
        let tx = TxScheduler::new(shared.metrics.clone(), shared.started);
        let ctx = Arc::new(Context { shared, tx });
        let shared = &ctx.shared;
        let clients = shared.clients_of(worker);
        for (i, client) in clients.enumerate() {
            let endpoint = endpoints[i % endpoints.len()].clone();
            tokio::spawn(simulate_user(endpoint, ctx.clone(), client));
        }
        ctx.tx.run().await;
    });
}
