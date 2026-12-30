//! Command-line options. Everything else is a constant in `const_settings`.

use crate::const_settings::{
    BROADCAST_INTERVAL_MS, MAX_CONNECTIONS_PER_WORKER, TIMING_WHEEL_TICKS,
};
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: server [options]
  -i, --interface NAME     network card (default: eth0)
  -w, --workers N          network worker threads (default: cores - 1)
      --max-clients N      clients per worker; more are refused (default: 65536)
      --stats-dir DIR      export counters as CSV into DIR
      --cooldown-secs N    paint cooldown, 1-300 (default: 300)
      --broadcast-interval-ms N
                           time between canvas updates, 10-1000 (default: 100)
      --canvas-file PATH   keep the canvas in this file (default: only in memory)";

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub interface: String,
    pub workers: Option<usize>,
    /// Per worker.
    pub max_clients: usize,
    pub stats_dir: Option<PathBuf>,
    pub cooldown_secs: usize,
    pub broadcast_interval_ms: u64,
    pub canvas_file: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interface: "eth0".into(),
            workers: None,
            max_clients: MAX_CONNECTIONS_PER_WORKER,
            stats_dir: None,
            cooldown_secs: TIMING_WHEEL_TICKS,
            broadcast_interval_ms: BROADCAST_INTERVAL_MS,
            canvas_file: None,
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
                "-i" | "--interface" => config.interface = value()?,
                "-w" | "--workers" => config.workers = Some(number(&flag, &value()?, 1, 64)?),
                "--max-clients" => {
                    config.max_clients = number(&flag, &value()?, 1, MAX_CONNECTIONS_PER_WORKER)?
                }
                "--stats-dir" => config.stats_dir = Some(value()?.into()),
                "--cooldown-secs" => {
                    config.cooldown_secs = number(&flag, &value()?, 1, TIMING_WHEEL_TICKS)?
                }
                "--broadcast-interval-ms" => {
                    config.broadcast_interval_ms = number(&flag, &value()?, 10, 1000)? as u64
                }
                "--canvas-file" => config.canvas_file = Some(value()?.into()),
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
        let config =
            parse("-i eno1 -w 5 --max-clients 9000 --cooldown-secs 10 --stats-dir /tmp/x --broadcast-interval-ms 250 --canvas-file /data/x")
                .unwrap();
        assert_eq!(config.interface, "eno1");
        assert_eq!(config.workers, Some(5));
        assert_eq!(config.max_clients, 9000);
        assert_eq!(config.cooldown_secs, 10);
        assert_eq!(config.broadcast_interval_ms, 250);
        assert_eq!(config.stats_dir, Some("/tmp/x".into()));
        assert_eq!(config.canvas_file, Some("/data/x".into()));
    }

    #[test]
    fn rejects_bad_options() {
        for args in [
            "--workers",
            "-w 0",
            "--max-clients 65537",
            "--cooldown-secs 301",
            "--broadcast-interval-ms 5",
            "--nope",
        ] {
            assert!(parse(args).is_err(), "{args}");
        }
    }
}
