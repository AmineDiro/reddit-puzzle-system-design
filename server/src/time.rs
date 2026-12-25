use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Instant;

/// Milliseconds since the first use of the clock. Monotonic: cooldowns and
/// broadcasts must not jump when the system time is adjusted.
pub struct AtomicTime {
    time_ms: AtomicU64,
}

// SAFETY: AtomicU64 is Send + Sync, so AtomicTime is too.
unsafe impl Sync for AtomicTime {}

pub static CLOCK: AtomicTime = AtomicTime {
    time_ms: AtomicU64::new(0),
};

impl AtomicTime {
    /// Call once at startup to set the initial time and spawn the background updater thread.
    pub fn init(&self) {
        self.time_ms.store(elapsed_ms(), Ordering::Relaxed);

        let updater = thread::Builder::new().name("clock".into());
        let spawned = updater.spawn(|| {
            loop {
                // 1ms sleep is perfectly fine to avoid VDSO hit on main worker loops
                thread::sleep(std::time::Duration::from_millis(1));
                CLOCK.time_ms.store(elapsed_ms(), Ordering::Relaxed);
            }
        });
        spawned.expect("Failed to spawn clock thread");
    }

    #[inline(always)]
    pub fn now_ms(&self) -> u64 {
        self.time_ms.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn now_sec(&self) -> u64 {
        self.now_ms() / 1000
    }
}

fn elapsed_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_starts_near_zero_and_only_moves_forward() {
        CLOCK.init();
        let first = CLOCK.now_ms();
        assert!(first < 60_000, "not a wall clock: {first}");
        thread::sleep(std::time::Duration::from_millis(50));
        assert!(CLOCK.now_ms() > first);
    }
}
