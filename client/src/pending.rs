//! Paint-to-visible latency of a user's own paints.

use std::time::Duration;

/// Stop waiting for an own paint to show up after this long.
const PAINT_VISIBLE_TIMEOUT: Duration = Duration::from_secs(10);

/// The own paint a user is waiting to see broadcast back, if any.
#[derive(Default)]
pub struct PendingPaint {
    /// `(index, color)` and the send time in microseconds since the start.
    paint: Option<((u32, u8), u64)>,
}

impl PendingPaint {
    pub fn is_none(&self) -> bool {
        self.paint.is_none()
    }

    pub fn matches(&self, entry: (u32, u8)) -> bool {
        self.paint.is_some_and(|(paint, _)| paint == entry)
    }

    /// Stop waiting; returns how long the paint has been on its way.
    pub fn take(&mut self, now_us: u64) -> Duration {
        let sent_us = self.paint.take().map_or(now_us, |(_, sent_us)| sent_us);
        Duration::from_micros(now_us - sent_us)
    }

    /// Wait for this paint, unless one is already on its way. At high paint
    /// rates this samples latency instead of biasing it. Returns true if an
    /// older paint was given up on.
    pub fn track(&mut self, index: u32, color: u8, now_us: u64) -> bool {
        let timeout = PAINT_VISIBLE_TIMEOUT.as_micros() as u64;
        let expired = self.paint.is_some_and(|(_, sent)| now_us - sent > timeout);
        if self.paint.is_none() || expired {
            self.paint = Some(((index, color), now_us));
        }
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_paint_tracks_one_at_a_time() {
        let mut pending = PendingPaint::default();
        assert!(pending.is_none());
        assert!(!pending.track(0, 0, 100));
        assert!(!pending.track(7, 7, 200)); // ignored, one is on its way
        assert!(pending.matches((0, 0)) && !pending.matches((7, 7)));
        assert_eq!(pending.take(1_100), Duration::from_millis(1));
        assert!(pending.is_none());
    }

    #[test]
    fn pending_paint_gives_up_after_the_timeout() {
        let mut pending = PendingPaint::default();
        pending.track(1, 1, 0);
        assert!(!pending.track(2, 2, 9_000_000));
        assert!(pending.track(3, 3, 10_000_001));
        assert!(pending.matches((3, 3)));
    }
}
