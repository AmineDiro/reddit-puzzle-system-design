use crate::const_settings::TIMING_WHEEL_TICKS;
use crate::cooldown::CooldownArray;

pub struct TimingWheel {
    pub wheel: Box<[CooldownArray; TIMING_WHEEL_TICKS]>,
    pub current_tick: usize,
    /// Buckets in use: the cooldown duration in ticks.
    ticks: usize,
}

impl TimingWheel {
    pub fn new() -> Self {
        Self::with_ticks(TIMING_WHEEL_TICKS)
    }

    /// A wheel with a shorter cooldown, using only the first `ticks` buckets.
    pub fn with_ticks(ticks: usize) -> Self {
        assert!((1..=TIMING_WHEEL_TICKS).contains(&ticks));
        // Allocate directly on the heap via Vec to avoid a ~2.4 MB stack frame.
        // Box::new([CooldownArray::new(); TIMING_WHEEL_TICKS]) constructs the
        // full array on the stack before boxing it — fatal in debug builds.
        // SAFETY: Vec is built with exactly TIMING_WHEEL_TICKS elements, so the
        // raw pointer cast from *mut [T] to *mut [T; N] is valid.
        let wheel: Box<[CooldownArray; TIMING_WHEEL_TICKS]> = unsafe {
            let boxed_slice: Box<[CooldownArray]> = (0..TIMING_WHEEL_TICKS)
                .map(|_| CooldownArray::new())
                .collect::<Vec<_>>()
                .into_boxed_slice();
            Box::from_raw(Box::into_raw(boxed_slice) as *mut [CooldownArray; TIMING_WHEEL_TICKS])
        };
        Self {
            wheel,
            current_tick: 0,
            ticks,
        }
    }

    #[inline(always)]
    pub fn tick(&mut self, master: &mut CooldownArray) {
        self.current_tick = (self.current_tick + 1) % self.ticks;

        let expiring_users = &mut self.wheel[self.current_tick];

        // SIMD Vectorized mass eviction (AND NOT)
        for (master_chunk, expiring_chunk) in
            master.bits.iter_mut().zip(expiring_users.bits.iter_mut())
        {
            *master_chunk &= !*expiring_chunk;
            *expiring_chunk = 0; // Wipe bucket for future use in one pass
        }
    }

    /// Advance the wheel by `elapsed_ticks`, evicting everything that expired.
    ///
    /// Capped at one full revolution: that already visits every bucket, so all
    /// existing cooldowns are cleared however long the caller was asleep.
    #[inline]
    pub fn advance(&mut self, elapsed_ticks: u64, master: &mut CooldownArray) {
        for _ in 0..elapsed_ticks.min(self.ticks as u64) {
            self.tick(master);
        }
    }

    #[inline(always)]
    pub fn add_cooldown(&mut self, local_id: u32) {
        // Find bucket that is basically just before current tick
        // So they will expire TIMING_WHEEL_TICKS ticks from now.
        self.wheel[self.current_tick].set_cooldown(local_id);
    }
}

impl Default for TimingWheel {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timing_wheel() {
        let mut master = CooldownArray::new();
        let mut wheel = TimingWheel::new();

        master.set_cooldown(55);
        wheel.add_cooldown(55);

        // ticking TIMING_WHEEL_TICKS-1 times shouldn't clear it
        for _ in 0..TIMING_WHEEL_TICKS - 1 {
            wheel.tick(&mut master);
            assert!(master.is_on_cooldown(55));
        }

        // Next tick should clear it
        wheel.tick(&mut master);
        assert!(!master.is_on_cooldown(55));
    }

    #[test]
    fn test_shorter_cooldown() {
        let mut master = CooldownArray::new();
        let mut wheel = TimingWheel::with_ticks(3);
        for _ in 0..4 {
            master.set_cooldown(9);
            wheel.add_cooldown(9);
            wheel.advance(2, &mut master);
            assert!(master.is_on_cooldown(9));
            wheel.advance(1, &mut master);
            assert!(!master.is_on_cooldown(9));
        }
    }

    #[test]
    fn test_advance_catches_up_on_missed_ticks() {
        let mut master = CooldownArray::new();
        let mut wheel = TimingWheel::new();

        master.set_cooldown(55);
        wheel.add_cooldown(55);

        // One late wakeup must count for all the seconds slept through
        wheel.advance(TIMING_WHEEL_TICKS as u64 - 1, &mut master);
        assert!(master.is_on_cooldown(55));

        wheel.advance(1, &mut master);
        assert!(!master.is_on_cooldown(55));
    }

    #[test]
    fn test_advance_beyond_full_revolution_clears_everything() {
        let mut master = CooldownArray::new();
        let mut wheel = TimingWheel::new();

        master.set_cooldown(1);
        wheel.add_cooldown(1);
        wheel.advance(10, &mut master);
        master.set_cooldown(2);
        wheel.add_cooldown(2);

        // Must also return promptly for a huge gap
        wheel.advance(u64::MAX, &mut master);
        assert!(master.bits.iter().all(|&b| b == 0));
        assert!(wheel.wheel.iter().all(|w| w.bits.iter().all(|&b| b == 0)));
    }
}
