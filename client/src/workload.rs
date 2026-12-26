//! What each simulated user paints, and when.
//!
//! Both depend only on the options, the seed and the client index, so a run can
//! be repeated exactly.

use clap::{Args, ValueEnum};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use std::time::Duration;

pub const CANVAS_WIDTH: u16 = 1000;
const CANVAS_HEIGHT: u16 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Pixels {
    /// Always (100, 200) in color 255: the original load generator.
    Fixed,
    /// A fresh random coordinate and color for every action.
    Uniform,
    /// The same, but everybody paints in one area of 100 x 100 pixels.
    Crowded,
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Timing {
    /// Stay connected and never paint.
    Idle,
    /// Wait a random time between --min-pixel-wait and --max-pixel-wait.
    Interval,
}

#[derive(Args, Clone, Copy, Debug)]
pub struct WorkloadArgs {
    #[arg(long, value_enum, default_value = "fixed")]
    pub pixels: Pixels,
    #[arg(long, value_enum, default_value = "interval")]
    pub timing: Timing,
    #[arg(long, default_value_t = 1000)]
    pub min_pixel_wait: u64,
    #[arg(long, default_value_t = 10000)]
    pub max_pixel_wait: u64,
}

pub struct Workload {
    args: WorkloadArgs,
    rng: SmallRng,
}

impl Workload {
    pub fn new(args: WorkloadArgs, seed: u64, process: &str, client: usize) -> Self {
        Self {
            args,
            rng: SmallRng::seed_from_u64(client_seed(seed, process, client)),
        }
    }

    /// Uniform random duration in `[min, max)`, or `min` for an empty range.
    pub fn random_ms(&mut self, min: u64, max: u64) -> Duration {
        Duration::from_millis(if min >= max {
            min
        } else {
            self.rng.gen_range(min..max)
        })
    }

    /// Delay until the first paint, or `None` to never paint.
    pub fn first_wait(&mut self) -> Option<Duration> {
        match self.args.timing {
            Timing::Idle => None,
            // Spread the first paints over a full cycle: starting right after
            // the handshake would copy the ramp-up shape into every cycle.
            Timing::Interval => Some(self.random_ms(0, self.args.max_pixel_wait)),
        }
    }

    /// Time from one scheduled paint to the next.
    pub fn interval(&mut self) -> Duration {
        self.random_ms(self.args.min_pixel_wait, self.args.max_pixel_wait)
            .max(Duration::from_millis(1))
    }

    pub fn pixel(&mut self) -> (u16, u16, u8) {
        match self.args.pixels {
            Pixels::Fixed => (100, 200, 255),
            Pixels::Uniform => (
                self.rng.gen_range(0..CANVAS_WIDTH),
                self.rng.gen_range(0..CANVAS_HEIGHT),
                self.rng.r#gen(),
            ),
            Pixels::Crowded => (
                self.rng.gen_range(400..500),
                self.rng.gen_range(400..500),
                self.rng.r#gen(),
            ),
        }
    }
}

/// FNV-1a over the seed, process name and client index: distinct streams for
/// every client of every process, stable across platforms.
fn client_seed(seed: u64, process: &str, client: usize) -> u64 {
    let bytes = seed
        .to_le_bytes()
        .into_iter()
        .chain(process.bytes())
        .chain((client as u64).to_le_bytes());
    bytes.fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pixels: Pixels, timing: Timing) -> WorkloadArgs {
        WorkloadArgs {
            pixels,
            timing,
            min_pixel_wait: 300_000,
            max_pixel_wait: 301_000,
        }
    }

    #[test]
    fn same_seed_same_stream() {
        let stream = |seed, process, client| {
            let mut w = Workload::new(
                args(Pixels::Uniform, Timing::Interval),
                seed,
                process,
                client,
            );
            (0..20).map(|_| w.pixel()).collect::<Vec<_>>()
        };
        assert_eq!(stream(1, "a", 0), stream(1, "a", 0));
        assert_ne!(stream(1, "a", 0), stream(1, "a", 1));
        assert_ne!(stream(1, "a", 0), stream(1, "b", 0));
        assert_ne!(stream(1, "a", 0), stream(2, "a", 0));
    }

    #[test]
    fn uniform_pixels_are_fresh_and_in_bounds() {
        let mut w = Workload::new(args(Pixels::Uniform, Timing::Interval), 1, "a", 0);
        let pixels: Vec<_> = (0..1000).map(|_| w.pixel()).collect();
        assert!(pixels.iter().all(|&(x, y, _)| x < 1000 && y < 1000));
        assert!(pixels.windows(2).all(|p| p[0] != p[1]));
    }

    #[test]
    fn first_paints_are_spread_over_the_whole_cycle() {
        let quarters = (0..4000).fold([0; 4], |mut counts, client| {
            let mut w = Workload::new(args(Pixels::Uniform, Timing::Interval), 1, "a", client);
            let wait = w.first_wait().unwrap().as_millis() as usize;
            counts[wait / 75_250] += 1;
            assert!(w.interval() >= Duration::from_secs(300));
            counts
        });
        assert!(
            quarters.iter().all(|n| (850..1150).contains(n)),
            "{quarters:?}"
        );
    }

    #[test]
    fn idle_never_paints() {
        let mut w = Workload::new(args(Pixels::Uniform, Timing::Idle), 1, "a", 0);
        assert_eq!(w.first_wait(), None);
    }
}
