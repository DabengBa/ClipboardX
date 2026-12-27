//! Pure standby memory reclamation policies governing idle-timer starvation guards,
//! deferred hidden-window GPU teardown, and background standby allocator trims.

use std::time::Duration;

use crate::policy::IdleReclaimTier;

/// Delay (milliseconds) after calling `window.remove_window()` during deep idle teardown before
/// running the post-teardown allocator release.
///
/// Allows asynchronous native window teardown (such as AppKit's foreground `close` + `autorelease`
/// drain that releases `CAMetalLayer`, `MetalRenderer`, and `MetalAtlas`) to finish deallocating
/// before the allocator purges freed pages back to the OS kernel.
pub const DEEP_IDLE_POST_TEARDOWN_TRIM_DELAY_MS: u64 = 250;

/// Cooldown (seconds) between incremental background storage/allocator trims while remaining in
/// [`IdleReclaimTier::DeepReclaimed`] as background clipboard captures arrive.
pub const STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS: u64 = 60;

/// Returns `true` when an incoming clipboard history update should reset the UI idle reclamation
/// timer.
///
/// While resting quietly in standby (hidden tray window or quiet docked capsule), background
/// clipboard captures must never reset `quiet_idle_since`; otherwise continuous copying in other
/// apps starves the 10s light and 60s deep reclamation tiers indefinitely.
pub const fn should_reset_idle_reclaim_on_history_change(is_quiet_standby: bool) -> bool {
    !is_quiet_standby
}

/// Returns `true` when a main-thread wakeup should reset the standby idle reclamation timer.
///
/// Background runtime wakeups (clipboard capture, storage publish, OCR completion) only need the
/// UI loop to drain queued events and must never clear `quiet_idle_since`; only explicit user
/// interaction with the UI or capsule resets the idle clock.
pub const fn should_reset_idle_reclaim_on_wakeup(is_user_interaction: bool) -> bool {
    is_user_interaction
}

/// Returns `true` when a process already in [`IdleReclaimTier::DeepReclaimed`] has accumulated
/// background clipboard activity for at least [`STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS`] and should
/// run an incremental storage + allocator cache trim.
pub fn should_run_standby_background_trim(
    tier: IdleReclaimTier,
    dirty_elapsed: Option<Duration>,
) -> bool {
    tier == IdleReclaimTier::DeepReclaimed
        && dirty_elapsed.is_some_and(|elapsed| {
            elapsed >= Duration::from_secs(STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS)
        })
}

/// What the current standby operation can safely do with rendered resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandbyReclaim {
    /// An active interaction or surface owns resources that the shell shares.
    Defer,
    /// Release shared caches without closing a window the user still expects.
    CachesOnly,
    /// Release shared caches and close a hidden, disposable history window.
    CloseHiddenPanel,
}

/// The role of the main window during quiet standby.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandbyPanel {
    Absent,
    HiddenAutoHide,
    RetainedCapsule,
}

/// Chooses which resources to release without using an OS or renderer distinction.
pub const fn standby_reclaim(panel: StandbyPanel, has_protected_resources: bool) -> StandbyReclaim {
    if has_protected_resources {
        StandbyReclaim::Defer
    } else {
        match panel {
            StandbyPanel::HiddenAutoHide => StandbyReclaim::CloseHiddenPanel,
            StandbyPanel::Absent | StandbyPanel::RetainedCapsule => StandbyReclaim::CachesOnly,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_background_copy_in_quiet_standby_never_starves_deep_idle_reclaim() {
        assert!(!should_reset_idle_reclaim_on_history_change(true));
        assert!(should_reset_idle_reclaim_on_history_change(false));
        assert!(!should_reset_idle_reclaim_on_wakeup(false));
        assert!(should_reset_idle_reclaim_on_wakeup(true));
    }

    #[test]
    fn counterexample_standby_closes_only_the_disposable_hidden_main_window() {
        assert_eq!(
            standby_reclaim(StandbyPanel::HiddenAutoHide, false),
            StandbyReclaim::CloseHiddenPanel
        );
        for panel in [StandbyPanel::Absent, StandbyPanel::RetainedCapsule] {
            assert_eq!(standby_reclaim(panel, false), StandbyReclaim::CachesOnly);
        }
        for panel in [
            StandbyPanel::Absent,
            StandbyPanel::HiddenAutoHide,
            StandbyPanel::RetainedCapsule,
        ] {
            assert_eq!(standby_reclaim(panel, true), StandbyReclaim::Defer);
        }
    }

    #[test]
    fn property_standby_background_trim_triggers_only_in_deep_reclaimed_after_cooldown() {
        for tier in [
            IdleReclaimTier::Active,
            IdleReclaimTier::LightReclaimed,
            IdleReclaimTier::DeepReclaimed,
        ] {
            assert!(!should_run_standby_background_trim(tier, None));
            for secs in [0_u64, 1, 30, 59, 60, 61, 300] {
                let expected = tier == IdleReclaimTier::DeepReclaimed
                    && secs >= STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS;
                assert_eq!(
                    should_run_standby_background_trim(tier, Some(Duration::from_secs(secs))),
                    expected
                );
            }
        }
    }
}
