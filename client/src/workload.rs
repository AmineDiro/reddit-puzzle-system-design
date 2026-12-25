//! What each simulated user paints, and when.
//!
//! Everything here is a pure function of the options, the seed and the client
//! index, so a run can be repeated exactly.

use clap::{Args, ValueEnum};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const CANVAS_WIDTH: u16 = 1000;
const CANVAS_HEIGHT: u16 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Pixels {
    /// Always (100, 200) in color 255: the original load generator.
    Fixed,
    /// A fresh random coordinate and color for every action.
    Uniform,
    /// Like uniform, inside a small square at the center of the canvas.
    Hotspot,
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Timing {
    /// Stay connected and never paint.
    Idle,
    /// Wait a random time between --min-pixel-wait and --max-pixel-wait.
    Interval,
    /// Paint once per --cooldown-ms, with a random initial phase per client.
    Cooldown,
    /// All clients paint together every --burst-period-ms of wall-clock time.
    Burst,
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
    /// Server cooldown the clients respect with `--timing cooldown`.
    #[arg(long, default_value_t = 300_000)]
    pub cooldown_ms: u64,
    #[arg(long, default_value_t = 10_000)]
    pub burst_period_ms: u64,
    /// Side of the hotspot square, in pixels.
    #[arg(long, default_value_t = 16)]
    pub hotspot_size: u16,
}

/// Upper bound of the pause added after each cooldown, so that a client does
/// not race the server's one-second cooldown resolution.
const COOLDOWN_SLACK_MS: u64 = 1000;

pub struct Workload {
    args: WorkloadArgs,
    rng: SmallRng,
    connection_seed: u64,
}

impl Workload {
    pub fn new(args: WorkloadArgs, seed: u64, process: &str, client: usize) -> Self {
        Self {
            args,
            rng: SmallRng::seed_from_u64(client_seed(seed, process, client)),
            connection_seed: client_seed(!seed, process, client),
        }
    }

    /// A second random stream for connection events, so that churn does not
    /// change what the user paints.
    pub fn connection_stream(&mut self) -> Self {
        Self {
            args: self.args,
            rng: SmallRng::seed_from_u64(self.connection_seed),
            connection_seed: self.connection_seed,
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

    /// Delay from `unix_ms` to the first paint, or `None` to never paint.
    pub fn first_wait(&mut self, unix_ms: u64) -> Option<Duration> {
        match self.args.timing {
            Timing::Idle => None,
            // Spread the first paints over a full cycle: starting right after
            // the handshake would copy the ramp-up shape into every cycle.
            Timing::Interval => Some(self.random_ms(0, self.args.max_pixel_wait)),
            Timing::Cooldown => Some(self.random_ms(0, self.args.cooldown_ms)),
            Timing::Burst => {
                let period = self.args.burst_period_ms.max(1);
                Some(Duration::from_millis(period - unix_ms % period))
            }
        }
    }

    /// Time from one scheduled paint to the next.
    pub fn interval(&mut self) -> Duration {
        let args = &self.args;
        let interval = match args.timing {
            Timing::Idle => Duration::MAX,
            Timing::Interval => self.random_ms(args.min_pixel_wait, args.max_pixel_wait),
            Timing::Cooldown => {
                self.random_ms(args.cooldown_ms, args.cooldown_ms + COOLDOWN_SLACK_MS)
            }
            Timing::Burst => Duration::from_millis(args.burst_period_ms),
        };
        interval.max(Duration::from_millis(1))
    }

    pub fn pixel(&mut self) -> (u16, u16, u8) {
        match self.args.pixels {
            Pixels::Fixed => (100, 200, 255),
            Pixels::Uniform => (
                self.rng.gen_range(0..CANVAS_WIDTH),
                self.rng.gen_range(0..CANVAS_HEIGHT),
                self.rng.r#gen(),
            ),
            Pixels::Hotspot => {
                let size = self.args.hotspot_size.clamp(1, CANVAS_WIDTH);
                (
                    (CANVAS_WIDTH - size) / 2 + self.rng.gen_range(0..size),
                    (CANVAS_HEIGHT - size) / 2 + self.rng.gen_range(0..size),
                    self.rng.r#gen(),
                )
            }
        }
    }
}

/// Wall-clock time, shared by all machines that take part in a burst.
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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
            min_pixel_wait: 20,
            max_pixel_wait: 50,
            cooldown_ms: 300_000,
            burst_period_ms: 10_000,
            hotspot_size: 16,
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
    fn hotspot_stays_in_its_square() {
        let mut w = Workload::new(args(Pixels::Hotspot, Timing::Interval), 1, "a", 0);
        for _ in 0..1000 {
            let (x, y, _) = w.pixel();
            assert!((492..508).contains(&x) && (492..508).contains(&y));
        }
    }

    #[test]
    fn cooldown_phases_are_spread_over_the_whole_cycle() {
        let quarters = (0..4000).fold([0; 4], |mut counts, client| {
            let mut w = Workload::new(args(Pixels::Uniform, Timing::Cooldown), 1, "a", client);
            let wait = w.first_wait(0).unwrap().as_millis() as usize;
            counts[wait / 75_000] += 1;
            assert!(w.interval() >= Duration::from_secs(300));
            counts
        });
        assert!(
            quarters.iter().all(|n| (850..1150).contains(n)),
            "{quarters:?}"
        );
    }

    #[test]
    fn bursts_align_to_the_wall_clock() {
        let mut w = Workload::new(args(Pixels::Uniform, Timing::Burst), 1, "a", 0);
        assert_eq!(w.first_wait(12_345), Some(Duration::from_millis(7_655)));
        assert_eq!(w.interval(), Duration::from_millis(10_000));
    }

    #[test]
    fn idle_never_paints() {
        let mut w = Workload::new(args(Pixels::Uniform, Timing::Idle), 1, "a", 0);
        assert_eq!(w.first_wait(0), None);
    }
}
