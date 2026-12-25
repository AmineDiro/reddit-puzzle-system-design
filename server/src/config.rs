//! Command-line options. Everything else is a constant in `const_settings`.

use crate::const_settings::TIMING_WHEEL_TICKS;
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: server [options]
  -w, --workers N          network worker threads (default: cores - 1)
      --stats-dir DIR      export counters as CSV into DIR
      --cooldown-secs N    paint cooldown, 1-300 (default: 300)";

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub workers: Option<usize>,
    pub stats_dir: Option<PathBuf>,
    pub cooldown_secs: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            workers: None,
            stats_dir: None,
            cooldown_secs: TIMING_WHEEL_TICKS,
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
        let config = parse("-w 5 --cooldown-secs 10 --stats-dir /tmp/x").unwrap();
        assert_eq!(config.workers, Some(5));
        assert_eq!(config.cooldown_secs, 10);
        assert_eq!(config.stats_dir, Some("/tmp/x".into()));
    }

    #[test]
    fn rejects_bad_options() {
        for args in ["--workers", "-w 0", "--cooldown-secs 301", "--nope"] {
            assert!(parse(args).is_err(), "{args}");
        }
    }
}
