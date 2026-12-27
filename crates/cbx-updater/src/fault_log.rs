//! Best-effort failure logging helpers for non-fatal updater cleanup and lock-release steps.
//!
//! Each helper preserves the caller's control flow while making the failure observable via
//! `tracing::warn!`, replacing silent `let _ =` discards on updater staging/rollback paths.

use std::io::ErrorKind;
use std::path::Path;

/// Logs a failed best-effort file removal, ignoring an already-absent path.
pub(crate) fn remove_file(path: &Path, context: &str) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != ErrorKind::NotFound
    {
        tracing::warn!(error = %err, path = %path.display(), context, "best-effort file removal failed");
    }
}

/// Logs a failed best-effort directory removal, ignoring an already-absent path.
pub(crate) fn remove_dir_all(path: &Path, context: &str) {
    if let Err(err) = std::fs::remove_dir_all(path)
        && err.kind() != ErrorKind::NotFound
    {
        tracing::warn!(error = %err, path = %path.display(), context, "best-effort directory removal failed");
    }
}

/// Logs a failed best-effort file rename.
pub(crate) fn rename(from: &Path, to: &Path, context: &str) {
    if let Err(err) = std::fs::rename(from, to) {
        tracing::warn!(error = %err, from = %from.display(), to = %to.display(), context, "best-effort rename failed");
    }
}

/// Logs a failed best-effort directory creation.
pub(crate) fn create_dir_all(path: &Path, context: &str) {
    if let Err(err) = std::fs::create_dir_all(path) {
        tracing::warn!(error = %err, path = %path.display(), context, "best-effort directory creation failed");
    }
}

/// Logs a failed best-effort file lock release.
pub(crate) fn unlock(file: &std::fs::File, context: &str) {
    if let Err(err) = file.unlock() {
        tracing::warn!(error = %err, context, "best-effort file unlock failed");
    }
}

/// Terminates and reaps a subprocess owned by the updater.
pub(crate) fn terminate_child(child: &mut std::process::Child, context: &str) {
    if let Err(err) = child.kill()
        && err.kind() != ErrorKind::InvalidInput
    {
        tracing::warn!(error = %err, context, "updater child termination failed");
    }
    if let Err(err) = child.wait() {
        tracing::warn!(error = %err, context, "updater child reap failed");
    }
}

/// Clears the active staged-update protection marker under `updates_dir`, logging failures.
pub(crate) fn clear_staged_marker(updates_dir: &Path) {
    remove_file(
        &updates_dir.join(".active-staged-update.json"),
        "staged marker clear",
    );
}
