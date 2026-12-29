//! Generation-guarded vault authentication and initialization execution on [`CoreEngineActor`].
//!
//! Binds each unlock, initialization, or passphrase-attachment intent to a single immutable
//! [`VaultAuthTicket`] minted at UI acceptance time and enforces linearized checks before queue
//! admission, before credential work, inside the atomic vault-transition publish lock, and after
//! publication so no queued, in-flight, or late-completing request can ever reopen a vault or
//! expose a post-lock readable window after a newer lock, reset, dataset switch, or shutdown.

use std::sync::Arc;
use std::sync::atomic::{Ordering, fence};

use cbx_domain::{
    AppConfig, ClipboardXError, DatasetEpoch, StorageError, VaultAuthOrigin, VaultAuthTicket,
    VaultEpoch, VaultLockReason, VaultPolicyChangeOutcome, VaultTrustedUnlockOrigin,
    VaultUnlockPolicy,
};
use crossbeam_channel::{Receiver, bounded};
use zeroize::Zeroizing;

use crate::actor::{CoreEngine, CoreEngineActor, actor_closed_error};
use crate::actor_queue::{
    ControlCommand, EngineTaskClass, PendingControlState, VaultLockControlState, VaultLockReceipt,
    WorkEnvelope,
};
use crate::snapshot::SnapshotRevocationGate;

/// Structured outcome of a generation-guarded vault unlock or initialization request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultAuthOutcome {
    /// Request remained valid across acceptance, execution, and snapshot publication; the vault
    /// session is unlocked under the returned epochs.
    Unlocked {
        vault_epoch: VaultEpoch,
        dataset_epoch: DatasetEpoch,
    },
    /// Trusted unlock policy was disabled, suppressed by lock reason, vault was not yet
    /// initialized, or no trusted DEK was available; the vault remains locked without error.
    NotUnlocked,
    /// A state change invalidated this request before it could authorize access.
    ///
    /// When `persisted_init` is `true`, an initialization or passphrase-attachment request had
    /// already durably written to disk before the superseding lock arrived, and its in-memory
    /// session key was immediately zeroized without opening the session.
    SupersededByLock { persisted_init: bool },
}

/// Deterministic lifecycle checkpoints inside generation-guarded vault authentication used by
/// controlled concurrency tests to inject locks at exact interleaving points without sleeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultAuthStage {
    /// Fired after dequeuing and passing the initial ticket check, right before credential
    /// verification or keyring access begins.
    BeforeAuthWork,
    /// Fired after credential verification/persistence and pre-built unlocked snapshot assembly
    /// complete on the engine thread, strictly before atomic publication into `snapshot_cell`.
    AfterAuthBeforePublish,
    /// Fired after atomic unlocked snapshot publication and before sending the reply back to the
    /// caller.
    AfterPublishBeforeReply,
}

/// Optional deterministic stage hook invoked during guarded vault auth execution.
pub type VaultAuthStageHook = Arc<dyn Fn(VaultAuthStage) + Send + Sync>;

#[derive(Clone, Copy)]
enum VaultAuthOpKind {
    TrustedUnlock(VaultTrustedUnlockOrigin),
    PassphraseUnlock,
    PassphraseInit,
    AttachPassphrase,
}

fn is_ticket_valid(
    ticket: VaultAuthTicket,
    control_state: &PendingControlState,
    gate: &SnapshotRevocationGate,
) -> bool {
    fence(Ordering::SeqCst);
    if control_state.is_shutdown_requested() || control_state.is_closed() {
        return false;
    }
    if control_state.desired_lock_gen() != ticket.accepted_lock_gen {
        return false;
    }
    let live = gate.current_epochs();
    live.dataset == ticket.accepted_dataset_epoch && live.vault == ticket.accepted_vault_epoch
}

fn immediate_outcome_receiver(
    outcome: VaultAuthOutcome,
) -> Receiver<Result<VaultAuthOutcome, ClipboardXError>> {
    let (tx, rx) = bounded(1);
    if tx.send(Ok(outcome)).is_err() {
        tracing::debug!("immediate vault auth outcome receiver dropped before read");
    }
    rx
}

struct GuardedAuthRequest<'a> {
    ticket: VaultAuthTicket,
    control_state: &'a PendingControlState,
    gate: &'a SnapshotRevocationGate,
    stage_hook: Option<&'a VaultAuthStageHook>,
    op_kind: VaultAuthOpKind,
    passphrase: Option<Zeroizing<Vec<u8>>>,
    cache_trusted: bool,
}

fn execute_guarded_vault_auth(
    engine: &mut CoreEngine,
    req: GuardedAuthRequest<'_>,
) -> Result<VaultAuthOutcome, ClipboardXError> {
    let GuardedAuthRequest {
        ticket,
        control_state,
        gate,
        stage_hook,
        op_kind,
        passphrase,
        cache_trusted,
    } = req;
    let fire_hook = |stage: VaultAuthStage| {
        if let Some(hook) = stage_hook {
            hook(stage);
        }
    };

    // 1. Pre-execution check: suppress passive auto-unlock under restricted lock reasons and drop
    //    superseded requests before touching keyring, KDF, or disk.
    if matches!(
        op_kind,
        VaultAuthOpKind::TrustedUnlock(VaultTrustedUnlockOrigin::AutoRefresh)
    ) && !control_state.allows_auto_trusted_unlock()
    {
        drop(passphrase);
        return Ok(VaultAuthOutcome::NotUnlocked);
    }

    if !is_ticket_valid(ticket, control_state, gate) {
        drop(passphrase);
        return Ok(VaultAuthOutcome::SupersededByLock {
            persisted_init: false,
        });
    }

    fire_hook(VaultAuthStage::BeforeAuthWork);

    // The storage deadline may have elapsed while this request waited for the writer.
    // Revoke the old generation before an unlock can replace its session.
    if is_ticket_valid(ticket, control_state, gate) && engine.expire_vault_if_timed_out()? {
        gate.with_vault_transition_lock(|| {
            let live = gate.current_epochs();
            if live.dataset == ticket.accepted_dataset_epoch
                && live.vault.0 == ticket.accepted_vault_epoch.0.saturating_add(1)
                && control_state.desired_lock_gen() == ticket.accepted_lock_gen
            {
                control_state.set_lock_reason(VaultLockReason::IdleTimeout);
            }
        });
        return Ok(VaultAuthOutcome::SupersededByLock {
            persisted_init: false,
        });
    }

    if matches!(
        op_kind,
        VaultAuthOpKind::TrustedUnlock(VaultTrustedUnlockOrigin::AutoRefresh)
    ) && !control_state.allows_auto_trusted_unlock()
    {
        drop(passphrase);
        return Ok(VaultAuthOutcome::NotUnlocked);
    }

    if !is_ticket_valid(ticket, control_state, gate) {
        drop(passphrase);
        return Ok(VaultAuthOutcome::SupersededByLock {
            persisted_init: false,
        });
    }

    // 2. Execute the underlying vault operation without publishing the unlocked snapshot yet.
    let mut persisted_init = false;
    let unlocked = match op_kind {
        VaultAuthOpKind::TrustedUnlock(_) => engine.try_unlock_vault_trusted_raw()?,
        VaultAuthOpKind::PassphraseUnlock => {
            let secret = passphrase.unwrap_or_else(|| Zeroizing::new(Vec::new()));
            let res = engine.unlock_vault_with_passphrase_raw(&secret, cache_trusted);
            drop(secret);
            res?;
            true
        }
        VaultAuthOpKind::PassphraseInit => {
            let secret = passphrase.unwrap_or_else(|| Zeroizing::new(Vec::new()));
            let res = engine.init_vault_with_passphrase_raw(&secret, cache_trusted);
            drop(secret);
            res?;
            persisted_init = true;
            true
        }
        VaultAuthOpKind::AttachPassphrase => {
            let secret = passphrase.unwrap_or_else(|| Zeroizing::new(Vec::new()));
            let res = engine.attach_vault_passphrase_raw(&secret);
            drop(secret);
            res?;
            persisted_init = true;
            engine.is_vault_unlocked()
        }
    };

    if !unlocked {
        fire_hook(VaultAuthStage::AfterAuthBeforePublish);
        if !is_ticket_valid(ticket, control_state, gate) {
            engine.force_lock_vault_session();
            return Ok(VaultAuthOutcome::SupersededByLock { persisted_init });
        }
        engine.publish_vault_state_snapshot()?;
        return Ok(VaultAuthOutcome::NotUnlocked);
    }

    // 3. Assemble the candidate unlocked snapshot in memory while `snapshot_cell` still holds
    //    the prior locked view, then pause at `AfterAuthBeforePublish` before entering the
    //    atomic publication lock.
    engine.clear_vault_rows_cache();
    let (mut candidate_snap, _pre_vault_epoch) = engine.build_render_snapshot_without_storing()?;

    fire_hook(VaultAuthStage::AfterAuthBeforePublish);

    // 4. Linearize ticket validation, VaultEpoch bump, snapshot publication, and lock-reason
    //    reset inside the nanosecond-scale vault transition lock so any lock arriving before
    //    this critical section leaves zero unlocked snapshot window, and any lock arriving after
    //    immediately revokes the published VaultEpoch before returning.
    let published = gate.with_vault_transition_lock(|| {
        if !is_ticket_valid(ticket, control_state, gate) {
            return None;
        }
        let unlocked_vault_epoch = gate.bump_vault_epoch();
        let live = gate.current_epochs();
        candidate_snap.dataset_epoch = live.dataset;
        candidate_snap.privacy_epoch = live.privacy;
        candidate_snap.vault_epoch = unlocked_vault_epoch;
        let rev = engine.commit_prebuilt_snapshot_locked(candidate_snap);
        control_state.set_lock_reason(VaultLockReason::InitialEntry);
        Some((unlocked_vault_epoch, rev))
    });

    let Some((unlocked_vault_epoch, committed_rev)) = published else {
        engine.force_lock_vault_session();
        return Ok(VaultAuthOutcome::SupersededByLock { persisted_init });
    };

    engine.finish_published_snapshot_wakeup(committed_rev);

    let published_ticket = VaultAuthTicket {
        accepted_vault_epoch: unlocked_vault_epoch,
        ..ticket
    };

    if !is_ticket_valid(published_ticket, control_state, gate) {
        engine.force_lock_vault_session();
        return Ok(VaultAuthOutcome::SupersededByLock { persisted_init });
    }

    fire_hook(VaultAuthStage::AfterPublishBeforeReply);

    if !is_ticket_valid(published_ticket, control_state, gate) {
        engine.force_lock_vault_session();
        return Ok(VaultAuthOutcome::SupersededByLock { persisted_init });
    }

    Ok(VaultAuthOutcome::Unlocked {
        vault_epoch: unlocked_vault_epoch,
        dataset_epoch: ticket.accepted_dataset_epoch,
    })
}

impl CoreEngineActor {
    /// Verifies the target policy's prerequisites and commits it on the single writer.
    ///
    /// `persist` runs after the accepted ticket was checked again following keyring access.
    pub fn change_vault_policy(
        &self,
        ticket: VaultAuthTicket,
        target: VaultUnlockPolicy,
        persist: impl FnOnce(VaultUnlockPolicy) -> Result<AppConfig, ClipboardXError> + Send + 'static,
    ) -> Result<VaultPolicyChangeOutcome, ClipboardXError> {
        let control_state = Arc::clone(&self.control_state);
        let gate = Arc::clone(self.snapshot.gate());
        self.exec_sized(std::mem::size_of::<VaultAuthTicket>(), move |engine| {
            let valid = || is_ticket_valid(ticket, &control_state, &gate);
            if ticket.origin != VaultAuthOrigin::ExplicitTrusted || !valid() {
                return Ok(VaultPolicyChangeOutcome::Superseded);
            }
            let vault = engine.vault().clone();
            let enable = target == VaultUnlockPolicy::TrustedDeviceNoPrompt;
            let was_unlocked = engine.is_vault_unlocked();
            let mut opened = false;
            let clear_cache = !enable
                && engine.config().local.vault_unlock_policy
                    == VaultUnlockPolicy::TrustedDeviceNoPrompt;
            if clear_cache && vault.exists() && !vault.has_passphrase_envelope() {
                return Err(ClipboardXError::config(
                    "set a vault passphrase before removing the trusted credential",
                ));
            }
            if enable && !was_unlocked {
                if !vault.try_unlock_cached()? {
                    return Ok(if valid() {
                        VaultPolicyChangeOutcome::CredentialUnavailable
                    } else {
                        VaultPolicyChangeOutcome::Superseded
                    });
                }
                opened = true;
            }

            // The validity check linearizes authorization against lock and session revocation.
            // Keep keyring and config IO outside the transition lock.
            let commit = || {
                if !gate.with_vault_transition_lock(valid) {
                    return Ok(None);
                }
                persist(target).map(Some)
            };
            let next_config = if (enable && was_unlocked) || clear_cache {
                vault.with_trusted_cache_change(enable, commit)
            } else {
                commit()
            };
            let next_config = match next_config {
                Ok(Some(config)) => config,
                Ok(None) => {
                    if opened {
                        engine.force_lock_vault_session();
                    }
                    return Ok(VaultPolicyChangeOutcome::Superseded);
                }
                Err(err) => {
                    if opened {
                        engine.force_lock_vault_session();
                    }
                    return Err(err);
                }
            };

            let expired = engine.adopt_vault_policy(&next_config);
            if opened || expired {
                engine.clear_vault_rows_cache();
                match engine.build_render_snapshot_without_storing() {
                    Ok((mut candidate, _)) => {
                        let revision = gate.with_vault_transition_lock(|| {
                            if !valid() {
                                return None;
                            }
                            candidate.vault_epoch = gate.bump_vault_epoch();
                            control_state.set_lock_reason(if expired {
                                VaultLockReason::IdleTimeout
                            } else {
                                VaultLockReason::InitialEntry
                            });
                            Some(engine.commit_prebuilt_snapshot_locked(candidate))
                        });
                        if let Some(revision) = revision {
                            engine.finish_published_snapshot_wakeup(revision);
                        } else {
                            engine.force_lock_vault_session();
                        }
                    }
                    Err(err) => {
                        engine.force_lock_vault_session();
                        tracing::warn!(error = %err, "failed to refresh snapshot after vault policy change");
                    }
                }
            }
            let live = gate.current_epochs();
            Ok(VaultPolicyChangeOutcome::Applied {
                dataset_epoch: live.dataset,
                vault_epoch: live.vault,
            })
        })
    }

    /// Captures the current monotonic lock generation, dataset epoch, and vault epoch bound to
    /// `origin` at UI or caller acceptance time.
    pub fn capture_vault_auth_ticket(&self, origin: VaultAuthOrigin) -> VaultAuthTicket {
        self.snapshot.gate().with_vault_transition_lock(|| {
            fence(Ordering::SeqCst);
            let epochs = self.snapshot.gate().current_epochs();
            let accepted_lock_gen = self.control_state.desired_lock_gen();
            VaultAuthTicket {
                origin,
                accepted_lock_gen,
                accepted_dataset_epoch: epochs.dataset,
                accepted_vault_epoch: epochs.vault,
            }
        })
    }

    /// Installs or clears a deterministic stage hook for guarded vault auth interleaving tests.
    pub fn set_vault_auth_stage_hook(&self, hook: Option<VaultAuthStageHook>) {
        if let Ok(mut slot) = self.vault_auth_hook.lock() {
            *slot = hook;
        }
    }

    /// Immediately revokes vault read authorization via `VaultEpoch` bump and records a
    /// coalesced manual lock-vault request without ever blocking on a saturated control channel.
    pub fn lock_vault_with_receipt(&self) -> VaultLockReceipt {
        self.lock_vault_with_reason_receipt(VaultLockReason::ManualUserLock)
    }

    /// Immediately revokes vault read authorization via `VaultEpoch` bump, stamps the authoritative
    /// [`VaultLockReason`], and records a coalesced lock-vault request inside the vault transition
    /// lock so every concurrent unlock publication and independent reader sees a strict total order.
    pub fn lock_vault_with_reason_receipt(&self, reason: VaultLockReason) -> VaultLockReceipt {
        let (is_closed, request_gen) = self.snapshot.gate().with_vault_transition_lock(|| {
            self.control_state.set_lock_reason(reason);
            self.snapshot.gate().bump_vault_epoch();
            fence(Ordering::SeqCst);
            if self.control_state.is_closed() {
                (true, 0)
            } else {
                (
                    false,
                    self.control_state.request_lock_vault_with_reason(reason),
                )
            }
        });
        if is_closed {
            return VaultLockReceipt::Closed {
                reason: actor_closed_error().to_string(),
            };
        }
        match self.control_tx.try_send(ControlCommand::LockVault) {
            Ok(()) => {
                if self.control_state.is_closed()
                    && self.control_state.applied_lock_gen() < request_gen
                {
                    VaultLockReceipt::Closed {
                        reason: actor_closed_error().to_string(),
                    }
                } else {
                    VaultLockReceipt::Accepted {
                        request_gen,
                        control_wakeup_queued: true,
                    }
                }
            }
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                if self.control_state.is_closed()
                    && self.control_state.applied_lock_gen() < request_gen
                {
                    VaultLockReceipt::Closed {
                        reason: actor_closed_error().to_string(),
                    }
                } else {
                    VaultLockReceipt::Accepted {
                        request_gen,
                        control_wakeup_queued: false,
                    }
                }
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                self.control_state.mark_closed();
                VaultLockReceipt::Closed {
                    reason: actor_closed_error().to_string(),
                }
            }
        }
    }

    /// Returns a lock-free snapshot of desired vs applied vault-lock generations, execution
    /// count, last error, and actor-closed status without sending any new control message.
    pub fn lock_vault_state(&self) -> VaultLockControlState {
        self.control_state.snapshot()
    }

    pub fn lock_vault(&self) -> Result<(), ClipboardXError> {
        self.lock_vault_with_reason(VaultLockReason::ManualUserLock)
    }

    pub fn lock_vault_with_reason(&self, reason: VaultLockReason) -> Result<(), ClipboardXError> {
        match self.lock_vault_with_reason_receipt(reason) {
            VaultLockReceipt::Accepted { .. } => Ok(()),
            VaultLockReceipt::Closed { .. } => Err(actor_closed_error()),
        }
    }

    /// Returns the authoritative current lock reason recorded on this actor.
    pub fn vault_lock_reason(&self) -> VaultLockReason {
        self.control_state.lock_reason()
    }

    /// Returns `true` only when passive UI refreshes may attempt silent trusted-device unlock.
    pub fn allows_auto_trusted_unlock(&self) -> bool {
        self.control_state.allows_auto_trusted_unlock()
    }

    pub fn reset_vault(&self) -> Result<(), ClipboardXError> {
        let _gen = self.snapshot.gate().with_vault_transition_lock(|| {
            self.snapshot.gate().bump_vault_epoch();
            self.control_state
                .request_lock_vault_with_reason(VaultLockReason::VaultReset)
        });
        self.exec(CoreEngine::reset_vault)
    }

    pub fn change_vault_passphrase(
        &self,
        current: &[u8],
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        let cur = Zeroizing::new(current.to_vec());
        let nxt = Zeroizing::new(next.to_vec());
        let bytes = 256usize
            .saturating_add(cur.capacity())
            .saturating_add(nxt.capacity());
        self.exec_sized(bytes, move |e| e.change_vault_passphrase(&cur, &nxt))
    }

    pub fn attach_vault_passphrase_while_unlocked(
        &self,
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        let ticket = self.capture_vault_auth_ticket(VaultAuthOrigin::AttachPassphrase);
        match self.attach_vault_passphrase_checked_with_ticket(ticket, next)? {
            VaultAuthOutcome::Unlocked { .. } => Ok(()),
            VaultAuthOutcome::NotUnlocked | VaultAuthOutcome::SupersededByLock { .. } => {
                Err(ClipboardXError::Storage(StorageError::VaultLocked))
            }
        }
    }

    pub fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
        self.exec(CoreEngine::enable_vault_trusted_while_unlocked)
    }

    pub fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError> {
        self.exec(CoreEngine::clear_vault_trusted_cache)
    }

    pub fn expire_vault_if_timed_out(&self) -> Result<bool, ClipboardXError> {
        let control_state = Arc::clone(&self.control_state);
        self.exec(move |engine| {
            let expired = engine.expire_vault_if_timed_out()?;
            if expired {
                let _gen =
                    control_state.request_lock_vault_with_reason(VaultLockReason::IdleTimeout);
            }
            Ok(expired)
        })
    }

    fn enqueue_guarded_vault_auth_with_ticket(
        &self,
        ticket: VaultAuthTicket,
        op_kind: VaultAuthOpKind,
        passphrase: Option<Zeroizing<Vec<u8>>>,
        cache_trusted: bool,
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        // Pre-admission gate: reject stale acceptance tickets before consuming queue slots,
        // touching OS keyrings, or running KDF work.
        if matches!(
            op_kind,
            VaultAuthOpKind::TrustedUnlock(VaultTrustedUnlockOrigin::AutoRefresh)
        ) && !self.control_state.allows_auto_trusted_unlock()
        {
            drop(passphrase);
            return Ok(immediate_outcome_receiver(VaultAuthOutcome::NotUnlocked));
        }

        if !is_ticket_valid(ticket, &self.control_state, self.snapshot.gate()) {
            drop(passphrase);
            return Ok(immediate_outcome_receiver(
                VaultAuthOutcome::SupersededByLock {
                    persisted_init: false,
                },
            ));
        }

        let (reply_tx, reply_rx) = bounded(1);
        let control_state = Arc::clone(&self.control_state);
        let gate = Arc::clone(self.snapshot.gate());
        let stage_hook = self.vault_auth_hook.lock().ok().and_then(|s| s.clone());
        let secret_bytes = passphrase.as_ref().map_or(0, |s| s.len());
        let estimated_bytes = secret_bytes.saturating_add(512);
        let cancel_gen = self.accounting.current_cancel_generation();

        let envelope = WorkEnvelope {
            class: EngineTaskClass::InteractiveWrite,
            estimated_bytes,
            cancel_gen,
            task: Box::new(move |engine, reservation| {
                let res = execute_guarded_vault_auth(
                    engine,
                    GuardedAuthRequest {
                        ticket,
                        control_state: &control_state,
                        gate: &gate,
                        stage_hook: stage_hook.as_ref(),
                        op_kind,
                        passphrase,
                        cache_trusted,
                    },
                );
                if reservation.reply(reply_tx, res).is_err() {
                    tracing::debug!("vault auth caller dropped before receiving guarded outcome");
                }
            }),
        };

        self.accounting
            .try_enqueue(&self.work_tx, envelope)
            .map_err(crate::actor::enqueue_reject_to_error)?;
        Ok(reply_rx)
    }

    /// Non-blocking submission of a ticket-bound trusted-device unlock attempt.
    pub fn submit_try_unlock_vault_trusted_with_ticket(
        &self,
        ticket: VaultAuthTicket,
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        let origin = ticket
            .origin
            .trusted_origin()
            .unwrap_or(VaultTrustedUnlockOrigin::AutoRefresh);
        self.enqueue_guarded_vault_auth_with_ticket(
            ticket,
            VaultAuthOpKind::TrustedUnlock(origin),
            None,
            false,
        )
    }

    /// Non-blocking submission of a ticket-bound passphrase unlock request.
    pub fn submit_unlock_vault_with_passphrase_with_ticket(
        &self,
        ticket: VaultAuthTicket,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        let secret = Zeroizing::new(passphrase.to_vec());
        self.enqueue_guarded_vault_auth_with_ticket(
            ticket,
            VaultAuthOpKind::PassphraseUnlock,
            Some(secret),
            cache_trusted,
        )
    }

    /// Non-blocking submission of a ticket-bound vault initialization request.
    pub fn submit_init_vault_with_passphrase_with_ticket(
        &self,
        ticket: VaultAuthTicket,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        let secret = Zeroizing::new(passphrase.to_vec());
        self.enqueue_guarded_vault_auth_with_ticket(
            ticket,
            VaultAuthOpKind::PassphraseInit,
            Some(secret),
            cache_trusted,
        )
    }

    /// Non-blocking submission of a ticket-bound passphrase attachment on an already-unlocked
    /// trusted vault.
    pub fn submit_attach_vault_passphrase_with_ticket(
        &self,
        ticket: VaultAuthTicket,
        passphrase: &[u8],
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        let secret = Zeroizing::new(passphrase.to_vec());
        self.enqueue_guarded_vault_auth_with_ticket(
            ticket,
            VaultAuthOpKind::AttachPassphrase,
            Some(secret),
            false,
        )
    }

    /// Executes a ticket-bound trusted-device unlock and returns its explicit outcome.
    pub fn try_unlock_vault_trusted_checked_with_ticket(
        &self,
        ticket: VaultAuthTicket,
    ) -> Result<VaultAuthOutcome, ClipboardXError> {
        let rx = self.submit_try_unlock_vault_trusted_with_ticket(ticket)?;
        rx.recv()
            .unwrap_or_else(|_| Err(crate::actor::actor_closed_error()))
    }

    /// Executes a ticket-bound passphrase unlock and returns its explicit outcome.
    pub fn unlock_vault_with_passphrase_checked_with_ticket(
        &self,
        ticket: VaultAuthTicket,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<VaultAuthOutcome, ClipboardXError> {
        let rx = self.submit_unlock_vault_with_passphrase_with_ticket(
            ticket,
            passphrase,
            cache_trusted,
        )?;
        rx.recv()
            .unwrap_or_else(|_| Err(crate::actor::actor_closed_error()))
    }

    /// Executes a ticket-bound vault initialization and returns its explicit outcome.
    pub fn init_vault_with_passphrase_checked_with_ticket(
        &self,
        ticket: VaultAuthTicket,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<VaultAuthOutcome, ClipboardXError> {
        let rx =
            self.submit_init_vault_with_passphrase_with_ticket(ticket, passphrase, cache_trusted)?;
        rx.recv()
            .unwrap_or_else(|_| Err(crate::actor::actor_closed_error()))
    }

    /// Executes a ticket-bound passphrase attachment on an already-unlocked trusted vault and
    /// returns its explicit outcome.
    pub fn attach_vault_passphrase_checked_with_ticket(
        &self,
        ticket: VaultAuthTicket,
        passphrase: &[u8],
    ) -> Result<VaultAuthOutcome, ClipboardXError> {
        let rx = self.submit_attach_vault_passphrase_with_ticket(ticket, passphrase)?;
        rx.recv()
            .unwrap_or_else(|_| Err(crate::actor::actor_closed_error()))
    }

    /// Non-blocking submission of a generation-guarded trusted-device unlock attempt tagged with
    /// its trigger `origin`, capturing an acceptance ticket immediately on the caller thread.
    pub fn submit_try_unlock_vault_trusted(
        &self,
        origin: VaultTrustedUnlockOrigin,
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        let auth_origin = match origin {
            VaultTrustedUnlockOrigin::AutoRefresh => VaultAuthOrigin::AutoTrustedRefresh,
            VaultTrustedUnlockOrigin::ExplicitUser => VaultAuthOrigin::ExplicitTrusted,
        };
        let ticket = self.capture_vault_auth_ticket(auth_origin);
        self.submit_try_unlock_vault_trusted_with_ticket(ticket)
    }

    /// Non-blocking submission of a generation-guarded passphrase unlock request.
    pub fn submit_unlock_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        let ticket = self.capture_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        self.submit_unlock_vault_with_passphrase_with_ticket(ticket, passphrase, cache_trusted)
    }

    /// Non-blocking submission of a generation-guarded vault initialization request.
    pub fn submit_init_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<Receiver<Result<VaultAuthOutcome, ClipboardXError>>, ClipboardXError> {
        let ticket = self.capture_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        self.submit_init_vault_with_passphrase_with_ticket(ticket, passphrase, cache_trusted)
    }

    /// Executes a generation-guarded trusted-device unlock and returns its explicit outcome.
    pub fn try_unlock_vault_trusted_checked(
        &self,
        origin: VaultTrustedUnlockOrigin,
    ) -> Result<VaultAuthOutcome, ClipboardXError> {
        let rx = self.submit_try_unlock_vault_trusted(origin)?;
        rx.recv()
            .unwrap_or_else(|_| Err(crate::actor::actor_closed_error()))
    }

    /// Executes a generation-guarded passphrase unlock and returns its explicit outcome.
    pub fn unlock_vault_with_passphrase_checked(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<VaultAuthOutcome, ClipboardXError> {
        let rx = self.submit_unlock_vault_with_passphrase(passphrase, cache_trusted)?;
        rx.recv()
            .unwrap_or_else(|_| Err(crate::actor::actor_closed_error()))
    }

    /// Executes a generation-guarded vault initialization and returns its explicit outcome.
    pub fn init_vault_with_passphrase_checked(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<VaultAuthOutcome, ClipboardXError> {
        let rx = self.submit_init_vault_with_passphrase(passphrase, cache_trusted)?;
        rx.recv()
            .unwrap_or_else(|_| Err(crate::actor::actor_closed_error()))
    }

    /// Generation-guarded silent trusted unlock; returns `Ok(false)` if suppressed or superseded.
    pub fn try_unlock_vault_trusted(&self) -> Result<bool, ClipboardXError> {
        match self.try_unlock_vault_trusted_checked(VaultTrustedUnlockOrigin::AutoRefresh)? {
            VaultAuthOutcome::Unlocked { .. } => Ok(true),
            VaultAuthOutcome::NotUnlocked | VaultAuthOutcome::SupersededByLock { .. } => Ok(false),
        }
    }

    /// Generation-guarded vault initialization; returns `Err(VaultLocked)` if superseded by a lock.
    pub fn init_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        match self.init_vault_with_passphrase_checked(passphrase, cache_trusted)? {
            VaultAuthOutcome::Unlocked { .. } => Ok(()),
            VaultAuthOutcome::NotUnlocked | VaultAuthOutcome::SupersededByLock { .. } => {
                Err(ClipboardXError::Storage(StorageError::VaultLocked))
            }
        }
    }

    /// Generation-guarded passphrase unlock; returns `Err(VaultLocked)` if superseded by a newer
    /// lock, reset, or dataset switch.
    pub fn unlock_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        match self.unlock_vault_with_passphrase_checked(passphrase, cache_trusted)? {
            VaultAuthOutcome::Unlocked { .. } => Ok(()),
            VaultAuthOutcome::NotUnlocked | VaultAuthOutcome::SupersededByLock { .. } => {
                Err(ClipboardXError::Storage(StorageError::VaultLocked))
            }
        }
    }
}
