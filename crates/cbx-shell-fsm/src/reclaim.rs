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

/// Returns `true` when a main-thread wakeup should reset the standby idle reclamation timer.
///
/// Background runtime wakeups (clipboard capture, storage publish, OCR completion) only need the
/// UI loop to drain queued events and must never clear `quiet_idle_since`; only explicit user
/// interaction with the UI or capsule resets the idle clock.
pub const fn should_reset_idle_reclaim_on_wakeup(is_user_interaction: bool) -> bool {
    is_user_interaction
}

/// Inputs deciding whether an ephemeral `--ui-worker` may safely exit and hand standby duties
/// back to the resident zero-GPU thin daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EphemeralWorkerStandbyExitInput {
    pub is_ephemeral_ui_worker: bool,
    pub warm_standby_secs: u64,
    pub quiet_idle_secs: u64,
    pub supports_native_standby_capsule: bool,
    pub idle_reclaim_tier: IdleReclaimTier,
    pub is_quiet_standby: bool,
    pub main_window_exists: bool,
    pub main_window_hidden: bool,
    pub in_quiet_capsule_standby: bool,
    pub main_window_opening: bool,
    pub has_pin_stickers: bool,
    pub has_color_loupe: bool,
    pub has_active_modal_dialog: bool,
    pub has_active_download: bool,
    pub has_in_flight_ocr: bool,
    pub has_in_flight_sync: bool,
    pub has_native_drag: bool,
    pub has_ready_update: bool,
    pub has_active_paste_queue: bool,
    pub has_active_external_editor: bool,
}

/// Evaluates whether an ephemeral `--ui-worker` process can exit back to the resident thin daemon.
///
/// - Platforms with `warm_standby_secs == 0` (Linux) exit immediately once the main panel is
///   hidden or closed and no auxiliary windows, downloads, OCR, sync, drag, staged update, or
///   active sequential paste queue work is pending.
/// - Platforms with `warm_standby_secs > 0` (macOS) stay warm during `< warm_standby_secs`
///   standby for instant re-summoning, then hand off to the resident daemon (including the native
///   zero-GPU edge capsule when docked) once `quiet_idle_secs >= warm_standby_secs` or upon
///   entering [`IdleReclaimTier::DeepReclaimed`].
pub const fn should_exit_ephemeral_ui_worker_on_standby(
    input: EphemeralWorkerStandbyExitInput,
) -> bool {
    if !input.is_ephemeral_ui_worker
        || input.main_window_opening
        || input.has_pin_stickers
        || input.has_color_loupe
        || input.has_active_modal_dialog
        || input.has_active_download
        || input.has_in_flight_ocr
        || input.has_in_flight_sync
        || input.has_native_drag
        || input.has_ready_update
        || input.has_active_paste_queue
        || input.has_active_external_editor
    {
        return false;
    }

    let hidden_or_absent = !input.main_window_exists || input.main_window_hidden;
    if input.warm_standby_secs == 0 {
        return hidden_or_absent;
    }

    let warm_grace_elapsed = input.quiet_idle_secs >= input.warm_standby_secs
        || matches!(input.idle_reclaim_tier, IdleReclaimTier::DeepReclaimed);
    if !input.is_quiet_standby || !warm_grace_elapsed {
        return false;
    }

    hidden_or_absent || (input.supports_native_standby_capsule && input.in_quiet_capsule_standby)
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
        assert!(!should_reset_idle_reclaim_on_wakeup(false));
        assert!(should_reset_idle_reclaim_on_wakeup(true));
    }

    #[test]
    fn counterexample_macos_ephemeral_worker_stays_warm_before_deep_idle_and_exits_with_native_capsule()
     {
        let base_mac = EphemeralWorkerStandbyExitInput {
            is_ephemeral_ui_worker: true,
            warm_standby_secs: 20,
            quiet_idle_secs: 10,
            supports_native_standby_capsule: true,
            idle_reclaim_tier: IdleReclaimTier::LightReclaimed,
            is_quiet_standby: true,
            main_window_exists: true,
            main_window_hidden: false,
            in_quiet_capsule_standby: true,
            main_window_opening: false,
            has_pin_stickers: false,
            has_color_loupe: false,
            has_active_modal_dialog: false,
            has_active_download: false,
            has_in_flight_ocr: false,
            has_in_flight_sync: false,
            has_native_drag: false,
            has_ready_update: false,
            has_active_paste_queue: false,
            has_active_external_editor: false,
        };

        // Warm 0..20s window keeps the GPUI worker alive for instant morphing.
        assert!(!should_exit_ephemeral_ui_worker_on_standby(base_mac));

        // Upon reaching warm_standby_secs (20s), quiet docked capsule hands off and exits even
        // before 60s DeepReclaimed.
        let warm_elapsed_capsule = EphemeralWorkerStandbyExitInput {
            quiet_idle_secs: 20,
            ..base_mac
        };
        assert!(should_exit_ephemeral_ui_worker_on_standby(
            warm_elapsed_capsule
        ));

        // Upon reaching 60s DeepReclaimed, quiet docked capsule also exits cleanly.
        let deep_capsule = EphemeralWorkerStandbyExitInput {
            idle_reclaim_tier: IdleReclaimTier::DeepReclaimed,
            ..base_mac
        };
        assert!(should_exit_ephemeral_ui_worker_on_standby(deep_capsule));

        // Hidden AutoHide panel at 60s DeepReclaimed also exits cleanly.
        let deep_autohide = EphemeralWorkerStandbyExitInput {
            idle_reclaim_tier: IdleReclaimTier::DeepReclaimed,
            main_window_hidden: true,
            in_quiet_capsule_standby: false,
            ..base_mac
        };
        assert!(should_exit_ephemeral_ui_worker_on_standby(deep_autohide));

        // Without native standby capsule support, a visible GPUI capsule must not exit.
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                supports_native_standby_capsule: false,
                ..deep_capsule
            }
        ));

        // Active pin stickers or downloads always block worker exit.
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_pin_stickers: true,
                ..deep_capsule
            }
        ));
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_active_download: true,
                ..deep_autohide
            }
        ));
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_in_flight_ocr: true,
                ..deep_autohide
            }
        ));
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_in_flight_sync: true,
                ..deep_autohide
            }
        ));
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_native_drag: true,
                ..deep_autohide
            }
        ));
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_ready_update: true,
                ..deep_autohide
            }
        ));
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_active_paste_queue: true,
                ..deep_autohide
            }
        ));
        assert!(!should_exit_ephemeral_ui_worker_on_standby(
            EphemeralWorkerStandbyExitInput {
                has_active_external_editor: true,
                ..deep_autohide
            }
        ));

        // Linux (warm_standby_secs == 0) keeps immediate exit upon panel hide.
        let linux_hidden = EphemeralWorkerStandbyExitInput {
            warm_standby_secs: 0,
            supports_native_standby_capsule: false,
            idle_reclaim_tier: IdleReclaimTier::Active,
            is_quiet_standby: false,
            main_window_hidden: true,
            in_quiet_capsule_standby: false,
            ..base_mac
        };
        assert!(should_exit_ephemeral_ui_worker_on_standby(linux_hidden));
    }

    #[test]
    fn property_ephemeral_worker_exit_never_kills_active_windows_or_downloads() {
        for is_worker in [false, true] {
            for warm_secs in [0_u64, 20] {
                for quiet_secs in [0_u64, 19, 20] {
                    for native_capsule in [false, true] {
                        for tier in [
                            IdleReclaimTier::Active,
                            IdleReclaimTier::LightReclaimed,
                            IdleReclaimTier::DeepReclaimed,
                        ] {
                            for quiet in [false, true] {
                                for hidden in [false, true] {
                                    for in_capsule in [false, true] {
                                        for blocker_bit in 0u8..=11 {
                                            let input = EphemeralWorkerStandbyExitInput {
                                                is_ephemeral_ui_worker: is_worker,
                                                warm_standby_secs: warm_secs,
                                                quiet_idle_secs: quiet_secs,
                                                supports_native_standby_capsule: native_capsule,
                                                idle_reclaim_tier: tier,
                                                is_quiet_standby: quiet,
                                                main_window_exists: true,
                                                main_window_hidden: hidden,
                                                in_quiet_capsule_standby: in_capsule,
                                                main_window_opening: blocker_bit == 1,
                                                has_pin_stickers: blocker_bit == 2,
                                                has_color_loupe: blocker_bit == 3,
                                                has_active_modal_dialog: blocker_bit == 4,
                                                has_active_download: blocker_bit == 5,
                                                has_in_flight_ocr: blocker_bit == 6,
                                                has_in_flight_sync: blocker_bit == 7,
                                                has_native_drag: blocker_bit == 8,
                                                has_ready_update: blocker_bit == 9,
                                                has_active_paste_queue: blocker_bit == 10,
                                                has_active_external_editor: blocker_bit == 11,
                                            };
                                            let blocked = blocker_bit != 0;
                                            let warm_elapsed = quiet_secs >= warm_secs
                                                || tier == IdleReclaimTier::DeepReclaimed;
                                            let expected = is_worker
                                                && !blocked
                                                && if warm_secs == 0 {
                                                    hidden
                                                } else {
                                                    quiet
                                                        && warm_elapsed
                                                        && (hidden
                                                            || (native_capsule && in_capsule))
                                                };
                                            assert_eq!(
                                                should_exit_ephemeral_ui_worker_on_standby(input),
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
