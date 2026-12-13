//! Pure standby memory reclamation policies governing idle-timer starvation guards,
//! deferred hidden-window GPU teardown, and background standby allocator trims.

use std::time::Duration;

use cbx_model::WindowBlurBehavior;

use crate::policy::IdleReclaimTier;

/// Delay (milliseconds) after calling `window.remove_window()` during deep idle teardown before
/// running the post-teardown allocator and working-set trim.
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

/// Inputs deciding whether 60s deep standby should tear down an already-hidden resident main
/// window to reclaim GPU surfaces (`CAMetalLayer` drawables, `MetalAtlas`, renderer buffers)
/// while keeping `< 60s` re-opens instantaneous and preserving docked capsules and active edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeepIdleWindowTeardownInput {
    pub prefers_deep_idle_hidden_window_teardown: bool,
    pub blur_behavior: WindowBlurBehavior,
    pub main_window_exists: bool,
    pub main_window_hidden: bool,
    pub main_window_opening: bool,
    pub on_settings: bool,
    pub blur_exempt: bool,
    pub has_active_modal_dialog: bool,
}

/// Evaluates whether 60s deep standby may safely close the hidden main window so the OS reclaims
/// resident GPU swapchains and sprite atlases until the next explicit summon.
pub const fn should_teardown_hidden_main_window_on_deep_idle(
    input: DeepIdleWindowTeardownInput,
) -> bool {
    input.prefers_deep_idle_hidden_window_teardown
        && matches!(input.blur_behavior, WindowBlurBehavior::AutoHide)
        && input.main_window_exists
        && input.main_window_hidden
        && !input.main_window_opening
        && !input.on_settings
        && !input.blur_exempt
        && !input.has_active_modal_dialog
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_background_copy_in_quiet_standby_never_starves_deep_idle_reclaim() {
        assert!(!should_reset_idle_reclaim_on_history_change(true));
        assert!(should_reset_idle_reclaim_on_history_change(false));
    }

    #[test]
    fn counterexample_macos_autohide_deep_idle_tears_down_hidden_window_but_preserves_capsule_and_edits()
     {
        let mac_hidden_autohide = DeepIdleWindowTeardownInput {
            prefers_deep_idle_hidden_window_teardown: true,
            blur_behavior: WindowBlurBehavior::AutoHide,
            main_window_exists: true,
            main_window_hidden: true,
            main_window_opening: false,
            on_settings: false,
            blur_exempt: false,
            has_active_modal_dialog: false,
        };
        assert!(should_teardown_hidden_main_window_on_deep_idle(
            mac_hidden_autohide
        ));

        // Docked capsule mode keeps the mini-capsule window alive even when temporarily hidden
        // for a fullscreen app so exiting fullscreen never flickers.
        assert!(!should_teardown_hidden_main_window_on_deep_idle(
            DeepIdleWindowTeardownInput {
                blur_behavior: WindowBlurBehavior::DockRightCapsule,
                ..mac_hidden_autohide
            }
        ));

        // Active Settings, blur-exempt inline editing, modal dialogs, or opening windows must
        // never be torn down.
        assert!(!should_teardown_hidden_main_window_on_deep_idle(
            DeepIdleWindowTeardownInput {
                on_settings: true,
                ..mac_hidden_autohide
            }
        ));
        assert!(!should_teardown_hidden_main_window_on_deep_idle(
            DeepIdleWindowTeardownInput {
                blur_exempt: true,
                ..mac_hidden_autohide
            }
        ));
        assert!(!should_teardown_hidden_main_window_on_deep_idle(
            DeepIdleWindowTeardownInput {
                has_active_modal_dialog: true,
                ..mac_hidden_autohide
            }
        ));
        assert!(!should_teardown_hidden_main_window_on_deep_idle(
            DeepIdleWindowTeardownInput {
                main_window_opening: true,
                ..mac_hidden_autohide
            }
        ));
        assert!(!should_teardown_hidden_main_window_on_deep_idle(
            DeepIdleWindowTeardownInput {
                prefers_deep_idle_hidden_window_teardown: false,
                ..mac_hidden_autohide
            }
        ));
    }

    #[test]
    fn property_deep_idle_window_teardown_holds_if_and_only_if_all_safety_guards_pass() {
        for prefers in [false, true] {
            for blur_behavior in [
                WindowBlurBehavior::AutoHide,
                WindowBlurBehavior::DockRightCapsule,
            ] {
                for exists in [false, true] {
                    for hidden in [false, true] {
                        for opening in [false, true] {
                            for on_settings in [false, true] {
                                for blur_exempt in [false, true] {
                                    for modal in [false, true] {
                                        let input = DeepIdleWindowTeardownInput {
                                            prefers_deep_idle_hidden_window_teardown: prefers,
                                            blur_behavior,
                                            main_window_exists: exists,
                                            main_window_hidden: hidden,
                                            main_window_opening: opening,
                                            on_settings,
                                            blur_exempt,
                                            has_active_modal_dialog: modal,
                                        };
                                        let expected = prefers
                                            && blur_behavior == WindowBlurBehavior::AutoHide
                                            && exists
                                            && hidden
                                            && !opening
                                            && !on_settings
                                            && !blur_exempt
                                            && !modal;
                                        assert_eq!(
                                            should_teardown_hidden_main_window_on_deep_idle(input),
                                            expected
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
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
