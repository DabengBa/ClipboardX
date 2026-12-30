//! Self-write loop suppression and runtime privacy/pause capture gating.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cbx_domain::AppConfig;

use super::privacy_markers::{
    is_linux_confidential_target_name, is_macos_confidential_pasteboard_type,
    is_private_browser_window_title, is_windows_presence_confidential_format,
};

const MAX_TRACKED_SEQUENCES: usize = 32;
const MAX_TRACKED_FINGERPRINTS: usize = 32;
const MAX_SEQUENCE_SPAN: u64 = 16;
const DEFAULT_RESUME_SEQUENCE_SUPPRESS_TTL: Duration = Duration::from_secs(5);

/// Prevents self-capture infinite loops when ClipboardX writes a history item
/// or autofill credential back to the OS clipboard.
///
/// Uses a dual-layer defense:
/// 1. OS clipboard sequence channel (`GetClipboardSequenceNumber` / `NSPasteboard.changeCount`).
/// 2. Content fingerprint fallback on platforms without sequence counters (Linux).
#[derive(Debug, Clone, Default)]
pub struct SelfWriteSuppressor {
    inner: Arc<Mutex<SuppressorState>>,
}

#[derive(Debug, Default)]
struct SuppressorState {
    writing_in_progress: usize,
    sequences: Vec<(u64, Instant)>,
    hashes: Vec<SuppressedEntry>,
    wildcard_until: Option<Instant>,
}

#[derive(Debug, Clone)]
struct SuppressedEntry {
    hash: String,
    expires_at: Instant,
}

/// RAII guard marking an active self-write critical section so racing OS clipboard-change
/// notifications that arrive before `post_seq` is recorded are never misclassified.
pub struct SelfWriteInProgressGuard {
    inner: Arc<Mutex<SuppressorState>>,
}

impl Drop for SelfWriteInProgressGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.writing_in_progress = guard.writing_in_progress.saturating_sub(1);
        }
    }
}

impl SelfWriteSuppressor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the beginning of an OS clipboard write critical section until the returned guard drops.
    pub fn begin_write(&self) -> SelfWriteInProgressGuard {
        if let Ok(mut guard) = self.inner.lock() {
            guard.writing_in_progress = guard.writing_in_progress.saturating_add(1);
        }
        SelfWriteInProgressGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Registers an exact OS clipboard sequence number as self-written for `ttl`.
    pub fn suppress_sequence(&self, seq: u64, ttl: Duration) {
        let now = Instant::now();
        let expires_at = now + ttl;
        if let Ok(mut guard) = self.inner.lock() {
            guard.sequences.retain(|(_, exp)| *exp > now);
            if let Some((_, existing_exp)) = guard.sequences.iter_mut().find(|(s, _)| *s == seq) {
                *existing_exp = (*existing_exp).max(expires_at);
            } else {
                if guard.sequences.len() >= MAX_TRACKED_SEQUENCES {
                    guard.sequences.remove(0);
                }
                guard.sequences.push((seq, expires_at));
            }
        }
    }

    /// Registers an optional current live OS clipboard sequence number as suppressed so content
    /// copied while capture was paused is not retroactively ingested upon resuming.
    pub fn suppress_observed_sequence(&self, current_seq: Option<u64>) {
        self.suppress_observed_sequence_for(current_seq, DEFAULT_RESUME_SEQUENCE_SUPPRESS_TTL);
    }

    /// Registers an optional current live OS clipboard sequence number as suppressed for `ttl`.
    pub fn suppress_observed_sequence_for(&self, current_seq: Option<u64>, ttl: Duration) {
        if let Some(seq) = current_seq {
            self.suppress_sequence(seq, ttl);
        }
    }

    /// Registers every OS clipboard sequence number transitioned during a single atomic self-write.
    pub fn suppress_sequence_range(
        &self,
        pre_seq: Option<u64>,
        post_seq: Option<u64>,
        ttl: Duration,
    ) {
        let Some(end) = post_seq else {
            return;
        };
        if let Some(start) = pre_seq
            && end > start
            && end - start <= MAX_SEQUENCE_SPAN
        {
            for seq in (start + 1)..=end {
                self.suppress_sequence(seq, ttl);
            }
        } else {
            self.suppress_sequence(end, ttl);
        }
    }

    /// Returns `true` if a clipboard change event observed at `current_seq` belongs to an in-flight
    /// or recently registered ClipboardX self-write.
    pub fn should_ignore_sequence(&self, current_seq: Option<u64>) -> bool {
        let now = Instant::now();
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        guard.sequences.retain(|(_, exp)| *exp > now);
        if guard.writing_in_progress > 0 {
            return true;
        }
        let Some(seq) = current_seq else {
            return false;
        };
        guard.sequences.iter().any(|(s, _)| *s == seq)
    }

    /// Marks `hash` (or a content fingerprint) as originating from ClipboardX for the next `ttl`.
    pub fn suppress_for(&self, hash: String, ttl: Duration) {
        if hash == "*" {
            self.suppress_all_for(ttl);
            return;
        }
        let now = Instant::now();
        let expires_at = now + ttl;
        if let Ok(mut guard) = self.inner.lock() {
            guard.hashes.retain(|entry| entry.expires_at > now);
            if let Some(existing) = guard.hashes.iter_mut().find(|entry| entry.hash == hash) {
                existing.expires_at = existing.expires_at.max(expires_at);
            } else {
                if guard.hashes.len() >= MAX_TRACKED_FINGERPRINTS {
                    guard.hashes.remove(0);
                }
                guard.hashes.push(SuppressedEntry { hash, expires_at });
            }
        }
    }

    /// Suppresses all incoming clipboard events unconditionally for `ttl` (used during autofill).
    pub fn suppress_all_for(&self, ttl: Duration) {
        let expires_at = Instant::now() + ttl;
        if let Ok(mut guard) = self.inner.lock() {
            guard.wildcard_until = Some(match guard.wildcard_until {
                Some(existing) => existing.max(expires_at),
                None => expires_at,
            });
        }
    }

    /// Clears any active blanket wildcard window while preserving exact sequence/hash entries.
    pub fn clear_wildcard(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.wildcard_until = None;
        }
    }

    /// Returns `true` if an incoming clipboard event with `hash` should be ignored.
    pub fn should_ignore(&self, hash: &str) -> bool {
        self.should_ignore_any(&[hash])
    }

    /// Returns `true` if an incoming clipboard event matching any candidate fingerprint should be ignored.
    pub fn should_ignore_any(&self, fingerprints: &[&str]) -> bool {
        let now = Instant::now();
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        if let Some(until) = guard.wildcard_until {
            if now <= until {
                return true;
            }
            guard.wildcard_until = None;
        }
        guard.hashes.retain(|entry| entry.expires_at > now);
        fingerprints
            .iter()
            .any(|fp| guard.hashes.iter().any(|entry| entry.hash == *fp))
    }
}

pub type ReadBackoffResolver = Arc<dyn Fn(Option<&str>, Option<&str>) -> u64 + Send + Sync>;

#[derive(Clone, Default)]
struct ReadBackoffHook(Option<ReadBackoffResolver>);

impl std::fmt::Debug for ReadBackoffHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ReadBackoffHook")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Runtime privacy and pause gate consulted before persisting any clipboard capture.
#[derive(Debug, Clone)]
pub struct CaptureGate {
    paused_until: Arc<Mutex<Option<PausedState>>>,
    policy: Arc<Mutex<Arc<CapturePolicy>>>,
    ignore_next_once: Arc<AtomicBool>,
    resume_baseline_epoch: Arc<AtomicU64>,
    read_backoff_hook: Arc<Mutex<ReadBackoffHook>>,
}

#[derive(Debug, Clone, Copy)]
enum PausedState {
    Indefinite,
    Until(Instant),
}

impl CaptureGate {
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            paused_until: Arc::new(Mutex::new(None)),
            policy: Arc::new(Mutex::new(Arc::new(CapturePolicy::new(config)))),
            ignore_next_once: Arc::new(AtomicBool::new(false)),
            resume_baseline_epoch: Arc::new(AtomicU64::new(0)),
            read_backoff_hook: Arc::new(Mutex::new(ReadBackoffHook::default())),
        }
    }

    /// Attaches a dynamic foreground read-backoff resolver backed by [`crate::QuirkEngine`].
    pub fn set_read_backoff_resolver(&self, resolver: ReadBackoffResolver) {
        if let Ok(mut guard) = self.read_backoff_hook.lock() {
            guard.0 = Some(resolver);
        }
    }

    /// Evaluates the dynamically configured read-backoff duration in milliseconds for `(app_name, app_id)`.
    pub fn resolve_read_backoff_ms(&self, app_name: Option<&str>, app_id: Option<&str>) -> u64 {
        let hook = self
            .read_backoff_hook
            .lock()
            .ok()
            .and_then(|guard| guard.0.clone());
        hook.map_or(0, |f| f(app_name, app_id))
    }

    pub fn update_from_config(&self, config: &AppConfig) {
        if let Ok(mut current) = self.policy.lock()
            && !current.matches(config)
        {
            *current = Arc::new(CapturePolicy::new(config));
        }
    }

    pub(super) fn begin_capture(&self) -> Option<CapturePermit> {
        if self.is_paused() {
            return None;
        }
        Some(CapturePermit {
            baseline: self.resume_baseline_epoch(),
            policy: Arc::clone(&*self.policy.lock().ok()?),
        })
    }

    pub(super) fn accepts(&self, permit: &CapturePermit) -> bool {
        !self.is_paused()
            && self.resume_baseline_epoch() == permit.baseline
            && self
                .policy
                .lock()
                .is_ok_and(|current| Arc::ptr_eq(&current, &permit.policy))
    }

    /// Arms a one-shot bypass that skips the next external clipboard change and automatically
    /// resumes normal capture thereafter.
    pub fn ignore_next_once(&self) {
        self.ignore_next_once.store(true, Ordering::Release);
    }

    /// Returns `true` when the one-shot ignore flag is currently armed without consuming it.
    pub fn is_ignore_next_once_armed(&self) -> bool {
        self.ignore_next_once.load(Ordering::Acquire)
    }

    /// Atomically consumes and returns the one-shot ignore flag.
    pub fn take_ignore_next_once(&self) -> bool {
        self.ignore_next_once.swap(false, Ordering::AcqRel)
    }

    /// Monotonic baseline epoch incremented whenever capture resumes from a paused state so
    /// polling watchers silently refresh their fingerprint baseline without emitting.
    pub fn resume_baseline_epoch(&self) -> u64 {
        self.resume_baseline_epoch.load(Ordering::Acquire)
    }

    /// Synchronizes the post-pause baseline by suppressing `current_seq` and advancing the
    /// polling baseline epoch so anything copied while paused is ignored.
    pub fn sync_resume_baseline(&self, suppressor: &SelfWriteSuppressor, current_seq: Option<u64>) {
        suppressor.suppress_observed_sequence(current_seq);
        self.resume_baseline_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub fn pause_indefinitely(&self) {
        if let Ok(mut guard) = self.paused_until.lock() {
            *guard = Some(PausedState::Indefinite);
        }
    }

    pub fn pause_for(&self, duration: Duration) {
        if let Ok(mut guard) = self.paused_until.lock() {
            *guard = Some(PausedState::Until(Instant::now() + duration));
        }
    }

    pub fn resume(&self) {
        if let Ok(mut guard) = self.paused_until.lock() {
            *guard = None;
        }
        self.resume_baseline_epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Resumes clipboard capture and immediately synchronizes `current_seq` and the Wayland
    /// polling baseline so items copied during the pause are never captured.
    pub fn resume_and_sync(&self, suppressor: &SelfWriteSuppressor, current_seq: Option<u64>) {
        self.sync_resume_baseline(suppressor, current_seq);
        if let Ok(mut guard) = self.paused_until.lock() {
            *guard = None;
        }
    }

    pub fn is_paused(&self) -> bool {
        let Ok(mut guard) = self.paused_until.lock() else {
            return true;
        };
        match *guard {
            None => false,
            Some(PausedState::Indefinite) => true,
            Some(PausedState::Until(until)) => {
                if Instant::now() >= until {
                    *guard = None;
                    self.resume_baseline_epoch.fetch_add(1, Ordering::AcqRel);
                    false
                } else {
                    true
                }
            }
        }
    }

    /// Returns `true` when OS confidential clipboard markers should be honored before capture.
    ///
    /// When users explicitly turn this off (for example to capture launcher utilities that attach
    /// `ExcludeClipboardContentFromMonitorProcessing`), OS marker probing can be short-circuited
    /// while `app_blacklist` password-manager protection remains active.
    pub fn ignores_confidential(&self) -> bool {
        self.policy
            .lock()
            .map(|policy| policy.ignore_confidential)
            .unwrap_or(true)
    }

    /// Evaluates whether capture should be skipped due to pause, OS confidentiality,
    /// private/incognito browser windows, ignored window titles, or application blacklist rules.
    pub fn should_skip_capture_with_os_marker(
        &self,
        source_app_name: Option<&str>,
        source_app_id: Option<&str>,
        window_title: Option<&str>,
        formats: &[String],
        os_confidential: bool,
    ) -> bool {
        self.begin_capture().is_none_or(|permit| {
            permit.policy.skips(
                source_app_name,
                source_app_id,
                window_title,
                formats,
                os_confidential,
            )
        })
    }
}

/// A policy replacement invalidates in-flight reads even when the old settings return.
pub(super) struct CapturePermit {
    baseline: u64,
    pub(super) policy: Arc<CapturePolicy>,
}

#[derive(Debug)]
pub(super) struct CapturePolicy {
    blacklist: Vec<String>,
    pub(super) ignore_confidential: bool,
    ignore_private_browsing: bool,
    pub(super) capture_file_manager_files: bool,
    ignored_window_titles: Vec<String>,
}

impl CapturePolicy {
    fn new(config: &AppConfig) -> Self {
        let cfg = &config.portable;
        Self {
            blacklist: cfg.app_blacklist.clone(),
            ignore_confidential: cfg.ignore_confidential_clipboard,
            ignore_private_browsing: cfg.ignore_private_browsing,
            capture_file_manager_files: cfg.capture_file_manager_files,
            ignored_window_titles: cfg.ignored_window_titles.clone(),
        }
    }

    fn matches(&self, config: &AppConfig) -> bool {
        let cfg = &config.portable;
        self.ignore_confidential == cfg.ignore_confidential_clipboard
            && self.ignore_private_browsing == cfg.ignore_private_browsing
            && self.capture_file_manager_files == cfg.capture_file_manager_files
            && self.blacklist == cfg.app_blacklist
            && self.ignored_window_titles == cfg.ignored_window_titles
    }

    pub(super) fn skips_marker(&self, formats: &[String], os_confidential: bool) -> bool {
        if self.ignore_confidential {
            if os_confidential {
                return true;
            }
            for fmt in formats {
                if is_macos_confidential_pasteboard_type(fmt)
                    || is_linux_confidential_target_name(fmt)
                    || is_windows_presence_confidential_format(fmt)
                {
                    return true;
                }
                let low = fmt.to_ascii_lowercase();
                if low.contains("concealedtype")
                    || low.contains("transienttype")
                    || low.contains("autogeneratedtype")
                    || low.contains("modifiedtype")
                    || low.contains("onepassword")
                    || low.contains("keeweb")
                    || low.contains("copyq-secret")
                    || low.contains("copyq-hidden")
                    || low.contains("gnome-password")
                    || low.contains("passwordmanagerhint")
                    || low.contains("excludeclipboardcontent")
                {
                    return true;
                }
            }
        }

        false
    }

    pub(super) fn skips(
        &self,
        source_app_name: Option<&str>,
        source_app_id: Option<&str>,
        window_title: Option<&str>,
        formats: &[String],
        os_confidential: bool,
    ) -> bool {
        if self.skips_marker(formats, os_confidential) {
            return true;
        }

        if self.ignore_private_browsing
            && let Some(title) = window_title
        {
            let matched_private = match (source_app_name, source_app_id) {
                (Some(name), Some(id)) => {
                    is_private_browser_window_title(name, Some(title))
                        || is_private_browser_window_title(id, Some(title))
                }
                (Some(name), None) => is_private_browser_window_title(name, Some(title)),
                (None, Some(id)) => is_private_browser_window_title(id, Some(title)),
                (None, None) => is_private_browser_window_title("", Some(title)),
            };
            if matched_private {
                return true;
            }
        }

        if let Some(title) = window_title
            && !self.ignored_window_titles.is_empty()
        {
            let title_lower = title.to_lowercase();
            for pattern in &self.ignored_window_titles {
                let p_low = pattern.trim().to_lowercase();
                if !p_low.is_empty() && title_lower.contains(&p_low) {
                    return true;
                }
            }
        }

        for blocked in &self.blacklist {
            let b_low = blocked.trim().to_ascii_lowercase();
            if b_low.is_empty() {
                continue;
            }
            if let Some(name) = source_app_name
                && name.to_ascii_lowercase().contains(&b_low)
            {
                return true;
            }
            if let Some(id) = source_app_id
                && id.to_ascii_lowercase().contains(&b_low)
            {
                return true;
            }
        }

        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppressor_tracks_exact_sequences_without_swallowing_next_user_copy() {
        let sup = SelfWriteSuppressor::new();
        {
            let _guard = sup.begin_write();
            assert!(sup.should_ignore_sequence(Some(101)));
            assert!(sup.should_ignore_sequence(None));
        }

        sup.suppress_sequence_range(Some(100), Some(102), Duration::from_secs(2));
        assert!(!sup.should_ignore_sequence(Some(100)));
        assert!(sup.should_ignore_sequence(Some(101)));
        assert!(sup.should_ignore_sequence(Some(102)));
        assert!(!sup.should_ignore_sequence(Some(103)));
        assert!(!sup.should_ignore_sequence(None));
    }

    #[test]
    fn suppressor_ignores_matching_hashes_fingerprints_and_explicit_wildcard() {
        let sup = SelfWriteSuppressor::new();
        sup.suppress_for("abc123".to_owned(), Duration::from_secs(2));
        sup.suppress_for("img_dims:800x600".to_owned(), Duration::from_secs(2));
        assert!(sup.should_ignore("abc123"));
        assert!(sup.should_ignore_any(&["different_hash", "img_dims:800x600"]));
        assert!(!sup.should_ignore("other"));

        sup.suppress_all_for(Duration::from_secs(2));
        assert!(sup.should_ignore("anything"));
        sup.clear_wildcard();
        assert!(!sup.should_ignore("anything"));
        assert!(sup.should_ignore("abc123"));
    }

    #[test]
    fn default_capture_gate_blocks_confidential_and_private_browsing_by_default() {
        let gate = CaptureGate::from_config(&AppConfig::default());
        assert!(gate.ignores_confidential());
        assert!(gate.should_skip_capture_with_os_marker(
            Some("1Password"),
            Some("1Password.exe"),
            Some("Sign in - [InPrivate] - Microsoft Edge"),
            &[
                "CF_UNICODETEXT".to_owned(),
                "org.nspasteboard.ConcealedType".to_owned(),
                "ExcludeClipboardContentFromMonitorProcessing".to_owned(),
            ],
            true,
        ));
        assert!(!gate.should_skip_capture_with_os_marker(
            Some("Editor"),
            Some("code.exe"),
            Some("main.rs"),
            &["CF_UNICODETEXT".to_owned()],
            false,
        ));

        let mut permissive_cfg = AppConfig::default();
        permissive_cfg.portable.ignore_confidential_clipboard = false;
        permissive_cfg.portable.ignore_private_browsing = false;
        let permissive_gate = CaptureGate::from_config(&permissive_cfg);
        assert!(!permissive_gate.ignores_confidential());
        assert!(!permissive_gate.should_skip_capture_with_os_marker(
            Some("1Password"),
            Some("1Password.exe"),
            Some("Sign in - [InPrivate] - Microsoft Edge"),
            &[
                "CF_UNICODETEXT".to_owned(),
                "org.nspasteboard.ConcealedType".to_owned(),
                "ExcludeClipboardContentFromMonitorProcessing".to_owned(),
            ],
            true,
        ));
    }

    #[test]
    fn capture_gate_skips_blacklisted_confidential_private_browsers_and_custom_titles() {
        let mut cfg = AppConfig::default();
        cfg.portable.app_blacklist = vec!["SecretVaultApp".to_owned()];
        cfg.portable.ignore_confidential_clipboard = true;
        cfg.portable.ignore_private_browsing = true;
        cfg.portable.ignored_window_titles =
            vec!["Corp Admin Console".to_owned(), "银行网银".to_owned()];
        let gate = CaptureGate::from_config(&cfg);
        assert!(gate.should_skip_capture_with_os_marker(
            Some("SecretVaultApp"),
            None,
            None,
            &[],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("Notes"),
            None,
            None,
            &["org.nspasteboard.ConcealedType".to_owned()],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("Notes"),
            None,
            None,
            &["x-kde-passwordManagerHint".to_owned()],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("Editor"),
            None,
            None,
            &["CF_UNICODETEXT".to_owned()],
            true
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("msedge"),
            None,
            Some("Sign in - [InPrivate] - Microsoft\u{200B} Edge"),
            &["CF_UNICODETEXT".to_owned()],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("chrome"),
            None,
            Some("Production - corp admin console - Dashboard"),
            &["CF_UNICODETEXT".to_owned()],
            false
        ));
        assert!(!gate.should_skip_capture_with_os_marker(
            Some("Editor"),
            None,
            Some("Normal Document"),
            &["CF_UNICODETEXT".to_owned()],
            false
        ));
    }

    #[test]
    fn capture_gate_supports_ignore_next_once_and_resume_baseline_sync() {
        let gate = CaptureGate::from_config(&AppConfig::default());
        assert!(!gate.is_ignore_next_once_armed());
        assert!(!gate.take_ignore_next_once());

        gate.ignore_next_once();
        assert!(gate.is_ignore_next_once_armed());
        assert!(gate.take_ignore_next_once());
        assert!(!gate.is_ignore_next_once_armed());
        assert!(!gate.take_ignore_next_once());

        let suppressor = SelfWriteSuppressor::new();
        let epoch_before = gate.resume_baseline_epoch();
        gate.pause_indefinitely();
        assert!(gate.is_paused());
        gate.resume_and_sync(&suppressor, Some(505));
        assert!(!gate.is_paused());
        assert!(gate.resume_baseline_epoch() > epoch_before);
        assert!(suppressor.should_ignore_sequence(Some(505)));
    }

    #[test]
    fn disabling_ignore_confidential_allows_exclude_markers_while_preserving_app_blacklist() {
        let mut cfg = AppConfig::default();
        cfg.portable.ignore_confidential_clipboard = false;
        cfg.portable.app_blacklist = AppConfig::preset_password_manager_blacklist();
        let gate = CaptureGate::from_config(&cfg);
        assert!(!gate.ignores_confidential());

        // Non-blacklisted tools emitting ExcludeClipboardContentFromMonitorProcessing (e.g. uTools)
        // are captured when `ignore_confidential_clipboard` is disabled.
        assert!(!gate.should_skip_capture_with_os_marker(
            Some("uTools"),
            Some("uTools.exe"),
            Some("uTools"),
            &[
                "CF_UNICODETEXT".to_owned(),
                "ExcludeClipboardContentFromMonitorProcessing".to_owned()
            ],
            true
        ));

        // Password managers in `app_blacklist` stay blocked unconditionally.
        assert!(gate.should_skip_capture_with_os_marker(
            Some("1Password"),
            Some("1Password.exe"),
            None,
            &["CF_UNICODETEXT".to_owned()],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("KeePassXC"),
            None,
            None,
            &["CF_UNICODETEXT".to_owned()],
            false
        ));
    }
}
