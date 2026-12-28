//! Vault unlock session and background-safe authentication service.
use std::sync::Arc;

use cbx_domain::{
    ClipboardXError, DatasetEpoch, VaultAuthOrigin, VaultAuthTicket, VaultEpoch, VaultFailureKind,
    VaultLockReason, VaultPassphraseChangePlan, VaultPolicyChangeOutcome, VaultUnlockPolicy,
};
use zeroize::Zeroizing;

/// Terminal outcome of an off-UI-thread vault unlock or initialization request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultAsyncAuthOutcome {
    /// Vault session unlocked (or initialized and unlocked) under the returned live epochs.
    Unlocked {
        dataset_epoch: DatasetEpoch,
        vault_epoch: VaultEpoch,
    },
    /// Trusted unlock is disabled, suppressed by the active lock reason, vault is not initialized,
    /// or no trusted DEK is available.
    NotUnlocked,
    /// A newer lock, reset, dataset switch, or shutdown superseded this authentication attempt.
    ///
    /// When `persisted_init` is `true`, vault initialization or passphrase attachment had already
    /// durably written to disk before the superseding lock arrived, and the in-memory DEK was
    /// immediately zeroed without opening the session.
    SupersededByLock { persisted_init: bool },
}

/// Background-safe (`Send + Sync`) vault authentication service executed off the UI thread so
/// OS keyring I/O, Argon2id derivation, and single-writer backpressure never block rendering.
pub trait VaultAuthService: Send + Sync {
    /// Attempts trusted-device unlock via the OS keyring bound to the caller's acceptance `ticket`.
    fn try_unlock_vault_trusted(
        &self,
        ticket: VaultAuthTicket,
    ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind>;
    /// Unlocks, attaches a passphrase to, or initializes the vault using `passphrase`, bound to
    /// the caller's acceptance `ticket`.
    fn unlock_or_init_vault_with_passphrase(
        &self,
        ticket: VaultAuthTicket,
        passphrase: Zeroizing<Vec<u8>>,
    ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind>;
    /// Applies and persists an explicit unlock policy under the caller's acceptance ticket.
    fn change_vault_policy(
        &self,
        ticket: VaultAuthTicket,
        target: VaultUnlockPolicy,
    ) -> Result<VaultPolicyChangeOutcome, ClipboardXError>;
}

/// UI-thread vault session control handle.
///
/// Blocking authentication and keyring operations are exposed exclusively through
/// [`Self::auth_service`] so UI callers dispatch them onto background executors.
pub trait VaultSessionPort {
    /// Captures an immutable authorization ticket from the authoritative engine state at UI
    /// acceptance time before spawning background authentication work.
    fn begin_vault_auth_ticket(&self, origin: VaultAuthOrigin) -> VaultAuthTicket;
    /// Background-safe vault authentication service for off-UI-thread unlock and policy work.
    fn auth_service(&self) -> Arc<dyn VaultAuthService>;
    /// Reports the session's cached trusted keyring capability without probing the OS.
    fn supports_trusted_vault_keyring(&self) -> bool;
    /// Locks the vault due to an explicit user action (`ManualUserLock`) without blocking.
    fn lock_vault_session(&self) -> Result<(), ClipboardXError> {
        self.lock_vault_session_with_reason(VaultLockReason::ManualUserLock)
    }
    /// Locks the vault with an explicit authoritative [`VaultLockReason`].
    fn lock_vault_session_with_reason(
        &self,
        reason: VaultLockReason,
    ) -> Result<(), ClipboardXError>;
    /// Returns the authoritative current lock reason recorded by the host/engine.
    fn vault_lock_reason(&self) -> VaultLockReason;
    /// Returns `true` only when passive refreshes may attempt silent trusted-device unlock.
    fn allows_auto_trusted_unlock(&self) -> bool {
        self.vault_lock_reason().allows_auto_trusted_unlock()
    }
    /// Deletes the vault and its key material.
    fn reset_vault_session(&self) -> Result<(), ClipboardXError>;
    /// Which passphrase operation applies to the current vault state.
    fn prepare_vault_passphrase_change(&self) -> VaultPassphraseChangePlan;
}
