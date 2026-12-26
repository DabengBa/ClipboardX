//! Account vault autofill orchestration and RAII clipboard restoration/scrubbing guard.

use std::thread;
use std::time::Duration;

use cbx_domain::{
    AutofillAction, CapabilitySet, ClipboardPayload, ClipboardSensitivity, ClipboardWriteBatch,
    ClipboardXError, ForegroundWindowToken, InputCapabilitySource, PlatformError,
    RuntimeCapabilityState, ShellPolicy, SimulatedKey, VaultAutofillBlock, VaultAutofillPlan,
    VaultEntry, VaultSecretDetail,
};

use super::gate::SelfWriteSuppressor;

/// Minimal host capability surface required to execute an account vault autofill sequence.
pub trait AutofillTargetDriver {
    fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet;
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
    /// Simulates the paste chord and re-verifies `target` (when provided) after any modifier
    /// release wait, so a focus change during the wait cannot redirect credentials.
    fn simulate_paste_for_foreground(
        &self,
        target: Option<ForegroundWindowToken>,
    ) -> Result<(), PlatformError>;
    /// Simulates a single key tap and re-verifies `target` (when provided) after modifier waits.
    fn simulate_key_tap(
        &self,
        key: SimulatedKey,
        target: Option<ForegroundWindowToken>,
    ) -> Result<(), PlatformError>;
}

/// Evaluates the current input facts and maps denied actions to an actionable error.
pub fn require_vault_autofill_plan(
    facts: CapabilitySet,
    target: Option<ForegroundWindowToken>,
    restore_clipboard: bool,
) -> Result<VaultAutofillPlan, PlatformError> {
    ShellPolicy::vault_autofill(facts, target, restore_clipboard).map_err(|blocked| match blocked {
        VaultAutofillBlock::MissingTarget => PlatformError::window(
            "vault autofill requires a foreground target; use the vault copy action to paste manually",
        ),
        VaultAutofillBlock::InputUnavailable(facts) => {
            let detail = format!(
                "vault autofill unavailable ({:?}, {:?}); use the vault copy action to paste manually",
                facts.sensitive_input, facts.input_source
            );
            match (facts.input_source, facts.sensitive_input) {
                (InputCapabilitySource::MacOsAccessibility, RuntimeCapabilityState::PermissionRequired | RuntimeCapabilityState::Denied) => {
                    PlatformError::AccessibilityPermissionDenied
                }
                (_, RuntimeCapabilityState::Unsupported) => PlatformError::unsupported(detail),
                _ => PlatformError::input_simulation(detail),
            }
        }
    })
}

/// RAII guard that snapshots the full OS clipboard before credential autofill, silences
/// self-capture during credential writes, and restores the exact prior clipboard (or forcibly
/// clears plaintext secrets) on scope exit so secret strings never persist.
struct ClipboardRestoreGuard<'a> {
    driver: &'a dyn AutofillTargetDriver,
    suppressor: &'a SelfWriteSuppressor,
    previous_batch: Option<ClipboardWriteBatch>,
    restore_enabled: bool,
    wrote_sensitive_secret: bool,
}

impl<'a> ClipboardRestoreGuard<'a> {
    fn enter(
        driver: &'a dyn AutofillTargetDriver,
        suppressor: &'a SelfWriteSuppressor,
        restore_enabled: bool,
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
            wrote_sensitive_secret: false,
        }
    }
}

/// Clears the clipboard after an autofill sequence, retrying a bounded number of times. Any
/// failure is logged (without secret material) so a persistent OS clipboard failure is visible
/// instead of silently leaving credentials behind.
fn clear_clipboard_bounded(driver: &dyn AutofillTargetDriver) {
    const MAX_CLEAR_ATTEMPTS: u8 = 3;
    for attempt in 1..=MAX_CLEAR_ATTEMPTS {
        match driver.clear_clipboard() {
            Ok(()) => return,
            Err(err) if attempt < MAX_CLEAR_ATTEMPTS => {
                tracing::warn!(
                    attempt,
                    error = %err,
                    "clipboard clear after autofill failed; retrying"
                );
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                tracing::warn!(
                    attempt,
                    error = %err,
                    "clipboard clear after autofill failed after all retries; manual clear may be required"
                );
            }
        }
    }
}

impl Drop for ClipboardRestoreGuard<'_> {
    fn drop(&mut self) {
        if !self.wrote_sensitive_secret {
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
                        clear_clipboard_bounded(self.driver);
                    }
                }
                None => {
                    clear_clipboard_bounded(self.driver);
                }
            }
        } else {
            clear_clipboard_bounded(self.driver);
        }
    }
}

fn verify_target_still_focused(
    driver: &dyn AutofillTargetDriver,
    target: ForegroundWindowToken,
) -> Result<(), ClipboardXError> {
    if !driver.is_foreground_window(target) {
        tracing::warn!(
            target_token = target.0,
            "foreground window changed mid-autofill; aborting remaining keystrokes"
        );
        return Err(PlatformError::window(
            "target foreground window changed during autofill".to_owned(),
        )
        .into());
    }
    Ok(())
}

/// Executes credential autofill using zeroizing [`VaultSecretDetail`] with guarded clipboard cleanup.
pub fn execute_secret_autofill(
    driver: &dyn AutofillTargetDriver,
    suppressor: &SelfWriteSuppressor,
    foreground: Option<ForegroundWindowToken>,
    secret: &VaultSecretDetail,
    action: AutofillAction,
    restore_clipboard: bool,
) -> Result<(), ClipboardXError> {
    let plan = require_vault_autofill_plan(
        driver.probe_sensitive_input(foreground),
        foreground,
        restore_clipboard,
    )?;
    driver.restore_and_verify_autofill_target(plan.target)?;
    let mut guard = ClipboardRestoreGuard::enter(driver, suppressor, plan.restore_clipboard);
    require_vault_autofill_plan(
        driver.probe_sensitive_input(foreground),
        foreground,
        restore_clipboard,
    )?;
    // An OS write may partially complete even when it reports an error.
    guard.wrote_sensitive_secret = true;

    match action {
        AutofillAction::UsernameOnly => {
            driver.write_confidential_text(&secret.username)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, plan.target)?;
            driver.simulate_paste_for_foreground(foreground)?;
        }
        AutofillAction::PasswordOnly => {
            suppressor.suppress_all_for(Duration::from_millis(1200));
            driver.write_confidential_text(&secret.password)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, plan.target)?;
            driver.simulate_paste_for_foreground(foreground)?;
        }
        AutofillAction::FullSequence => {
            driver.write_confidential_text(&secret.username)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, plan.target)?;
            driver.simulate_paste_for_foreground(foreground)?;

            thread::sleep(Duration::from_millis(85));
            verify_target_still_focused(driver, plan.target)?;
            driver.simulate_key_tap(SimulatedKey::Tab, foreground)?;
            thread::sleep(Duration::from_millis(65));

            require_vault_autofill_plan(
                driver.probe_sensitive_input(foreground),
                foreground,
                restore_clipboard,
            )?;
            suppressor.suppress_all_for(Duration::from_millis(1200));
            driver.write_confidential_text(&secret.password)?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(driver, plan.target)?;
            driver.simulate_paste_for_foreground(foreground)?;

            if secret.auto_submit {
                thread::sleep(Duration::from_millis(80));
                verify_target_still_focused(driver, plan.target)?;
                driver.simulate_key_tap(SimulatedKey::Enter, foreground)?;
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

    use cbx_domain::VaultEntryId;

    use super::*;

    fn supported_input() -> CapabilitySet {
        CapabilitySet::sensitive_input(
            RuntimeCapabilityState::Supported,
            InputCapabilitySource::WindowsInputDesktop,
        )
    }

    struct FakeDriver {
        clipboard: Mutex<Option<ClipboardPayload>>,
        ops: Mutex<Vec<String>>,
        facts: CapabilitySet,
        foreground_checks: Mutex<VecDeque<bool>>,
        default_foreground_match: bool,
        fail_write_matching: Option<String>,
        fail_clear_attempts: Mutex<u8>,
    }

    impl FakeDriver {
        fn new(initial: Option<ClipboardPayload>) -> Self {
            Self {
                clipboard: Mutex::new(initial),
                ops: Mutex::new(Vec::new()),
                facts: supported_input(),
                foreground_checks: Mutex::new(VecDeque::new()),
                default_foreground_match: true,
                fail_write_matching: None,
                fail_clear_attempts: Mutex::new(0),
            }
        }

        fn with_failing_clear_attempts(self, attempts: u8) -> Self {
            if let Ok(mut guard) = self.fail_clear_attempts.lock() {
                *guard = attempts;
            }
            self
        }

        fn with_facts(mut self, facts: CapabilitySet) -> Self {
            self.facts = facts;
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
        fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet {
            self.facts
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
                return Err(PlatformError::clipboard(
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
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("clear_attempt".to_owned());
            }
            if let Ok(mut remaining) = self.fail_clear_attempts.lock()
                && *remaining > 0
            {
                *remaining -= 1;
                return Err(PlatformError::clipboard(
                    "simulated clipboard clear failure".to_owned(),
                ));
            }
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
                return Err(PlatformError::window(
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

        fn simulate_paste_for_foreground(
            &self,
            _target: Option<ForegroundWindowToken>,
        ) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("paste".to_owned());
            }
            Ok(())
        }

        fn simulate_key_tap(
            &self,
            key: SimulatedKey,
            _target: Option<ForegroundWindowToken>,
        ) -> Result<(), PlatformError> {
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
            category: cbx_domain::VaultCategory::Common,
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
                Some(ForegroundWindowToken(55)),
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
    fn autofill_denial_never_writes_credential_fields_or_changes_focus() {
        for facts in [
            CapabilitySet::unprobed(),
            CapabilitySet::sensitive_input(
                RuntimeCapabilityState::Unsupported,
                InputCapabilitySource::WaylandTargetVerification,
            ),
            CapabilitySet::sensitive_input(
                RuntimeCapabilityState::Denied,
                InputCapabilitySource::MacOsAccessibility,
            ),
        ] {
            for action in [
                AutofillAction::UsernameOnly,
                AutofillAction::PasswordOnly,
                AutofillAction::FullSequence,
            ] {
                let driver = FakeDriver::new(None).with_facts(facts);
                assert!(
                    execute_account_autofill(
                        &driver,
                        &SelfWriteSuppressor::new(),
                        Some(ForegroundWindowToken(7)),
                        &sample_entry(true),
                        action,
                        true,
                    )
                    .is_err()
                );
                assert!(driver.ops.lock().is_ok_and(|ops| ops.is_empty()));
            }
        }
    }

    #[test]
    fn property_autofill_all_credential_writes_use_confidential_channel_across_modes_and_actions() {
        for action in [
            AutofillAction::UsernameOnly,
            AutofillAction::PasswordOnly,
            AutofillAction::FullSequence,
        ] {
            for restore_clipboard in [true, false] {
                let driver = FakeDriver::new(Some(ClipboardPayload::Text {
                    plain: "ordinary-user-clip".to_owned(),
                }));
                let entry = sample_entry(false);
                assert!(
                    execute_account_autofill(
                        &driver,
                        &SelfWriteSuppressor::new(),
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
                assert!(!ops.contains(&forbidden_user_plain));
                assert!(!ops.contains(&forbidden_pass_plain));
                assert_eq!(
                    ops.contains(&expected_user_conf),
                    action != AutofillAction::PasswordOnly
                );
                assert_eq!(
                    ops.contains(&expected_pass_conf),
                    action != AutofillAction::UsernameOnly
                );
                assert_eq!(
                    driver.read_clipboard_snapshot().ok().flatten(),
                    restore_clipboard.then(|| ClipboardPayload::Text {
                        plain: "ordinary-user-clip".to_owned(),
                    }),
                );
            }
        }
    }

    struct ConfidentialSnapshotDriver {
        prior_batch: Option<ClipboardWriteBatch>,
        restored_batches: std::sync::Mutex<Vec<ClipboardWriteBatch>>,
        ops: std::sync::Mutex<Vec<String>>,
    }

    impl AutofillTargetDriver for ConfidentialSnapshotDriver {
        fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet {
            supported_input()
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

        fn simulate_paste_for_foreground(
            &self,
            _target: Option<ForegroundWindowToken>,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn simulate_key_tap(
            &self,
            _key: SimulatedKey,
            _target: Option<ForegroundWindowToken>,
        ) -> Result<(), PlatformError> {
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
    #[test]
    fn counterexample_autofill_drop_retries_clipboard_clear_and_never_leaves_secret_unattempted() {
        // Transient failure: first two clears fail, third succeeds; Drop must retry and clear.
        let driver = FakeDriver::new(Some(ClipboardPayload::Text {
            plain: "prior".to_owned(),
        }))
        .with_failing_clear_attempts(2);
        let suppressor = SelfWriteSuppressor::new();
        let res = execute_account_autofill(
            &driver,
            &suppressor,
            Some(ForegroundWindowToken(5)),
            &sample_entry(false),
            AutofillAction::PasswordOnly,
            false,
        );
        assert!(res.is_ok());
        let ops = driver.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            ops.iter()
                .filter(|op| op.as_str() == "clear_attempt")
                .count(),
            3,
            "clear must be retried after transient failures: {ops:?}"
        );
        assert_eq!(
            driver.read_clipboard_snapshot().ok().flatten(),
            None,
            "secret must be cleared once a retry succeeds"
        );

        // Persistent failure: all attempts fail, but the guard still retries the bounded budget
        // and logs warnings instead of silently giving up after a single attempt.
        let stubborn = FakeDriver::new(Some(ClipboardPayload::Text {
            plain: "prior".to_owned(),
        }))
        .with_failing_clear_attempts(250);
        let suppressor2 = SelfWriteSuppressor::new();
        let res2 = execute_account_autofill(
            &stubborn,
            &suppressor2,
            Some(ForegroundWindowToken(6)),
            &sample_entry(false),
            AutofillAction::PasswordOnly,
            false,
        );
        assert!(res2.is_ok());
        let ops2 = stubborn.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            ops2.iter()
                .filter(|op| op.as_str() == "clear_attempt")
                .count(),
            3,
            "persistent clear failure must consume the bounded retry budget: {ops2:?}"
        );
    }
}
