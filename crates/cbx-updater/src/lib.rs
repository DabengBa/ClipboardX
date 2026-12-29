#![forbid(unsafe_code)]

//! Pure-safe offline-verified background self-updater for ClipboardX.
//!
//! Provides zero-telemetry GitHub Releases manifest polling, Ed25519 + streaming SHA-256 dual
//! verification, cross-platform installation strategy detection, unconditional macOS `.app`
//! bundle transaction coordination, and atomic executable / AppImage replacement with rollback.

mod fault_log;
#[cfg(feature = "network")]
pub mod github;
#[cfg(feature = "network")]
mod http;
pub mod installer;
mod lifecycle;
pub mod macos_bundle;
mod macos_stage;
pub mod macos_verify;
pub mod manifest;
mod tarball;
mod verifier;
pub mod windows_msi;

pub use cbx_domain::SelfUpdateStrategy;
#[cfg(feature = "network")]
pub use github::GitHubUpdateClient;
pub use installer::{
    MAX_EXTRACTED_BINARY_BYTES, MAX_UPDATE_ARCHIVE_BYTES, StagedUpdate,
    apply_atomic_binary_replacement, can_self_update_directory, cleanup_stale_backup,
    clear_staged_update_protection, mark_staged_update_protected, prune_stale_updates_dir,
    verify_staged_file,
};
#[cfg(feature = "network")]
pub use installer::{
    download_and_verify_release, download_and_verify_release_cancellable,
    download_and_verify_release_with_progress,
};
pub use verifier::ManifestVerifier;

/// Test-only re-export of the atomic copy helper so integration tests can exercise the
/// snapshot fallback without growing the high-cohesion `installer.rs` module past its line budget.
#[doc(hidden)]
pub fn copy_then_atomic_rename_for_test(
    source: &std::path::Path,
    target: &std::path::Path,
    original_mode: Option<u32>,
    remove_source: bool,
) -> std::io::Result<()> {
    installer::copy_then_atomic_rename(source, target, original_mode, remove_source)
}
pub use lifecycle::{
    STARTUP_HEALTH_TIMEOUT, UpdateApplyOutcome, UpdateRecoveryNotice, UpdateSessionLock,
    UpdateStartupGuard, allows_update_startup_handoff, apply_staged_update,
    begin_locked_startup_session, begin_startup_session, detect_self_update_strategy,
    detect_self_update_strategy_for, detect_self_update_strategy_for_os, handle_updater_cli_args,
    handle_updater_cli_args_with_lock, try_acquire_update_session_lock,
};
pub use manifest::{
    DEFAULT_RELEASE_PUBLIC_KEY_HEX, ManifestAsset, RELEASE_MANIFEST_ASSET_NAME,
    SignedUpdateManifest, canonical_asset_signing_bytes, canonical_manifest_signing_bytes,
    current_platform_key, is_newer_semver, platform_key_for_strategy, release_asset_platform_key,
    verify_ed25519_hex, version_matches_update_channel,
};
