//! Deterministic headless GPUI UI interaction and layout tests powered by `gpui-kit/test-support`.
//!
//! Runs in-memory across Windows, macOS, and Linux CI without requiring a live display server,
//! GPU swapchain, OS keyring, or global hotkey/tray hooks.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_engine::apply_text_transform;
use cbx_model::{
    AppPasteFormatMode, AppPasteShortcutMode, CapturedClipboardEvent, CapturedNativeFormat,
    ClipboardPayload, DEFAULT_COLOR_PICKER_GRID_RADIUS, FilterTab, ListItemStyle,
    MouseTriggerButton, OsKind, PasteActionMode, RgbColor, ScreenPixelGrid, SettingsTab,
    SmartSubtype, TextTransformKind, TrayAction, VaultCategory, VaultEntryDraft,
};
use cbx_shell_fsm::QueueAdvanceOutcome;
use gpui_kit::{
    AppContext, Modifiers, MouseButton, Styled, TestAppContext, VisualTestContext, point, px, size,
};
use zeroize::Zeroizing;

use crate::runtime::AppRuntime;
use crate::shell::tray_menu::{TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH, TrayMenuCommand, TrayMenuView};
use crate::shell::{AppWorkspaceView, window_shadow_margin};

static HEADLESS_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static HEADLESS_UI_SERIAL_LOCK: Mutex<()> = Mutex::new(());

/// Serializes headless GPUI tests that share process-wide `WindowInputArbiter`, global locale,
/// and OS clipboard state, resetting transient input guards before each test begins.
pub(crate) fn acquire_headless_ui_test_lock() -> MutexGuard<'static, ()> {
    let guard = HEADLESS_UI_SERIAL_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cbx_ui_primitives::reset_window_input_arbiter();
    crate::i18n::set_locale("zh-CN");
    guard
}

pub(crate) struct IsolatedTestDir(PathBuf);

impl IsolatedTestDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = HEADLESS_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cbx_headless_ui_{prefix}_{}_{nanos}_{seq}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&path);
        Self(path)
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for IsolatedTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn build_test_runtime(dir: &IsolatedTestDir) -> Option<Rc<AppRuntime>> {
    let res = AppRuntime::new_for_headless_ui_test(dir.path());
    assert!(
        res.is_ok(),
        "failed to bootstrap isolated headless UI test runtime: {:?}",
        res.err()
    );
    res.ok()
}

pub(crate) fn ingest_text(rt: &AppRuntime, text: &str, app_name: &str, ts_ms: i64) {
    let event = CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some(app_name.to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    };
    let res = rt.engine.ingest_event(event);
    assert!(
        res.is_ok(),
        "ingest_event should succeed for test fixture: {res:?}"
    );
}

fn open_tray_menu_for_test(
    cx: &mut TestAppContext,
    runtime: Rc<AppRuntime>,
    received: Rc<RefCell<Vec<TrayMenuCommand>>>,
) -> Option<(VisualTestContext, gpui_kit::AnyWindowHandle)> {
    let pad = window_shadow_margin() * 2.0;
    cx.update(gpui_kit::init);
    let sink = Rc::clone(&received);
    let handle = cx.open_window(
        size(px(TRAY_MENU_WIDTH + pad), px(TRAY_MENU_HEIGHT + pad)),
        move |window, cx| {
            let view = cx.new(|cx| {
                TrayMenuView::new(
                    runtime,
                    Rc::new(move |cmd| {
                        sink.borrow_mut().push(cmd);
                    }),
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
    for selector in [
        "tray-menu-shadow-host",
        "tray-menu-card",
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

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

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

    // Toggle CompactSingleLine (31px) row density and verify headless draw succeeds.
    runtime.update_config(|cfg| cfg.list_item_style = ListItemStyle::CompactSingleLine);
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_search_query("", cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 3);
    runtime.update_config(|cfg| cfg.list_item_style = ListItemStyle::DefaultTwoLine);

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

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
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
        .engine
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
    let insert_res = runtime.engine.create_vault_entry(draft);
    assert!(insert_res.is_ok(), "vault insert failed: {insert_res:?}");
    let _ = runtime.engine.lock_vault();
    let _ = runtime.engine.sync_barrier();
    assert!(!runtime.render_snapshot().vault_unlocked);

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
    assert!(!runtime.render_snapshot().vault_unlocked);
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
    assert!(runtime.render_snapshot().vault_unlocked);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 1);

    // Re-lock and refresh UI: immediately clears visible vault rows and selection.
    let _ = runtime.engine.lock_vault();
    let _ = runtime.engine.sync_barrier();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 0);
    assert!(!vcx.read(|cx| history.read(cx).test_selected_vault_is_some()));

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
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

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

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
    let ingest_res = runtime.engine.ingest_event(CapturedClipboardEvent {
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
    runtime.set_compact_mode(false);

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

    let after_edit = runtime.engine.load_cold_clip(clip_id);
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
        runtime.engine.load_paste_payload(clip_id, false).ok(),
        Some(ClipboardPayload::Text {
            plain: "derived-clean-override".to_owned(),
        })
    );
    assert!(vcx.debug_bounds("meta-derived-badge").is_some());
    assert!(vcx.debug_bounds("top-restore-original-chip").is_some());

    // Verify 31px compact single-line row rendering with derived badge also draws cleanly.
    runtime.update_config(|cfg| cfg.list_item_style = ListItemStyle::CompactSingleLine);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    runtime.update_config(|cfg| cfg.list_item_style = ListItemStyle::DefaultTwoLine);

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
        runtime.engine.load_paste_payload(clip_id, false).ok(),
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
    assert!(runtime.snapshot_config().dual_channel_image_paste);

    if let Some(b) = dual_bounds {
        let pt = b.center();
        vcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
    }
    assert!(!runtime.snapshot_config().dual_channel_image_paste);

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
        runtime.snapshot_config().external_editor_command,
        "code --reuse-window"
    );

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

#[gpui_kit::test]
fn workspace_headless_sequential_queue_transforms_app_rules_and_hotkeys(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("sequential_queue_and_rules");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.update_config(|c| {
        c.paste_mode = PasteActionMode::CopyOnly;
    });

    ingest_text(&runtime, "cell-alpha", "Excel", 1_700_000_101_000);
    ingest_text(&runtime, "cell-beta", "Excel", 1_700_000_102_000);
    ingest_text(
        &runtime,
        "parseHTTPResponseURL",
        "VSCode",
        1_700_000_103_000,
    );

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
    assert!(vcx.debug_bounds("topbar-queue-record-btn").is_some());

    // 2. Render the real standalone external context-menu popup for the first text clip and verify
    //    all 13 transform chips render cleanly.
    let built_menu = vcx.read(|cx| history.read(cx).build_context_menu_for_row(0));
    assert!(built_menu.is_some());
    if let Some(menu) = built_menu {
        let rt_popup = Rc::clone(&runtime);
        let popup_handle = cx.open_window(size(px(300.0), px(520.0)), move |window, cx| {
            let view = cx.new(|cx| {
                crate::shell::context_popup::ExternalContextPopupView::new(
                    rt_popup,
                    menu,
                    Rc::new(|_| {}),
                    Rc::new(|| {}),
                    window,
                    cx,
                )
            });
            gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
        });
        let mut popup_vcx = VisualTestContext::from_window(popup_handle.into(), cx);
        redraw_headless(&mut popup_vcx);
        for chip_sel in [
            "ctx-clean-trim",
            "ctx-clean-single-line",
            "ctx-clean-lower",
            "ctx-clean-upper",
            "ctx-clean-merge-pdf",
            "ctx-clean-dedup-sort",
            "ctx-clean-escape-quotes",
            "ctx-clean-unescape-quotes",
            "ctx-case-camel",
            "ctx-case-pascal",
            "ctx-case-snake",
            "ctx-case-kebab",
            "ctx-case-screaming-snake",
        ] {
            assert!(
                popup_vcx.debug_bounds(chip_sel).is_some(),
                "expected external context-menu transform chip `{chip_sel}` to be rendered"
            );
        }
    }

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

    // 3. Load sequential paste queue, verify history banner + standby capsule badge (`1/3` -> `2/3` -> clear).
    let clip_ids: Vec<_> = runtime
        .render_snapshot()
        .clips
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(clip_ids.len(), 3);
    assert_eq!(runtime.enqueue_sequential_paste(clip_ids.clone()), 3);
    assert_eq!(runtime.paste_queue_snapshot().badge_fraction(), (1, 3));

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            let _ = h.dismiss_transient_popovers(cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("history-paste-queue-banner").is_some());
    assert!(vcx.debug_bounds("queue-banner-advance-btn").is_some());

    let first_out = runtime.advance_sequential_paste_queue_with(|_| Ok(()));
    assert!(matches!(
        first_out,
        Ok(QueueAdvanceOutcome::Advanced { item_id, .. }) if item_id == clip_ids[0]
    ));
    assert_eq!(runtime.paste_queue_snapshot().badge_fraction(), (2, 3));

    // Switch workspace into standby mini-capsule stage and verify live `2/3` progress badge renders.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| ws.test_enter_capsule_stage_immediate(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("mini-capsule-queue-badge").is_some());

    runtime.clear_sequential_paste_queue();
    assert!(!runtime.paste_queue_snapshot().is_active());

    // Toggle continuous queue recording on and off.
    assert!(runtime.toggle_sequential_queue_recording());
    assert!(runtime.paste_queue_snapshot().capture_recording);
    assert!(!runtime.toggle_sequential_queue_recording());
    assert!(!runtime.paste_queue_snapshot().is_active());

    // Restore full panel and open Settings -> General & Paste to test Per-App Paste Rules UI.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.restore_full_panel(false, false, window, cx);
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
    assert_eq!(runtime.snapshot_config().app_paste_rules.len(), 1);
    assert_eq!(
        runtime.snapshot_config().app_paste_rules[0].app_pattern,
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
    let updated_rule = runtime.snapshot_config().app_paste_rules[0].clone();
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

    runtime.update_config(|c| {
        c.mouse_trigger_button = MouseTriggerButton::MiddleClickHold;
    });
    assert!(runtime.snapshot_config().mouse_trigger_button.is_enabled());

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

pub(crate) fn click_debug_selector(
    vcx: &mut VisualTestContext,
    selector: &'static str,
    mods: Modifiers,
) {
    let bounds = vcx.debug_bounds(selector);
    assert!(bounds.is_some(), "missing rendered bounds for `{selector}`");
    if let Some(b) = bounds {
        vcx.simulate_mouse_down(b.center(), MouseButton::Left, mods);
        vcx.simulate_mouse_up(b.center(), MouseButton::Left, mods);
        vcx.run_until_parked();
    }
}

pub(crate) fn redraw_headless(vcx: &mut VisualTestContext) {
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
}

#[gpui_kit::test]
fn workspace_headless_word_explode_color_picker_tags_and_eviction_pool(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("word_explode_color_tags_eviction");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.update_config(|c| c.paste_mode = PasteActionMode::CopyOnly);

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

    // 2. Native Screen Magnifier Color Picker: capability gate, 9x9 grid injection, 1px arrow nudge & `#RRGGBB` ingestion.
    assert_eq!(
        vcx.debug_bounds("topbar-color-picker-btn").is_some(),
        runtime.platform.supports_screen_color_picker()
    );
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
        let snap_after_pick = runtime.render_snapshot();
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
    runtime.update_config(|c| c.retention.max_items = 1);
    let _ = runtime.engine.sync_barrier();
    assert_eq!(runtime.render_snapshot().pending_eviction.item_count, 1);
    assert_eq!(runtime.render_snapshot().total_clip_count, 3);
    assert_eq!(runtime.engine.prune_retention().unwrap_or(0), 0);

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
    assert_eq!(runtime.render_snapshot().pending_eviction.item_count, 0);
    assert_eq!(runtime.render_snapshot().total_clip_count, 4);

    assert_eq!(runtime.engine.prune_retention().unwrap_or(0), 1);
    let _ = runtime.engine.sync_barrier();
    redraw_headless(&mut vcx);

    click_debug_selector(
        &mut vcx,
        "storage-eviction-purge-now-btn",
        Modifiers::none(),
    );
    assert_eq!(runtime.render_snapshot().pending_eviction.item_count, 0);
    assert_eq!(runtime.render_snapshot().total_clip_count, 3);

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

#[gpui_kit::test]
fn counterexample_slim_topbar_image_zoom_credits_and_settings_width_invariants(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("slim_topbar_img_zoom_credits");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.update_config(|c| c.smooth_collapse_animation = false);

    let png_bytes = include_bytes!("../../../assets/brand/tray_icon_64.png").to_vec();
    let img_event = CapturedClipboardEvent {
        payload: ClipboardPayload::Image {
            png_bytes,
            width: 1080,
            height: 1920,
        },
        native_formats: Vec::new(),
        source_app_name: Some("Snipaste".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_000_500_000,
    };
    assert!(runtime.engine.ingest_event(img_event).is_ok());

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(540.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    // 1. Image zoom segmented chips (`Fit` + `1:1`) for a `1080x1920` portrait screenshot must render
    //    both chips clearly and center the `1:1` canvas directly on the image midpoint instead of a
    //    blank top-left corner.
    assert!(vcx.debug_bounds("top-img-fit-chip").is_some());
    assert!(vcx.debug_bounds("top-img-scale-chip").is_some());
    let fit_bounds = vcx.debug_bounds("preview-img-fit-box");
    assert!(
        fit_bounds
            .is_some_and(|b| f32::from(b.size.width) > 100.0 && f32::from(b.size.height) > 80.0),
        "fit image preview container collapsed: {fit_bounds:?}"
    );
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    let scroll_bounds = vcx.debug_bounds("preview-img-actual-scroll");
    let node_bounds = vcx.debug_bounds("preview-img-actual-node");
    assert!(
        scroll_bounds
            .is_some_and(|b| f32::from(b.size.width) > 100.0 && f32::from(b.size.height) > 80.0),
        "1:1 actual-size image preview container collapsed to empty bounds: {scroll_bounds:?}"
    );
    if let (Some(sb), Some(nb)) = (scroll_bounds, node_bounds) {
        assert_eq!(
            (f32::from(nb.size.width), f32::from(nb.size.height)),
            (1080.0, 1920.0)
        );
        let sb_cx = f32::from(sb.origin.x) + f32::from(sb.size.width) * 0.5;
        let sb_cy = f32::from(sb.origin.y) + f32::from(sb.size.height) * 0.5;
        let nb_cx = f32::from(nb.origin.x) + f32::from(nb.size.width) * 0.5;
        let nb_cy = f32::from(nb.origin.y) + f32::from(nb.size.height) * 0.5;
        assert!(
            (nb_cx - sb_cx).abs() <= 1.5 && (nb_cy - sb_cy).abs() <= 1.5,
            "1:1 image node must center symmetrically inside viewport: viewport={sb:?}, node={nb:?}"
        );
    } else {
        panic!("missing 1:1 image node bounds: {node_bounds:?}");
    }
    click_debug_selector(&mut vcx, "top-img-fit-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("preview-img-fit-box").is_some());

    // 2. Slim mode TopBar strips secondary tool buttons (`queue`, `color_picker`, `lan_drop`) to keep search input wide.
    let history = vcx.read(|cx| workspace.read(cx).test_history());
    assert!(vcx.debug_bounds("topbar-queue-record-btn").is_some());
    assert!(vcx.debug_bounds("topbar-batch-manage-btn").is_some());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.apply_slim_mode(true, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("topbar-queue-record-btn").is_none());
    assert!(vcx.debug_bounds("topbar-color-picker-btn").is_none());
    assert!(vcx.debug_bounds("topbar-lan-drop-btn").is_none());
    assert!(vcx.debug_bounds("topbar-batch-manage-btn").is_none());

    // 3. Opening Settings while `is_compact_mode == true` and `AutoHide` is active keeps `is_on_settings() == true`,
    //    and clicking `[Credits]` (`about-notices-btn`) opens the instant offline credits island without blocking.
    runtime.update_config(|c| {
        c.is_compact_mode = true;
        c.blur_behavior = cbx_model::WindowBlurBehavior::AutoHide;
    });
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::AboutUpdates), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.read(|cx| workspace.read(cx).is_on_settings()));
    assert!(vcx.debug_bounds("about-notices-btn").is_some());

    click_debug_selector(&mut vcx, "about-notices-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("settings-credits-island").is_some());

    click_debug_selector(&mut vcx, "credits-back-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("settings-credits-island").is_none());

    // 4. Clicking `[Prune Expired]` and `[Reclaim Space (VACUUM)]` on Storage & Backup immediately
    //    renders both the in-card confirmation banner and the viewport-anchored floating feedback toast.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::StorageBackup), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("settings-prune-now").is_some());
    assert!(vcx.debug_bounds("settings-reclaim-disk-space").is_some());
    assert!(
        vcx.debug_bounds("settings-retention-status-banner")
            .is_none()
    );

    click_debug_selector(&mut vcx, "settings-prune-now", Modifiers::none());
    redraw_headless(&mut vcx);
    let island_bounds = vcx.debug_bounds("settings-content-island");
    let inline_banner = vcx.debug_bounds("settings-retention-status-banner");
    let toast_pill = vcx.debug_bounds("settings-feedback-toast");
    assert!(
        inline_banner.is_some() && toast_pill.is_some(),
        "storage prune button rendered no visible feedback: inline={inline_banner:?}, toast={toast_pill:?}"
    );
    if let (Some(ib), Some(tb)) = (island_bounds, toast_pill) {
        assert!(
            f32::from(tb.origin.y) + f32::from(tb.size.height)
                <= f32::from(ib.origin.y) + f32::from(ib.size.height) + 1.0,
            "floating feedback toast overflowed below visible settings island: island={ib:?}, toast={tb:?}"
        );
    }

    click_debug_selector(&mut vcx, "settings-reclaim-disk-space", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(
        vcx.debug_bounds("settings-retention-status-banner")
            .is_some()
    );
    assert!(vcx.debug_bounds("settings-feedback-toast").is_some());

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

#[gpui_kit::test]
fn headless_dual_pane_batch_manage_select_delete_undo_and_slim_isolation(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("dual_batch_manage_isolation");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.update_config(|c| {
        c.smooth_collapse_animation = false;
        c.hide_favorites_in_all = false;
    });

    ingest_text(&runtime, "pinned-protected", "Notes", 1_700_000_001_000);
    ingest_text(&runtime, "starred-protected", "Notes", 1_700_000_002_000);
    ingest_text(&runtime, "temp-alpha", "Editor", 1_700_000_003_000);
    ingest_text(&runtime, "temp-beta", "Browser", 1_700_000_004_000);
    let _ = runtime.engine.sync_barrier();
    let snap = runtime.render_snapshot();
    if let Some(pin_id) = snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("pinned-protected"))
        .map(|c| c.id)
    {
        let _ = runtime.engine.pin_item(pin_id);
    }
    if let Some(fav_id) = snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("starred-protected"))
        .map(|c| c.id)
    {
        let _ = runtime.engine.toggle_favorite(fav_id);
    }
    let _ = runtime.engine.sync_barrier();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(540.0)), move |window, cx| {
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
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 4);

    // Clicking the dual-pane batch management button reveals both the left header strip and right batch dock.
    click_debug_selector(&mut vcx, "topbar-batch-manage-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));
    assert!(vcx.debug_bounds("batch-manage-header-strip").is_some());
    assert!(vcx.debug_bounds("right-pane-batch-dock").is_some());

    // Select All Unpinned skips both top-pinned and favorited clips, then bulk-deletes only the 2 temporary clips.
    click_debug_selector(&mut vcx, "batch-select-all-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "multi-batch-delete-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 2);

    // Atomic UndoBatch restores both deleted clips in a single undo step.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_undo_last_delete(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 4);

    // Collapsing to single-column slim mode strictly exits batch mode and hides all batch UI surfaces.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.apply_slim_mode(true, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));
    assert!(vcx.debug_bounds("batch-manage-header-strip").is_none());
    assert!(vcx.debug_bounds("right-pane-batch-dock").is_none());

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}
