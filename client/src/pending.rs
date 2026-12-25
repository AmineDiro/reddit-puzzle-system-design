//! Paint-to-visible latency of a user's own paints.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Stop waiting for an own paint to show up after this long.
const PAINT_VISIBLE_TIMEOUT: Duration = Duration::from_secs(10);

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
    pub fn track(&self, index: u32, color: u8, now_us: u64) -> bool {
        let age = now_us - self.sent_us.load(Ordering::Relaxed);
        let expired = !self.is_none() && age > PAINT_VISIBLE_TIMEOUT.as_micros() as u64;
        if self.is_none() || expired {
            self.key.store(Self::key(index, color), Ordering::Relaxed);
            self.sent_us.store(now_us, Ordering::Relaxed);
        }
        expired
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
