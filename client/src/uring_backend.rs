//! The io_uring backend: one plain loop per worker around the sans-I/O engine.
//!
//! Every turn runs what is due, sends what is ready, then sleeps in the kernel
//! until a packet arrives or the next deadline. Sockets are connected, so a
//! receive completion only has to carry the payload.
//!
//! Unlike Quinn, packets are sent without ECN marks. The benchmark server does
//! not report ECN, so Quinn stops marking after the handshake as well.

use crate::engine::Engine;
use crate::{Shared, socket, tls};
use bytes::Bytes;
use io_uring::types::{Fd, SubmitArgs, Timespec};
use io_uring::{IoUring, cqueue, opcode, squeue};
use socket2::Socket;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// Receive buffers per worker. A datagram stays in the socket buffer while
/// none is free.
const BUFFERS: u16 = 4096;
/// Larger than any UDP payload on a 1500-byte MTU path.
const BUFFER_SIZE: usize = 2048;
const GROUP: u16 = 0;
const SQ_ENTRIES: u32 = 1024;
/// More than all receive buffers, so completions cannot overflow the queue.
const CQ_ENTRIES: u32 = 4 * BUFFERS as u32;
const MAX_WAIT: Duration = Duration::from_secs(1);

/// Packets handed to the kernel but not completed yet. When all slots are
/// taken, the engine keeps the rest: that is the backpressure.
const SENDS: usize = 1024;

/// `user_data` of buffer returns. Receives carry their socket index and sends
/// their slot plus `SEND`.
const PROVIDE: u64 = u64::MAX;
const SEND: u64 = 1 << 32;

struct Worker {
    // Declared first: the ring must close before the memory it writes to goes.
    ring: IoUring,
    slab: Vec<u8>,
    /// Contents of packets in flight; the kernel reads them until completion.
    sending: Vec<Bytes>,
    free_sends: Vec<usize>,
    sockets: Vec<Socket>,
    engine: Engine,
    completions: Vec<cqueue::Entry>,
}

/// Run worker number `worker` on the current thread, forever.
pub fn run(worker: usize, shared: Shared) {
    let mut worker = Worker::new(worker, shared);
    loop {
        worker.turn();
    }
}

impl Worker {
    fn new(worker: usize, shared: Shared) -> Self {
        let buffers = &shared.args.buffers;
        let config = tls::build_optimized_config(buffers);
        let sockets: Vec<Socket> = (0..shared.args.endpoints.max(1))
            .map(|i| {
                let (socket, effective) =
                    socket::connected(buffers, shared.addr).expect("no UDP socket");
                if i == 0 {
                    println!("worker {worker}: UDP buffers per endpoint: {effective:?}");
                }
                socket
            })
            .collect();
        let clients = shared.clients_of(worker);
        let ring = IoUring::builder()
            .setup_single_issuer()
            .setup_defer_taskrun()
            .setup_cqsize(CQ_ENTRIES)
            .build(SQ_ENTRIES)
            .expect("io_uring is not available");
        let mut this = Self {
            ring,
            slab: vec![0; BUFFERS as usize * BUFFER_SIZE],
            sending: vec![Bytes::new(); SENDS],
            free_sends: (0..SENDS).collect(),
            engine: Engine::new(shared, config, clients, sockets.len()),
            sockets,
            completions: Vec::new(),
        };
        this.provide(0, BUFFERS);
        for socket in 0..this.sockets.len() {
            this.receive(socket);
        }
        this
    }

    fn turn(&mut self) {
        let now = Instant::now();
        let more = self.engine.run_due(now);
        while let Some(&slot) = self.free_sends.last() {
            let Some((socket, packet)) = self.engine.poll_transmit(now) else {
                break;
            };
            self.free_sends.pop();
            self.send(slot, socket, packet);
        }
        let wait = match self.engine.next_deadline() {
            _ if more => Duration::ZERO,
            Some(at) => at.saturating_duration_since(Instant::now()).min(MAX_WAIT),
            None => MAX_WAIT,
        };
        self.submit_and_wait(wait);

        let now = Instant::now();
        let mut completions = std::mem::take(&mut self.completions);
        completions.extend(self.ring.completion());
        for cqe in completions.drain(..) {
            self.complete(now, cqe);
        }
        self.completions = completions;
    }

    fn complete(&mut self, now: Instant, cqe: cqueue::Entry) {
        if cqe.user_data() == PROVIDE {
            // Only failures are reported, and nothing can work without buffers.
            panic!("cannot provide buffers: error {}", -cqe.result());
        }
        if cqe.user_data() & SEND != 0 {
            // A packet that could not be sent is lost: QUIC's business.
            let slot = (cqe.user_data() - SEND) as usize;
            self.sending[slot] = Bytes::new();
            self.free_sends.push(slot);
            return;
        }
        if let Some(id) = cqueue::buffer_select(cqe.flags()) {
            let start = id as usize * BUFFER_SIZE;
            let len = cqe.result().max(0) as usize;
            // The kernel handed this buffer over and does not touch it again
            // until `provide`.
            self.engine
                .on_packet(now, &self.slab[start..start + len.min(BUFFER_SIZE)]);
            self.provide(id, 1);
        }
        // The receive also ends on errors: out of buffers, or an ICMP error
        // because the server is not up. Both are temporary.
        if !cqueue::more(cqe.flags()) {
            self.receive(cqe.user_data() as usize);
        }
    }

    /// Give `count` buffers starting at `first` to the kernel.
    fn provide(&mut self, first: u16, count: u16) {
        let addr = self.slab[first as usize * BUFFER_SIZE..].as_mut_ptr();
        let sqe = opcode::ProvideBuffers::new(addr, BUFFER_SIZE as i32, count, GROUP, first)
            .build()
            .flags(squeue::Flags::SKIP_SUCCESS)
            .user_data(PROVIDE);
        self.push(sqe);
    }

    fn send(&mut self, slot: usize, socket: usize, packet: Bytes) {
        let fd = Fd(self.sockets[socket].as_raw_fd());
        let sqe = opcode::Send::new(fd, packet.as_ptr(), packet.len() as u32).build();
        self.sending[slot] = packet;
        self.push(sqe.user_data(SEND | slot as u64));
    }

    /// Receive from a socket until further notice.
    fn receive(&mut self, socket: usize) {
        let fd = Fd(self.sockets[socket].as_raw_fd());
        let sqe = opcode::RecvMulti::new(fd, GROUP).build();
        self.push(sqe.user_data(socket as u64));
    }

    fn push(&mut self, sqe: squeue::Entry) {
        // SAFETY: entries refer to `slab` and `sockets`, which live as long as
        // the ring and never move, or to a packet that `sending` keeps alive
        // until its completion.
        while unsafe { self.ring.submission().push(&sqe) }.is_err() {
            self.ring.submit().expect("io_uring submission failed");
        }
    }

    fn submit_and_wait(&mut self, wait: Duration) {
        let timeout = Timespec::from(wait);
        let args = SubmitArgs::new().timespec(&timeout);
        if let Err(e) = self.ring.submitter().submit_with_args(1, &args) {
            match e.raw_os_error() {
                Some(libc::ETIME | libc::EINTR | libc::EBUSY) => {}
                _ => panic!("io_uring wait failed: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Args;
    use crate::metrics::LoadMetrics;
    use clap::Parser;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A Quinn server on loopback that counts paints and sends every client a
    /// steady stream of deltas.
    fn start_server(paints: Arc<AtomicU64>) -> std::net::SocketAddr {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let mut crypto = rustls::ServerConfig::builder()
            .with_safe_defaults()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::Certificate(cert.cert.der().to_vec())],
                rustls::PrivateKey(cert.key_pair.serialize_der()),
            )
            .unwrap();
        crypto.alpn_protocols = vec![b"h3".to_vec()];
        let config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async move {
                let any = "127.0.0.1:0".parse().unwrap();
                let endpoint = quinn::Endpoint::server(config, any).unwrap();
                addr_tx.send(endpoint.local_addr().unwrap()).unwrap();
                while let Some(connecting) = endpoint.accept().await {
                    let paints = paints.clone();
                    tokio::spawn(async move {
                        let Ok(conn) = connecting.await else { return };
                        let mut tick = tokio::time::interval(Duration::from_millis(10));
                        loop {
                            tokio::select! {
                                paint = conn.read_datagram() => match paint {
                                    Ok(_) => paints.fetch_add(1, Ordering::Relaxed),
                                    Err(_) => return,
                                },
                                _ = tick.tick() => {
                                    let _ = conn.send_datagram(vec![0; 1000].into());
                                    0
                                }
                            };
                        }
                    });
                }
            });
        });
        addr_rx.recv().unwrap()
    }

    fn worker(options: &str) -> (Worker, Arc<LoadMetrics>, Arc<AtomicU64>) {
        let paints = Arc::new(AtomicU64::new(0));
        let addr = start_server(paints.clone());
        let base = format!("client --target {addr} --id test --max-conn-jitter 0 --endpoints 4");
        let args = Args::parse_from(base.split(' ').chain(options.split_whitespace()));
        let metrics = Arc::new(LoadMetrics::default());
        let now = Instant::now();
        let shared = Shared {
            args,
            addr,
            paint_after: now,
            started: now,
            metrics: metrics.clone(),
        };
        (Worker::new(0, shared), metrics, paints)
    }

    #[test]
    fn sends_and_receives_over_real_sockets() {
        let (mut worker, metrics, paints) =
            worker("--clients 50 --pixels uniform --min-pixel-wait 20 --max-pixel-wait 20");
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            worker.turn();
        }
        assert_eq!(metrics.active.get(), 50);
        assert_eq!((metrics.failed.get(), metrics.missed.get()), (0, 0));
        let sent = metrics.tx_pixels.get();
        assert!(sent > 5000, "{sent}");
        let arrived = paints.load(Ordering::Relaxed);
        assert!(arrived + 200 >= sent, "{arrived} of {sent}");
        // More datagrams than buffers: they must have been recycled.
        let received = metrics.rx_datagrams.get();
        assert!(received > 2 * BUFFERS as u64, "{received}");
        assert_eq!(metrics.rx_bytes.get(), 1000 * received);
    }

    #[test]
    fn sleeps_when_idle() {
        let (mut worker, metrics, _) = worker("--clients 1 --timing idle");
        worker.engine.run_due(Instant::now());
        let start = Instant::now();
        let mut turns = 0;
        while start.elapsed() < Duration::from_secs(1) {
            worker.turn();
            turns += 1;
        }
        assert_eq!(metrics.active.get(), 1);
        // About 100 broadcasts per second, each with an ACK timer.
        assert!(turns < 1000, "{turns} turns");
    }
}
