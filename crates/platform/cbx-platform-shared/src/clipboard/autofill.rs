//! Account vault autofill orchestration and RAII clipboard restoration/scrubbing guard.

use std::thread;
use std::time::Duration;

use cbx_model::{
    ClipboardPayload, ClipboardSensitivity, ClipboardWriteBatch, ClipboardXError,
    ForegroundWindowToken, PlatformCapabilities, PlatformError, SimulatedKey, VaultEntry,
    VaultSecretDetail,
};

use super::gate::SelfWriteSuppressor;

/// Credential injection mode triggered from the vault UI or shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutofillAction {
    /// Paste username -> Tab -> paste password (-> optional Enter).
    FullSequence,
    /// Paste only the username.
    UsernameOnly,
    /// Paste only the password (e.g. two-step login flows / `Shift+Enter`).
    PasswordOnly,
}

/// Minimal host capability surface required to execute an account vault autofill sequence.
pub trait AutofillTargetDriver {
    fn capabilities(&self) -> PlatformCapabilities;
    fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError>;
    /// Reads a multi-format snapshot preserving any OS-native confidential marker metadata.
    fn read_clipboard_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        Ok(self
            .read_clipboard_snapshot()?
            .map(ClipboardWriteBatch::primary_only))
    }
    fn write_clipboard(&self, payload: &ClipboardPayload) -> Result<(), PlatformError>;
    /// Writes a multi-format batch while honoring [`ClipboardSensitivity::Confidential`] markers.
    fn write_clipboard_batch(&self, batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
        match batch.sensitivity {
            ClipboardSensitivity::Confidential => match &batch.primary {
                ClipboardPayload::Text { plain } => self.write_confidential_text(plain),
                ClipboardPayload::RichText { plain, .. } => self.write_confidential_text(plain),
                _ => self.write_clipboard(&batch.primary),
            },
            ClipboardSensitivity::Standard => self.write_clipboard(&batch.primary),
        }
    }
    /// Atomically writes sensitive credential text to the OS clipboard with OS-standard
    /// confidential/history-exclusion markers so external history managers never capture it.
    fn write_confidential_text(&self, secret: &str) -> Result<(), PlatformError>;
    fn clear_clipboard(&self) -> Result<(), PlatformError>;
    fn restore_and_verify_autofill_target(
        &self,
        target: ForegroundWindowToken,
    ) -> Result<(), PlatformError>;
    fn is_foreground_window(&self, target: ForegroundWindowToken) -> bool;
    fn simulate_paste_for_foreground(&self) -> Result<(), PlatformError>;
    fn simulate_key_tap(&self, key: SimulatedKey) -> Result<(), PlatformError>;
}

/// RAII guard that snapshots the full OS clipboard before credential autofill, silences
/// self-capture during credential writes, and restores the exact prior clipboard (or forcibly
/// clears plaintext secrets) on scope exit so secret strings never persist.
pub struct ClipboardRestoreGuard<'a> {
    driver: &'a dyn AutofillTargetDriver,
    suppressor: &'a SelfWriteSuppressor,
    previous_batch: Option<ClipboardWriteBatch>,
    restore_enabled: bool,
    wrote_sensitive_secret: bool,
}

impl<'a> ClipboardRestoreGuard<'a> {
    pub fn enter(
        driver: &'a dyn AutofillTargetDriver,
        suppressor: &'a SelfWriteSuppressor,
        restore_enabled: bool,
    ) -> Self {
        Self::enter_with_secret_tracking(driver, suppressor, restore_enabled, false)
    }

    pub fn enter_with_secret_tracking(
        driver: &'a dyn AutofillTargetDriver,
        suppressor: &'a SelfWriteSuppressor,
        restore_enabled: bool,
        wrote_sensitive_secret: bool,
    ) -> Self {
        let previous_batch = if restore_enabled {
            driver.read_clipboard_batch_snapshot().ok().flatten()
        } else {
            None
        };
        suppressor.suppress_all_for(Duration::from_millis(1500));
        Self {
            driver,
            suppressor,
            previous_batch,
            restore_enabled,
            wrote_sensitive_secret,
        }
    }
}

impl Drop for ClipboardRestoreGuard<'_> {
    fn drop(&mut self) {
        if !self.restore_enabled && !self.wrote_sensitive_secret {
            return;
        }
        thread::sleep(Duration::from_millis(150));
        self.suppressor.suppress_all_for(Duration::from_millis(600));
        if self.restore_enabled {
            match &self.previous_batch {
                Some(prev) => {
                    if let Err(err) = self.driver.write_clipboard_batch(prev) {
                        tracing::warn!(
                            error = %err,
                            "failed to restore previous clipboard after autofill; clearing clipboard to prevent secret retention"
                        );
                        self.suppressor.suppress_all_for(Duration::from_millis(900));
                        let _ = self.driver.clear_clipboard();
                    }
                }
                None => {
                    let _ = self.driver.clear_clipboard();
                }
            }
        } else if self.wrote_sensitive_secret {
            let _ = self.driver.clear_clipboard();
        }
    }
}

fn verify_target_still_focused(
    driver: &dyn AutofillTargetDriver,
    foreground: Option<ForegroundWindowToken>,
    can_verify: bool,
) -> Result<(), ClipboardXError> {
    if can_verify
        && let Some(target) = foreground
        && !driver.is_foreground_window(target)
    {
        tracing::warn!(
            target_token = target.0,
            "foreground window changed mid-autofill; aborting remaining keystrokes"
        );
        return Err(PlatformError::Window(
            "target foreground window changed during autofill".to_owned(),
        )
        .into());
    }
    Ok(())
}

/// Executes credential autofill using zeroizing [`VaultSecretDetail`] under
/// [`ClipboardRestoreGuard`] protection.
pub fn execute_secret_autofill(
    driver: &dyn AutofillTargetDriver,
    suppressor: &SelfWriteSuppressor,
    foreground: Option<ForegroundWindowToken>,
    secret: &VaultSecretDetail,
    action: AutofillAction,
    restore_clipboard: bool,
) -> Result<(), ClipboardXError> {
    let caps = driver.capabilities();
    if !caps.auto_paste {
        suppressor.suppress_all_for(Duration::from_millis(800));
        match action {
            AutofillAction::UsernameOnly => {
                driver.write_confidential_text(&secret.username)?;
            }
            AutofillAction::FullSequence | AutofillAction::PasswordOnly => {
                driver.write_confidential_text(&secret.password)?;
            }
        }
        return Ok(());
    }

    let wrote_sensitive_secret = matches!(
        action,
        AutofillAction::FullSequence | AutofillAction::PasswordOnly
    );
    let _guard = ClipboardRestoreGuard::enter_with_secret_tracking(
        driver,
        suppressor,
        restore_clipboard,
        wrote_sensitive_secret,
    );

    if let Some(target) = foreground {
        driver.restore_and_verify_autofill_target(target)?;
    }

    let can_verify = caps.foreground_window_capture;

    match action {
        AutofillAction::UsernameOnly => {
            driver.write_confidential_text(&secret.username)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, foreground, can_verify)?;
            driver.simulate_paste_for_foreground()?;
        }
        AutofillAction::PasswordOnly => {
            suppressor.suppress_all_for(Duration::from_millis(1200));
            driver.write_confidential_text(&secret.password)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, foreground, can_verify)?;
            driver.simulate_paste_for_foreground()?;
        }
        AutofillAction::FullSequence => {
            driver.write_confidential_text(&secret.username)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, foreground, can_verify)?;
            driver.simulate_paste_for_foreground()?;

            thread::sleep(Duration::from_millis(85));
            verify_target_still_focused(driver, foreground, can_verify)?;
            driver.simulate_key_tap(SimulatedKey::Tab)?;
            thread::sleep(Duration::from_millis(65));

            suppressor.suppress_all_for(Duration::from_millis(1200));
            driver.write_confidential_text(&secret.password)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, foreground, can_verify)?;
            driver.simulate_paste_for_foreground()?;

            if secret.auto_submit {
                thread::sleep(Duration::from_millis(80));
                verify_target_still_focused(driver, foreground, can_verify)?;
                driver.simulate_key_tap(SimulatedKey::Enter)?;
            }
        }
    }

    Ok(())
}

/// Executes credential autofill from a full [`VaultEntry`] record.
pub fn execute_account_autofill(
    driver: &dyn AutofillTargetDriver,
    suppressor: &SelfWriteSuppressor,
    foreground: Option<ForegroundWindowToken>,
    entry: &VaultEntry,
    action: AutofillAction,
    restore_clipboard: bool,
) -> Result<(), ClipboardXError> {
    let secret = entry.to_secret_detail();
    execute_secret_autofill(
        driver,
        suppressor,
        foreground,
        &secret,
        action,
        restore_clipboard,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use cbx_model::{ClipboardWatchMode, VaultEntryId};

    use super::*;

    struct FakeDriver {
        clipboard: Mutex<Option<ClipboardPayload>>,
        ops: Mutex<Vec<String>>,
        caps: PlatformCapabilities,
        foreground_checks: Mutex<VecDeque<bool>>,
        default_foreground_match: bool,
        fail_write_matching: Option<String>,
    }

    impl FakeDriver {
        fn new(initial: Option<ClipboardPayload>) -> Self {
            Self {
                clipboard: Mutex::new(initial),
                ops: Mutex::new(Vec::new()),
                caps: PlatformCapabilities::windows_desktop(),
                foreground_checks: Mutex::new(VecDeque::new()),
                default_foreground_match: true,
                fail_write_matching: None,
            }
        }

        fn with_caps(mut self, caps: PlatformCapabilities) -> Self {
            self.caps = caps;
            self
        }

        fn with_fail_write_matching(mut self, plain_text: impl Into<String>) -> Self {
            self.fail_write_matching = Some(plain_text.into());
            self
        }

        fn with_foreground_sequence(
            mut self,
            checks: impl IntoIterator<Item = bool>,
            default_after: bool,
        ) -> Self {
            self.foreground_checks = Mutex::new(checks.into_iter().collect());
            self.default_foreground_match = default_after;
            self
        }
    }

    impl AutofillTargetDriver for FakeDriver {
        fn capabilities(&self) -> PlatformCapabilities {
            self.caps.clone()
        }

        fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
            Ok(self.clipboard.lock().ok().and_then(|g| g.clone()))
        }

        fn write_clipboard(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
            if let (Some(needle), ClipboardPayload::Text { plain }) =
                (self.fail_write_matching.as_deref(), payload)
                && plain == needle
            {
                if let Ok(mut ops) = self.ops.lock() {
                    ops.push(format!("write_fail:{plain}"));
                }
                return Err(PlatformError::Clipboard(
                    "simulated write failure".to_owned(),
                ));
            }
            if let Ok(mut g) = self.clipboard.lock() {
                *g = Some(payload.clone());
            }
            if let Ok(mut ops) = self.ops.lock() {
                match payload {
                    ClipboardPayload::Text { plain } => ops.push(format!("write:{plain}")),
                    ClipboardPayload::Image { width, height, .. } => {
                        ops.push(format!("write:img:{width}x{height}"))
                    }
                    ClipboardPayload::RichText { plain, .. } => {
                        ops.push(format!("write:rtf:{plain}"))
                    }
                    ClipboardPayload::Files { paths } => {
                        ops.push(format!("write:files:{}", paths.len()))
                    }
                }
            }
            Ok(())
        }

        fn write_confidential_text(&self, secret: &str) -> Result<(), PlatformError> {
            if let Ok(mut g) = self.clipboard.lock() {
                *g = Some(ClipboardPayload::Text {
                    plain: secret.to_owned(),
                });
            }
            if let Ok(mut ops) = self.ops.lock() {
                ops.push(format!("write_confidential:{secret}"));
            }
            Ok(())
        }

        fn clear_clipboard(&self) -> Result<(), PlatformError> {
            if let Ok(mut g) = self.clipboard.lock() {
                *g = None;
            }
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("clear".to_owned());
            }
            Ok(())
        }

        fn restore_and_verify_autofill_target(
            &self,
            target: ForegroundWindowToken,
        ) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("focus".to_owned());
            }
            if !self.is_foreground_window(target) || !self.is_foreground_window(target) {
                return Err(PlatformError::Window(
                    "target foreground window did not become active".to_owned(),
                ));
            }
            Ok(())
        }

        fn is_foreground_window(&self, _: ForegroundWindowToken) -> bool {
            self.foreground_checks
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(self.default_foreground_match)
        }

        fn simulate_paste_for_foreground(&self) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("paste".to_owned());
            }
            Ok(())
        }

        fn simulate_key_tap(&self, key: SimulatedKey) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push(format!("key:{key:?}"));
            }
            Ok(())
        }
    }

    fn sample_entry(auto_submit: bool) -> VaultEntry {
        VaultEntry {
            id: VaultEntryId(1),
            title: "GitHub".to_owned(),
            username: "dev@clipboardx.io".to_owned(),
            password: "s3cr3t-password".to_owned(),
            login_url: String::new(),
            category: cbx_model::VaultCategory::Common,
            totp_secret: String::new(),
            note: String::new(),
            auto_submit,
            pinyin_index: String::new(),
            updated_at_ms: 0,
        }
    }

    #[test]
    fn autofill_runs_full_sequence_and_restores_prior_clipboard() {
        let driver = FakeDriver::new(Some(ClipboardPayload::Text {
            plain: "original clipboard text".to_owned(),
        }));
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(true);

        let res = execute_account_autofill(
            &driver,
            &suppressor,
            Some(ForegroundWindowToken(99)),
            &entry,
            AutofillAction::FullSequence,
            true,
        );
        assert!(res.is_ok());
        assert_eq!(
            driver.read_clipboard_snapshot().ok().flatten(),
            Some(ClipboardPayload::Text {
                plain: "original clipboard text".to_owned()
            })
        );
        assert!(suppressor.should_ignore("arbitrary-hash"));
        let ops = driver.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            ops,
            vec![
                "focus",
                "write_confidential:dev@clipboardx.io",
                "paste",
                "key:Tab",
                "write_confidential:s3cr3t-password",
                "paste",
                "key:Enter",
                "write:original clipboard text",
            ]
        );
    }

    #[test]
    fn autofill_aborts_password_when_focus_changes_and_scrubs_on_restore_failure() {
        let switched = FakeDriver::new(Some(ClipboardPayload::Text {
            plain: "safe-prior".to_owned(),
        }))
        .with_foreground_sequence([true, true, true, false], false);
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(true);
        assert!(
            execute_account_autofill(
                &switched,
                &suppressor,
                Some(ForegroundWindowToken(99)),
                &entry,
                AutofillAction::FullSequence,
                true,
            )
            .is_err()
        );
        let ops = switched.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            ops,
            vec![
                "focus",
                "write_confidential:dev@clipboardx.io",
                "paste",
                "write:safe-prior"
            ]
        );

        let fail_restore = FakeDriver::new(Some(ClipboardPayload::Text {
            plain: "prior-text-cannot-restore".to_owned(),
        }))
        .with_fail_write_matching("prior-text-cannot-restore");
        let suppressor_fail = SelfWriteSuppressor::new();
        assert!(
            execute_account_autofill(
                &fail_restore,
                &suppressor_fail,
                Some(ForegroundWindowToken(55)),
                &sample_entry(false),
                AutofillAction::PasswordOnly,
                true,
            )
            .is_ok()
        );
        assert_eq!(fail_restore.read_clipboard_snapshot().ok().flatten(), None);

        let no_restore_secret = FakeDriver::new(Some(ClipboardPayload::Text {
            plain: "old-text".to_owned(),
        }));
        let suppressor_no_restore = SelfWriteSuppressor::new();
        assert!(
            execute_account_autofill(
                &no_restore_secret,
                &suppressor_no_restore,
                None,
                &sample_entry(false),
                AutofillAction::PasswordOnly,
                false,
            )
            .is_ok()
        );
        assert_eq!(
            no_restore_secret.read_clipboard_snapshot().ok().flatten(),
            None
        );
    }

    #[test]
    fn autofill_degrades_to_copy_only_when_auto_paste_is_unavailable() {
        let driver = FakeDriver::new(None).with_caps(PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandDataControlPolling,
        ));
        let suppressor = SelfWriteSuppressor::new();
        assert!(
            execute_account_autofill(
                &driver,
                &suppressor,
                Some(ForegroundWindowToken(99)),
                &sample_entry(true),
                AutofillAction::FullSequence,
                true,
            )
            .is_ok()
        );
        let ops = driver.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(ops, vec!["write_confidential:s3cr3t-password"]);
    }

    #[test]
    fn autofill_never_writes_password_through_unmarked_standard_clipboard() {
        for auto_paste in [true, false] {
            for action in [AutofillAction::PasswordOnly, AutofillAction::FullSequence] {
                let caps = if auto_paste {
                    PlatformCapabilities::windows_desktop()
                } else {
                    PlatformCapabilities::linux_wayland(
                        false,
                        ClipboardWatchMode::WaylandDataControlPolling,
                    )
                };
                let driver = FakeDriver::new(Some(ClipboardPayload::Text {
                    plain: "ordinary-user-clip".to_owned(),
                }))
                .with_caps(caps);
                let suppressor = SelfWriteSuppressor::new();
                let entry = sample_entry(false);
                assert!(
                    execute_account_autofill(
                        &driver,
                        &suppressor,
                        Some(ForegroundWindowToken(7)),
                        &entry,
                        action,
                        true,
                    )
                    .is_ok()
                );
                let ops = driver.ops.lock().map(|g| g.clone()).unwrap_or_default();
                assert!(
                    ops.iter()
                        .any(|op| op == "write_confidential:s3cr3t-password"),
                    "password must always use confidential clipboard channel (auto_paste={auto_paste}, action={action:?}): {ops:?}"
                );
                assert!(
                    !ops.iter().any(|op| op == "write:s3cr3t-password"),
                    "password must never be written via standard unmarked clipboard (auto_paste={auto_paste}, action={action:?}): {ops:?}"
                );
            }
        }
    }

    #[test]
    fn counterexample_degraded_username_only_autofill_uses_confidential_channel() {
        let driver = FakeDriver::new(Some(ClipboardPayload::Text {
            plain: "prior-item".to_owned(),
        }))
        .with_caps(PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandDataControlEventStream,
        ));
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(false);

        assert!(
            execute_account_autofill(
                &driver,
                &suppressor,
                Some(ForegroundWindowToken(42)),
                &entry,
                AutofillAction::UsernameOnly,
                true,
            )
            .is_ok()
        );
        let ops = driver.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(ops, vec!["write_confidential:dev@clipboardx.io"]);
    }

    #[test]
    fn property_autofill_all_credential_writes_use_confidential_channel_across_modes_and_actions() {
        for auto_paste in [true, false] {
            for action in [
                AutofillAction::UsernameOnly,
                AutofillAction::PasswordOnly,
                AutofillAction::FullSequence,
            ] {
                for restore_clipboard in [true, false] {
                    let caps = if auto_paste {
                        PlatformCapabilities::windows_desktop()
                    } else {
                        PlatformCapabilities::linux_wayland(
                            false,
                            ClipboardWatchMode::WaylandDataControlPolling,
                        )
                    };
                    let driver = FakeDriver::new(Some(ClipboardPayload::Text {
                        plain: "ordinary-user-clip".to_owned(),
                    }))
                    .with_caps(caps);
                    let suppressor = SelfWriteSuppressor::new();
                    let entry = sample_entry(false);
                    assert!(
                        execute_account_autofill(
                            &driver,
                            &suppressor,
                            Some(ForegroundWindowToken(7)),
                            &entry,
                            action,
                            restore_clipboard,
                        )
                        .is_ok()
                    );
                    let ops = driver.ops.lock().map(|g| g.clone()).unwrap_or_default();
                    let expected_user_conf = format!("write_confidential:{}", entry.username);
                    let expected_pass_conf = format!("write_confidential:{}", entry.password);
                    let forbidden_user_plain = format!("write:{}", entry.username);
                    let forbidden_pass_plain = format!("write:{}", entry.password);

                    assert!(
                        !ops.iter()
                            .any(|op| op == &forbidden_user_plain || op == &forbidden_pass_plain),
                        "vault credentials must never be written via unmarked standard clipboard (auto_paste={auto_paste}, action={action:?}, restore={restore_clipboard}): {ops:?}"
                    );
                    match (auto_paste, action) {
                        (_, AutofillAction::UsernameOnly) => {
                            assert!(ops.contains(&expected_user_conf));
                        }
                        (_, AutofillAction::PasswordOnly)
                        | (false, AutofillAction::FullSequence) => {
                            assert!(ops.contains(&expected_pass_conf));
                        }
                        (true, AutofillAction::FullSequence) => {
                            assert!(ops.contains(&expected_user_conf));
                            assert!(ops.contains(&expected_pass_conf));
                        }
                    }
                }
            }
        }
    }

    struct ConfidentialSnapshotDriver {
        prior_batch: Option<ClipboardWriteBatch>,
        restored_batches: std::sync::Mutex<Vec<ClipboardWriteBatch>>,
        ops: std::sync::Mutex<Vec<String>>,
    }

    impl AutofillTargetDriver for ConfidentialSnapshotDriver {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::windows_desktop()
        }

        fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
            Ok(self.prior_batch.as_ref().map(|b| b.primary.clone()))
        }

        fn read_clipboard_batch_snapshot(
            &self,
        ) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
            Ok(self.prior_batch.clone())
        }

        fn write_clipboard(&self, _payload: &ClipboardPayload) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("write_standard".to_owned());
            }
            Ok(())
        }

        fn write_clipboard_batch(&self, batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
            if let Ok(mut restored) = self.restored_batches.lock() {
                restored.push(batch.clone());
            }
            if let Ok(mut ops) = self.ops.lock() {
                ops.push(format!("write_batch:{:?}", batch.sensitivity));
            }
            Ok(())
        }

        fn write_confidential_text(&self, secret: &str) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push(format!("write_confidential:{secret}"));
            }
            Ok(())
        }

        fn clear_clipboard(&self) -> Result<(), PlatformError> {
            Ok(())
        }

        fn restore_and_verify_autofill_target(
            &self,
            _target: ForegroundWindowToken,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn is_foreground_window(&self, _target: ForegroundWindowToken) -> bool {
            true
        }

        fn simulate_paste_for_foreground(&self) -> Result<(), PlatformError> {
            Ok(())
        }

        fn simulate_key_tap(&self, _key: SimulatedKey) -> Result<(), PlatformError> {
            Ok(())
        }
    }

    #[test]
    fn counterexample_restore_guard_preserves_third_party_confidential_clipboard_sensitivity() {
        let driver = ConfidentialSnapshotDriver {
            prior_batch: Some(ClipboardWriteBatch::confidential_text(
                "1password-prior-secret",
            )),
            restored_batches: std::sync::Mutex::new(Vec::new()),
            ops: std::sync::Mutex::new(Vec::new()),
        };
        let suppressor = SelfWriteSuppressor::new();
        assert!(
            execute_account_autofill(
                &driver,
                &suppressor,
                Some(ForegroundWindowToken(88)),
                &sample_entry(false),
                AutofillAction::PasswordOnly,
                true,
            )
            .is_ok()
        );
        let restored = driver
            .restored_batches
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].sensitivity, ClipboardSensitivity::Confidential);
        assert_eq!(
            restored[0].primary,
            ClipboardPayload::Text {
                plain: "1password-prior-secret".to_owned()
            }
        );
        let ops = driver.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert!(!ops.iter().any(|op| op == "write_standard"));
    }
}
