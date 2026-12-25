//! Open-loop schedule: when paints are due, regardless of how we keep up.
//!
//! Deadlines are absolute. Each one is the previous *deadline* plus an
//! interval, never "now" plus an interval, so an overloaded generator falls
//! behind visibly instead of quietly lowering the offered load.
//!
//! Policy for overdue paints: a late paint is still sent, but only one. Every
//! further deadline that has already passed is counted as missed and skipped,
//! so a stall never turns into a catch-up burst.

use crate::workload::Workload;
use std::time::Duration;
use tokio::time::Instant;

/// What happened to the schedule when one due paint was taken.
#[derive(Debug, PartialEq)]
pub struct Due {
    /// How long after its deadline the paint is sent.
    pub lateness: Duration,
    /// Deadlines that passed entirely and are skipped.
    pub missed: u64,
}

pub struct Schedule {
    next: Option<Instant>,
}

impl Schedule {
    pub fn new(first: Option<Instant>) -> Self {
        Self { next: first }
    }

    pub fn next(&self) -> Option<Instant> {
        self.next
    }

    /// Drop every deadline up to `now` without painting or counting it.
    pub fn skip_until(&mut self, now: Instant, workload: &mut Workload) {
        while let Some(next) = self.next.filter(|&next| next <= now) {
            self.next = Some(next + workload.interval());
        }
    }

    /// Take the paint that is due at `now`, if any, and move past it.
    pub fn take_due(&mut self, now: Instant, workload: &mut Workload) -> Option<Due> {
        let deadline = self.next.filter(|&next| next <= now)?;
        let mut next = deadline + workload.interval();
        let mut missed = 0;
        while next <= now {
            missed += 1;
            next += workload.interval();
        }
        self.next = Some(next);
        Some(Due {
            lateness: now - deadline,
            missed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::{Pixels, Timing, WorkloadArgs};

    fn every_40ms() -> Workload {
        let args = WorkloadArgs {
            pixels: Pixels::Fixed,
            timing: Timing::Interval,
            min_pixel_wait: 40,
            max_pixel_wait: 40,
            cooldown_ms: 0,
            burst_period_ms: 0,
            hotspot_size: 1,
        };
        Workload::new(args, 1, "test", 0)
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn late_wakeups_do_not_shift_the_schedule() {
        let start = Instant::now();
        let mut workload = every_40ms();
        let mut schedule = Schedule::new(Some(start));
        // Always 3 ms late: the 100th paint is still due at 100 x 40 ms.
        for i in 0..100 {
            let due = schedule.take_due(start + MS * (40 * i + 3), &mut workload);
            assert_eq!(
                due,
                Some(Due {
                    lateness: MS * 3,
                    missed: 0
                })
            );
        }
        assert_eq!(schedule.next(), Some(start + MS * 4000));
    }

    #[test]
    fn a_stall_sends_one_paint_and_counts_the_rest() {
        let start = Instant::now();
        let mut workload = every_40ms();
        let mut schedule = Schedule::new(Some(start));
        let due = schedule.take_due(start + MS * 210, &mut workload).unwrap();
        assert_eq!((due.lateness, due.missed), (MS * 210, 5));
        // No burst: nothing more is due until the regular grid resumes.
        assert_eq!(schedule.take_due(start + MS * 211, &mut workload), None);
        assert_eq!(schedule.next(), Some(start + MS * 240));
    }

    #[test]
    fn offline_time_is_not_owed() {
        let start = Instant::now();
        let mut workload = every_40ms();
        let mut schedule = Schedule::new(Some(start));
        schedule.skip_until(start + MS * 90, &mut workload);
        assert_eq!(schedule.next(), Some(start + MS * 120));
    }

    #[test]
    fn nothing_due_early_or_when_idle() {
        let start = Instant::now();
        let mut workload = every_40ms();
        assert_eq!(
            Schedule::new(Some(start + MS)).take_due(start, &mut workload),
            None
        );
        assert_eq!(Schedule::new(None).take_due(start, &mut workload), None);
    }
}
