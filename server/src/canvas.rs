use crate::const_settings::{CANVAS_HEIGHT, CANVAS_SIZE, CANVAS_WIDTH};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub type Pixels = Box<[u8; CANVAS_SIZE]>;

/// A blank canvas, allocated on the heap without passing over the stack.
pub fn blank() -> Pixels {
    vec![0; CANVAS_SIZE].into_boxed_slice().try_into().unwrap()
}

/// The authoritative canvas. Only the master writes to it.
pub struct Canvas {
    pub pixels: Pixels,
}

impl Default for Canvas {
    fn default() -> Self {
        Self::new()
    }
}

impl Canvas {
    pub fn new() -> Self {
        Self { pixels: blank() }
    }

    #[inline(always)]
    pub fn set_pixel(&mut self, x: usize, y: usize, color: u8) {
        if x < CANVAS_WIDTH && y < CANVAS_HEIGHT {
            self.pixels[y * CANVAS_WIDTH + x] = color;
        }
    }
}

/// A published state of the canvas. Never changes while anyone can see it.
pub struct Snapshot {
    /// Counts publications, starting at 1. Never reused, unlike a slot index.
    pub version: u64,
    pub pixels: Pixels,
    /// Room for the worst case, two bytes per pixel.
    compressed: Box<[u8]>,
    compressed_len: usize,
}

impl Snapshot {
    fn new() -> Self {
        Self {
            version: 0,
            pixels: blank(),
            compressed: vec![0; CANVAS_SIZE * 2].into_boxed_slice(),
            compressed_len: 0,
        }
    }

    /// The RLE-compressed canvas.
    pub fn compressed(&self) -> &[u8] {
        &self.compressed[..self.compressed_len]
    }
}

/// Hands the latest snapshot from the master to the workers.
///
/// Workers poll the version and take the lock only when it changed, just long
/// enough to clone or replace an `Arc`. While a worker holds a snapshot, the
/// master cannot reuse its memory.
pub struct SnapshotStore {
    version: AtomicU64,
    latest: Mutex<Arc<Snapshot>>,
}

impl Default for SnapshotStore {
    fn default() -> Self {
        Self {
            version: AtomicU64::new(0),
            latest: Mutex::new(Arc::new(Snapshot::new())),
        }
    }
}

impl SnapshotStore {
    /// The latest snapshot, if it is newer than `seen`.
    #[inline]
    pub fn newer_than(&self, seen: u64) -> Option<Arc<Snapshot>> {
        if self.version.load(Ordering::Acquire) == seen {
            return None;
        }
        Some(self.latest.lock().unwrap().clone())
    }
}

/// The master's side of a `SnapshotStore`. Recycles snapshots nobody reads
/// any more, so publishing does not allocate in the steady state.
pub struct Publisher {
    store: Arc<SnapshotStore>,
    retired: Vec<Arc<Snapshot>>,
}

impl Publisher {
    pub fn new(store: Arc<SnapshotStore>) -> Self {
        Self {
            store,
            retired: Vec::new(),
        }
    }

    /// Publish a copy of `canvas`, compressed by `compress`. Returns the
    /// compressed length.
    pub fn publish(
        &mut self,
        canvas: &Canvas,
        compress: impl FnOnce(&[u8], &mut [u8]) -> usize,
    ) -> usize {
        let unused = self
            .retired
            .iter_mut()
            .position(|snapshot| Arc::get_mut(snapshot).is_some());
        let mut next = match unused {
            Some(index) => self.retired.swap_remove(index),
            None => Arc::new(Snapshot::new()),
        };
        let version = self.store.version.load(Ordering::Relaxed) + 1;
        let snapshot = Arc::get_mut(&mut next).expect("nobody else has it");
        snapshot.version = version;
        snapshot.pixels.copy_from_slice(&canvas.pixels[..]);
        snapshot.compressed_len = compress(&snapshot.pixels[..], &mut snapshot.compressed);
        let len = snapshot.compressed_len;

        let previous = std::mem::replace(&mut *self.store.latest.lock().unwrap(), next);
        self.store.version.store(version, Ordering::Release);
        self.retired.push(previous);
        len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::master::rle_compress;

    fn setup() -> (Canvas, Arc<SnapshotStore>, Publisher) {
        let store = Arc::new(SnapshotStore::default());
        (Canvas::new(), store.clone(), Publisher::new(store))
    }

    #[test]
    fn publishes_the_canvas() {
        let (mut canvas, store, mut publisher) = setup();
        assert!(store.newer_than(0).is_none());
        canvas.set_pixel(10, 10, 255);
        canvas.set_pixel(CANVAS_WIDTH, 0, 9); // ignored
        publisher.publish(&canvas, rle_compress);
        let snapshot = store.newer_than(0).unwrap();
        assert_eq!(snapshot.version, 1);
        assert_eq!(snapshot.pixels, canvas.pixels);
        let runs = snapshot.compressed().chunks(2);
        let decoded: Vec<u8> = runs.flat_map(|r| vec![r[1]; r[0] as usize]).collect();
        assert!(decoded == canvas.pixels[..]);
        assert!(store.newer_than(1).is_none());
    }

    #[test]
    fn any_number_of_publications_is_noticed() {
        let (mut canvas, store, mut publisher) = setup();
        // A slot index would be back at its old value after a full lap.
        for laps in 1..=40 {
            canvas.set_pixel(0, 0, laps);
            publisher.publish(&canvas, |_, _| 0);
        }
        assert_eq!(store.newer_than(0).unwrap().pixels[0], 40);
    }

    #[test]
    fn a_held_snapshot_never_changes() {
        let (mut canvas, store, mut publisher) = setup();
        canvas.set_pixel(0, 0, 1);
        publisher.publish(&canvas, |_, _| 0);
        let held = store.newer_than(0).unwrap();
        for color in 2..50 {
            canvas.set_pixel(0, 0, color);
            publisher.publish(&canvas, |_, _| 0);
        }
        assert_eq!((held.version, held.pixels[0]), (1, 1));
        // Only the held one is kept; the rest is one buffer, reused.
        assert_eq!(publisher.retired.len(), 2);
    }

    #[test]
    fn concurrent_readers_see_consistent_snapshots() {
        let (mut canvas, store, mut publisher) = setup();
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let mut seen = 0;
                    while seen < 200 {
                        if let Some(snapshot) = store.newer_than(seen) {
                            assert!(snapshot.version > seen);
                            seen = snapshot.version;
                            let color = seen as u8;
                            assert_eq!(snapshot.pixels[0], color);
                            assert_eq!(snapshot.pixels[CANVAS_SIZE - 1], color);
                        }
                    }
                });
            }
            for version in 1..=200u64 {
                canvas.set_pixel(0, 0, version as u8);
                canvas.set_pixel(CANVAS_WIDTH - 1, CANVAS_HEIGHT - 1, version as u8);
                publisher.publish(&canvas, |_, _| 0);
            }
        });
    }
}
