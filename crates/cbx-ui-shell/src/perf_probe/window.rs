//! Native window and history operations exercised by the performance probe.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_domain::{ClipKind, WindowBlurBehavior, WindowRole};
use cbx_platform_shared::NativeWindowHandle;
use cbx_ui_core::image_registry::{CachedGpuImage, ImageRegistry, release_gpu_image};
use cbx_ui_core::platform_bridge::{bind_gpui_frame_window_role, effective_blur_behavior};
use gpui_kit::prelude::*;
use gpui_kit::{AsyncApp, Context, Entity, Window, WindowHandle, div, img, px, rgb};

use super::{Events, ProbeHost, ProbeResult};
use crate::perf_probe_args::options::{Options, Stage};
use crate::{AppWorkspaceView, ShellController, smoke::smoke_window_options};

const SEARCH_TOKEN: &str = "CBX-PERF-ANCHOR";
const FRAME_TIMEOUT: Duration = Duration::from_secs(4);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

struct ProbeView {
    workspace: Option<Entity<AppWorkspaceView>>,
    image: Option<CachedGpuImage>,
    glyph_sample: bool,
}

impl Render for ProbeView {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .bg(rgb(0x162536))
            .children(self.workspace.clone())
            .when(self.glyph_sample, |root| {
                root.child(
                    div()
                        .absolute()
                        .right(px(16.))
                        .bottom(px(16.))
                        .bg(rgb(0x162536))
                        .text_color(rgb(0xffffff))
                        .child("ClipboardX · 字形 · العربية · Ελληνικά · Кириллица"),
                )
            })
            .children(self.image.clone().map(|image| {
                div()
                    .absolute()
                    .right(px(16.))
                    .bottom(px(16.))
                    .child(img(image.into_image_source()).w(px(128.)).h(px(96.)))
            }))
            .child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(0.))
                    .w(px(24.))
                    .h(px(24.))
                    .bg(rgb(0xff00aa)),
            )
    }
}

struct ProbeWindow {
    handle: WindowHandle<ProbeView>,
    native: Option<NativeWindowHandle>,
    images: Option<Rc<ImageRegistry>>,
    generation: u8,
}

async fn create(
    stage: Stage,
    generation: u8,
    runtime: &ProbeHost,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<ProbeWindow> {
    let ports = runtime
        .workspace
        .clone()
        .ok_or("workspace ports unavailable")?;
    let images =
        (stage != Stage::E).then(|| Rc::new(ImageRegistry::new(ports.query(), ports.desktop())));
    let image = if matches!(
        stage,
        Stage::GImage | Stage::GPreview | Stage::HRetain | Stage::HDestroy | Stage::HRebuild
    ) {
        let projection = ports.query().render_snapshot();
        let id = projection
            .clips
            .iter()
            .find(|item| item.kind == ClipKind::Image)
            .map(|item| item.id)
            .ok_or("fixture image not present in the history projection")?;
        let registry = images.as_ref().ok_or("image registry unavailable")?;
        let entry = if stage == Stage::GPreview {
            registry
                .get_or_load_image_full(id)
                .filter(|entry| entry.is_full_res)
        } else {
            registry.get_or_load_image_thumb(id)
        }
        .ok_or("fixture image could not be loaded in the requested cache tier")?;
        events.write(
            "image_cache_loaded",
            &format!(
                "generation={generation};full_resolution={};estimated_bytes={}",
                entry.is_full_res, entry.estimated_bytes
            ),
        )?;
        Some(entry.image)
    } else {
        None
    };
    let frame_seen = Rc::new(Cell::new(false));
    let native = Rc::new(Cell::new(None));
    let frame_for_window = Rc::clone(&frame_seen);
    let native_for_window = Rc::clone(&native);
    let images_for_window = images.clone();
    let platform = Arc::clone(&runtime.platform);
    let task = cx.update(move |cx| {
        let compositor = cx.compositor_name().to_owned();
        let mut options = smoke_window_options(&compositor);
        options.titlebar = Some(gpui_kit::TitlebarOptions {
            title: Some(format!("ClipboardX perf generation {generation}").into()),
            appears_transparent: true,
            ..Default::default()
        });
        crate::window_session::open_window(cx, options, move |window, cx| {
            native_for_window.set(bind_gpui_frame_window_role(
                &platform,
                WindowRole::Main,
                window,
            ));
            window.on_next_frame(move |_, _| frame_for_window.set(true));
            cx.new(|cx| ProbeView {
                workspace: images_for_window.map(|images| {
                    cx.new(|cx| {
                        AppWorkspaceView::new(ports, platform, images, Rc::new(|_| {}), window, cx)
                    })
                }),
                image,
                glyph_sample: stage == Stage::GGlyph,
            })
        })
    });
    let handle = task.await?;
    events.write(
        "window_created",
        &format!(
            "generation={generation};native_bound={}",
            native.get().is_some()
        ),
    )?;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    while !frame_seen.get() {
        if Instant::now() >= deadline {
            return Err("window frame callback timed out".into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    events.write("frame_callback", &format!("generation={generation}"))?;
    Ok(ProbeWindow {
        handle,
        native: native.get(),
        images,
        generation,
    })
}

async fn search(window: &ProbeWindow, events: &Events, cx: &mut AsyncApp) -> ProbeResult<()> {
    events.write("search_requested", "source=fixture")?;
    cx.update(|cx| {
        window.handle.update(cx, |root, window, cx| {
            let history = root
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.read(cx).history())
                .cloned()
                .ok_or("fixture search requires mounted history")?;
            history.update(cx, |panel, cx| {
                panel.perf_probe_search(SEARCH_TOKEN, window, cx)
            });
            Ok::<(), Box<dyn std::error::Error>>(())
        })
    })??;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        let rows = cx.update(|cx| {
            window.handle.update(cx, |root, _, cx| {
                root.workspace.as_ref().and_then(|workspace| {
                    workspace
                        .read(cx)
                        .history()
                        .and_then(|history| history.read(cx).perf_probe_search_result(SEARCH_TOKEN))
                })
            })
        })?;
        if let Some(count) = rows {
            if count != 1 {
                return Err(format!("expected one fixture result, observed {count}").into());
            }
            events.write("search_applied", "matching_rows=1")?;
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("fixture search did not settle".into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

fn drain_window_images(
    window: &ProbeWindow,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<()> {
    let Some(images) = &window.images else {
        return Ok(());
    };
    events.write(
        "resource_release_requested",
        &format!("generation={};owner=image_registry", window.generation),
    )?;
    let drained = cx.update(|cx| {
        window.handle.update(cx, |root, window, cx| {
            root.image = None;
            let mut entries = images.drain_image_cache();
            entries.extend(images.take_evicted_gpu_images());
            let count = entries.len();
            for entry in entries {
                release_gpu_image(entry, Some(window), cx);
            }
            count
        })
    })?;
    events.write(
        "cache_entries_drained",
        &format!("generation={};count={drained}", window.generation),
    )?;
    Ok(())
}

async fn remove(
    probe: ProbeWindow,
    runtime: &ProbeHost,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<()> {
    let detail = format!("generation={}", probe.generation);
    events.write("window_remove_requested", &detail)?;
    cx.update(|cx| {
        probe.handle.update(cx, |_, window, _| {
            window.remove_window();
        })
    })?;
    if let Some(native) = probe.native {
        runtime
            .platform
            .window_frame
            .unbind_window_role(WindowRole::Main, Some(native));
    }
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        if cx
            .update(|cx| probe.handle.update(cx, |_, _, _| ()))
            .is_err()
        {
            events.write("window_entity_removed", &detail)?;
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("GPUI window entity was not removed before deadline".into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

async fn close_and_verify(
    probe: ProbeWindow,
    exercise_auxiliary_views: bool,
    runtime: &ProbeHost,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<()> {
    let generation = probe.generation;
    let (workspace, history, extra) = cx
        .update(|cx| {
            probe.handle.update(cx, |root, window, cx| {
                let workspace = root.workspace.as_ref()?;
                workspace.update(cx, |view, cx| {
                    let history = view.history()?.clone();
                    if view.settings_view().is_some() {
                        return None;
                    }
                    let extra = if exercise_auxiliary_views {
                        let settings = view.ensure_settings_view(window, cx).downgrade();
                        let vault = history
                            .update(cx, |panel, cx| panel.probe_vault_lifetime(window, cx))?;
                        Some((settings, vault))
                    } else {
                        None
                    };
                    Some((workspace.downgrade(), history.downgrade(), extra))
                })
            })
        })?
        .ok_or("missing workspace/history or unexpected eager settings/vault")?;
    let details = if extra.is_some() {
        ";settings_released=true;vault_inputs_released=7"
    } else {
        ""
    };
    let registry = Rc::downgrade(probe.images.as_ref().ok_or("missing image registry")?);
    let managed =
        cbx_ui_core::platform_bridge::static_capabilities().supports_windowless_graphics_session();
    remove(probe, runtime, events, cx).await?;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        let retired = cx.update(|cx| {
            cx.windows().is_empty() && (!managed || cx.graphical_environment().is_none())
        });
        if retired
            && registry.upgrade().is_none()
            && workspace.upgrade().is_none()
            && history.upgrade().is_none()
            && extra
                .as_ref()
                .is_none_or(|(settings, vault)| settings.upgrade().is_none() && vault())
        {
            events.write(
                "retired",
                &format!(
                    "generation={generation};registry_dropped=true;session_detached={managed};views_released=true{details}"
                ),
            )?;
            cx.background_executor()
                .timer(Duration::from_millis(
                    cbx_shell_fsm::DEEP_IDLE_POST_TEARDOWN_TRIM_DELAY_MS,
                ))
                .await;
            if !cx.update(|cx| cx.windows().is_empty()) {
                return Err("window reopened during teardown".into());
            }
            (runtime.reclaim)();
            events.write("reclaim_requested", &format!("generation={generation}"))?;
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("window, views, image registry or managed session still retained".into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Measure consecutive GPUI callbacks, independently of the native display scanout.
fn sample_frame(window: &mut Window, samples: Rc<std::cell::RefCell<Vec<Instant>>>) {
    window.on_next_frame(move |window, _| {
        let now = Instant::now();
        samples.borrow_mut().push(now);
        let elapsed = now.duration_since(samples.borrow()[0]);
        if elapsed < Duration::from_secs(2) {
            sample_frame(window, samples);
        }
    });
    window.refresh();
}

fn record_renderer(first: &ProbeWindow, events: &Events, cx: &mut AsyncApp) -> ProbeResult<()> {
    let specs = cx.update(|cx| first.handle.update(cx, |_, window, _| window.gpu_specs()))?;
    if let Some(specs) = specs {
        events.write(
            "renderer",
            &format!(
                "emulated={};device={}",
                specs.is_software_emulated, specs.device_name
            ),
        )?;
    } else {
        let backend = cx.update(|cx| {
            cx.debug_state()
                .pointer("/windows/0/platform/renderer/backend")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_owned()
        });
        events.write("renderer", &backend)?;
    }
    Ok(())
}

async fn measure_cadence(
    first: &ProbeWindow,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<()> {
    record_renderer(first, events, cx)?;
    let samples = Rc::new(std::cell::RefCell::new(Vec::new()));
    cx.update(|cx| {
        first.handle.update(cx, |_, window, _| {
            sample_frame(window, Rc::clone(&samples));
        })
    })?;
    cx.background_executor()
        .timer(Duration::from_millis(2400))
        .await;
    let samples = samples.borrow();
    let mut gaps: Vec<_> = samples
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]).as_micros())
        .collect();
    if gaps.is_empty() || gaps.iter().sum::<u128>() < 1_990_000 {
        return Err("incomplete frame cadence trace".into());
    }
    gaps.sort_unstable();
    let fps = gaps.len() as f64 * 1_000_000.0 / gaps.iter().sum::<u128>() as f64;
    events.write(
        "callbacks",
        &format!(
            "fps={fps:.2};p95_us={};count={}",
            gaps[(gaps.len() * 95).div_ceil(100) - 1],
            gaps.len()
        ),
    )?;
    Ok(())
}

pub(super) async fn run(
    options: &Options,
    runtime: &ProbeHost,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<()> {
    let stage = options.stage;
    events.write("open", "")?;
    let first = create(stage, 1, runtime, events, cx).await?;
    if stage == Stage::FSearch {
        search(&first, events, cx).await?;
    }
    events.write("ready", "generation=1")?;
    match stage {
        Stage::FCycle => {
            // Keep every generation on the same history-only workload.
            let mut current = first;
            loop {
                let generation = current.generation;
                record_renderer(&current, events, cx)?;
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                close_and_verify(current, false, runtime, events, cx).await?;
                cx.background_executor().timer(options.hold).await;
                if generation == 12 {
                    break;
                }
                let next = generation + 1;
                events.write("rebuild_requested", &format!("generation={next}"))?;
                current = create(stage, next, runtime, events, cx).await?;
            }
        }
        Stage::FWake | Stage::FFocus => {
            let require_focus = stage == Stage::FFocus;
            if std::env::var_os("CBX_PERF_CADENCE").is_some() {
                measure_cadence(&first, events, cx).await?;
            }
            cx.background_executor().timer(options.hold).await;
            for _ in 0..5 {
                if !runtime.platform.window_frame.set_main_window_visible(false) {
                    return Err("native hide failed".into());
                }
                events.write("hide", "")?;
                cx.background_executor()
                    .timer(Duration::from_millis(400))
                    .await;
                if require_focus {
                    if cx.update(|cx| {
                        first
                            .handle
                            .update(cx, |_, window, _| window.is_window_active())
                    })? {
                        return Err("hidden history window still has keyboard focus".into());
                    }
                    events.write("focus_released", "")?;
                }
                events.write("wake", "")?;
                if require_focus {
                    // Keep the synchronous native call outside a GPUI window borrow.
                    runtime
                        .platform
                        .window_frame
                        .bring_main_window_to_front(false);
                    events.write("promotion_returned", "")?;
                } else if !runtime.platform.window_frame.set_main_window_visible(true) {
                    return Err("native show failed".into());
                }
                let seen = Rc::new(Cell::new(false));
                let flag = Rc::clone(&seen);
                cx.update(|cx| {
                    first.handle.update(cx, |_, window, _| {
                        window.on_next_frame(move |_, _| flag.set(true));
                        window.refresh();
                    })
                })?;
                let start = Instant::now();
                while !seen.get() {
                    if start.elapsed() >= Duration::from_secs(2) {
                        return Err("wake frame timed out".into());
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(1))
                        .await;
                }
                if require_focus {
                    events.write("wake_frame", "")?;
                    while !cx.update(|cx| {
                        first
                            .handle
                            .update(cx, |_, window, _| window.is_window_active())
                    })? {
                        if start.elapsed() >= Duration::from_secs(2) {
                            return Err("history keyboard focus timed out".into());
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(5))
                            .await;
                    }
                    events.write("focus_acquired", "")?;
                }
                events.write("awake", "")?;
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;
            }
            close_and_verify(first, false, runtime, events, cx).await?;
            cx.background_executor().timer(options.hold).await;
            events.write("rebuild_requested", "generation=2")?;
            let rebuilt = create(stage, 2, runtime, events, cx).await?;
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            close_and_verify(rebuilt, true, runtime, events, cx).await?;
            cx.background_executor().timer(options.hold).await;
        }
        Stage::HRetain | Stage::HDestroy | Stage::HRebuild => {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            events.write("hide_requested", "generation=1")?;
            drain_window_images(&first, events, cx)?;
            if stage == Stage::HRetain {
                if !runtime.platform.window_frame.set_main_window_visible(false) {
                    return Err("native hide with retained window is unavailable".into());
                }
                events.write("visibility_call_accepted", "generation=1;visible=false")?;
                cx.background_executor().timer(options.hold).await;
                cx.update(|cx| first.handle.update(cx, |_, _, _| ()))?;
                events.write("window_entity_retained", "generation=1")?;
                remove(first, runtime, events, cx).await?;
            } else {
                remove(first, runtime, events, cx).await?;
                cx.background_executor().timer(options.hold).await;
                if stage == Stage::HRebuild {
                    events.write("rebuild_requested", "generation=2")?;
                    let rebuilt = create(stage, 2, runtime, events, cx).await?;
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    remove(rebuilt, runtime, events, cx).await?;
                }
            }
        }
        _ => {
            cx.background_executor().timer(options.hold).await;
            remove(first, runtime, events, cx).await?;
        }
    }
    Ok(())
}

pub(super) async fn run_capsule(
    options: &Options,
    runtime: &mut ProbeHost,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<()> {
    let enabled = options.stage == Stage::HCapsuleOn;
    let requested = if enabled {
        WindowBlurBehavior::DockRightCapsule
    } else {
        WindowBlurBehavior::AutoHide
    };
    let ports = runtime.shell.take().ok_or("capsule ports unavailable")?;
    let config = ports
        .config()
        .update_config_with(&mut |cfg| cfg.portable.blur_behavior = requested);
    if effective_blur_behavior(&config) != requested {
        return Err("requested capsule behavior is unavailable in this session".into());
    }
    let controller = cx.update(|cx| {
        let controller = ShellController::build_with_ports(ports, cx);
        ShellController::open_initial_surface(&controller, true, None, cx);
        controller
    });
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        let observed = cx.update(|cx| {
            let controller = controller.borrow();
            if enabled {
                controller
                    .active_window
                    .as_ref()
                    .is_some_and(|(_, window)| window.read(cx).is_quiet_capsule_idle())
            } else {
                controller.active_window.is_none() && !controller.main_window_opening
            }
        });
        if observed {
            events.write(
                "capsule_observed",
                if enabled {
                    "enabled=true"
                } else {
                    "enabled=false"
                },
            )?;
            break;
        }
        if Instant::now() >= deadline {
            return Err("requested capsule state was not reached".into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    events.write("ready", "")?;
    cx.background_executor().timer(options.hold).await;
    Ok(())
}
