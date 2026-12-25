//! Client-side recovery: turns numbered deltas that may be lost, repeated or
//! reordered into an ordered stream, and knows what to ask for again.

use std::collections::BTreeMap;

/// A gap may just be reordering: wait this long before asking for
/// the missing deltas.
const GAP_PATIENCE_MS: u64 = 250;
/// Ask again if a request or its answer got lost.
const RETRY_MS: u64 = 2_000;
/// Deltas kept while waiting. With more than this missing, start over.
const MAX_WAITING: usize = 1_024;

/// `T` is what to keep of a delta until its turn comes.
#[derive(Debug)]
pub struct Tracker<T> {
    /// The next number to apply. `None` until the first snapshot.
    next: Option<u32>,
    /// Arrived early: after a gap, or before the snapshot.
    waiting: BTreeMap<u32, T>,
    /// Since when something has been missing.
    behind_since: Option<u64>,
    last_request: Option<u64>,
}

impl<T> Tracker<T> {
    /// A new connection. The server sends the first snapshot unasked.
    pub fn new(now_ms: u64) -> Self {
        Self {
            next: None,
            waiting: BTreeMap::new(),
            behind_since: Some(now_ms),
            last_request: None,
        }
    }

    /// Up to date as far as the client can know.
    pub fn is_synced(&self) -> bool {
        self.behind_since.is_none()
    }

    /// A delta arrived. Calls `apply` for every delta that is now in order.
    pub fn delta(&mut self, now_ms: u64, sequence: u32, delta: T, mut apply: impl FnMut(T)) {
        match self.next {
            Some(next) if sequence < next => return, // repeated, or in the snapshot
            Some(next) if sequence == next && self.is_synced() => {
                self.next = Some(next + 1);
                apply(delta);
                return;
            }
            _ => {}
        }
        if self.waiting.len() == MAX_WAITING {
            self.waiting.pop_first();
        }
        self.waiting.insert(sequence, delta);
        self.advance(now_ms, apply);
    }

    /// A snapshot holding everything before `next` replaced the canvas. Call
    /// this only if `accepts` said so.
    pub fn snapshot(&mut self, now_ms: u64, next: u32, apply: impl FnMut(T)) {
        self.next = Some(next);
        self.waiting = self.waiting.split_off(&next);
        self.advance(now_ms, apply);
    }

    /// Whether a snapshot is newer than what has been applied already.
    pub fn accepts(&self, next: u32) -> bool {
        self.next.is_none_or(|mine| next >= mine)
    }

    /// The server has sent everything before `next`.
    pub fn heartbeat(&mut self, now_ms: u64, next: u32) {
        if self.next.is_some_and(|mine| mine < next) {
            self.behind_since.get_or_insert(now_ms);
        }
    }

    /// The first missing delta, if it is time to ask for it. Counts as having
    /// asked.
    pub fn request(&mut self, now_ms: u64) -> Option<u32> {
        // The first snapshot comes unasked on a reliable stream.
        let (next, since) = (self.next?, self.behind_since?);
        let patient = now_ms < since + GAP_PATIENCE_MS;
        let asked = self
            .last_request
            .is_some_and(|at| at >= since && now_ms < at + RETRY_MS);
        if patient || asked {
            return None;
        }
        self.last_request = Some(now_ms);
        Some(next)
    }

    fn advance(&mut self, now_ms: u64, mut apply: impl FnMut(T)) {
        let Some(mut next) = self.next else { return };
        let before = next;
        while let Some(delta) = self.waiting.remove(&next) {
            apply(delta);
            next += 1;
        }
        self.next = Some(next);
        if self.waiting.is_empty() {
            self.behind_since = None;
        } else if self.behind_since.is_none() || next != before {
            // A new gap, or the next one after an older gap closed.
            self.behind_since = Some(now_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    fn synced(next: u32) -> Tracker<u32> {
        let mut tracker = Tracker::new(0);
        tracker.snapshot(0, next, |_| {});
        tracker
    }

    fn feed(tracker: &mut Tracker<u32>, now: u64, sequence: u32) -> Vec<u32> {
        let mut applied = Vec::new();
        tracker.delta(now, sequence, sequence, |d| applied.push(d));
        applied
    }

    #[test]
    fn reordered_deltas_are_applied_in_order() {
        let mut t = synced(5);
        assert_eq!(feed(&mut t, 0, 5), [5]);
        assert_eq!(feed(&mut t, 0, 7), []);
        assert!(!t.is_synced());
        assert_eq!(feed(&mut t, 0, 8), []);
        assert_eq!(feed(&mut t, 10, 6), [6, 7, 8]);
        assert!(t.is_synced());
        assert_eq!(t.request(10_000), None);
    }

    #[test]
    fn repeated_deltas_are_ignored() {
        let mut t = synced(5);
        assert_eq!(feed(&mut t, 0, 5), [5]);
        assert_eq!(feed(&mut t, 0, 5), []);
        assert_eq!(feed(&mut t, 0, 3), []);
        assert!(t.is_synced());
    }

    #[test]
    fn a_lasting_gap_asks_once_until_the_retry() {
        let mut t = synced(5);
        feed(&mut t, 1_000, 6);
        assert_eq!(t.request(1_100), None);
        assert_eq!(t.request(1_250), Some(5));
        assert_eq!(t.request(1_300), None);
        assert_eq!(t.request(3_250), Some(5));
        // The answer closes the gap and the waiting delta is not lost.
        let mut applied = Vec::new();
        t.snapshot(3_300, 6, |d| applied.push(d));
        assert_eq!(applied, [6]);
        assert!(t.is_synced());
    }

    #[test]
    fn a_heartbeat_reveals_a_lost_last_delta() {
        let mut t = synced(5);
        t.heartbeat(0, 5);
        assert!(t.is_synced());
        t.heartbeat(100, 6);
        assert!(!t.is_synced());
        assert_eq!(t.request(400), Some(5));
    }

    #[test]
    fn old_snapshots_are_refused() {
        let t = synced(5);
        assert!(!t.accepts(4));
        assert!(t.accepts(5));
        assert!(Tracker::<u32>::new(0).accepts(0));
    }

    #[test]
    fn waiting_deltas_are_bounded() {
        let mut t = Tracker::new(0);
        for sequence in 0..5_000 {
            feed(&mut t, 0, sequence);
        }
        assert_eq!(t.waiting.len(), MAX_WAITING);
    }

    /// Server and client joined by a network that loses, repeats and reorders.
    #[test]
    fn replicas_converge() {
        const PIXELS: usize = 64;
        for seed in 0..200 {
            let mut rng = SmallRng::seed_from_u64(seed);
            let (mut truth, mut replica) = ([0u8; PIXELS], [0u8; PIXELS]);
            let mut history = Vec::new();
            let mut next = 0u32;
            let mut tracker: Tracker<(usize, u8)> = Tracker::new(0);
            // (arrival, message)
            enum Packet {
                Delta(u32, (usize, u8)),
                Heartbeat(u32),
                Snapshot(u32, [u8; PIXELS]),
            }
            let mut network = vec![(300, Packet::Snapshot(next, truth))];
            for now in (0..60_000).step_by(10) {
                // The first 30 s are lossy and busy, the rest quiet and clean.
                let busy = now < 30_000;
                if busy && rng.gen_bool(0.3) {
                    let change = (rng.gen_range(0..PIXELS), rng.r#gen());
                    truth[change.0] = change.1;
                    history.push(change);
                    for _ in 0..rng.gen_range(0..3) {
                        let at = now + rng.gen_range(1..100);
                        network.push((at, Packet::Delta(next, change)));
                    }
                    next += 1;
                }
                if now % 1_000 == 0 && (!busy || rng.gen_bool(0.7)) {
                    network.push((now + 5, Packet::Heartbeat(next)));
                }
                let (due, later): (Vec<_>, Vec<_>) =
                    network.into_iter().partition(|(at, _)| *at <= now);
                network = later;
                for (_, packet) in due {
                    match packet {
                        Packet::Delta(sequence, change) => {
                            tracker.delta(now, sequence, change, |(i, color)| replica[i] = color)
                        }
                        Packet::Heartbeat(next) => tracker.heartbeat(now, next),
                        Packet::Snapshot(next, canvas) if tracker.accepts(next) => {
                            replica = canvas;
                            tracker.snapshot(now, next, |(i, color)| replica[i] = color);
                        }
                        Packet::Snapshot(..) => {}
                    }
                }
                if let Some(first) = tracker.request(now)
                    && (!busy || rng.gen_bool(0.7))
                {
                    let at = now + rng.gen_range(10..200);
                    if next - first > 20 {
                        network.push((at, Packet::Snapshot(next, truth)));
                        continue;
                    }
                    for sequence in first..next {
                        if !busy || rng.gen_bool(0.7) {
                            let change = history[sequence as usize];
                            network.push((at, Packet::Delta(sequence, change)));
                        }
                    }
                }
            }
            assert!(tracker.is_synced(), "seed {seed}");
            assert_eq!(replica, truth, "seed {seed}");
        }
    }
}
