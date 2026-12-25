//! One paint scheduler per worker.
//!
//! A single task sleeps until the earliest deadline of any user, then sends
//! everything that is due. Users need no timer of their own, so their tasks
//! only wake up for received datagrams.

use crate::metrics::LoadMetrics;
use crate::schedule::Schedule;
use crate::wire;
use crate::workload::Workload;
use quinn::Connection;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};

/// Stop waiting for an own paint to show up after this long.
const PAINT_VISIBLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Paints sent before the sockets and receivers get a turn.
const BATCH: usize = 128;

/// The own paint a user is waiting to see broadcast back, if any.
///
/// Written by the scheduler and read for every received delta, on the same
/// thread. Atomics only make it shareable; there is no concurrent access.
#[derive(Default)]
pub struct PendingPaint {
    /// `index << 8 | color`, plus one so that zero means none.
    key: AtomicU64,
    /// Send time in microseconds since the worker started.
    sent_us: AtomicU64,
}

impl PendingPaint {
    fn key(index: u32, color: u8) -> u64 {
        ((index as u64) << 8 | color as u64) + 1
    }

    pub fn is_none(&self) -> bool {
        self.key.load(Ordering::Relaxed) == 0
    }

    pub fn matches(&self, (index, color): (u32, u8)) -> bool {
        self.key.load(Ordering::Relaxed) == Self::key(index, color)
    }

    /// Stop waiting; returns how long the paint has been on its way.
    pub fn take(&self, now_us: u64) -> Duration {
        self.key.store(0, Ordering::Relaxed);
        Duration::from_micros(now_us - self.sent_us.load(Ordering::Relaxed))
    }

    /// Wait for this paint, unless one is already on its way. At high paint
    /// rates this samples latency instead of biasing it. Returns true if an
    /// older paint was given up on.
    fn track(&self, index: u32, color: u8, now_us: u64) -> bool {
        let age = now_us - self.sent_us.load(Ordering::Relaxed);
        let expired = !self.is_none() && age > PAINT_VISIBLE_TIMEOUT.as_micros() as u64;
        if self.is_none() || expired {
            self.key.store(Self::key(index, color), Ordering::Relaxed);
            self.sent_us.store(now_us, Ordering::Relaxed);
        }
        expired
    }
}

struct Painter {
    conn: Option<Connection>,
    workload: Workload,
    schedule: Schedule,
    pending: Arc<PendingPaint>,
    /// Whether anyone looks for this user's paints in the broadcasts.
    validated: bool,
}

#[derive(Default)]
struct State {
    painters: Vec<Painter>,
    /// Deadlines by painter. An entry is stale, and ignored, unless it matches
    /// the painter's current deadline.
    deadlines: BinaryHeap<Reverse<(Instant, usize)>>,
}

pub struct TxScheduler {
    /// Never contended: every user of a worker runs on the same thread.
    state: Mutex<State>,
    earlier_deadline: Notify,
    started: Instant,
    metrics: Arc<LoadMetrics>,
}

impl TxScheduler {
    pub fn new(metrics: Arc<LoadMetrics>) -> Self {
        Self {
            state: Mutex::default(),
            earlier_deadline: Notify::new(),
            started: Instant::now(),
            metrics,
        }
    }

    pub fn now_us(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    /// Add a user, offline for now. Returns its id and its pending paint.
    pub fn register(
        &self,
        workload: Workload,
        schedule: Schedule,
        validated: bool,
    ) -> (usize, Arc<PendingPaint>) {
        let mut state = self.state.lock().unwrap();
        let pending = Arc::new(PendingPaint::default());
        state.painters.push(Painter {
            conn: None,
            workload,
            schedule,
            pending: pending.clone(),
            validated,
        });
        (state.painters.len() - 1, pending)
    }

    /// The user can paint again. Deadlines from its offline time are not owed.
    pub fn connected(&self, id: usize, conn: Connection) {
        let mut state = self.state.lock().unwrap();
        let painter = &mut state.painters[id];
        painter.conn = Some(conn);
        painter
            .schedule
            .skip_until(Instant::now(), &mut painter.workload);
        let Some(deadline) = painter.schedule.next() else {
            return;
        };
        let earliest = state.deadlines.peek().map(|Reverse((at, _))| *at);
        state.deadlines.push(Reverse((deadline, id)));
        if earliest.is_none_or(|at| deadline < at) {
            self.earlier_deadline.notify_one();
        }
    }

    pub fn disconnected(&self, id: usize) {
        self.state.lock().unwrap().painters[id].conn = None;
    }

    pub async fn run(&self) {
        loop {
            let next = self.state.lock().unwrap().deadlines.peek().copied();
            match next {
                Some(Reverse((deadline, _))) => tokio::select! {
                    _ = sleep_until(deadline) => {}
                    _ = self.earlier_deadline.notified() => continue,
                },
                None => {
                    self.earlier_deadline.notified().await;
                    continue;
                }
            }
            while self.send_due(Instant::now()) {
                tokio::task::yield_now().await;
            }
        }
    }

    /// Send up to one batch of due paints, most overdue first. Returns true if
    /// more are due.
    fn send_due(&self, now: Instant) -> bool {
        let state = &mut *self.state.lock().unwrap();
        for _ in 0..BATCH {
            let due = state.deadlines.peek().filter(|Reverse((at, _))| *at <= now);
            let Some(&Reverse((deadline, id))) = due else {
                return false;
            };
            state.deadlines.pop();
            let painter = &mut state.painters[id];
            if painter.schedule.next() == Some(deadline) && painter.conn.is_some() {
                self.paint(painter, now);
                let next = painter.schedule.next().expect("a painter keeps painting");
                state.deadlines.push(Reverse((next, id)));
            }
        }
        true
    }

    fn paint(&self, painter: &mut Painter, now: Instant) {
        let metrics = &self.metrics;
        let Some(due) = painter.schedule.take_due(now, &mut painter.workload) else {
            return;
        };
        metrics.scheduled.add(1 + due.missed);
        metrics.missed.add(due.missed);
        metrics.record_lateness(due.lateness);

        let pixel = painter.workload.pixel();
        let paint = wire::encode_paint(pixel);
        let Some(conn) = &painter.conn else { return };
        // Quinn makes room by dropping the oldest unsent datagram.
        let overflow = conn.datagram_send_buffer_space() < paint.len();
        if conn.send_datagram(paint).is_err() {
            // Closing: the user's own task notices and reports it.
            return;
        }
        if overflow {
            metrics.enqueue_errors.add(1);
            return;
        }
        metrics.tx_pixels.add(1);
        let index = wire::pixel_index(pixel);
        if painter.validated && painter.pending.track(index, pixel.2, self.now_us()) {
            metrics.paints_unseen.add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_paint_tracks_one_at_a_time() {
        let pending = PendingPaint::default();
        assert!(pending.is_none());
        assert!(!pending.track(0, 0, 100));
        assert!(!pending.track(7, 7, 200)); // ignored, one is on its way
        assert!(pending.matches((0, 0)) && !pending.matches((7, 7)));
        assert_eq!(pending.take(1_100), Duration::from_millis(1));
        assert!(pending.is_none());
    }

    #[test]
    fn pending_paint_gives_up_after_the_timeout() {
        let pending = PendingPaint::default();
        pending.track(1, 1, 0);
        assert!(!pending.track(2, 2, 9_000_000));
        assert!(pending.track(3, 3, 10_000_001));
        assert!(pending.matches((3, 3)));
    }
}
