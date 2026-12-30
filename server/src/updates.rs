//! Hands what the master publishes to all workers.
//!
//! The master encodes every update once. Workers share it through an `Arc`
//! and only copy its datagrams into the queues of their connections.

use crate::canvas::Canvas;
use crate::const_settings::{CANVAS_SIZE, FIRST_HEARTBEAT_MS, HEARTBEAT_INTERVAL_MS};
use crate::delta::Deltas;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Updates kept for clients that lost some, and for workers that fall behind:
/// one minute with the default interval. Who misses more gets a snapshot.
pub const HISTORY: usize = 600;

/// One publication. Never changes.
pub struct Update {
    /// Counts publications, starting at 1.
    pub version: u64,
    /// What changed since the previous one; may be empty.
    pub deltas: Deltas,
    /// The number of the first delta, here or in a later update.
    pub first: u32,
    /// Sent when nothing has changed for a while, so that clients notice if
    /// they lost the last delta.
    pub heartbeat: Option<[u8; protocol::HEADER_LEN]>,
    /// The canvas including `deltas`, if someone asked, ready to be streamed.
    pub snapshot: Option<Arc<[u8]>>,
}

/// Everything that changed from delta `first` on, as one list with the latest
/// color of each pixel, ready to be streamed. `None` if `updates` start later.
pub fn merge(updates: &[Arc<Update>], first: u32) -> Option<Arc<[u8]>> {
    if updates.first()?.first > first {
        return None;
    }
    let end = |u: &Update| u.first + u.deltas.len() as u32;
    let missed = &updates[updates.partition_point(|u| end(u) <= first)..];
    let next = end(updates.last()?);
    let mut bytes = protocol::stream_header(next, protocol::PIXELS).to_vec();
    // One bit per pixel: its latest color is in the list already.
    let mut seen = vec![0u64; CANVAS_SIZE.div_ceil(64)];
    // Newest first: the first color we meet for a pixel is the latest.
    for datagram in missed.iter().rev().flat_map(|u| u.deltas.datagrams()) {
        for (index, color) in protocol::read_entries(&datagram[protocol::HEADER_LEN..]) {
            let (word, bit) = (index as usize / 64, 1 << (index % 64));
            if seen[word] & bit == 0 {
                seen[word] |= bit;
                protocol::write_entry(index, color, &mut bytes);
            }
        }
    }
    Some(bytes.into())
}

#[derive(Default)]
pub struct UpdateLog {
    version: AtomicU64,
    recent: Mutex<VecDeque<Arc<Update>>>,
    snapshot_wanted: AtomicBool,
}

impl UpdateLog {
    /// The updates after version `seen`. Takes the lock only if there are any.
    #[inline]
    pub fn since(&self, seen: u64) -> Vec<Arc<Update>> {
        if self.version.load(Ordering::Acquire) == seen {
            return Vec::new();
        }
        let recent = self.recent.lock().unwrap();
        recent
            .iter()
            .filter(|u| u.version > seen)
            .cloned()
            .collect()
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
    pub fn new(log: Arc<UpdateLog>, interval_ms: u64) -> Self {
        Self {
            log,
            version: 0,
            next_sequence: 0,
            quiet: 0,
            heartbeats: [FIRST_HEARTBEAT_MS, HEARTBEAT_INTERVAL_MS]
                .map(|ms| ms.div_ceil(interval_ms)),
            runs: vec![0; CANVAS_SIZE * 2].into_boxed_slice(),
        }
    }

    /// Publish what changed since the last call.
    pub fn publish(&mut self, canvas: &mut Canvas) {
        self.version += 1;
        let start = self.next_sequence;
        let (deltas, next) = Deltas::encode(start, canvas.take_changes());
        self.next_sequence = next;
        self.quiet = if deltas.is_empty() { self.quiet + 1 } else { 0 };
        let [first, every] = self.heartbeats;
        let heartbeat = self.quiet == first || (self.quiet > 0 && self.quiet.is_multiple_of(every));

        // Read before the canvas is encoded: whoever asks later gets the next.
        let wanted = self.log.snapshot_wanted.swap(false, Ordering::AcqRel);
        let snapshot = wanted.then(|| {
            let len = rle_compress(canvas.pixels(), &mut self.runs);
            let bytes = protocol::stream_header(next, protocol::CANVAS)
                .into_iter()
                .chain(self.runs[..len].iter().copied());
            Arc::from_iter(bytes)
        });
        self.log.push(Update {
            version: self.version,
            deltas,
            first: start,
            heartbeat: heartbeat.then(|| protocol::heartbeat(next)),
            snapshot,
        });
    }
}

#[inline(always)]
fn rle_compress(src: &[u8], dst: &mut [u8]) -> usize {
    if src.is_empty() {
        return 0;
    }
    let mut src_idx = 0;
    let mut dst_idx = 0;
    let len = src.len();

    while src_idx < len {
        let color = src[src_idx];
        let mut count = 1;
        src_idx += 1;

        // SIMD optimization for x86_64
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx2") {
                unsafe {
                    use std::arch::x86_64::*;
                    let color_vec = _mm256_set1_epi8(color as i8);
                    while src_idx + 32 <= len && count + 32 <= 255 {
                        let chunk = _mm256_loadu_si256(src.as_ptr().add(src_idx) as *const __m256i);
                        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, color_vec)) as u32;
                        if mask == 0xFFFFFFFF {
                            count += 32;
                            src_idx += 32;
                        } else {
                            let matching = (!mask).trailing_zeros() as usize;
                            count += matching;
                            src_idx += matching;
                            break;
                        }
                    }
                }
            } else if is_x86_feature_detected!("sse2") {
                unsafe {
                    use std::arch::x86_64::*;
                    let color_vec = _mm_set1_epi8(color as i8);
                    while src_idx + 16 <= len && count + 16 <= 255 {
                        let chunk = _mm_loadu_si128(src.as_ptr().add(src_idx) as *const __m128i);
                        let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, color_vec)) as u32;
                        if mask == 0xFFFF {
                            count += 16;
                            src_idx += 16;
                        } else {
                            let matching = (!mask).trailing_zeros() as usize;
                            count += matching;
                            src_idx += matching;
                            break;
                        }
                    }
                }
            }
        }

        while src_idx < len && src[src_idx] == color && count < 255 {
            count += 1;
            src_idx += 1;
        }

        dst[dst_idx] = count as u8;
        dst[dst_idx + 1] = color;
        dst_idx += 2;
    }
    dst_idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Message;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    fn setup() -> (Canvas, Arc<UpdateLog>, Publisher) {
        let log = Arc::new(UpdateLog::default());
        let publisher = Publisher::new(log.clone(), 100);
        (Canvas::new(), log, publisher)
    }

    /// The numbers and entries in the deltas of `updates`.
    fn decode(updates: &[Arc<Update>]) -> Vec<(u32, Vec<(u32, u8)>)> {
        let datagrams = updates.iter().flat_map(|u| u.deltas.datagrams());
        let decode = |datagram| match protocol::parse(datagram) {
            Some(Message::Delta { sequence, entries }) => {
                (sequence, protocol::read_entries(entries).collect())
            }
            _ => panic!("not a delta"),
        };
        datagrams.map(decode).collect()
    }

    #[test]
    fn updates_are_numbered_across_publications() {
        let (mut canvas, log, mut publisher) = setup();
        assert!(log.since(0).is_empty());
        for color in 1..=3 {
            canvas.set_pixel(0, 0, color);
            publisher.publish(&mut canvas);
        }
        publisher.publish(&mut canvas); // nothing changed
        let updates = log.since(1);
        assert_eq!(
            updates.iter().map(|u| u.version).collect::<Vec<_>>(),
            [2, 3, 4]
        );
        assert_eq!(decode(&updates), [(1, vec![(0, 2)]), (2, vec![(0, 3)])]);
        assert!(log.since(4).is_empty());
    }

    #[test]
    fn a_merge_equals_all_missed_updates() {
        let mut rng = StdRng::seed_from_u64(1);
        let (mut canvas, log, mut publisher) = setup();
        // The canvas as it was before each update.
        let mut before = Vec::new();
        for round in 0..40 {
            before.push(canvas.pixels().to_vec());
            // Some updates are empty, others need two datagrams.
            for _ in 0..[0, 1, 50, 500][round % 4] {
                canvas.set_pixel(rng.gen_range(0..40), rng.gen_range(0..40), rng.r#gen());
            }
            publisher.publish(&mut canvas);
        }
        let updates = log.since(0);
        for (update, mut replica) in updates.iter().zip(before) {
            let merged = merge(&updates, update.first).unwrap();
            let (header, entries) = merged.split_at(protocol::HEADER_LEN);
            let last = updates.last().unwrap();
            let next = last.first + last.deltas.len() as u32;
            assert_eq!(header, protocol::stream_header(next, protocol::PIXELS));
            assert!(entries.len() <= 40 * 40 * protocol::ENTRY_LEN);
            for (index, color) in protocol::read_entries(entries) {
                replica[index as usize] = color;
            }
            assert!(replica == canvas.pixels());
        }
        assert!(merge(&updates[4..], 0).is_none());
        assert!(merge(&[], 0).is_none());
    }

    #[test]
    fn snapshots_come_on_demand_and_match_the_canvas() {
        let (mut canvas, log, mut publisher) = setup();
        canvas.set_pixel(10, 10, 255);
        publisher.publish(&mut canvas);
        canvas.set_pixel(11, 10, 254);
        log.request_snapshot();
        log.request_snapshot();
        publisher.publish(&mut canvas);
        publisher.publish(&mut canvas);
        let updates = log.since(1);
        assert!(updates[1].snapshot.is_none());
        let snapshot = updates[0].snapshot.as_ref().unwrap();
        let (next, runs) = snapshot.split_at(5);
        assert_eq!(next, protocol::stream_header(2, protocol::CANVAS)); // deltas 0 and 1 are included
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
        let updates = log.since(1);
        let beats: Vec<_> = updates.iter().filter(|u| u.heartbeat.is_some()).collect();
        assert_eq!(beats[0].version, 1 + 10);
        assert_eq!(beats[0].heartbeat, Some(protocol::heartbeat(1)));
        assert_eq!(beats[1].version, 1 + 50);
    }

    #[test]
    fn a_slow_worker_gets_the_recent_updates() {
        let (mut canvas, log, mut publisher) = setup();
        for i in 0..800 {
            canvas.set_pixel(i, 0, 1);
            publisher.publish(&mut canvas);
        }
        let updates = log.since(3);
        assert_eq!(updates.len(), HISTORY);
        assert_eq!(updates.last().unwrap().version, 800);
        // The gap between 2 and the first number tells clients about the loss.
        assert_eq!(decode(&updates)[0].0, 800 - HISTORY as u32);
    }

    #[test]
    fn concurrent_workers_see_every_update_in_order() {
        let (mut canvas, log, mut publisher) = setup();
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let (mut seen, mut last_color) = (0, 0);
                    while last_color < 200 {
                        let updates = log.since(seen);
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
