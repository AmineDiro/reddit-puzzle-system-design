//! One paint scheduler per worker.
//!
//! A single task sleeps until the earliest deadline of any user, then sends
//! everything that is due. Users need no timer of their own, so their tasks
//! only wake up for received datagrams.

use crate::metrics::LoadMetrics;
use crate::pending::PendingPaint;
use crate::schedule::Schedule;
use crate::wire;
use crate::workload::Workload;
use quinn::Connection;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Notify;
use tokio::time::sleep_until;

/// Paints sent before the sockets and receivers get a turn.
const BATCH: usize = 128;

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
    metrics: Arc<LoadMetrics>,
    started: Instant,
}

impl TxScheduler {
    pub fn new(metrics: Arc<LoadMetrics>, started: Instant) -> Self {
        Self {
            state: Mutex::default(),
            earlier_deadline: Notify::new(),
            started,
            metrics,
        }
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
                    _ = sleep_until(deadline.into()) => {}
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
        if painter.validated
            && painter
                .pending
                .track(index, pixel.2, (now - self.started).as_micros() as u64)
        {
            metrics.paints_unseen.add(1);
        }
    }
}
