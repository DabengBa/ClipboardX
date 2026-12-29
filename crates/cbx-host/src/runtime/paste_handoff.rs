//! Binds a deferred clipboard paste to the request, session and target that prepared it.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use cbx_domain::{ForegroundWindowToken, PlatformError};
use cbx_ipc::host::PasteHandoff;

use super::AppRuntime;
use super::components::PendingAutoPaste;
use super::paste_executor::PasteSessionGuard;

pub(super) fn take_pending_paste(
    pending: &mut Option<PendingAutoPaste>,
    handoff: PasteHandoff,
) -> Option<PendingAutoPaste> {
    if pending
        .as_ref()
        .is_some_and(|entry| entry.handoff == handoff)
    {
        pending.take()
    } else {
        None
    }
}

pub(super) fn matches_handoff_target(
    pending: &PendingAutoPaste,
    target: Option<ForegroundWindowToken>,
) -> bool {
    pending.handoff.target == target
}

impl AppRuntime {
    /// Records the input session the shell is running so queued pastes can tell whether the
    /// panel was summoned again before they inject.
    pub fn publish_input_session(&self, session: u64) {
        self.ui.input_session.store(session, Ordering::Release);
    }

    pub fn pending_paste_handoff(&self) -> PasteHandoff {
        let session = self.ui.input_session.load(Ordering::Acquire);
        let state = self.ui.auto_paste.current.lock().ok();
        state
            .as_deref()
            .and_then(|state| state.pending.as_ref())
            .filter(|entry| entry.handoff.session == session)
            .map_or_else(
                || PasteHandoff {
                    session,
                    watermark: state.as_deref().map_or(0, |state| state.watermark),
                    ..PasteHandoff::default()
                },
                |entry| entry.handoff,
            )
    }

    /// Drops the queued paste only if this callback owns it.
    pub fn discard_pending_auto_paste(&self, handoff: PasteHandoff) {
        if let Ok(mut guard) = self.ui.auto_paste.current.lock() {
            take_pending_paste(&mut guard.pending, handoff);
        }
    }

    /// Enqueues Stage-2 background foreground verification and native paste injection onto the
    /// serial [`PasteExecutor`] after the UI thread restored focus for input `session`.
    pub fn dispatch_pending_auto_paste(
        &self,
        handoff: PasteHandoff,
        target: Option<ForegroundWindowToken>,
    ) {
        let pending = self
            .ui
            .auto_paste
            .current
            .lock()
            .ok()
            .and_then(|mut guard| take_pending_paste(&mut guard.pending, handoff));
        if let Some(pending) = pending.filter(|pending| matches_handoff_target(pending, target)) {
            let guard = self.paste_guard(handoff);
            self.dispatch
                .dispatch_auto_paste(pending.handoff.target, pending.label, guard);
        }
    }

    pub(super) fn paste_guard(&self, handoff: PasteHandoff) -> PasteSessionGuard {
        PasteSessionGuard {
            current: Arc::clone(&self.ui.input_session),
            requested: handoff.session,
            owner: Arc::clone(&self.ui.auto_paste),
            watermark: handoff.watermark,
        }
    }

    pub(super) fn reserve_paste(
        &self,
        origin: PasteHandoff,
    ) -> Result<PasteHandoff, PlatformError> {
        let mut state = self
            .ui
            .auto_paste
            .current
            .lock()
            .map_err(|_| superseded_paste())?;
        if self.ui.input_session.load(Ordering::Acquire) != origin.session
            || state.watermark != origin.watermark
        {
            return Err(superseded_paste());
        }
        state.watermark = state.watermark.wrapping_add(1);
        state.pending = None;
        state.clipboard_sequence = None;
        Ok(PasteHandoff {
            session: origin.session,
            watermark: state.watermark,
            ..PasteHandoff::default()
        })
    }

    pub(super) fn write_for_paste_handoff(
        &self,
        origin: PasteHandoff,
        write: impl FnOnce() -> Result<(), PlatformError>,
    ) -> Result<PasteHandoff, PlatformError> {
        let handoff = self.reserve_paste(origin)?;
        let watermark = handoff.watermark;
        let _transfer = self.ui.auto_paste.transfer.try_lock().map_err(|_| {
            PlatformError::input_simulation("a clipboard transfer is already in progress")
        })?;
        if self.ui.input_session.load(Ordering::Acquire) != origin.session
            || self
                .ui
                .auto_paste
                .current
                .lock()
                .map_err(|_| superseded_paste())?
                .watermark
                != watermark
        {
            return Err(superseded_paste());
        }
        write()?;
        let sequence = self.platform.clipboard.sequence_number();
        let mut state = self
            .ui
            .auto_paste
            .current
            .lock()
            .map_err(|_| superseded_paste())?;
        if state.watermark == watermark {
            state.clipboard_sequence = sequence;
        }
        Ok(handoff)
    }

    pub(super) fn queue_auto_paste(
        &self,
        origin: PasteHandoff,
        target: Option<ForegroundWindowToken>,
        label: &'static str,
    ) -> bool {
        let Ok(mut state) = self.ui.auto_paste.current.lock() else {
            return false;
        };
        if self.ui.input_session.load(Ordering::Acquire) != origin.session
            || state.watermark != origin.watermark
            || state.pending.is_some()
        {
            return false;
        }
        state.pending = Some(PendingAutoPaste {
            handoff: PasteHandoff {
                request: Some(origin.watermark),
                target,
                ..origin
            },
            label,
        });
        true
    }
}

pub(super) fn superseded_paste() -> PlatformError {
    PlatformError::input_simulation("paste superseded by a newer input action")
}
