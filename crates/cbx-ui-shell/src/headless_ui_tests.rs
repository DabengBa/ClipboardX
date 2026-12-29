//! Deterministic headless GPUI UI interaction and layout tests powered by `gpui-kit/test-support`.
//!
//! Runs in-memory across Windows, macOS, and Linux CI without requiring a live display server,
//! GPU swapchain, OS keyring, or global hotkey/tray hooks.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_content::apply_text_transform;
use cbx_domain::{
    AppPasteFormatMode, AppPasteShortcutMode, CapturedClipboardEvent, CapturedNativeFormat,
    ClipboardPayload, DEFAULT_COLOR_PICKER_GRID_RADIUS, FilterTab, ListItemStyle,
    MouseTriggerButton, OsKind, PasteActionMode, RgbColor, ScreenPixelGrid, SettingsTab,
    SmartSubtype, TextTransformKind, TrayAction, VaultCategory, VaultEntryDraft,
};
use cbx_host::runtime::AppRuntime;
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime, ingest_text};
use cbx_shell_fsm::QueueAdvanceOutcome;
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};
use gpui_kit::{
    AppContext, Modifiers, MouseButton, Styled, TestAppContext, VisualTestContext, point, px, size,
};
use zeroize::Zeroizing;

use crate::tray_menu::{TrayMenuCommand, TrayMenuView, tray_menu_scaled_size};
use crate::{AppWorkspaceView, window_shadow_margin};

fn open_tray_menu_for_test(
    cx: &mut TestAppContext,
    runtime: Rc<AppRuntime>,
    received: Rc<RefCell<Vec<TrayMenuCommand>>>,
) -> Option<(VisualTestContext, gpui_kit::AnyWindowHandle)> {
    let pad = window_shadow_margin() * 2.0;
    let ui_scale = runtime.config().snapshot_config().ui_scale_factor();
    let (menu_w, menu_h) = tray_menu_scaled_size(ui_scale);
    cx.update(gpui_kit::init);
    let sink = Rc::clone(&received);
    let tray_port =
        crate::host_adapters::adapt_view_ports(runtime.clone(), runtime.platform.clone());
    let handle = cx.open_window(
        size(px(menu_w + pad), px(menu_h + pad)),
        move |window, cx| {
            let view = cx.new(|cx| {
                TrayMenuView::new(
                    tray_port,
                    Rc::new(move |cmd| sink.borrow_mut().push(cmd)),
                    Rc::new(|| {}),
                    Rc::new(|| {}),
                    window,
                    cx,
                )
            });
            gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
        },
    );
    let any_handle: gpui_kit::AnyWindowHandle = handle.into();
    let mut vcx = VisualTestContext::from_window(any_handle, cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    Some((vcx, any_handle))
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn tray_menu_headless_layout_click_actions_shadow_outside_and_escape(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("tray");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let received: Rc<RefCell<Vec<TrayMenuCommand>>> = Rc::new(RefCell::new(Vec::new()));

    // 1. Verify layout bounds and clicking "Ignore next copy" dispatches command and closes window.
    let Some((mut vcx, handle)) =
        open_tray_menu_for_test(cx, Rc::clone(&runtime), Rc::clone(&received))
    else {
        return;
    };
    let card_bounds = vcx.debug_bounds("tray-menu-card");
    assert!(card_bounds.is_some(), "missing tray-menu-card bounds");
    for selector in [
        "tray-menu-shadow-host",
        "tray-menu-card",
        "tray-menu-status",
        "tray-item-show",
        "tray-item-pause",
        "tray-item-ignore-next",
        "tray-item-settings",
        "tray-item-quit",
    ] {
        let bounds = vcx.debug_bounds(selector);
        assert!(bounds.is_some(), "missing rendered bounds for `{selector}`");
        if let Some(b) = bounds {
            assert!(
                f32::from(b.size.width) > 0.0 && f32::from(b.size.height) > 0.0,
                "selector `{selector}` rendered with zero dimensions: {b:?}"
            );
            if selector != "tray-menu-shadow-host"
                && selector != "tray-menu-card"
                && let Some(card) = card_bounds
            {
                assert!(
                    f32::from(b.origin.x) >= f32::from(card.origin.x) - 0.5
                        && f32::from(b.origin.x + b.size.width)
                            <= f32::from(card.origin.x + card.size.width) + 0.5
                        && f32::from(b.origin.y) >= f32::from(card.origin.y) - 0.5
                        && f32::from(b.origin.y + b.size.height)
                            <= f32::from(card.origin.y + card.size.height) + 0.5,
                    "selector `{selector}` overflowed tray-menu-card: item={b:?}, card={card:?}"
                );
            }
        }
    }

    if let Some(ignore_bounds) = vcx.debug_bounds("tray-item-ignore-next") {
        vcx.simulate_mouse_down(ignore_bounds.center(), MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    assert_eq!(
        received.borrow().as_slice(),
        &[TrayMenuCommand::IgnoreNextCopy]
    );
    assert!(
        cx.update(|cx| handle.update(cx, |_, _, _| {}).is_err()),
        "tray menu window should close after triggering a menu item"
    );

    // 2. Verify clicking "Pause" dispatches `TogglePause`.
    received.borrow_mut().clear();
    let Some((mut vcx, _handle)) =
        open_tray_menu_for_test(cx, Rc::clone(&runtime), Rc::clone(&received))
    else {
        return;
    };
    if let Some(pause_bounds) = vcx.debug_bounds("tray-item-pause") {
        vcx.simulate_mouse_down(pause_bounds.center(), MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    assert_eq!(
        received.borrow().as_slice(),
        &[TrayMenuCommand::Platform(TrayAction::TogglePause)]
    );

    // 3. Verify clicking inside the card header does NOT dismiss, while pressing Escape DOES dismiss.
    let Some((mut vcx, handle)) =
        open_tray_menu_for_test(cx, Rc::clone(&runtime), Rc::clone(&received))
    else {
        return;
    };
    if let Some(card_bounds) = vcx.debug_bounds("tray-menu-card") {
        let header_pt = point(
            card_bounds.origin.x + px(16.0),
            card_bounds.origin.y + px(10.0),
        );
        vcx.simulate_mouse_down(header_pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    assert!(
        cx.update(|cx| handle.update(cx, |_, _, _| {}).is_ok()),
        "clicking inside card header must keep tray menu open"
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(
        cx.update(|cx| handle.update(cx, |_, _, _| {}).is_err()),
        "pressing Escape must close tray menu window"
    );

    // 4. On platforms with an outer transparent shadow margin (Windows), clicking the shadow edge
    //    outside the visible card must immediately dismiss the menu.
    if window_shadow_margin() >= 8.0 {
        let Some((mut vcx, handle)) =
            open_tray_menu_for_test(cx, Rc::clone(&runtime), Rc::clone(&received))
        else {
            return;
        };
        let outer_shadow_pt = point(px(4.0), px(4.0));
        vcx.simulate_mouse_down(outer_shadow_pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert!(
            cx.update(|cx| handle.update(cx, |_, _, _| {}).is_err()),
            "clicking transparent shadow host margin must dismiss tray menu immediately"
        );
    }

    // 5. Verify 140% UI scaling in both Chinese and English keeps every row and header status
    //    strictly inside `tray-menu-card` without clipping or horizontal overflow.
    for locale in [cbx_domain::Locale::ZhCn, cbx_domain::Locale::EnUs] {
        runtime.config().update_config(|cfg| {
            cfg.portable.locale = locale;
            cfg.portable.ui_scale_percent = 140;
            cfg.portable.toggle_hotkey = "Ctrl+Shift+V".to_owned();
        });
        let Some((mut vcx, handle)) =
            open_tray_menu_for_test(cx, Rc::clone(&runtime), Rc::clone(&received))
        else {
            return;
        };
        let (expected_w, expected_h) = tray_menu_scaled_size(1.4);
        let card = vcx.debug_bounds("tray-menu-card");
        assert!(card.is_some(), "missing scaled tray-menu-card bounds");
        if let Some(card) = card {
            assert!(
                (f32::from(card.size.width) - expected_w).abs() <= 1.0
                    && (f32::from(card.size.height) - expected_h).abs() <= 1.0,
                "scaled tray card mismatch for {locale:?}: got={card:?}, expected=({expected_w}, {expected_h})"
            );
            for selector in [
                "tray-menu-status",
                "tray-item-show",
                "tray-item-pause",
                "tray-item-ignore-next",
                "tray-item-settings",
                "tray-item-quit",
            ] {
                let b = vcx.debug_bounds(selector);
                assert!(b.is_some(), "missing `{selector}` at 140% scale");
                if let Some(b) = b {
                    assert!(
                        f32::from(b.origin.x) >= f32::from(card.origin.x) - 0.5
                            && f32::from(b.origin.x + b.size.width)
                                <= f32::from(card.origin.x + card.size.width) + 0.5
                            && f32::from(b.origin.y) >= f32::from(card.origin.y) - 0.5
                            && f32::from(b.origin.y + b.size.height)
                                <= f32::from(card.origin.y + card.size.height) + 0.5,
                        "scaled selector `{selector}` overflowed card under {locale:?}: item={b:?}, card={card:?}"
                    );
                }
            }
        }
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        let _ = cx.update(|cx| handle.update(cx, |_, window, _| window.remove_window()));
    }

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn workspace_headless_renders_history_filters_search_and_settings(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("workspace");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    ingest_text(
        &runtime,
        "ClipboardX 无头 UI 测试文本",
        "Notes",
        1_700_000_001_000,
    );
    ingest_text(
        &runtime,
        "fn main() {\n    let count = 42;\n    println!(\"{count}\");\n}",
        "VSCode",
        1_700_000_002_000,
    );
    ingest_text(&runtime, "#3B82F6", "Figma", 1_700_000_003_000);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(540.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let ws_entity = ws_slot.borrow_mut().take();
    assert!(
        ws_entity.is_some(),
        "workspace window and entity should be initialized"
    );
    let Some(workspace) = ws_entity else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 3);

    // Filter by Code tab -> only code snippet remains.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_switch_filter_tab(FilterTab::Code, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::Code
    );
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 1);

    // Filter by Color tab -> only hex color item remains.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_switch_filter_tab(FilterTab::Color, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 1);

    // Switch back to All and run search query -> matches Chinese text entry.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_switch_filter_tab(FilterTab::All, cx);
            h.test_set_search_query("无头", cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 1);

    // Toggle CompactSingleLine (31px) and ClassicBadgeTwoLine row styles and verify headless draws
    // render the mutually exclusive type indicator without duplicating inline tags.
    runtime
        .config()
        .update_config(|cfg| cfg.portable.list_item_style = ListItemStyle::CompactSingleLine);
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_search_query("", cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 3);

    runtime
        .config()
        .update_config(|cfg| cfg.portable.list_item_style = ListItemStyle::ClassicBadgeTwoLine);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 3);
    assert!(vcx.debug_bounds("clip-row-classic-badge-ix-0").is_some());
    assert!(vcx.debug_bounds("clip-row-micro-tag-ix-0").is_none());

    runtime
        .config()
        .update_config(|cfg| cfg.portable.list_item_style = ListItemStyle::DefaultTwoLine);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("clip-row-micro-tag-ix-0").is_some());
    assert!(vcx.debug_bounds("clip-row-classic-badge-ix-0").is_none());

    // Open Settings and cycle through all 9 tabs across the 3 navigation groups, then exit cleanly.
    for &tab in SettingsTab::ALL {
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| ws.open_settings(Some(tab), window, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert!(vcx.read(|cx| workspace.read(cx).is_on_settings()));
        if tab == SettingsTab::AboutUpdates {
            assert!(vcx.debug_bounds("about-copy-diagnostics-btn").is_some());
            assert!(vcx.debug_bounds("about-open-logs-btn").is_some());
        }
    }

    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| ws.exit_settings(window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| workspace.read(cx).is_on_settings()));

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn workspace_headless_vault_lock_screen_enforces_lock_and_unlocks(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("vault");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let pass = Zeroizing::new("StrongVaultPass!2026".to_owned());

    let init_res = runtime
        .history()
        .init_vault_with_passphrase(pass.as_bytes(), false);
    assert!(
        init_res.is_ok(),
        "vault initialization failed: {init_res:?}"
    );

    let draft = VaultEntryDraft {
        title: "GitHub Production".to_owned(),
        username: "octocat".to_owned(),
        password: Zeroizing::new("s3cr3t-p@ss".to_owned()).to_string(),
        login_url: "https://github.com/login".to_owned(),
        category: VaultCategory::Work,
        totp_secret: "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ".to_owned(),
        note: "release signing account".to_owned(),
        auto_submit: false,
    };
    let insert_res = runtime.history().create_vault_entry(draft);
    assert!(insert_res.is_ok(), "vault insert failed: {insert_res:?}");
    let _ = runtime.lock_vault_session();
    let _ = runtime.history().sync_barrier();
    assert!(!runtime.history().render_snapshot().vault_unlocked);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(540.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let ws_entity = ws_slot.borrow_mut().take();
    assert!(
        ws_entity.is_some(),
        "vault workspace window should initialize"
    );
    let Some(workspace) = ws_entity else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());

    // Switch to Accounts tab while locked: must show zero unlocked entries and no selected vault item.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_switch_filter_tab(FilterTab::Accounts, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(!runtime.history().render_snapshot().vault_unlocked);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 0);
    assert!(!vcx.read(|cx| history.read(cx).test_selected_vault_is_some()));

    // Unlock with valid passphrase and refresh UI: password-free credential row appears safely.
    assert!(
        runtime
            .engine
            .unlock_vault_with_passphrase(pass.as_bytes(), false)
            .is_ok()
    );
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(runtime.history().render_snapshot().vault_unlocked);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 1);

    // Re-lock and refresh UI: immediately clears visible vault rows and selection.
    let _ = runtime.lock_vault_session();
    let _ = runtime.history().sync_barrier();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 0);
    assert!(!vcx.read(|cx| history.read(cx).test_selected_vault_is_some()));

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn workspace_headless_delete_and_undo_restores_history_item(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("undo");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    ingest_text(&runtime, "first-clip", "Editor", 1_700_000_010_000);
    ingest_text(&runtime, "second-clip", "Editor", 1_700_000_020_000);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(540.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let ws_entity = ws_slot.borrow_mut().take();
    assert!(
        ws_entity.is_some(),
        "undo workspace window should initialize"
    );
    let Some(workspace) = ws_entity else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 2);

    let target_id = vcx.read(|cx| history.read(cx).test_first_clip_id());
    assert!(target_id.is_some());
    if let Some(id) = target_id {
        vcx.update(|window, cx| {
            history.update(cx, |h, cx| h.test_delete_clip_with_undo(id, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
    }
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 1);
    assert!(vcx.read(|cx| history.read(cx).test_has_undo_banner()));

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_undo_last_delete(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 2);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

fn verify_general_settings_controls(
    vcx: &mut VisualTestContext,
    workspace: &gpui_kit::Entity<AppWorkspaceView>,
    runtime: &Rc<AppRuntime>,
) {
    // 5. Open Settings -> General & Paste and verify dual-channel image paste switch + external editor input.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::GeneralPaste), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let dual_bounds = vcx.debug_bounds("toggle-dual-image-paste");
    let editor_card_bounds = vcx.debug_bounds("external-editor-card");
    assert!(
        dual_bounds.is_some(),
        "expected `toggle-dual-image-paste` switch card in General & Paste settings"
    );
    assert!(
        editor_card_bounds.is_some(),
        "expected `external-editor-card` input card in General & Paste settings"
    );
    assert!(
        runtime
            .config()
            .snapshot_config()
            .portable
            .dual_channel_image_paste
    );

    if let Some(b) = dual_bounds {
        let pt = b.center();
        vcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    assert!(
        !runtime
            .config()
            .snapshot_config()
            .portable
            .dual_channel_image_paste
    );

    let settings_entity = vcx.read(|cx| workspace.read(cx).test_settings());
    assert!(settings_entity.is_some());
    if let Some(settings) = settings_entity {
        vcx.update(|window, cx| {
            settings.update(cx, |s, cx| {
                s.test_focus_external_editor_input(window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.simulate_input("code --reuse-window");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
    }
    assert_eq!(
        runtime
            .config()
            .snapshot_config()
            .local
            .external_editor_command,
        "code --reuse-window"
    );
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn workspace_headless_general_settings_and_lossless_derived_edit_restore_cycle(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("derived_and_general");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };

    // Ingest a >8 KiB rich-text + native-format clip to verify full-payload loading and lossless restore.
    let long_plain = format!("HEADER-{}-TAIL", "x".repeat(12_000));
    let native_os = OsKind::from_std_env();
    let ingest_res = runtime.history().ingest_event(CapturedClipboardEvent {
        payload: ClipboardPayload::RichText {
            plain: long_plain.clone(),
            html: Some("<b>rich-table-cell</b>".to_owned()),
            rtf: Some("{\\rtf1\\ansi rich-table-cell}".to_owned()),
        },
        native_formats: vec![CapturedNativeFormat {
            os_kind: native_os,
            format_name: "XML Spreadsheet".to_owned(),
            bytes: b"<Workbook/>".to_vec(),
        }],
        source_app_name: Some("Excel".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_000_050_000,
    });
    assert!(
        matches!(ingest_res, Ok(Some(_))),
        "expected rich multi-format clip ingestion to succeed: {ingest_res:?}"
    );
    let Ok(Some(clip_id)) = ingest_res else {
        return;
    };

    // Ensure dual-pane mode so the right-hand preview/editor surface is rendered.
    runtime.config().set_compact_mode(false);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(560.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    // 1. Preview header exposes external editor chip without derived badge before editing.
    assert!(vcx.debug_bounds("top-open-external-editor-chip").is_some());
    assert!(vcx.debug_bounds("meta-derived-badge").is_none());
    assert!(vcx.debug_bounds("top-restore-original-chip").is_none());

    // 2. Open inline content editor -> loads 100% untruncated >8 KiB payload.
    let history = vcx.read(|cx| workspace.read(cx).test_history());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_begin_content_edit(window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let loaded_editor_text = vcx.read(|cx| history.read(cx).test_content_editor_value(cx));
    assert_eq!(loaded_editor_text.len(), long_plain.len());
    assert_eq!(loaded_editor_text, long_plain);
    assert!(vcx.debug_bounds("content-edit-external-btn").is_some());
    assert!(vcx.debug_bounds("content-edit-save-in-place").is_some());
    assert!(vcx.debug_bounds("content-edit-restore-btn").is_none());

    // 3. Save edited text in place -> writes lossless `derived_text` while keeping rich/native formats.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_content_editor_value("derived-clean-override", window, cx);
            h.test_save_content_edit_in_place(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let after_edit = runtime.history().load_cold_clip(clip_id);
    assert!(after_edit.is_ok());
    if let Ok(item) = after_edit {
        assert!(item.summary.has_derived_text());
        assert_eq!(
            item.summary.derived_text.as_deref(),
            Some("derived-clean-override")
        );
        assert!(item.summary.has_native_formats);
    }
    assert_eq!(
        runtime.history().load_paste_payload(clip_id, false).ok(),
        Some(ClipboardPayload::Text {
            plain: "derived-clean-override".to_owned(),
        })
    );
    assert!(vcx.debug_bounds("meta-derived-badge").is_some());
    assert!(vcx.debug_bounds("top-restore-original-chip").is_some());

    // Verify 31px compact single-line row rendering with derived badge also draws cleanly.
    runtime
        .config()
        .update_config(|cfg| cfg.portable.list_item_style = ListItemStyle::CompactSingleLine);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    runtime
        .config()
        .update_config(|cfg| cfg.portable.list_item_style = ListItemStyle::DefaultTwoLine);

    // Re-open editor while derived_text is active -> restore button appears in editor header.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_begin_content_edit(window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("content-edit-restore-btn").is_some());

    // 4. Restore original content -> clears `derived_text` and recovers 100% original rich + native payload.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_restore_original_content(clip_id, window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds("meta-derived-badge").is_none());
    assert!(vcx.debug_bounds("top-restore-original-chip").is_none());
    assert_eq!(
        runtime.history().load_paste_payload(clip_id, false).ok(),
        Some(ClipboardPayload::RichText {
            plain: long_plain,
            html: Some("<b>rich-table-cell</b>".to_owned()),
            rtf: Some("{\\rtf1\\ansi rich-table-cell}".to_owned()),
        })
    );
    let restored_batch = runtime
        .engine
        .load_write_batch(clip_id, false, Some(native_os));
    assert!(restored_batch.is_ok());
    if let Ok(batch) = restored_batch {
        assert_eq!(batch.native_formats.len(), 1);
        assert_eq!(batch.native_formats[0].format_name, "XML Spreadsheet");
    }

    verify_general_settings_controls(&mut vcx, &workspace, &runtime);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

fn assert_offline_text_transforms() {
    // 1. Verify all 13 offline text cleaning & developer case transforms deterministically.
    assert_eq!(
        apply_text_transform("  hi \n ", TextTransformKind::Trim),
        "hi"
    );
    assert_eq!(
        apply_text_transform("a\n  b\tc", TextTransformKind::SingleLine),
        "a b c"
    );
    assert_eq!(
        apply_text_transform("AbC", TextTransformKind::Lowercase),
        "abc"
    );
    assert_eq!(
        apply_text_transform("AbC", TextTransformKind::Uppercase),
        "ABC"
    );
    assert_eq!(
        apply_text_transform("inter-\nnational\ntext", TextTransformKind::MergePdfLines),
        "international text"
    );
    assert_eq!(
        apply_text_transform("z\na\nz\n", TextTransformKind::DeduplicateSortLines),
        "a\nz"
    );
    assert_eq!(
        apply_text_transform("say \"hi\"", TextTransformKind::EscapeQuotes),
        "say \\\"hi\\\""
    );
    assert_eq!(
        apply_text_transform("\"say \\\"hi\\\"\"", TextTransformKind::UnescapeQuotes),
        "say \"hi\""
    );
    assert_eq!(
        apply_text_transform("parse_http_url", TextTransformKind::CamelCase),
        "parseHttpUrl"
    );
    assert_eq!(
        apply_text_transform("parse_http_url", TextTransformKind::PascalCase),
        "ParseHttpUrl"
    );
    assert_eq!(
        apply_text_transform("parseHTTPResponseURL", TextTransformKind::SnakeCase),
        "parse_http_response_url"
    );
    assert_eq!(
        apply_text_transform("parseHTTPResponseURL", TextTransformKind::KebabCase),
        "parse-http-response-url"
    );
    assert_eq!(
        apply_text_transform(
            "parseHTTPResponseURL",
            TextTransformKind::ScreamingSnakeCase
        ),
        "PARSE_HTTP_RESPONSE_URL"
    );
}

fn verify_external_context_clean_submenu(
    vcx: &mut VisualTestContext,
    cx: &mut TestAppContext,
    runtime: &Rc<AppRuntime>,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
) {
    // 2. Render the real standalone external context-menu popup for the first text clip, drill down
    //    in-place into the shared 14-action text cleaning card, and verify every chip + back return.
    let built_menu = vcx.read(|cx| history.read(cx).build_context_menu_for_row(0));
    assert!(built_menu.is_some());
    if let Some(menu) = built_menu {
        let menu_port =
            crate::host_adapters::adapt_view_ports(runtime.clone(), runtime.platform.clone());
        let popup_handle = cx.open_window(size(px(560.0), px(360.0)), move |window, cx| {
            let view = cx.new(|cx| {
                crate::context_popup::ExternalContextPopupView::new(
                    menu_port,
                    menu,
                    None,
                    Rc::new(|_| {}),
                    Rc::new(|_| {}),
                    Rc::new(|| {}),
                    Rc::new(|| {}),
                    window,
                    cx,
                )
            });
            gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
        });
        let mut popup_vcx = VisualTestContext::from_window(popup_handle.into(), cx);
        redraw_headless(&mut popup_vcx);
        for main_sel in [
            "ctx-paste",
            "ctx-paste-plain",
            "ctx-copy-only",
            "ctx-open-clean-drilldown",
            "ctx-pin-screen",
            "ctx-group",
            "ctx-edit-content",
            "ctx-open-external",
            "ctx-del",
        ] {
            assert!(
                popup_vcx.debug_bounds(main_sel).is_some(),
                "expected external context-menu element `{main_sel}` to be rendered"
            );
        }
        assert!(popup_vcx.debug_bounds("ctx-top-pin").is_none());
        assert!(popup_vcx.debug_bounds("ctx-favorite").is_none());

        // Hovering or clicking "Clean & Transform" opens the side-by-side 14-action submenu
        // beside the main menu without replacing the main menu.
        if let Some(trigger_bounds) = popup_vcx.debug_bounds("ctx-open-clean-drilldown") {
            popup_vcx.simulate_mouse_move(trigger_bounds.center(), None, Modifiers::none());
            popup_vcx.run_until_parked();
            redraw_headless(&mut popup_vcx);
        }
        if popup_vcx.debug_bounds("shared-text-clean-card").is_none() {
            click_debug_selector(
                &mut popup_vcx,
                "ctx-open-clean-drilldown",
                Modifiers::none(),
            );
            redraw_headless(&mut popup_vcx);
        }
        assert!(
            popup_vcx.debug_bounds("ctx-paste").is_some(),
            "main menu must remain visible beside the cascading text-clean submenu"
        );
        for chip_sel in [
            "shared-text-clean-card",
            "clean-mode-paste",
            "clean-mode-copy",
            "ctx-clean-trim",
            "ctx-clean-single-line",
            "ctx-clean-merge-pdf",
            "ctx-clean-dedup-sort",
            "ctx-clean-swap-slashes",
            "ctx-clean-escape-quotes",
            "ctx-clean-unescape-quotes",
            "ctx-clean-lower",
            "ctx-clean-upper",
            "ctx-case-camel",
            "ctx-case-pascal",
            "ctx-case-snake",
            "ctx-case-kebab",
            "ctx-case-screaming-snake",
        ] {
            assert!(
                popup_vcx.debug_bounds(chip_sel).is_some(),
                "expected cascading text-clean chip `{chip_sel}` to be rendered"
            );
        }

        // First Escape collapses the cascading submenu while leaving the main menu open.
        popup_vcx.simulate_keystrokes("escape");
        popup_vcx.run_until_parked();
        redraw_headless(&mut popup_vcx);
        assert!(popup_vcx.debug_bounds("shared-text-clean-card").is_none());
        assert!(popup_vcx.debug_bounds("ctx-paste").is_some());
    }
}

fn verify_sequential_queue_banner_and_capsule(
    vcx: &mut VisualTestContext,
    workspace: &gpui_kit::Entity<AppWorkspaceView>,
    runtime: &Rc<AppRuntime>,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
) {
    // 3. Load sequential paste queue, verify history banner + standby capsule badge (`1/3` -> `2/3` -> clear).
    let clip_ids: Vec<_> = runtime
        .history()
        .render_snapshot()
        .clips
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(clip_ids.len(), 3);
    assert_eq!(
        runtime.paste().enqueue_sequential_paste(clip_ids.clone()),
        3
    );
    assert_eq!(
        runtime.paste().paste_queue_snapshot().badge_fraction(),
        (1, 3)
    );

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            let _ = h.dismiss_transient_popovers(cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("history-paste-queue-banner").is_some());
    assert!(vcx.debug_bounds("queue-banner-advance-btn").is_some());

    let first_out = runtime.advance_sequential_paste_queue_with(None, |_| Ok(()));
    assert!(matches!(
        first_out,
        Ok(QueueAdvanceOutcome::Advanced { item_id, .. }) if item_id == clip_ids[0]
    ));
    assert_eq!(
        runtime.paste().paste_queue_snapshot().badge_fraction(),
        (2, 3)
    );

    // Switch workspace into standby mini-capsule stage and verify live `2/3` progress badge renders.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_enter_capsule_stage_immediate(window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("mini-capsule-queue-badge").is_some());

    runtime.paste().clear_sequential_paste_queue();
    assert!(!runtime.paste().paste_queue_snapshot().is_active());

    // Toggle continuous queue recording on and off.
    assert!(runtime.paste().toggle_sequential_queue_recording());
    assert!(runtime.paste().paste_queue_snapshot().capture_recording);
    assert!(!runtime.paste().toggle_sequential_queue_recording());
    assert!(!runtime.paste().paste_queue_snapshot().is_active());
}

fn verify_app_paste_rules_ui(
    vcx: &mut VisualTestContext,
    workspace: &gpui_kit::Entity<AppWorkspaceView>,
    runtime: &Rc<AppRuntime>,
) {
    // Restore full panel and open Settings -> General & Paste to test Per-App Paste Rules UI.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.restore_full_panel(false, false, true, window, cx);
            ws.open_settings(Some(SettingsTab::GeneralPaste), window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("app-paste-rules-card").is_some());

    if let Some(settings) = vcx.read(|cx| workspace.read(cx).test_settings()) {
        vcx.update(|window, cx| {
            settings.update(cx, |s, cx| s.test_focus_app_rule_input(window, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.simulate_input("wezterm");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
    }
    assert_eq!(
        runtime
            .config()
            .snapshot_config()
            .portable
            .app_paste_rules
            .len(),
        1
    );
    assert_eq!(
        runtime.config().snapshot_config().portable.app_paste_rules[0].app_pattern,
        "wezterm"
    );

    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    for rule_sel in [
        "app-rule-fmt-0",
        "app-rule-key-0",
        "app-rule-delay-0",
        "app-rule-del-0",
    ] {
        assert!(
            vcx.debug_bounds(rule_sel).is_some(),
            "expected app paste rule control `{rule_sel}`"
        );
    }
    if let Some(b) = vcx.debug_bounds("app-rule-fmt-0") {
        let pt = b.center();
        vcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    if let Some(b) = vcx.debug_bounds("app-rule-key-0") {
        let pt = b.center();
        vcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    if let Some(b) = vcx.debug_bounds("app-rule-delay-0") {
        let pt = b.center();
        vcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    let updated_rule = runtime.config().snapshot_config().portable.app_paste_rules[0].clone();
    assert_eq!(updated_rule.format_mode, AppPasteFormatMode::ForcePlainText);
    assert_eq!(updated_rule.shortcut_mode, AppPasteShortcutMode::PrimaryV);
    assert_eq!(updated_rule.extra_delay_ms, 35);
    assert!(AppRuntime::resolve_app_rule_paste_plain_mode(
        updated_rule.format_mode,
        false,
        false,
    ));
    assert!(!AppRuntime::resolve_app_rule_paste_plain_mode(
        updated_rule.format_mode,
        false,
        true,
    ));
}

fn verify_hotkey_and_mouse_trigger_settings(
    vcx: &mut VisualTestContext,
    workspace: &gpui_kit::Entity<AppWorkspaceView>,
    runtime: &Rc<AppRuntime>,
) {
    // 5. Switch to Settings -> Hotkeys: verify 4th queue-advance slot & mouse hold trigger controls.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::Hotkeys), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("hotkey-row-queue-advance").is_some());
    assert!(vcx.debug_bounds("mouse-trigger-card").is_some());
    assert_eq!(
        vcx.debug_bounds("win-v-takeover-section").is_some(),
        runtime.platform.supports_native_win_v_takeover()
    );

    runtime.config().update_config(|c| {
        c.portable.mouse_trigger_button = MouseTriggerButton::MiddleClickHold;
    });
    assert!(
        runtime
            .config()
            .snapshot_config()
            .portable
            .mouse_trigger_button
            .is_enabled()
    );
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn workspace_headless_sequential_queue_transforms_app_rules_and_hotkeys(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("sequential_queue_and_rules");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.portable.paste_mode = PasteActionMode::CopyOnly;
    });

    ingest_text(&runtime, "cell-alpha", "Excel", 1_700_000_101_000);
    ingest_text(&runtime, "cell-beta", "Excel", 1_700_000_102_000);
    ingest_text(
        &runtime,
        "parseHTTPResponseURL",
        "VSCode",
        1_700_000_103_000,
    );

    assert_offline_text_transforms();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(920.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    assert!(vcx.debug_bounds("topbar-toolbox-btn").is_some());
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("topbar-queue-record-btn").is_some());
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);

    verify_external_context_clean_submenu(&mut vcx, cx, &runtime, &history);

    // Dismiss context menu, multi-select all 3 clips, and verify `[Queue Paste]` button in floating card.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            let _ = h.dismiss_transient_popovers(cx);
            assert_eq!(h.test_select_all_visible_clips(cx), 3);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("multi-enqueue-sequential-btn").is_some());

    verify_sequential_queue_banner_and_capsule(&mut vcx, &workspace, &runtime, &history);

    verify_app_paste_rules_ui(&mut vcx, &workspace, &runtime);
    verify_hotkey_and_mouse_trigger_settings(&mut vcx, &workspace, &runtime);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn workspace_headless_word_explode_color_picker_tags_and_eviction_pool(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("word_explode_color_tags_eviction");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime
        .config()
        .update_config(|c| c.portable.paste_mode = PasteActionMode::CopyOnly);

    // Seed three distinct history items with ascending timestamps (`id_old` -> `id_mid` -> `id_top`).
    ingest_text(
        &runtime,
        "legacy evicted payload",
        "Notes",
        1_700_000_201_000,
    );
    ingest_text(
        &runtime,
        "frontend ui token list",
        "Figma",
        1_700_000_202_000,
    );
    ingest_text(
        &runtime,
        "parseHTTPResponseURL 离线分词 2026",
        "VSCode",
        1_700_000_203_000,
    );

    let initial_clips: Vec<_> = runtime
        .history()
        .render_snapshot()
        .clips
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(initial_clips.len(), 3);
    let (id_top, id_mid) = (initial_clips[0], initial_clips[1]);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(760.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());

    // 1. Word-explode UI chip has been retired in favor of direct mouse text selection inside the preview editor.
    assert!(vcx.debug_bounds("top-word-explode-chip").is_none());

    // 2. Native Screen Magnifier Color Picker: capability gate inside the quick toolbox, 9x9 grid injection, 1px arrow nudge & `#RRGGBB` ingestion.
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.debug_bounds("topbar-color-picker-btn").is_some(),
        runtime.platform.supports_screen_color_picker()
    );
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    let mut pixels = vec![RgbColor::new(0x1E, 0x29, 0x3B); 81];
    pixels[50] = RgbColor::new(0x10, 0xB9, 0x81);
    if let Some(grid) = ScreenPixelGrid::new(-1280, -360, DEFAULT_COLOR_PICKER_GRID_RADIUS, pixels)
    {
        vcx.update(|window, cx| {
            history.update(cx, |h, cx| h.test_inject_color_picker_grid(grid, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("screen-color-picker-modal").is_some());
        assert!(vcx.debug_bounds("color-grid-cell-4_4").is_some());

        vcx.simulate_keystrokes("right down");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read(|cx| history.read(cx).test_color_picker_center()),
            Some((-1279, -359, RgbColor::new(0x10, 0xB9, 0x81)))
        );

        click_debug_selector(&mut vcx, "color-picker-commit-btn", Modifiers::none());
        redraw_headless(&mut vcx);

        assert!(vcx.debug_bounds("screen-color-picker-modal").is_none());
        let snap_after_pick = runtime.history().render_snapshot();
        assert_eq!(snap_after_pick.clips[0].preview_text, "#10B981");
        assert_eq!(snap_after_pick.clips[0].subtype, SmartSubtype::Color);
    }

    // 3. Multi-Tag `#tag` Editor, Quick Chip Strip & Boolean `tag:a tag:b|c` Filtering.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_open_tag_modal_for_clip(id_top, window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("modal-tag-editor-section").is_some());

    vcx.simulate_input("#work, backend");
    click_debug_selector(&mut vcx, "tag-add-btn", Modifiers::none());
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_open_tag_modal_for_clip(id_mid, window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    click_debug_selector(&mut vcx, "existing-tag-toggle-work", Modifiers::none());
    vcx.simulate_input("frontend");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("quick-tag-filter-strip").is_some());

    click_debug_selector(&mut vcx, "quick-tag-chip-work", Modifiers::none());
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        "tag:work"
    );
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 2);

    vcx.update(|_, cx| {
        history.update(cx, |h, cx| {
            h.test_set_search_query("tag:work tag:backend|frontend", cx);
            assert_eq!(h.test_visible_row_count(), 2);
            h.test_set_search_query("tag:work tag:backend", cx);
            assert_eq!(h.test_visible_row_count(), 1);
            h.test_set_search_query("", cx);
        });
    });
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 4);

    // 4. Settings -> Storage & Backup: 72h Pending Eviction Buffer (over-limit stage -> restore all -> purge now).
    // Tightening `retention.max_items` triggers immediate pruning in `CoreEngine::update_config`.
    runtime
        .config()
        .update_config(|c| c.portable.retention.max_items = 1);
    let _ = runtime.history().sync_barrier();
    assert_eq!(
        runtime
            .history()
            .render_snapshot()
            .pending_eviction
            .item_count,
        1
    );
    assert_eq!(runtime.history().render_snapshot().total_clip_count, 3);
    assert_eq!(runtime.history().prune_retention().unwrap_or(0), 0);

    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::StorageBackup), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("pending-eviction-pool-card").is_some());

    click_debug_selector(
        &mut vcx,
        "storage-eviction-restore-all-btn",
        Modifiers::none(),
    );
    assert_eq!(
        runtime
            .history()
            .render_snapshot()
            .pending_eviction
            .item_count,
        0
    );
    assert_eq!(runtime.history().render_snapshot().total_clip_count, 4);

    assert_eq!(runtime.history().prune_retention().unwrap_or(0), 1);
    let _ = runtime.history().sync_barrier();
    redraw_headless(&mut vcx);

    click_debug_selector(
        &mut vcx,
        "storage-eviction-purge-now-btn",
        Modifiers::none(),
    );
    assert_eq!(
        runtime
            .history()
            .render_snapshot()
            .pending_eviction
            .item_count,
        0
    );
    assert_eq!(runtime.history().render_snapshot().total_clip_count, 3);

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn headless_hotkeys_settings_quick_paste_prefix_selector_and_conflict_banner(
    cx: &mut TestAppContext,
) {
    let _serial = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("quick_paste_settings_ui");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    assert_eq!(
        runtime
            .config()
            .snapshot_config()
            .portable
            .quick_paste_hotkey_prefix,
        cbx_domain::QuickPasteHotkeyPrefix::Disabled
    );

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(760.0), px(920.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::Hotkeys), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    if runtime.shell().capabilities().supports_quick_paste_hotkeys {
        assert!(vcx.debug_bounds("quick-paste-hotkeys-section").is_some());
        assert!(vcx.debug_bounds("quick-paste-conflict-banner").is_none());

        // Selecting the high-conflict `Ctrl` prefix surfaces the warning banner.
        runtime.config().update_config(|c| {
            c.portable.quick_paste_hotkey_prefix = cbx_domain::QuickPasteHotkeyPrefix::Ctrl;
        });
        redraw_headless(&mut vcx);
        assert!(vcx.debug_bounds("quick-paste-conflict-banner").is_some());

        // Switching to `CtrlAlt` or `Disabled` clears the high-conflict warning banner.
        runtime.config().update_config(|c| {
            c.portable.quick_paste_hotkey_prefix = cbx_domain::QuickPasteHotkeyPrefix::CtrlAlt;
        });
        redraw_headless(&mut vcx);
        assert!(vcx.debug_bounds("quick-paste-conflict-banner").is_none());
    } else {
        assert!(vcx.debug_bounds("quick-paste-wayland-banner").is_some());
    }

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
