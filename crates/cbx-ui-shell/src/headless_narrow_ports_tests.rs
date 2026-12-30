//! Headless GPUI verification proving that the hover preview popup, desktop pin sticker, and
//! external right-click context menu can be constructed and driven solely by minimal in-memory
//! narrow capability ports with zero `AppRuntime`, zero `Host`, and zero SQLite handles.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use cbx_domain::{
    AppConfig, ClipItem, ClipItemId, ClipKind, ClipSummary, ClipboardPayload, ClipboardXError,
    SmartSubtype,
};
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::view_ports::{ContextMenuPort, HoverPreviewPort, PinStickerPort};
use cbx_ui_history::HoverPreviewContent;
use cbx_ui_history::overlays::BuiltContextMenu;
use cbx_ui_history::preview::PreparedPreview;
use gpui_kit::{TestAppContext, VisualTestContext, prelude::*, px, size};

use crate::context_popup::ExternalContextPopupView;
use crate::hover_preview::{HoverPreviewPopupView, HoverPreviewSpec, compute_spec_geometry};
use crate::pin_sticker::{PinStickerPayload, PinStickerView};

fn sample_text_clip(id: i64, text: &str) -> ClipItem {
    ClipItem {
        summary: ClipSummary {
            id: ClipItemId(id),
            content_hash: format!("hash-{id}"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: text.to_owned(),
            ocr_text: String::new(),
            alias: String::new(),
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: Some("FakeEditor".to_owned()),
            is_favorite: false,
            pin_order: None,
            group_id: None,
            use_count: 1,
            byte_size: text.len() as u64,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
            sync_uuid: String::new(),
            derived_text: None,
            has_native_formats: false,
            tags: Vec::new(),
            match_snippet: None,
        },
        full_text: text.to_owned(),
        formats: Vec::new(),
    }
}

struct FakeHoverPreviewPort {
    cfg: Arc<AppConfig>,
    zoom_writes: RefCell<Vec<(bool, i32)>>,
    copied_payloads: RefCell<Vec<ClipboardPayload>>,
    toasts: RefCell<Vec<String>>,
    fail_copy: Cell<bool>,
}

impl FakeHoverPreviewPort {
    fn new() -> Self {
        Self {
            cfg: Arc::new(AppConfig::default()),
            zoom_writes: RefCell::new(Vec::new()),
            copied_payloads: RefCell::new(Vec::new()),
            toasts: RefCell::new(Vec::new()),
            fail_copy: Cell::new(false),
        }
    }
}

impl HoverPreviewPort for FakeHoverPreviewPort {
    fn snapshot_config(&self) -> Arc<AppConfig> {
        Arc::clone(&self.cfg)
    }

    fn persist_hover_zoom_steps(&self, is_image: bool, steps: i32) {
        self.zoom_writes.borrow_mut().push((is_image, steps));
    }

    fn cursor_screen_pos(&self) -> Option<(i32, i32)> {
        Some((200, 200))
    }

    fn is_own_process_foreground(&self) -> bool {
        true
    }

    fn is_left_mouse_button_down(&self) -> bool {
        false
    }

    fn is_cursor_over_main_window(&self) -> Option<bool> {
        Some(false)
    }

    fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), ClipboardXError> {
        if self.fail_copy.get() {
            return Err(ClipboardXError::validation("injected copy failure"));
        }
        self.copied_payloads.borrow_mut().push(payload.clone());
        Ok(())
    }

    fn push_toast(&self, message: String) {
        self.toasts.borrow_mut().push(message);
    }

    fn local_utc_offset_seconds(&self) -> i32 {
        8 * 3600
    }

    fn open_external_url(&self, _url: &str) -> Result<(), ClipboardXError> {
        Ok(())
    }

    fn reveal_file_in_os(&self, _raw_path: &str) -> Result<(), ClipboardXError> {
        Ok(())
    }
}

struct FakePinStickerPort {
    cfg: Arc<AppConfig>,
    pasted_ids: RefCell<Vec<(ClipItemId, bool, bool)>>,
    copied_snippets: RefCell<Vec<ClipboardPayload>>,
}

impl FakePinStickerPort {
    fn new() -> Self {
        Self {
            cfg: Arc::new(AppConfig::default()),
            pasted_ids: RefCell::new(Vec::new()),
            copied_snippets: RefCell::new(Vec::new()),
        }
    }
}

impl PinStickerPort for FakePinStickerPort {
    fn snapshot_config(&self) -> Arc<AppConfig> {
        Arc::clone(&self.cfg)
    }

    fn execute_paste(
        &self,
        id: ClipItemId,
        plain_only: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        self.pasted_ids
            .borrow_mut()
            .push((id, plain_only, copy_only));
        Ok(())
    }

    fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), ClipboardXError> {
        self.copied_snippets.borrow_mut().push(payload.clone());
        Ok(())
    }

    fn trigger_ocr_now(&self, _id: ClipItemId) {}
}

struct FakeContextMenuPort {
    cfg: Arc<AppConfig>,
}

impl ContextMenuPort for FakeContextMenuPort {
    fn snapshot_config(&self) -> Arc<AppConfig> {
        Arc::clone(&self.cfg)
    }
}

#[gpui_kit::test]
fn fake_hover_preview_port_constructs_and_drives_preview_without_runtime(cx: &mut TestAppContext) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let fake = Rc::new(FakeHoverPreviewPort::new());
    let port: Rc<dyn HoverPreviewPort> = Rc::clone(&fake) as Rc<dyn HoverPreviewPort>;

    let item = sample_text_clip(42, "minimal-fake-preview-body");
    let prepared = PreparedPreview::from_item(&item);
    let content = HoverPreviewContent::Clip {
        item: Rc::new(item),
        prepared: Rc::new(prepared),
        image: None,
        image_orig_dims: (0, 0),
    };
    let geom = compute_spec_geometry(&content);
    let spec = HoverPreviewSpec {
        content,
        geometry: geom,
        opened_on_left: false,
        anchor_row_center_y: 120,
    };

    let view_slot: Rc<RefCell<Option<gpui_kit::Entity<HoverPreviewPopupView>>>> =
        Rc::new(RefCell::new(None));
    let capture = Rc::clone(&view_slot);
    let handle = cx.open_window(size(px(460.0), px(420.0)), move |window, cx| {
        let view =
            cx.new(|cx| HoverPreviewPopupView::new(port, spec, Rc::new(Cell::new(1)), window, cx));
        *capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let Some(popup) = view_slot.borrow_mut().take() else {
        panic!("expected HoverPreviewPopupView entity");
    };
    vcx.update(|window, cx| {
        popup.update(cx, |view, cx| {
            view.test_step_zoom(2, window, cx);
            view.copy_text_with_feedback("k1", "copied-from-fake".to_owned(), cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    assert_eq!(*fake.zoom_writes.borrow(), vec![(false, 2)]);
    assert_eq!(fake.copied_payloads.borrow().len(), 1);
    assert!(fake.toasts.borrow().is_empty());

    // Inject copy failure and verify error surfaces as toast via narrow port.
    fake.fail_copy.set(true);
    vcx.update(|_, cx| {
        popup.update(cx, |view, cx| {
            view.copy_text_with_feedback("k2", "will-fail".to_owned(), cx);
        });
    });
    assert_eq!(fake.toasts.borrow().len(), 1);
}

#[gpui_kit::test]
fn fake_pin_sticker_and_context_menu_ports_render_without_runtime(cx: &mut TestAppContext) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);

    // 1. PinStickerView driven purely by FakePinStickerPort.
    let fake_pin = Rc::new(FakePinStickerPort::new());
    let pin_port: Rc<dyn PinStickerPort> = Rc::clone(&fake_pin) as Rc<dyn PinStickerPort>;
    let item = sample_text_clip(77, "sticky-note-from-fake-port");
    let prepared = PreparedPreview::from_item(&item);
    let payload = PinStickerPayload {
        sticker_id: 1,
        item: Rc::new(item),
        prepared: Rc::new(prepared),
        image: None,
        base_w: 320.0,
        base_h: 180.0,
    };
    let pin_slot: Rc<RefCell<Option<gpui_kit::Entity<PinStickerView>>>> =
        Rc::new(RefCell::new(None));
    let pin_capture = Rc::clone(&pin_slot);
    let pin_win = cx.open_window(size(px(360.0), px(220.0)), move |window, cx| {
        let view =
            cx.new(|cx| PinStickerView::new(pin_port, payload, Rc::new(|_, _| {}), window, cx));
        *pin_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let mut pin_vcx = VisualTestContext::from_window(pin_win.into(), cx);
    pin_vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let Some(pin_entity) = pin_slot.borrow_mut().take() else {
        panic!("expected PinStickerView entity");
    };
    pin_vcx.update(|window, cx| {
        pin_entity.update(cx, |view, cx| {
            view.sync_theme(window, cx);
            view.copy_primary_content(cx);
            view.copy_plain_snippet("snippet-only".to_owned(), cx);
        });
        let _ = window.draw(cx);
    });
    assert_eq!(
        *fake_pin.pasted_ids.borrow(),
        vec![(ClipItemId(77), false, true)]
    );
    assert_eq!(fake_pin.copied_snippets.borrow().len(), 1);

    // 2. ExternalContextPopupView driven purely by FakeContextMenuPort.
    let menu_port: Rc<dyn ContextMenuPort> = Rc::new(FakeContextMenuPort {
        cfg: Arc::new(AppConfig::default()),
    });
    let menu = BuiltContextMenu {
        base_width: 220.0,
        sections: Vec::new(),
        clean_source: None,
        clean_intent: None,
    };
    let menu_win = cx.open_window(size(px(260.0), px(180.0)), move |window, cx| {
        let view = cx.new(|cx| {
            ExternalContextPopupView::new(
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
    let mut menu_vcx = VisualTestContext::from_window(menu_win.into(), cx);
    menu_vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
}

#[test]
fn production_host_projects_all_six_narrow_capabilities_accurately() {
    let dir = cbx_host::test_support::IsolatedTestDir::new("narrow-cap-prod");
    let Some(runtime) = cbx_host::test_support::build_test_runtime(&dir) else {
        panic!("expected isolated test runtime");
    };
    let host = cbx_client::Host::new(Rc::clone(&runtime) as Rc<dyn cbx_ipc::host::HostPorts>);

    let query = host.query_capability();
    let command = host.command_capability();
    let preview = host.preview_capability();
    let vault = host.vault_capability();
    let settings = host.settings_capability();
    let lifecycle = host.lifecycle_capability();

    // 1. Command writes a clip item; Query reads it back without mutation or shutdown access.
    let item_id = command
        .history()
        .create_text_item("capability-prod-check".to_owned(), String::new(), None)
        .expect("command capability should create a text clip");
    lifecycle
        .engine()
        .sync_barrier()
        .expect("lifecycle barrier should succeed");
    let cold = query
        .history()
        .load_cold_clip(item_id)
        .expect("query capability should load the created clip");
    assert_eq!(cold.full_text, "capability-prod-check");

    // 2. Preview reads config, persists hover zoom steps, and pushes a toast.
    let before_zoom = preview
        .config()
        .snapshot_config()
        .window
        .hover_text_zoom_steps;
    let target_zoom = if before_zoom == 2 { 3 } else { 2 };
    preview
        .config()
        .persist_hover_zoom_steps(false, target_zoom);
    assert_eq!(
        preview
            .config()
            .snapshot_config()
            .window
            .hover_text_zoom_steps,
        target_zoom
    );
    preview.push_toast("preview-toast-ok".to_owned());
    assert_eq!(
        lifecycle.shell().take_pending_toast().as_deref(),
        Some("preview-toast-ok")
    );

    // 3. Settings observes non-secret maintenance counts without vault secret decryption access.
    let status = settings.maintenance().maintenance_status();
    assert!(status.total_clip_count >= 1);
    assert!(!status.vault_unlocked);

    // 4. Vault locks cleanly via its narrow session port.
    assert!(vault.session().lock_vault_session().is_ok());

    // 5. Lifecycle controls visibility and clean engine shutdown.
    lifecycle.engine().set_ui_visible(false);
    lifecycle.engine().shutdown();
}
