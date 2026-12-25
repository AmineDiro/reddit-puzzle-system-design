//! Command-line options. Everything else is a constant in `const_settings`.

use crate::const_settings::{BROADCAST_INTERVAL_MS, TIMING_WHEEL_TICKS};
use protocol::Encoding;
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: server [options]
  -w, --workers N          network worker threads (default: cores - 1)
      --stats-dir DIR      export counters as CSV into DIR
      --cooldown-secs N    paint cooldown, 1-300 (default: 300)
      --encoding NAME      wide (5 bytes per pixel), compact (4) or
                           palette16 (3, colors 0-15 only) (default: compact)
      --broadcast-interval-ms N
                           time between canvas updates, 10-1000 (default: 100)";

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub workers: Option<usize>,
    pub stats_dir: Option<PathBuf>,
    pub cooldown_secs: usize,
    pub encoding: Encoding,
    pub broadcast_interval_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            workers: None,
            stats_dir: None,
            cooldown_secs: TIMING_WHEEL_TICKS,
            encoding: Encoding::Compact,
            broadcast_interval_ms: BROADCAST_INTERVAL_MS,
        }
    }
}

impl Config {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut config = Self::default();
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or(format!("{flag} needs a value"));
            match flag.as_str() {
                "-w" | "--workers" => config.workers = Some(number(&flag, &value()?, 1, 1024)?),
                "--stats-dir" => config.stats_dir = Some(value()?.into()),
                "--cooldown-secs" => {
                    config.cooldown_secs = number(&flag, &value()?, 1, TIMING_WHEEL_TICKS)?
                }
                "--broadcast-interval-ms" => {
                    config.broadcast_interval_ms = number(&flag, &value()?, 10, 1000)? as u64
                }
                "--encoding" => {
                    config.encoding = match value()?.as_str() {
                        "wide" => Encoding::Wide,
                        "compact" => Encoding::Compact,
                        "palette16" => Encoding::Palette16,
                        other => return Err(format!("unknown encoding {other}")),
                    }
                }
                _ => return Err(format!("unknown option {flag}")),
            }
        }
        Ok(config)
    }
}

fn number(flag: &str, value: &str, min: usize, max: usize) -> Result<usize, String> {
    match value.parse() {
        Ok(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(format!("{flag} must be between {min} and {max}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> Result<Config, String> {
        Config::parse(args.split_whitespace().map(String::from))
    }

    #[test]
    fn parses_options() {
        assert_eq!(parse(""), Ok(Config::default()));
        let config = parse("-w 5 --cooldown-secs 10 --stats-dir /tmp/x --encoding palette16 --broadcast-interval-ms 250").unwrap();
        assert_eq!(config.workers, Some(5));
        assert_eq!(config.cooldown_secs, 10);
        assert_eq!(config.broadcast_interval_ms, 250);
        assert_eq!(config.encoding, Encoding::Palette16);
        assert_eq!(config.stats_dir, Some("/tmp/x".into()));
    }

    #[test]
    fn rejects_bad_options() {
        for args in [
            "--workers",
            "-w 0",
            "--cooldown-secs 301",
            "--encoding 5",
            "--broadcast-interval-ms 5",
            "--nope",
        ] {
            assert!(parse(args).is_err(), "{args}");
        }
    }
}
