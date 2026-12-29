//! A worker owns one queue of the network card and all players whose packets
//! arrive there. Linux only.

use crate::config::Config;
use crate::const_settings::{
    DGRAM_MAX_SEND_SIZE, TIMER_CHECK_INTERVAL, WORKER_MAX_WAIT, WORKER_SEND_AT_ONCE,
    WORKER_WAIT_FOR,
};
use crate::hot_lines;
use crate::master::PixelWrite;
use crate::nic::{Filter, Nic};
use crate::packet;
use crate::paint::{Outcome, PaintGate};
use crate::spsc::SpscRingBuffer;
use crate::stats::WorkerStats;
use crate::transport::TransportState;
use crate::updates::{Update, UpdateLog};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xdp::Packet;

pub struct WorkerCore {
    master_queue: Arc<SpscRingBuffer<PixelWrite>>,
    gate: PaintGate,
    transport: TransportState,
    updates: Arc<UpdateLog>,
    last_version: u64,
    round: Option<Round>,
    /// How long a round takes.
    round_time: Duration,
    stats: Arc<WorkerStats>,
}

/// Sending the latest updates to everybody. Spread over time: all at once
/// would overflow the queues of the network.
struct Round {
    updates: Vec<Arc<Update>>,
    start: Instant,
    /// The first player who has not got them yet.
    next: u32,
}

/// Classify the outcome of queueing one datagram on a connection.
fn count_enqueue(stats: &WorkerStats, result: quiche::Result<()>) {
    match result {
        Ok(()) => stats.dgram_enqueued.inc(),
        Err(quiche::Error::Done) => stats.dgram_enqueue_queue_full.inc(),
        Err(quiche::Error::BufferTooShort) => stats.dgram_enqueue_too_large.inc(),
        Err(_) => stats.dgram_enqueue_other_error.inc(),
    }
}

impl WorkerCore {
    pub fn new(
        master_queue: Arc<SpscRingBuffer<PixelWrite>>,
        updates: Arc<UpdateLog>,
        config: &Config,
        stats: Arc<WorkerStats>,
    ) -> Self {
        Self {
            master_queue,
            gate: PaintGate::new(config.cooldown_secs),
            transport: TransportState::new(config.max_clients),
            updates,
            last_version: 0,
            round: None,
            // The rest of the time is a reserve for the next round.
            round_time: Duration::from_millis(config.broadcast_interval_ms) * 4 / 5,
            stats,
        }
    }

    fn handle_tick(&mut self, now: Instant, last_tick: &mut Instant) {
        // A stalled worker may have missed several ticks: catch up on all.
        let seconds = (now - *last_tick).as_secs();
        if seconds > 0 {
            self.gate.advance(seconds);
            *last_tick += Duration::from_secs(seconds);
        }
    }

    /// Send the latest updates to the players whose turn it is by now. Returns
    /// true if we are late.
    fn handle_broadcast(&mut self, nic: &mut Nic, now: Instant) -> bool {
        let mut round = match self.round.take() {
            Some(round) => round,
            None => {
                let updates = self.updates.since(self.last_version);
                let Some(latest) = updates.last() else {
                    return false;
                };
                self.last_version = latest.version;
                Round {
                    updates,
                    start: now,
                    next: 0,
                }
            }
        };

        let datagrams: Vec<&[u8]> = round
            .updates
            .iter()
            .flat_map(|u| {
                u.deltas
                    .datagrams()
                    .chain(u.heartbeat.as_ref().map(|h| &h[..]))
            })
            .collect();
        if !datagrams.is_empty() {
            let slots = self.transport.connections.slots();
            let passed = (now - round.start).as_secs_f32() / self.round_time.as_secs_f32();
            let due = (slots as f32 * passed.min(1.0)) as u32;
            let end = due.min(round.next + WORKER_SEND_AT_ONCE);
            // Queue and send in one visit, while the CPU has the connection in
            // its cache.
            for slot in round.next..end {
                self.transport
                    .connections
                    .prefetch(slot + 1, hot_lines::SEND);
                let Some(session) = self.transport.connections.get_mut(slot) else {
                    continue;
                };
                for datagram in &datagrams {
                    count_enqueue(&self.stats, session.conn.dgram_send(datagram));
                }
                if !self.send_packets(nic, slot) {
                    self.transport.connections.mark_ready(slot);
                }
            }
            round.next = round.next.max(end);
            if round.next < slots {
                self.round = Some(round);
                return end < due;
            }
        }
        self.finish_round(&round.updates);
        false
    }

    /// Everybody has the updates. Now help those who miss older ones.
    fn finish_round(&mut self, updates: &[Arc<Update>]) {
        for update in updates {
            // It contains the deltas so far; everything later reaches every
            // connection as well. So a client can always continue from it.
            if let Some(snapshot) = &update.snapshot {
                let count = self.transport.offer_snapshot(snapshot);
                self.stats.snapshots_sent.add(count);
            }
        }
        if !self.transport.awaiting_catch_up.is_empty() {
            let count = self.transport.catch_up(&self.updates.since(0));
            self.stats.caught_up.add(count);
        }
        // Not everybody's turn yet, or the update with the snapshot is gone.
        if !self.transport.awaiting_snapshot.is_empty() {
            self.updates.request_snapshot();
        }
    }

    /// Handle all packets that have arrived. Returns how many.
    fn receive(&mut self, nic: &mut Nic) -> usize {
        let count = nic.receive();
        // While we handle one packet, the session of the next one is loaded.
        let mut next = self.take(nic);
        while let Some(mut packet) = next {
            next = self.take(nic);
            self.handle_packet(&mut packet);
            nic.done(packet);
        }
        nic.refill();
        count
    }

    fn take(&self, nic: &mut Nic) -> Option<Packet> {
        let mut packet = nic.take()?;
        if let Some(received) = packet::parse(&mut packet) {
            self.transport.prefetch(received.payload);
        }
        Some(packet)
    }

    fn handle_packet(&mut self, frame: &mut [u8]) {
        let Some(packet) = packet::parse(frame) else {
            self.stats.rx_errors.inc();
            return;
        };
        self.stats.udp_rx_packets.inc();
        self.stats.udp_rx_bytes.add(packet.payload.len() as u64);

        let waiting = self.transport.awaiting_snapshot.len();
        let paints =
            self.transport
                .handle_incoming(packet.payload, packet.from, packet.to, packet.link);
        if let Some((user_id, pixels)) = paints {
            for &pixel in pixels {
                self.stats.pixels_received.inc();
                match self.gate.paint(user_id, pixel, &self.master_queue) {
                    Outcome::Accepted => self.stats.pixels_accepted.inc(),
                    Outcome::OnCooldown => self.stats.pixels_rejected_cooldown.inc(),
                    Outcome::Invalid => self.stats.pixels_rejected_invalid.inc(),
                    Outcome::QueueFull => self.stats.spsc_dropped.inc(),
                }
            }
        }
        if self.transport.awaiting_snapshot.len() > waiting {
            self.updates.request_snapshot();
        }
    }

    /// Send what the connections in the ready queue have. Whoever is blocked
    /// by congestion control comes back with the next acknowledgement or
    /// timeout; whoever finds no free frame stays first in the queue.
    fn flush_outgoing(&mut self, nic: &mut Nic) {
        while let Some(slot) = self.transport.connections.next_ready() {
            if !self.send_packets(nic, slot) {
                self.transport.connections.not_done(slot);
                return;
            }
        }
    }

    /// Send everything one connection has to send. Returns false if the frames
    /// ran out before that.
    fn send_packets(&mut self, nic: &mut Nic, slot: u32) -> bool {
        let Some(session) = self.transport.connections.get_mut(slot) else {
            return true;
        };
        session.snapshot.advance(&mut session.conn);
        let start = session.link.headers();
        loop {
            let Some(mut frame) = nic.frame() else {
                self.stats.tx_pool_exhausted.inc();
                return false;
            };
            let room = &mut frame[start..start + DGRAM_MAX_SEND_SIZE];
            match session.conn.send(room) {
                Ok((len, info)) => {
                    let (SocketAddr::V4(from), SocketAddr::V4(to)) = (info.from, info.to) else {
                        unreachable!("the filter only lets IPv4 through");
                    };
                    nic.send(frame, len, &session.link, from, to);
                    self.stats.udp_tx_packets.inc();
                    self.stats.udp_tx_bytes.add(len as u64);
                    if session.is_idle() {
                        break;
                    }
                }
                Err(_) => {
                    nic.unused(frame);
                    break;
                }
            }
        }
        if self.transport.connections.served(slot) {
            self.gate.forget(slot);
        }
        true
    }

    fn maintain_connections(&mut self, nic: &Nic, now: Instant, last_check: &mut Instant) {
        if now - *last_check >= TIMER_CHECK_INTERVAL {
            self.transport.connections.run_timers(now);
            self.stats
                .connections
                .set(self.transport.connections.len() as u64);
            self.stats.rx_buffers_exhausted.set(nic.lost());
            self.stats
                .datagrams_malformed
                .set(self.transport.malformed_datagrams);
            self.stats
                .refused_packets
                .set(self.transport.refused_packets);

            *last_check = now;
        }
    }

    /// Serve the players of one queue, on one core.
    pub fn run(mut self, core_id: usize, filter: &Filter, queue: u32) {
        core_affinity::set_for_current(core_affinity::CoreId { id: core_id });
        let mut nic = Nic::open(filter, queue).unwrap_or_else(|e| {
            eprintln!("Cannot open queue {queue} of the network card: {e}");
            std::process::exit(1);
        });
        if queue == 0 {
            println!("Zero copy: {}", nic.is_zero_copy());
        }

        let mut last_tick = Instant::now();
        let mut last_check = last_tick;
        loop {
            let now = Instant::now();
            self.handle_tick(now, &mut last_tick);
            let late = self.handle_broadcast(&mut nic, now);
            let received = self.receive(&mut nic);
            self.flush_outgoing(&mut nic);
            nic.flush();
            self.maintain_connections(&nic, now, &mut last_check);
            // The card goes on without us, so nothing has to wake us up.
            if received < WORKER_WAIT_FOR && !late {
                std::thread::sleep(WORKER_MAX_WAIT);
            }
        }
    }
}
