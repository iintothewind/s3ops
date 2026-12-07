//! Rolling file log (LOG-1): every Event log line is also written to
//! `<data_dir>/logs/s3ops.YYYY-MM-DD.log`, one file per day, the last 14 kept. Messages never
//! contain secrets (NFR-5): keys are only ever formatted through `redact`.

use std::path::Path;

use tracing::Level;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

use crate::transfer::LogLevel;

const KEEP_FILES: usize = 14;

/// Flushes buffered lines when dropped; keep it alive for the whole process.
pub struct LogGuard(#[allow(dead_code)] WorkerGuard);

/// Installs the global file logger. Fails when the directory is unusable or a logger is
/// already installed.
pub fn init(dir: &Path) -> Result<LogGuard, String> {
    // The appender prunes old files in `dir` before creating it.
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("s3ops")
        .filename_suffix("log")
        .max_log_files(KEEP_FILES)
        .build(dir)
        .map_err(|e| e.to_string())?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    // Only s3ops' own lines; libraries (eframe, wgpu, hyper) stay out of the file.
    let layer = fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .with_target(false)
        .with_filter(Targets::new().with_target(TARGET, Level::INFO));
    tracing_subscriber::registry()
        .with(layer)
        .try_init()
        .map_err(|e| e.to_string())?;
    Ok(LogGuard(guard))
}

const TARGET: &str = "s3ops";

/// Writes one Event log line to the file log.
pub fn write(level: LogLevel, message: &str) {
    match level {
        LogLevel::Info => tracing::info!(target: TARGET, "{message}"),
        LogLevel::Warn => tracing::warn!(target: TARGET, "{message}"),
        LogLevel::Error => tracing::error!(target: TARGET, "{message}"),
    }
}
