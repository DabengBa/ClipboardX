//! Headless GPUI integration tests verifying settings pages rendered inside the shell workspace.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_domain::{Locale, SettingsTab, UpdateReleaseInfo, WindowPopupPosition};
use cbx_host::runtime::UpdateState;
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime};
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};
use gpui_kit::{AppContext, Modifiers, TestAppContext, VisualTestContext, px, size};

use crate::AppWorkspaceView;

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn headless_release_notes_summary_and_full_island_render_structured_markdown(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("release_notes_markdown");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.portable.locale = Locale::ZhCn;
    });
    runtime.test_set_update_status(UpdateState::Available(UpdateReleaseInfo {
        version: "0.8.17".to_owned(),
        published_at: "2026-12-18T00:00:00Z".to_owned(),
        release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.8.17".to_owned(),
        notes: "\
> 全面升级更新日志结构化 Markdown 富文本排版与 `SettingsTypography` 统一规范。

### ✨ 新功能与体验升级
- **支持 `Argon2id` 行内代码高亮**：参见 [发布说明](https://github.com/GXSZone/ClipboardX) 与 #168
- **唤窗默认复位顶部**：解决翻页后重新唤出找不到最新内容的问题
- **单栏分组筛选弹窗**：工具箱与快捷键语义完全统一
- **Bento 卡片层次重构**：同步设置页彻底对齐项目视觉规范
- **全岛滚动卡片流**：支持二级子项与有序列表

---

### ✨ Structured Release Notes (English)
> Upgrades in-app changelog rendering with `StyledText` spans and Bento cards.

- **Inline `Argon2id` Highlighting**: Clean typography for #168.
"
        .to_owned(),
        download_url: "https://github.com/GXSZone/ClipboardX/releases/download/v0.8.17/app.zip"
            .to_owned(),
        sha256_hex: "a".repeat(64),
        signature_hex: "b".repeat(128),
    }));

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(620.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        cbx_ui_primitives::BorderlessWindowRoot::new(view, window, cx)
    });
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::AboutUpdates), window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    assert!(
        vcx.debug_bounds("about-release-notes-summary-well")
            .is_some(),
        "About page must render structured release notes summary well"
    );
    assert!(
        vcx.debug_bounds("about-summary-expand-more-link").is_some(),
        "summary well with >4 items must expose clickable expand-more footer link"
    );

    click_debug_selector(
        &mut vcx,
        "about-summary-expand-more-link",
        Modifiers::none(),
    );
    redraw_headless(&mut vcx);

    assert!(
        vcx.debug_bounds("settings-release-notes-island").is_some(),
        "clicking expand link must open full-island release notes reader"
    );
    assert!(
        vcx.debug_bounds("release-notes-summary-quote").is_some(),
        "full-island release notes reader must render the blockquote callout card"
    );
    assert!(
        vcx.debug_bounds("about-full-release-notes-scroll")
            .is_some(),
        "full-island release notes reader must render scrollable section cards"
    );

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
fn window_sticker_settings_switches_screen_center_and_follow_cursor_monitor(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("window_sticker_popup_monitor");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(560.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        cbx_ui_primitives::BorderlessWindowRoot::new(view, window, cx)
    });
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::WindowSticker), window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    // All five popup-position segments (`AutoEdge`, `ScreenCenter`, `FollowCursor`,
    // `FollowCaret`, `RememberLast`) and the `follow_cursor_monitor` switch render cleanly.
    for sel in [
        "popup-pos-seg-0",
        "popup-pos-seg-1",
        "popup-pos-seg-2",
        "popup-pos-seg-3",
        "popup-pos-seg-4",
    ] {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "missing popup position pill `{sel}`"
        );
    }
    assert!(vcx.debug_bounds("toggle-follow-cursor-monitor").is_some());
    assert_eq!(
        runtime.config().snapshot_config().portable.popup_position,
        WindowPopupPosition::AutoEdge
    );
    assert!(
        runtime
            .config()
            .snapshot_config()
            .portable
            .follow_cursor_monitor
    );

    // Select `ScreenCenter` (`popup-pos-seg-1`) and verify config updates.
    click_debug_selector(&mut vcx, "popup-pos-seg-1", Modifiers::none());
    redraw_headless(&mut vcx);
    assert_eq!(
        runtime.config().snapshot_config().portable.popup_position,
        WindowPopupPosition::ScreenCenter
    );

    // Toggle `follow_cursor_monitor` off and verify user intent is persisted.
    click_debug_selector(&mut vcx, "toggle-follow-cursor-monitor", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(
        !runtime
            .config()
            .snapshot_config()
            .portable
            .follow_cursor_monitor
    );

    // Switching to `FollowCursor` (`popup-pos-seg-2`) locks the toggle visually without
    // overwriting the user's explicit `follow_cursor_monitor = false` preference.
    click_debug_selector(&mut vcx, "popup-pos-seg-2", Modifiers::none());
    redraw_headless(&mut vcx);
    assert_eq!(
        runtime.config().snapshot_config().portable.popup_position,
        WindowPopupPosition::FollowCursor
    );
    click_debug_selector(&mut vcx, "toggle-follow-cursor-monitor", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(
        !runtime
            .config()
            .snapshot_config()
            .portable
            .follow_cursor_monitor
    );

    // Switching back to `ScreenCenter` and re-enabling `follow_cursor_monitor` restores `true`.
    click_debug_selector(&mut vcx, "popup-pos-seg-1", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "toggle-follow-cursor-monitor", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(
        runtime
            .config()
            .snapshot_config()
            .portable
            .follow_cursor_monitor
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
