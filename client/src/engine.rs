//! The simulated users on top of quinn-proto, without any I/O.
//!
//! The caller owns sockets and time: it feeds received packets in, takes
//! packets to send out, and calls `run_due` no later than `next_deadline`.
//! That keeps every protocol and scheduling decision testable in memory.
//!
//! Work is always driven by an event. A session enters the ready queue when a
//! packet arrives, a QUIC timer fires or a paint is queued, and leaves it once
//! it has nothing left to send. Idle sessions are never visited.

use crate::metrics::LoadMetrics;
use crate::pending::PendingPaint;
use crate::schedule::Schedule;
use crate::wire;
use crate::workload::{Workload, unix_ms};
use crate::{Shared, Wire};
use bytes::{Bytes, BytesMut};
use protocol::{Message, Tracker};
use quinn_proto::{
    ClientConfig, Connection, ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig,
    Event, StreamEvent, StreamId,
};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

/// Application events handled before packets get a turn again.
const BATCH: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Action {
    Connect,
    Paint,
    /// End of the connection's churn lifetime.
    Expire,
}

struct User {
    workload: Workload,
    schedule: Schedule,
    /// Random stream for connection events.
    random: Workload,
    pending: PendingPaint,
    validated: bool,
    socket: usize,
    /// Current session. A closing one is already detached from its user.
    session: Option<usize>,
    expires: Option<Instant>,
}

struct Session {
    conn: Connection,
    /// `None` once the user has moved on and only the QUIC close is left.
    user: Option<usize>,
    socket: usize,
    established: bool,
    in_ready_queue: bool,
    /// The one entry in `timers` that counts; others for this slot are stale.
    timer: Option<Instant>,
    /// Wire v2 only.
    sync: Option<Sync>,
}

/// Which deltas a session has seen, and the snapshot it is receiving.
struct Sync {
    tracker: Tracker<()>,
    counted_synced: bool,
    incoming: Vec<Incoming>,
}

struct Incoming {
    stream: StreamId,
    /// The first bytes: the number of the first delta after the snapshot.
    next: [u8; 4],
    len: usize,
}

pub struct Engine {
    shared: Shared,
    config: ClientConfig,
    endpoint: Endpoint,
    users: Vec<User>,
    /// Indexed by `ConnectionHandle`, which quinn-proto reuses once drained.
    sessions: Vec<Option<Box<Session>>>,
    ready: VecDeque<usize>,
    /// QUIC timers by session, kept apart from what users want to do.
    timers: BinaryHeap<Reverse<(Instant, usize)>>,
    actions: BinaryHeap<Reverse<(Instant, Action, usize)>>,
}

impl Engine {
    /// `clients` are global client indices, spread over `sockets` round-robin.
    pub fn new(
        shared: Shared,
        config: ClientConfig,
        clients: impl Iterator<Item = usize>,
        sockets: usize,
    ) -> Self {
        let now = Instant::now();
        let mut actions = BinaryHeap::new();
        let args = &shared.args;
        let users = clients
            .enumerate()
            .map(|(id, client)| {
                let mut workload = Workload::new(args.workload, args.seed, &args.id, client);
                let random = workload.connection_stream();
                let connect_at = now + workload.random_ms(0, args.max_conn_jitter);
                actions.push(Reverse((connect_at, Action::Connect, id)));
                let wait_from = shared.paint_after.max(connect_at);
                let first_paint = workload
                    .first_wait(unix_ms() + (connect_at - now).as_millis() as u64)
                    .map(|wait| wait_from + wait);
                User {
                    workload,
                    schedule: Schedule::new(first_paint),
                    random,
                    pending: PendingPaint::default(),
                    validated: client < args.validate_clients,
                    socket: id % sockets,
                    session: None,
                    expires: None,
                }
            })
            .collect();
        Self {
            endpoint: Endpoint::new(Arc::new(EndpointConfig::default()), None, true),
            shared,
            config,
            users,
            sessions: Vec::new(),
            ready: VecDeque::new(),
            timers: BinaryHeap::new(),
            actions,
        }
    }

    fn metrics(&self) -> &LoadMetrics {
        &self.shared.metrics
    }

    /// When `run_due` has to be called next, at the latest.
    pub fn next_deadline(&self) -> Option<Instant> {
        let timer = self.timers.peek().map(|Reverse((at, _))| *at);
        let action = self.actions.peek().map(|Reverse((at, ..))| *at);
        timer.into_iter().chain(action).min()
    }

    /// Handle one received UDP payload.
    pub fn on_packet(&mut self, now: Instant, payload: &[u8]) {
        let data = BytesMut::from(payload);
        let addr = self.shared.addr;
        let event = self.endpoint.handle(now, addr, None, None, data);
        // Replies to packets of no known session, such as stateless resets.
        // The server is done with those connections: nothing to tell it.
        while self.endpoint.poll_transmit().is_some() {}
        let Some((handle, DatagramEvent::ConnectionEvent(event))) = event else {
            return;
        };
        if let Some(session) = &mut self.sessions[handle.0] {
            session.conn.handle_event(event);
            // Read now: a burst of packets must not overflow the QUIC queue.
            self.read_datagrams(now, handle.0);
            self.mark_ready(handle.0);
        }
    }

    /// Run user actions and QUIC timers that are due. Returns true if more
    /// user actions are due than fit in one batch.
    pub fn run_due(&mut self, now: Instant) -> bool {
        while let Some(&Reverse((at, slot))) = self.timers.peek().filter(|t| t.0.0 <= now) {
            self.timers.pop();
            let Some(session) = &mut self.sessions[slot] else {
                continue;
            };
            if session.timer == Some(at) {
                session.timer = None;
                session.conn.handle_timeout(now);
                self.mark_ready(slot);
            }
        }
        for _ in 0..BATCH {
            let due = self.actions.peek().filter(|a| a.0.0 <= now);
            let Some(&Reverse((at, action, user))) = due else {
                return false;
            };
            self.actions.pop();
            match action {
                Action::Connect => self.connect(now, user),
                Action::Paint => self.paint(now, at, user),
                Action::Expire => self.expire(now, at, user),
            }
        }
        true
    }

    /// The next packet to send and the socket to send it from, or `None` when
    /// no session has anything left to send.
    pub fn poll_transmit(&mut self, now: Instant) -> Option<(usize, Bytes)> {
        while let Some(&slot) = self.ready.front() {
            if let Some(session) = &mut self.sessions[slot] {
                if let Some(transmit) = session.conn.poll_transmit(now, 1) {
                    // Take turns, so that one session cannot starve the rest.
                    self.ready.rotate_left(1);
                    return Some((session.socket, transmit.contents));
                }
                session.in_ready_queue = false;
            }
            self.ready.pop_front();
            self.settle(now, slot);
        }
        None
    }

    fn mark_ready(&mut self, slot: usize) {
        if let Some(session) = &mut self.sessions[slot]
            && !std::mem::replace(&mut session.in_ready_queue, true)
        {
            self.ready.push_back(slot);
        }
    }

    /// After a session has sent everything: exchange events with the endpoint,
    /// report state changes, rearm its timer and drop it once drained.
    fn settle(&mut self, now: Instant, slot: usize) {
        let handle = ConnectionHandle(slot);
        let Some(session) = &mut self.sessions[slot] else {
            return;
        };
        while let Some(event) = session.conn.poll_endpoint_events() {
            if let Some(event) = self.endpoint.handle_event(handle, event) {
                session.conn.handle_event(event);
            }
        }
        if session.conn.is_drained() {
            self.lost(now, slot);
            self.sessions[slot] = None;
            return;
        }
        let (mut connected, mut lost, mut readable) = (false, false, false);
        while let Some(event) = session.conn.poll() {
            match event {
                Event::Connected => connected = true,
                Event::ConnectionLost { .. } => lost = true,
                Event::Stream(StreamEvent::Opened { .. } | StreamEvent::Readable { .. }) => {
                    readable = true;
                }
                _ => {}
            }
        }
        if connected {
            self.connected(now, slot);
        }
        if lost {
            self.lost(now, slot);
        } else if readable {
            self.read_snapshots(now, slot);
        }
        let Some(session) = &mut self.sessions[slot] else {
            return;
        };
        // Timers mostly move later with every packet. Only an earlier one
        // needs a new entry; a later one is looked up when the old entry fires,
        // because handling a timeout too early is a no-op that rearms.
        let deadline = session.conn.poll_timeout();
        if let Some(at) = deadline
            && session.timer.is_none_or(|armed| at < armed)
        {
            session.timer = Some(at);
            self.timers.push(Reverse((at, slot)));
        }
    }

    fn connect(&mut self, now: Instant, id: usize) {
        let config = self.config.clone();
        let connected = self.endpoint.connect(config, self.shared.addr, "localhost");
        let Ok((handle, conn)) = connected else {
            self.metrics().failed.add(1);
            self.retry_later(now, id);
            return;
        };
        let user = &mut self.users[id];
        user.session = Some(handle.0);
        let session = Session {
            conn,
            user: Some(id),
            socket: user.socket,
            established: false,
            in_ready_queue: false,
            timer: None,
            sync: None,
        };
        if handle.0 >= self.sessions.len() {
            self.sessions.resize_with(handle.0 + 1, || None);
        }
        self.sessions[handle.0] = Some(Box::new(session));
        self.mark_ready(handle.0);
    }

    fn connected(&mut self, now: Instant, slot: usize) {
        let Some(session) = &mut self.sessions[slot] else {
            return;
        };
        session.established = true;
        if self.shared.args.wire == Wire::V2 {
            session.sync = Some(Sync {
                tracker: Tracker::new(self.shared.us_since_start(now) / 1000),
                counted_synced: false,
                incoming: Vec::new(),
            });
        }
        let Some(id) = session.user else { return };
        let user = &mut self.users[id];
        // Deadlines from offline time are not owed.
        user.schedule.skip_until(now, &mut user.workload);
        if let Some(at) = user.schedule.next() {
            self.actions.push(Reverse((at, Action::Paint, id)));
        }
        let churn = self.shared.args.churn_lifetime_ms;
        if churn > 0 {
            let at = now + user.random.random_ms(1, 2 * churn);
            user.expires = Some(at);
            self.actions.push(Reverse((at, Action::Expire, id)));
        }
        let validated = user.validated as u64;
        let metrics = self.metrics();
        metrics.connected_total.add(1);
        metrics.active.add(1);
        metrics.validated_active.add(validated);
    }

    /// The connection is gone without the user asking for it.
    fn lost(&mut self, now: Instant, slot: usize) {
        let Some(session) = &mut self.sessions[slot] else {
            return;
        };
        let Some(id) = session.user.take() else {
            return;
        };
        let established = session.established;
        stop_counting_sync(session, &self.shared.metrics);
        self.detach(id, established);
        if established {
            self.metrics().dropped_total.add(1);
        } else {
            self.metrics().failed.add(1);
        }
        self.retry_later(now, id);
    }

    fn detach(&mut self, id: usize, established: bool) {
        let user = &mut self.users[id];
        user.session = None;
        user.expires = None;
        let validated = user.validated as u64;
        if established {
            self.metrics().active.sub(1);
            self.metrics().validated_active.sub(validated);
        }
    }

    fn retry_later(&mut self, now: Instant, id: usize) {
        if self.shared.args.reconnect {
            let at = now + self.users[id].random.random_ms(1000, 3000);
            self.actions.push(Reverse((at, Action::Connect, id)));
        }
    }

    fn expire(&mut self, now: Instant, at: Instant, id: usize) {
        let user = &mut self.users[id];
        if user.expires != Some(at) {
            return; // belongs to an earlier connection
        }
        let Some(slot) = user.session else { return };
        if let Some(session) = &mut self.sessions[slot] {
            session.user = None;
            stop_counting_sync(session, &self.shared.metrics);
            session.conn.close(now, 0u32.into(), Bytes::new());
        }
        self.mark_ready(slot);
        self.detach(id, true);
        self.connect(now, id);
    }

    fn paint(&mut self, now: Instant, at: Instant, id: usize) {
        let user = &mut self.users[id];
        let Some(slot) = user.session else { return };
        if user.schedule.next() != Some(at) {
            return; // belongs to an earlier connection
        }
        let Some(session) = &mut self.sessions[slot] else {
            return;
        };
        if !session.established {
            return;
        }
        let Some(due) = user.schedule.take_due(now, &mut user.workload) else {
            return;
        };
        if let Some(next) = user.schedule.next() {
            self.actions.push(Reverse((next, Action::Paint, id)));
        }
        let metrics = &self.shared.metrics;
        metrics.scheduled.add(1 + due.missed);
        metrics.missed.add(due.missed);
        metrics.record_lateness(due.lateness);

        let pixel = user.workload.pixel();
        let paint = wire::encode_paint(pixel);
        let mut queue = session.conn.datagrams();
        // quinn-proto makes room by dropping the oldest unsent datagram.
        let overflow = queue.send_buffer_space() < paint.len();
        if queue.send(paint).is_err() || overflow {
            metrics.enqueue_errors.add(1);
            return;
        }
        metrics.tx_pixels.add(1);
        let now_us = self.shared.us_since_start(now);
        if user.validated
            && user
                .pending
                .track(wire::pixel_index(pixel), pixel.2, now_us)
        {
            metrics.paints_unseen.add(1);
        }
        self.mark_ready(slot);
    }

    fn read_datagrams(&mut self, now: Instant, slot: usize) {
        let Some(session) = &mut self.sessions[slot] else {
            return;
        };
        let metrics = &self.shared.metrics;
        let now_us = self.shared.us_since_start(now);
        while let Some(datagram) = session.conn.datagrams().recv() {
            metrics.rx_datagrams.add(1);
            metrics.rx_bytes.add(datagram.len() as u64);
            let Some(user) = session.user.map(|id| &self.users[id]) else {
                continue;
            };
            match &mut session.sync {
                None if user.validated => {
                    if let Some(entries) = wire::delta_entries(&datagram) {
                        validate(user, metrics, now_us, datagram.len() / 5, entries);
                    }
                }
                None => {}
                Some(sync) => match protocol::parse(&datagram) {
                    Some(Message::Delta {
                        sequence,
                        encoding,
                        entries,
                    }) => {
                        sync.tracker.delta(now_us / 1000, sequence, (), |()| {});
                        if user.validated {
                            let count = entries.len() / encoding.entry_size();
                            validate(user, metrics, now_us, count, encoding.read(entries));
                        }
                    }
                    Some(Message::Heartbeat { next }) => {
                        sync.tracker.heartbeat(now_us / 1000, next);
                    }
                    None => {}
                },
            }
        }
        // Broadcasts and heartbeats come often enough to check for gaps here.
        if let Some(sync) = &mut session.sync {
            sync.update(&mut session.conn, metrics, now_us / 1000);
        }
    }

    /// Read snapshot streams as data arrives. Their content only counts.
    fn read_snapshots(&mut self, now: Instant, slot: usize) {
        let Some(session) = &mut self.sessions[slot] else {
            return;
        };
        let Some(sync) = &mut session.sync else {
            return;
        };
        let metrics = &self.shared.metrics;
        while let Some(stream) = session.conn.streams().accept(Dir::Uni) {
            sync.incoming.push(Incoming {
                stream,
                next: [0; 4],
                len: 0,
            });
        }
        let now_ms = self.shared.us_since_start(now) / 1000;
        let tracker = &mut sync.tracker;
        sync.incoming.retain_mut(|incoming| {
            let mut stream = session.conn.recv_stream(incoming.stream);
            let Ok(mut chunks) = stream.read(true) else {
                return false;
            };
            let open = loop {
                match chunks.next(usize::MAX) {
                    Ok(Some(chunk)) => {
                        for &byte in chunk.bytes.iter().take(4usize.saturating_sub(incoming.len)) {
                            incoming.next[incoming.len] = byte;
                            incoming.len += 1;
                        }
                        metrics.snapshot_bytes.add(chunk.bytes.len() as u64);
                    }
                    Ok(None) => {
                        let next = u32::from_le_bytes(incoming.next);
                        if incoming.len == 4 && tracker.accepts(next) {
                            tracker.snapshot(now_ms, next, |()| {});
                        }
                        metrics.snapshots.add(1);
                        break false;
                    }
                    Err(quinn_proto::ReadError::Blocked) => break true,
                    Err(quinn_proto::ReadError::Reset(_)) => break false,
                }
            };
            let _ = chunks.finalize(); // the session is flushed below anyway
            open
        });
        sync.update(&mut session.conn, metrics, now_ms);
        self.mark_ready(slot);
    }
}

impl Sync {
    /// Ask for a snapshot if one is needed and keep the gauge right.
    fn update(&mut self, conn: &mut Connection, metrics: &LoadMetrics, now_ms: u64) {
        if self.tracker.should_request(now_ms) {
            let _ = conn.datagrams().send(Bytes::from_static(&protocol::RESYNC));
            metrics.resyncs.add(1);
        }
        let synced = self.tracker.is_synced();
        if synced != self.counted_synced {
            self.counted_synced = synced;
            if synced {
                metrics.synced.add(1);
            } else {
                metrics.synced.sub(1);
            }
        }
    }
}

/// The session is over: it no longer counts as synced.
fn stop_counting_sync(session: &mut Session, metrics: &LoadMetrics) {
    if session.sync.take().is_some_and(|sync| sync.counted_synced) {
        metrics.synced.sub(1);
    }
}

/// Count updates and look for the user's own paint among them.
fn validate(
    user: &User,
    metrics: &LoadMetrics,
    now_us: u64,
    count: usize,
    mut entries: impl Iterator<Item = (u32, u8)>,
) {
    metrics.rx_updates.add(count as u64);
    let pending = &user.pending;
    if !pending.is_none() && entries.any(|entry| pending.matches(entry)) {
        metrics.record_latency(pending.take(now_us));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Args, tls};
    use clap::Parser;
    use quinn_proto::{ServerConfig, Transmit};
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::time::Duration;

    const MS: Duration = Duration::from_millis(1);

    /// A real QUIC server in memory: records paints and can broadcast.
    struct Server {
        endpoint: Endpoint,
        conns: HashMap<ConnectionHandle, Connection>,
        paints: Vec<Bytes>,
        accepted: usize,
    }

    impl Server {
        fn new() -> Self {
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
            let config = ServerConfig::with_crypto(Arc::new(crypto));
            Self {
                endpoint: Endpoint::new(Arc::default(), Some(Arc::new(config)), true),
                conns: HashMap::new(),
                paints: Vec::new(),
                accepted: 0,
            }
        }

        fn broadcast(&mut self, data: &[u8]) {
            for conn in self.conns.values_mut().filter(|c| !c.is_closed()) {
                conn.datagrams().send(Bytes::copy_from_slice(data)).unwrap();
            }
        }

        /// A 100 KB snapshot for everyone, holding the deltas before `next`.
        fn send_snapshots(&mut self, next: u32) {
            for conn in self.conns.values_mut() {
                let stream = conn.streams().open(Dir::Uni).unwrap();
                let mut data = next.to_le_bytes().to_vec();
                data.resize(100_000, 1);
                let mut send = conn.send_stream(stream);
                assert_eq!(send.write(&data).unwrap(), data.len());
                send.finish().unwrap();
            }
        }

        /// Handle packets, then return everything the server wants to send.
        fn exchange(&mut self, now: Instant, packets: Vec<(usize, Bytes)>) -> Vec<(usize, Bytes)> {
            for (socket, packet) in packets {
                let from = SocketAddr::from(([10, 0, 0, 1], 1000 + socket as u16));
                match self
                    .endpoint
                    .handle(now, from, None, None, packet[..].into())
                {
                    Some((handle, DatagramEvent::NewConnection(conn))) => {
                        self.accepted += 1;
                        self.conns.insert(handle, conn);
                    }
                    Some((handle, DatagramEvent::ConnectionEvent(event))) => {
                        self.conns.get_mut(&handle).unwrap().handle_event(event);
                    }
                    None => {}
                }
            }
            let mut out = Vec::new();
            let to_socket = |t: Transmit| (t.destination.port() as usize - 1000, t.contents);
            let endpoint = &mut self.endpoint;
            self.conns.retain(|&handle, conn| {
                if conn.poll_timeout().is_some_and(|at| at <= now) {
                    conn.handle_timeout(now);
                }
                while conn.poll().is_some() {}
                self.paints
                    .extend(std::iter::from_fn(|| conn.datagrams().recv()));
                while let Some(event) = conn.poll_endpoint_events() {
                    if let Some(event) = endpoint.handle_event(handle, event) {
                        conn.handle_event(event);
                    }
                }
                out.extend(std::iter::from_fn(|| conn.poll_transmit(now, 1)).map(to_socket));
                !conn.is_drained()
            });
            out
        }
    }

    struct World {
        engine: Engine,
        server: Server,
        metrics: Arc<LoadMetrics>,
        now: Instant,
        /// Drop every n-th packet in each direction; 0 delivers everything.
        drop_every: usize,
        packets: usize,
    }

    impl World {
        fn new(options: &str) -> Self {
            let base = "client --target 10.0.0.2:4433 --id test --max-conn-jitter 0 --reconnect";
            let args = Args::parse_from(base.split(' ').chain(options.split_whitespace()));
            let now = Instant::now();
            let metrics = Arc::new(LoadMetrics::default());
            let shared = Shared {
                addr: args.target.parse().unwrap(),
                paint_after: now,
                started: now,
                metrics: metrics.clone(),
                args,
            };
            let config = tls::build_optimized_config(&shared.args.buffers, shared.args.wire);
            let clients = shared.clients_of(0);
            Self {
                engine: Engine::new(shared, config, clients, 4),
                server: Server::new(),
                metrics,
                now,
                drop_every: 0,
                packets: 0,
            }
        }

        fn deliver(&mut self, packets: Vec<(usize, Bytes)>) -> Vec<(usize, Bytes)> {
            let mut kept = Vec::new();
            for packet in packets {
                self.packets += 1;
                if self.drop_every == 0 || !self.packets.is_multiple_of(self.drop_every) {
                    kept.push(packet);
                }
            }
            kept
        }

        /// Advance simulated time in 1 ms steps, one network round trip each.
        fn run(&mut self, duration: Duration) {
            let end = self.now + duration;
            while self.now < end {
                self.now += MS;
                while self.engine.run_due(self.now) {}
                let sent = std::iter::from_fn(|| self.engine.poll_transmit(self.now)).collect();
                let sent = self.deliver(sent);
                let replies = self.server.exchange(self.now, sent);
                for (_, packet) in self.deliver(replies) {
                    self.engine.on_packet(self.now, &packet);
                }
            }
        }
    }

    #[test]
    fn users_connect_and_paint_on_schedule() {
        let mut world =
            World::new("--clients 20 --pixels uniform --min-pixel-wait 40 --max-pixel-wait 40");
        world.run(MS * 2000);
        let m = world.metrics.clone();
        assert_eq!(m.active.get(), 20);
        assert_eq!(
            (m.failed.get(), m.dropped_total.get(), m.missed.get()),
            (0, 0, 0)
        );
        // 20 users x 25 paints/s x 2 s, minus the handshake.
        assert!(
            (960..=1000).contains(&m.tx_pixels.get()),
            "{}",
            m.tx_pixels.get()
        );
        world.run(MS * 2);
        assert!(world.server.paints.len() as u64 >= m.tx_pixels.get() - 20);
        assert!(world.server.paints.iter().all(|paint| paint.len() == 5));
    }

    #[test]
    fn broadcasts_reach_every_user_and_measure_latency() {
        let mut world =
            World::new("--clients 10 --validate-clients 10 --pixels fixed --max-pixel-wait 50");
        world.run(MS * 200);
        assert!(world.metrics.tx_pixels.get() > 0);
        let mut delta = (200 * 1000 + 100u32).to_le_bytes().to_vec();
        delta.push(255);
        world.server.broadcast(&delta);
        world.run(MS * 5);
        assert_eq!(world.metrics.rx_datagrams.get(), 10);
        assert_eq!(world.metrics.rx_updates.get(), 10);
        let latencies: u64 = world.metrics.latency.iter().map(|b| b.get()).sum();
        assert!(latencies > 0);
    }

    #[test]
    fn wire_v2_recovers_from_lost_deltas() {
        let options = "--clients 10 --validate-clients 10 --timing idle --wire v2";
        let mut world = World::new(options);
        world.run(MS * 100);
        world.server.send_snapshots(0);
        world.run(MS * 50);
        let m = world.metrics.clone();
        assert_eq!(
            (m.synced.get(), m.snapshots.get(), m.resyncs.get()),
            (10, 10, 0)
        );

        let encoding = protocol::Encoding::Compact;
        let delta = |sequence| {
            let mut delta = protocol::delta_header(encoding, sequence).to_vec();
            encoding.write(7, 200, &mut delta);
            delta
        };
        world.server.broadcast(&delta(0));
        world.server.broadcast(&delta(2)); // number 1 is lost
        world.run(MS * 10);
        assert_eq!((m.synced.get(), m.rx_updates.get()), (0, 20));
        world.run(MS * 300);
        world.server.broadcast(&protocol::heartbeat(3));
        world.run(MS * 10);
        assert_eq!(m.resyncs.get(), 10);
        assert_eq!(world.server.paints.len(), 10); // the RESYNC datagrams
        assert_eq!(world.server.paints[0][..], protocol::RESYNC);
        world.server.send_snapshots(2);
        world.run(MS * 50);
        assert_eq!((m.synced.get(), m.resyncs.get()), (10, 10));
    }

    #[test]
    fn handshakes_survive_packet_loss() {
        let mut world = World::new("--clients 20 --timing idle");
        world.drop_every = 5;
        world.run(MS * 10_000);
        assert_eq!(world.metrics.active.get(), 20);
    }

    #[test]
    fn churn_replaces_connections_and_frees_sessions() {
        let mut world = World::new("--clients 10 --timing idle --churn-lifetime-ms 200");
        world.run(MS * 10_000);
        let m = world.metrics.clone();
        assert!(m.connected_total.get() > 200, "{}", m.connected_total.get());
        assert_eq!((m.failed.get(), m.dropped_total.get()), (0, 0));
        assert!((8..=10).contains(&m.active.get()));
        // Closed sessions drain and their slots are reused.
        assert!(
            world.engine.sessions.len() < 60,
            "{}",
            world.engine.sessions.len()
        );
    }

    #[test]
    fn lost_connections_are_reported_and_retried() {
        let mut world = World::new("--clients 5 --timing idle");
        world.run(MS * 100);
        for conn in world.server.conns.values_mut() {
            conn.close(world.now, 1u32.into(), Bytes::new());
        }
        world.run(MS * 10);
        assert_eq!(world.metrics.active.get(), 0);
        assert_eq!(world.metrics.dropped_total.get(), 5);
        world.run(MS * 4000);
        assert_eq!(world.metrics.active.get(), 5);
        assert_eq!(world.server.accepted, 10);
    }

    #[test]
    fn idle_sessions_are_not_visited() {
        let mut world = World::new("--clients 50 --timing idle");
        world.run(MS * 2000);
        assert!(world.engine.ready.is_empty());
        // Everything due has run, so the caller may sleep until the deadline.
        assert!(world.engine.next_deadline().unwrap() > world.now);
        // Stale timer entries must not pile up.
        assert!(
            world.engine.timers.len() < 300,
            "{}",
            world.engine.timers.len()
        );
    }
}
