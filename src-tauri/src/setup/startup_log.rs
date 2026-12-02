//! Early file logging for release startup diagnostics.
//!
//! Release builds hide the console (`windows_subsystem`), so a panic or a
//! failed `setup` step leaves no visible trace. This module appends
//! timestamped lines to `<app_data>/logs/startup.log` (best effort, never
//! panics) so a fresh-PC silent exit still leaves evidence on disk.

use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

/// Resolve the log file path, creating nothing yet. Falls back to the OS
/// temp dir so logging still works when the app data dir itself cannot be
/// resolved (e.g. missing permissions on a fresh profile).
pub fn log_path(handle: &AppHandle) -> PathBuf {
    let base = handle
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("io.w4y.project-vault"));
    base.join("logs").join("startup.log")
}

/// Truncate/create the log with a boot header. Never panics; all IO errors
/// are swallowed (there is nowhere visible to report them in release).
pub fn init(handle: &AppHandle) -> PathBuf {
    let path = log_path(handle);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let header = format!(
        "--- boot v{} at {} ---\n",
        env!("CARGO_PKG_VERSION"),
        stamp()
    );
    let _ = std::fs::write(&path, header);
    path
}

/// Append one timestamped line. Best effort; never panics.
pub fn append(path: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "[{}] {line}", stamp());
    }
}

fn stamp() -> String {
    // No chrono/time dep: seconds since epoch is enough to order boots.
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .to_string()
}
