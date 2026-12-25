//! Hands what the master publishes to all workers.
//!
//! The master encodes every update once. Workers share it through an `Arc`
//! and only copy its datagrams into the queues of their connections.

use crate::canvas::Canvas;
use crate::const_settings::{CANVAS_SIZE, FIRST_HEARTBEAT_MS, HEARTBEAT_INTERVAL_MS};
use crate::delta::Deltas;
use crate::master::rle_compress;
use protocol::Encoding;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Updates kept for workers that fall behind. One that misses more leaves a
/// gap in the sequence, which clients notice like any other loss.
const HISTORY: usize = 64;

/// One publication. Never changes.
pub struct Update {
    /// Counts publications, starting at 1.
    pub version: u64,
    /// What changed since the previous one; may be empty.
    pub deltas: Deltas,
    /// Sent when nothing has changed for a while, so that clients notice if
    /// they lost the last delta.
    pub heartbeat: Option<[u8; protocol::HEADER_LEN]>,
    /// The canvas including `deltas`, if someone asked: the number of the next
    /// delta, then RLE runs.
    pub snapshot: Option<Arc<[u8]>>,
}

#[derive(Default)]
pub struct UpdateLog {
    version: AtomicU64,
    recent: Mutex<VecDeque<Arc<Update>>>,
    snapshot_wanted: AtomicBool,
}

impl UpdateLog {
    /// Append the updates after version `seen` to `out`. Takes the lock only
    /// if there are any.
    #[inline]
    pub fn since(&self, seen: u64, out: &mut Vec<Arc<Update>>) {
        if self.version.load(Ordering::Acquire) == seen {
            return;
        }
        let recent = self.recent.lock().unwrap();
        out.extend(recent.iter().filter(|u| u.version > seen).cloned());
    }

    /// Ask for a snapshot in an update published after this call.
    pub fn request_snapshot(&self) {
        self.snapshot_wanted.store(true, Ordering::Release);
    }

    fn push(&self, update: Update) {
        let version = update.version;
        let update = Arc::new(update);
        let mut recent = self.recent.lock().unwrap();
        let expired = (recent.len() == HISTORY).then(|| recent.pop_front());
        recent.push_back(update);
        drop(recent);
        self.version.store(version, Ordering::Release);
        drop(expired); // frees memory, so not under the lock
    }
}

/// The master's side of an `UpdateLog`.
pub struct Publisher {
    log: Arc<UpdateLog>,
    encoding: Encoding,
    version: u64,
    next_sequence: u32,
    /// Publications since something changed.
    quiet: u64,
    /// Quiet publications before a heartbeat: the first, then every so many.
    heartbeats: [u64; 2],
    /// Room for the worst case, two bytes per pixel.
    runs: Box<[u8]>,
}

impl Publisher {
    pub fn new(log: Arc<UpdateLog>, encoding: Encoding, interval_ms: u64) -> Self {
        Self {
            log,
            encoding,
            version: 0,
            next_sequence: 0,
            quiet: 0,
            heartbeats: [FIRST_HEARTBEAT_MS, HEARTBEAT_INTERVAL_MS]
                .map(|ms| ms.div_ceil(interval_ms)),
            runs: vec![0; CANVAS_SIZE * 2].into_boxed_slice(),
        }
    }

    /// Publish what changed since the last call. Returns the size of the
    /// snapshot if somebody asked for one.
    pub fn publish(&mut self, canvas: &mut Canvas) -> Option<usize> {
        self.version += 1;
        let mut deltas = Deltas::default();
        self.next_sequence =
            deltas.encode(self.encoding, self.next_sequence, canvas.take_changes());
        let next = self.next_sequence;
        self.quiet = if deltas.is_empty() { self.quiet + 1 } else { 0 };
        let [first, every] = self.heartbeats;
        let heartbeat = self.quiet == first || (self.quiet > 0 && self.quiet.is_multiple_of(every));

        // Read before the canvas is encoded: whoever asks later gets the next.
        let wanted = self.log.snapshot_wanted.swap(false, Ordering::AcqRel);
        let snapshot = wanted.then(|| {
            let len = rle_compress(canvas.pixels(), &mut self.runs);
            let bytes = next
                .to_le_bytes()
                .into_iter()
                .chain(self.runs[..len].iter().copied());
            Arc::from_iter(bytes)
        });
        let len = snapshot.as_ref().map(|bytes: &Arc<[u8]>| bytes.len());
        self.log.push(Update {
            version: self.version,
            deltas,
            heartbeat: heartbeat.then(|| protocol::heartbeat(next)),
            snapshot,
        });
        len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Message;

    fn setup() -> (Canvas, Arc<UpdateLog>, Publisher) {
        let log = Arc::new(UpdateLog::default());
        let publisher = Publisher::new(log.clone(), Encoding::Compact, 100);
        (Canvas::new(), log, publisher)
    }

    fn since(log: &UpdateLog, seen: u64) -> Vec<Arc<Update>> {
        let mut updates = Vec::new();
        log.since(seen, &mut updates);
        updates
    }

    /// The numbers and entries in the deltas of `updates`.
    fn decode(updates: &[Arc<Update>]) -> Vec<(u32, Vec<(u32, u8)>)> {
        let datagrams = updates.iter().flat_map(|u| u.deltas.datagrams());
        let decode = |datagram| match protocol::parse(datagram) {
            Some(Message::Delta {
                sequence,
                encoding,
                entries,
            }) => (sequence, encoding.read(entries).collect()),
            _ => panic!("not a delta"),
        };
        datagrams.map(decode).collect()
    }

    #[test]
    fn updates_are_numbered_across_publications() {
        let (mut canvas, log, mut publisher) = setup();
        assert!(since(&log, 0).is_empty());
        for color in 1..=3 {
            canvas.set_pixel(0, 0, color);
            publisher.publish(&mut canvas);
        }
        publisher.publish(&mut canvas); // nothing changed
        let updates = since(&log, 1);
        assert_eq!(
            updates.iter().map(|u| u.version).collect::<Vec<_>>(),
            [2, 3, 4]
        );
        assert_eq!(decode(&updates), [(1, vec![(0, 2)]), (2, vec![(0, 3)])]);
        assert!(since(&log, 4).is_empty());
    }

    #[test]
    fn snapshots_come_on_demand_and_match_the_canvas() {
        let (mut canvas, log, mut publisher) = setup();
        canvas.set_pixel(10, 10, 255);
        assert_eq!(publisher.publish(&mut canvas), None);
        canvas.set_pixel(11, 10, 254);
        log.request_snapshot();
        log.request_snapshot();
        let size = publisher.publish(&mut canvas).unwrap();
        assert_eq!(publisher.publish(&mut canvas), None);
        let updates = since(&log, 1);
        let snapshot = updates[0].snapshot.as_ref().unwrap();
        assert_eq!(snapshot.len(), size);
        let (next, runs) = snapshot.split_at(4);
        assert_eq!(next, [2, 0, 0, 0]); // deltas 0 and 1 are included
        let mut decoded = vec![9; CANVAS_SIZE];
        protocol::decode_runs(runs, &mut decoded).unwrap();
        assert!(decoded == canvas.pixels());
    }

    #[test]
    fn heartbeats_follow_the_last_change() {
        let (mut canvas, log, mut publisher) = setup();
        canvas.set_pixel(0, 0, 1);
        publisher.publish(&mut canvas);
        for _ in 0..HISTORY - 1 {
            publisher.publish(&mut canvas);
        }
        let updates = since(&log, 1);
        let beats: Vec<_> = updates.iter().filter(|u| u.heartbeat.is_some()).collect();
        assert_eq!(beats[0].version, 1 + 10);
        assert_eq!(beats[0].heartbeat, Some(protocol::heartbeat(1)));
        assert_eq!(beats[1].version, 1 + 50);
    }

    #[test]
    fn a_slow_worker_gets_the_recent_updates() {
        let (mut canvas, log, mut publisher) = setup();
        for i in 0..200 {
            canvas.set_pixel(i, 0, 1);
            publisher.publish(&mut canvas);
        }
        let updates = since(&log, 3);
        assert_eq!(updates.len(), HISTORY);
        assert_eq!(updates.last().unwrap().version, 200);
        // The gap between 2 and the first number tells clients about the loss.
        assert_eq!(decode(&updates)[0].0, 200 - HISTORY as u32);
    }

    #[test]
    fn concurrent_workers_see_every_update_in_order() {
        let (mut canvas, log, mut publisher) = setup();
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let (mut seen, mut last_color) = (0, 0);
                    while last_color < 200 {
                        let updates = since(&log, seen);
                        for (_, entries) in decode(&updates) {
                            assert!(entries[0].1 > last_color);
                            last_color = entries[0].1;
                        }
                        seen = updates.last().map_or(seen, |u| u.version);
                    }
                });
            }
            for color in 1..=200 {
                canvas.set_pixel(0, 0, color);
                publisher.publish(&mut canvas);
            }
        });
    }
}
