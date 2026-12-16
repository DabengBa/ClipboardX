//! Pure-functional dismissal rules for custom tray menus and standalone external context menus.

use std::time::Duration;

/// Grace period (milliseconds) before outside mouse clicks dismiss a freshly opened popup menu.
pub const TRAY_MENU_OUTSIDE_CLICK_GRACE_MS: u64 = 80;

/// Grace period (milliseconds) before focus-loss polling dismisses a freshly opened popup menu
/// while the OS settles foreground activation.
pub const TRAY_MENU_FOCUS_BLUR_GRACE_MS: u64 = 220;

fn is_outside_menu_press(elapsed: Duration, pressed: bool, cursor_over: Option<bool>) -> bool {
    elapsed >= Duration::from_millis(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS)
        && pressed
        && cursor_over == Some(false)
}

/// Evaluates whether the custom tray context menu should close based on outside clicks and focus.
pub fn should_close_tray_menu(
    elapsed: Duration,
    strict_os_foreground_focus: bool,
    os_fg: bool,
    window_active: bool,
    mouse_just_pressed: bool,
    cursor_over_tray: Option<bool>,
) -> bool {
    if is_outside_menu_press(elapsed, mouse_just_pressed, cursor_over_tray) {
        return true;
    }
    if elapsed < Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS) {
        return false;
    }
    if strict_os_foreground_focus {
        !os_fg || !window_active
    } else {
        !window_active
    }
}

/// Inputs governing whether the standalone slim-mode external context menu should close on a
/// focus-polling tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalContextMenuCloseInput {
    pub elapsed: Duration,
    pub non_activating: bool,
    pub transient_target_alive: bool,
    pub strict_os_fg: bool,
    pub os_fg: bool,
    pub popup_active: bool,
    pub main_active: bool,
    pub mouse_just_pressed: bool,
    pub cursor_over_popup: Option<bool>,
}

/// Evaluates whether the standalone external context-menu popup should dismiss on the current tick.
///
/// Key invariants across Windows, macOS (`NonactivatingPanel`), and Linux:
/// 1. Outside clicks only dismiss after [`TRAY_MENU_OUTSIDE_CLICK_GRACE_MS`] so the opening
///    right-click release/bounce never kills a freshly opened menu.
/// 2. In `non_activating` mode (passive overlay or hover-expanded capsule), dismissal occurs only
///    on outside clicks or when focus moves to a *different* external application (`!os_fg &&
///    !transient_target_alive`)—never when ClipboardX itself holds foreground.
/// 3. In activating mode, the companion main panel stays open right beside the popup; keeping
///    either the popup or the main panel active while our own process owns OS foreground (`os_fg`)
///    must never dismiss the menu.
pub fn should_close_external_context_menu(input: ExternalContextMenuCloseInput) -> bool {
    if input.non_activating {
        return is_outside_menu_press(
            input.elapsed,
            input.mouse_just_pressed,
            input.cursor_over_popup,
        ) || (input.elapsed >= Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS)
            && !input.os_fg
            && !input.transient_target_alive);
    }
    should_close_tray_menu(
        input.elapsed,
        input.strict_os_fg,
        input.os_fg,
        input.popup_active || input.main_active,
        input.mouse_just_pressed,
        input.cursor_over_popup,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_closes_on_outside_click_and_strict_os_foreground_loss() {
        let early = Duration::from_millis(40);
        let after_click_grace = Duration::from_millis(100);
        let after_blur_grace = Duration::from_millis(260);

        assert!(!should_close_tray_menu(
            early,
            true,
            false,
            false,
            true,
            Some(false),
        ));
        assert!(should_close_tray_menu(
            after_click_grace,
            true,
            true,
            true,
            true,
            Some(false),
        ));
        assert!(!should_close_tray_menu(
            after_click_grace,
            true,
            true,
            true,
            true,
            Some(true),
        ));
        assert!(should_close_tray_menu(
            after_blur_grace,
            true,
            false,
            true,
            false,
            None,
        ));
        assert!(!should_close_tray_menu(
            after_blur_grace,
            true,
            true,
            true,
            false,
            None,
        ));
        assert!(!should_close_tray_menu(
            after_blur_grace,
            false,
            false,
            true,
            false,
            None,
        ));
        assert!(should_close_tray_menu(
            after_blur_grace,
            false,
            false,
            false,
            false,
            None,
        ));
    }

    #[test]
    fn property_external_context_menu_never_dismisses_while_own_process_holds_focus_without_outside_click()
     {
        for elapsed_ms in [0_u64, 50, 200, 300, 500, 2000, 10_000] {
            for non_activating in [false, true] {
                for transient_target_alive in [false, true] {
                    for strict_os_fg in [false, true] {
                        for (popup_active, main_active) in
                            [(true, false), (false, true), (true, true)]
                        {
                            for cursor_over in [None, Some(true), Some(false)] {
                                assert!(
                                    !should_close_external_context_menu(
                                        ExternalContextMenuCloseInput {
                                            elapsed: Duration::from_millis(elapsed_ms),
                                            non_activating,
                                            transient_target_alive,
                                            strict_os_fg,
                                            os_fg: true,
                                            popup_active,
                                            main_active,
                                            mouse_just_pressed: false,
                                            cursor_over_popup: cursor_over,
                                        }
                                    ),
                                    "menu unexpectedly closed at {elapsed_ms}ms (non_activating={non_activating}, popup={popup_active}, main={main_active})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn property_non_activating_context_menu_never_dismisses_solely_from_lack_of_own_focus() {
        for elapsed_ms in [0_u64, 50, 200, 500, 2000, 10_000] {
            for strict_os_fg in [false, true] {
                for os_fg in [false, true] {
                    for popup_active in [false, true] {
                        for main_active in [false, true] {
                            for cursor_over in [None, Some(true)] {
                                for pressed in [false, true] {
                                    assert!(
                                        !should_close_external_context_menu(
                                            ExternalContextMenuCloseInput {
                                                elapsed: Duration::from_millis(elapsed_ms),
                                                non_activating: true,
                                                transient_target_alive: true,
                                                strict_os_fg,
                                                os_fg,
                                                popup_active,
                                                main_active,
                                                mouse_just_pressed: pressed,
                                                cursor_over_popup: cursor_over,
                                            }
                                        ),
                                        "non-activating menu must stay open while target popup lives and no outside click occurred"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn external_context_menu_closes_on_outside_click_and_external_focus_loss() {
        let base = ExternalContextMenuCloseInput {
            elapsed: Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS),
            non_activating: true,
            transient_target_alive: false,
            strict_os_fg: true,
            os_fg: false,
            popup_active: false,
            main_active: false,
            mouse_just_pressed: false,
            cursor_over_popup: None,
        };
        assert!(should_close_external_context_menu(base));
        assert!(!should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS - 1),
                ..base
            }
        ));
        assert!(should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS),
                transient_target_alive: true,
                os_fg: true,
                mouse_just_pressed: true,
                cursor_over_popup: Some(false),
                ..base
            }
        ));
        assert!(!should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS - 1),
                transient_target_alive: true,
                os_fg: true,
                mouse_just_pressed: true,
                cursor_over_popup: Some(false),
                ..base
            }
        ));
        assert!(should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                non_activating: false,
                os_fg: true,
                popup_active: false,
                main_active: false,
                ..base
            }
        ));
        assert!(should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS),
                non_activating: false,
                os_fg: true,
                main_active: true,
                mouse_just_pressed: true,
                cursor_over_popup: Some(false),
                ..base
            }
        ));
    }
}
