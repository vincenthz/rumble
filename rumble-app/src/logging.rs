//! Structured logging initialization via [`tracing`].
//!
//! * CLI (`init_cli`): logs to stderr, defaulting to `warn` (override with
//!   `RUST_LOG=info` or `RUST_LOG=debug`) so normal CLI output stays clean.
//! * GUIs (`init_gui`): logs to `<config_dir>/rumble.log` (truncating if the
//!   existing log exceeds 1 MiB) so Windows (`windows_subsystem = "windows"`)
//!   and macOS `.app` bundles always have diagnosable logs.

use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;

use crate::config;

const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Path to the GUI log file, if a platform config directory is available.
pub fn log_path() -> Option<PathBuf> {
    Some(config::config_dir()?.join("rumble.log"))
}

/// Initialize structured logging for `rumble` CLI (stderr, default `warn`).
pub fn init_cli() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Initialize structured logging for GUIs (persisted `rumble.log`, default `info`).
pub fn init_gui() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if let Some(path) = log_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let truncate = fs::metadata(&path)
            .map(|m| m.len() > MAX_LOG_BYTES)
            .unwrap_or(false);
        if let Ok(file) = OpenOptions::new()
            .create(true)
            .write(true)
            .append(!truncate)
            .truncate(truncate)
            .open(&path)
        {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .try_init();
            return;
        }
    }
    // Fallback to stderr if the log file cannot be opened.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
