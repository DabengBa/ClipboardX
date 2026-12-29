//! Desktop sticker admission, asynchronous loading and native window lifecycle.

use crate::ShellController;
use crate::effect_executor::schedule_pin_sticker_window_bind;
use crate::pin_sticker::{
    PinStickerAdmission, PinStickerLoad, PinStickerPayload, PinStickerView, compute_pin_base_size,
    decode_sticker_data_uri_image, next_cascade_offset, pin_window_total_size,
    scale_pin_base_size_for_ui_scale,
};
use cbx_config::t;
use cbx_domain::{ClipItem, ClipItemId, ClipKind, SmartSubtype, WindowRole};
use cbx_ipc::host::UiEvent;
use cbx_platform_shared::NativeWindowHandle;
use cbx_ui_core::image_decode::load_image_for_tier_from_item_off_thread;
use cbx_ui_core::image_registry::{CachedGpuImage, ImagePreviewLoadTier};
use cbx_ui_core::platform_bridge::{
    extract_native_window_handle, mount_borderless_window_root, window_options_for_role,
};
use cbx_ui_history::preview::PreparedPreview;
use gpui_kit::{AnyWindowHandle, App, AppContext, Bounds, Entity, WindowBounds, point, px, size};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

struct LoadedPinSticker {
    item: ClipItem,
    prepared: PreparedPreview,
    image: Option<CachedGpuImage>,
    image_dims: (u32, u32),
    reusable_image: bool,
}

impl ShellController {
    pub(super) fn open_pin_sticker(&mut self, item_id: ClipItemId, cx: &mut App) {
        self.close_hover_preview(cx);
        let (data, _, privacy) = self.ports.query().live_epochs();
        match self.pin_sticker_loads.enqueue(item_id, (data, privacy)) {
            PinStickerAdmission::Start(load) => self.spawn_pin_sticker_load(load, cx),
            PinStickerAdmission::Queued | PinStickerAdmission::Duplicate => {}
            PinStickerAdmission::Full => {
                self.ports
                    .shell()
                    .push_toast(t!("toast.pin_sticker_queue_full").into_owned());
                self.ports.shell().notify_ui(UiEvent::HistoryUpdated);
            }
        }
    }

    fn report_sticker_failure(&self) {
        self.ports
            .shell()
            .push_toast(t!("toast.pin_sticker_failed").into_owned());
        self.ports.shell().notify_ui(UiEvent::HistoryUpdated);
    }

    fn finish_pin_sticker_load(&mut self, load: PinStickerLoad, cx: &mut App) -> bool {
        let current = self.pin_sticker_loads.finish(load);
        if let Some(next) = self.pin_sticker_loads.start_next() {
            self.spawn_pin_sticker_load(next, cx);
        }
        current
    }

    fn spawn_pin_sticker_load(&self, load: PinStickerLoad, cx: &mut App) {
        let item_id = load.item;
        let (data_epoch, privacy_epoch) = load.epochs;
        let history = self.ports.query();
        let desktop = self.ports.desktop();
        let workspace = self.workspace_history(cx).map(|view| view.downgrade());
        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let query = Arc::clone(&history);
            let Some((item, prepared)) = cx
                .background_executor()
                .spawn(async move {
                    if !query.authorize_clip_access(item_id, data_epoch, privacy_epoch) {
                        return None;
                    }
                    let item = query.load_cold_clip(item_id).ok()?;
                    let prepared = PreparedPreview::from_item(&item);
                    Some((item, prepared))
                })
                .await
            else {
                if let Some(ctrl) = weak_ctrl.upgrade() {
                    cx.update(|cx| {
                        let mut shell = ctrl.borrow_mut();
                        if shell.finish_pin_sticker_load(load, cx)
                            && history.authorize_clip_access(item_id, data_epoch, privacy_epoch)
                        {
                            shell.report_sticker_failure();
                        }
                    });
                }
                return;
            };
            let Some(ctrl) = weak_ctrl.upgrade() else {
                return;
            };
            if !ctrl.borrow().pin_sticker_loads.is_current(load)
                || !history.authorize_clip_access(item_id, data_epoch, privacy_epoch)
            {
                cx.update(|cx| ctrl.borrow_mut().finish_pin_sticker_load(load, cx));
                return;
            }
            let cached = cx.update(|cx| {
                let windows = cx.windows();
                let existing =
                    ctrl.borrow()
                        .pin_stickers
                        .iter()
                        .find_map(|(_, handle, _, view)| {
                            if windows.contains(handle) {
                                view.read(cx).reusable_image_for(&item, load.epochs)
                            } else {
                                None
                            }
                        });
                existing.or_else(|| {
                    workspace
                        .and_then(|view| view.upgrade())
                        .and_then(|view| view.read(cx).cached_full_image(&item))
                })
            });
            drop(ctrl);
            let query = Arc::clone(&history);
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let dims = (prepared.image_dims.0 as u32, prepared.image_dims.1 as u32);
                    let (image, image_dims, reusable_image) = if let Some((image, dims)) = cached {
                        (Some(image), dims, true)
                    } else if item.summary.kind == ClipKind::Image {
                        let full = load_image_for_tier_from_item_off_thread(
                            query.as_ref(),
                            desktop.as_ref(),
                            &item,
                            ImagePreviewLoadTier::FullResolutionOnDemand,
                        )
                        .map(|ready| {
                            let entry = ready.entry;
                            (entry.image, (entry.orig_w, entry.orig_h), entry.is_full_res)
                        });
                        match full {
                            Some((image, decoded_dims, reusable)) => {
                                let resolved = if dims.0 > 0 && dims.1 > 0 {
                                    dims
                                } else {
                                    decoded_dims
                                };
                                (Some(image), resolved, reusable)
                            }
                            None => (None, dims, false),
                        }
                    } else if item.summary.subtype == SmartSubtype::Base64 {
                        decode_sticker_data_uri_image(&item)
                            .map_or((None, (0, 0), false), |(image, w, h)| {
                                (Some(image), (w, h), true)
                            })
                    } else {
                        (None, (0, 0), false)
                    };
                    LoadedPinSticker {
                        item,
                        prepared,
                        image,
                        image_dims,
                        reusable_image,
                    }
                })
                .await;
            cx.update(|cx| {
                if let Some(ctrl) = weak_ctrl.upgrade() {
                    let mut shell = ctrl.borrow_mut();
                    if shell.pin_sticker_loads.is_current(load)
                        && history.authorize_clip_access(item_id, data_epoch, privacy_epoch)
                    {
                        if loaded.item.summary.kind == ClipKind::Image && loaded.image.is_none() {
                            shell.finish_pin_sticker_load(load, cx);
                            shell.report_sticker_failure();
                        } else {
                            shell.mount_pin_sticker(loaded, load, cx);
                        }
                    } else {
                        shell.finish_pin_sticker_load(load, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn mount_pin_sticker(&mut self, loaded: LoadedPinSticker, load: PinStickerLoad, cx: &mut App) {
        let LoadedPinSticker {
            item,
            prepared,
            image,
            image_dims,
            reusable_image,
        } = loaded;
        let epochs = load.epochs;
        let item_id = item.summary.id;
        let (raw_w, raw_h) = compute_pin_base_size(&item, &prepared, image_dims);
        let ui_scale = self.ports.config().snapshot_config().ui_scale_factor();
        let (base_w, base_h) = scale_pin_base_size_for_ui_scale(raw_w, raw_h, ui_scale);
        let (total_w, total_h) = pin_window_total_size(base_w, base_h);

        let sticker_id = self.pin_sticker_seq;
        self.pin_sticker_seq = self.pin_sticker_seq.wrapping_add(1);
        let (dx, dy) = next_cascade_offset(sticker_id);

        let active_display_id = self.active_window.as_ref().and_then(|(handle, _)| {
            handle
                .update(cx, |_, window, cx| window.display(cx).map(|d| d.id()))
                .ok()
                .flatten()
        });
        let base_bounds = WindowBounds::centered(active_display_id, size(total_w, total_h), cx);
        let cascaded_bounds = match base_bounds {
            WindowBounds::Windowed(b) => WindowBounds::Windowed(Bounds::new(
                point(b.origin.x + px(dx), b.origin.y + px(dy)),
                b.size,
            )),
            other => other,
        };

        let compositor = cx.compositor_name();
        let options =
            window_options_for_role(WindowRole::PinSticker, cascaded_bounds, true, compositor);

        let payload = PinStickerPayload {
            sticker_id,
            item: Rc::new(item),
            prepared: Rc::new(prepared),
            image,
            base_w,
            base_h,
        };

        let sticker_port: Rc<dyn cbx_ui_core::view_ports::PinStickerPort> =
            Rc::clone(&self.ports.view_ports) as Rc<dyn cbx_ui_core::view_ports::PinStickerPort>;
        let platform = Arc::clone(&self.ports.platform);
        let close_tx = self.pin_close_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        let built_view_slot: Rc<RefCell<Option<Entity<PinStickerView>>>> =
            Rc::new(RefCell::new(None));
        let built_view_capture = Rc::clone(&built_view_slot);
        let opened_native_slot: Rc<Cell<Option<NativeWindowHandle>>> = Rc::new(Cell::new(None));
        let opened_native_writer = Rc::clone(&opened_native_slot);
        let query = self.ports.query();
        let build_query = Arc::clone(&query);
        let weak_build_ctrl = self.weak_self.clone();

        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = crate::window_session::open_window(cx, options, move |window, cx| {
            let native = extract_native_window_handle(window);
            opened_native_writer.set(native);
            if !weak_build_ctrl.upgrade().is_some_and(|ctrl| {
                ctrl.try_borrow()
                    .is_ok_and(|shell| shell.pin_sticker_loads.is_current(load))
            }) || !build_query.authorize_clip_access(item_id, epochs.0, epochs.1)
            {
                struct EmptySticker;
                impl gpui_kit::Render for EmptySticker {
                    fn render(
                        &mut self,
                        _: &mut gpui_kit::Window,
                        _: &mut gpui_kit::Context<'_, Self>,
                    ) -> impl gpui_kit::IntoElement {
                        gpui_kit::div()
                    }
                }
                return mount_borderless_window_root(cx.new(|_| EmptySticker), 0.0, window, cx);
            }
            let on_close = Rc::new(move |sid: u64, _cx: &mut App| {
                let _ = close_tx.send(sid);
                wake();
            });
            let view = cx.new(|cx| {
                let mut view = PinStickerView::new(sticker_port, payload, on_close, window, cx);
                if reusable_image {
                    view.mark_reusable_image(epochs, image_dims);
                }
                view
            });
            *built_view_capture.borrow_mut() = Some(view.clone());
            mount_borderless_window_root(view, cbx_domain::LayoutSpec::WINDOW_RADIUS, window, cx)
        });

        let weak_ctrl = self.weak_self.clone();
        let pin_handoff = self.ports.paste().pending_paste_handoff();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            let built_view = built_view_slot.borrow_mut().take();
            let opened_native = opened_native_slot.get();
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, cx| {
                            if let Some(view) = built_view {
                                view.update(cx, |v, cx| v.release_gpu_resources(Some(window), cx));
                            }
                            window.remove_window();
                        });
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_frame
                            .unbind_window_role(WindowRole::PinSticker, Some(h));
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                let allowed = shell.finish_pin_sticker_load(load, cx)
                    && query.authorize_clip_access(item_id, epochs.0, epochs.1);
                match (opened, built_view) {
                    (Ok(handle), Some(view)) if allowed => {
                        shell
                            .pin_stickers
                            .push((sticker_id, handle.into(), opened_native, view));
                        schedule_pin_sticker_window_bind(opened_native, cx);
                        if pin_handoff.request.is_none()
                            && !shell.main_window_hidden
                            && shell.ports.config().snapshot_config().portable.pin_hide_panel_after_pin
                        {
                            shell.handle_after_paste(pin_handoff, cx);
                        }
                    }
                    (Err(err), _) => {
                        if let Some(h) = opened_native {
                            platform
                                .window_frame
                                .unbind_window_role(WindowRole::PinSticker, Some(h));
                        }
                        if allowed {
                            shell.report_sticker_failure();
                        }
                        tracing::warn!(error = %err, "failed to open pinned desktop sticker window");
                    }
                    (Ok(handle), view) => {
                        let _ = handle.update(cx, |_, window, cx| {
                            if let Some(view) = view {
                                view.update(cx, |v, cx| v.release_gpu_resources(Some(window), cx));
                            }
                            window.remove_window();
                        });
                        if let Some(h) = opened_native {
                            platform
                                .window_frame
                                .unbind_window_role(WindowRole::PinSticker, Some(h));
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn sync_pin_stickers_theme(&mut self, cx: &mut App) {
        let platform = Arc::clone(&self.ports.platform);
        self.pin_stickers.retain(|(_, handle, native, view)| {
            let view = view.clone();
            let alive = handle
                .update(cx, |_, window, cx| {
                    view.update(cx, |v, cx| v.sync_theme(window, cx));
                })
                .is_ok()
                || cx.windows().contains(handle);
            if !alive {
                view.update(cx, |v, cx| v.release_gpu_resources(None, cx));
                if let Some(h) = *native {
                    platform
                        .window_frame
                        .unbind_window_role(WindowRole::PinSticker, Some(h));
                }
            }
            alive
        });
    }

    /// Re-syncs all open desktop pin stickers from storage when history or background OCR updates.
    pub(super) fn refresh_pin_stickers_from_storage(&mut self, cx: &mut App) {
        if self.pin_stickers.is_empty() {
            return;
        }
        let query = self.ports.query();
        let platform = Arc::clone(&self.ports.platform);
        self.pin_stickers.retain(|(_, handle, native, view)| {
            let item_id = view.read(cx).item_id();
            let alive = if let Ok(latest) = query.load_cold_clip(item_id) {
                let view = view.clone();
                handle
                    .update(cx, |_, window, cx| {
                        view.update(cx, |v, cx| {
                            let _ = v.refresh_from_item(latest, window, cx);
                        });
                    })
                    .is_ok()
            } else {
                handle.update(cx, |_, _, _| {}).is_ok()
            };
            let alive = alive || cx.windows().contains(handle);
            if !alive {
                view.update(cx, |v, cx| v.release_gpu_resources(None, cx));
                if let Some(h) = *native {
                    platform
                        .window_frame
                        .unbind_window_role(WindowRole::PinSticker, Some(h));
                }
            }
            alive
        });
    }

    pub(super) fn close_all_pin_stickers(&mut self, cx: &mut App) {
        self.pin_sticker_loads.invalidate();
        for (_, handle, native, view) in self.pin_stickers.drain(..) {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.release_gpu_resources(Some(window), cx));
                window.remove_window();
            });
            if let Some(h) = native {
                self.ports
                    .platform
                    .window_frame
                    .unbind_window_role(WindowRole::PinSticker, Some(h));
            }
        }
    }
}
