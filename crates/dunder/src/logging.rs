use std::io::{self, Write};

use log::{LevelFilter, Log, Metadata, Record};

use crate::time;

static LOGGER: StderrLogger = StderrLogger;

struct StderrLogger;

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let (secs, millis) = time::unix_now_secs_and_millis();
        let ts = time::format_rfc3339_utc(secs, millis);
        let mut stderr = io::stderr().lock();
        let _ = writeln!(
            stderr,
            "{ts} {:<5} {} {}",
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {
        let _ = io::stderr().flush();
    }
}

/// Initializes the global stderr logger.
///
/// The `DUNDER_LOG` environment variable (and then `RUST_LOG`) overrides `default_level`
/// when set to a valid log level name (`off`, `error`, `warn`, `info`, `debug`, `trace`).
/// Safe to call multiple times (for example across tests in the same process).
pub fn init(default_level: LevelFilter) {
    let level = env_level("DUNDER_LOG")
        .or_else(|| env_level("RUST_LOG"))
        .unwrap_or(default_level);
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(level);
}

pub fn parse_level(raw: &str) -> Option<LevelFilter> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" | "warning" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

fn env_level(var: &str) -> Option<LevelFilter> {
    let value = std::env::var(var).ok()?;
    parse_level(&value)
}
