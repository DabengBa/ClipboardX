//! Drives [`ShellFocusPolicy`]: platform foreground and pointer events, toolkit window
//! activation and view notifications trigger a pump that samples the shell's focus facts, feeds
//! the changes and queued lifecycle inputs to the policy, and carries out its decisions. The
//! policy's single wake-up is one timer task; nothing here polls.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_domain::WindowBlurBehavior;
use cbx_platform_shared::{ForegroundChange, PointerButton, PointerButtonEvent};
use cbx_shell_fsm::{
    FocusEffect, FocusInput, FocusPolicyCaps, FocusSurface, PanelExemptions, PanelFocusMode,
    PanelStage, PointerPress, TRAY_MENU_FOCUS_BLUR_GRACE_MS, merge_panel_cursor_coverage,
    resolve_visible_panel_topmost, should_restore_main_focus_from_hover_preview,
};
use cbx_ui_primitives::{is_blind_dragging, is_hotkey_held};
use gpui_kit::{AnyWindowHandle, App};

use crate::effect_executor::schedule_hover_popup_restore_main_focus;
use crate::{FloatingStage, ShellAction, ShellController};
use cbx_ui_core::platform_bridge::{effective_blur_behavior, static_capabilities};

/// Upper bound on policy rounds per pump. Each round consumes a queued input or a fact change
/// caused by the previous round's effects; a settled shell needs two or three.
const MAX_FOCUS_ROUNDS: usize = 16;

/// Corridor (logical px) between the panel and an open context menu that still counts as being
/// over the panel.
const CONTEXT_MENU_CORRIDOR_PX: f32 = 24.0;

/// Focus policy capabilities of the running platform.
pub(crate) fn focus_policy_caps() -> FocusPolicyCaps {
    let caps = static_capabilities();
    FocusPolicyCaps {
        strict_os_foreground_focus: caps.strict_os_foreground_focus,
        passive_key_hook: caps.supports_passive_overlay_key_hook(),
    }
}

/// Shell state the focus policy reads, sampled on every pump; only changes reach the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FocusFacts {
    stage: PanelStage,
    exemptions: PanelExemptions,
    mode: PanelFocusMode,
    has_anchor: bool,
    own_foreground: bool,
    anchor_in_front: bool,
    main_active: bool,
    preview_active: bool,
    context_active: bool,
    tray_active: bool,
    pointer_over: bool,
    tray_opened: Option<Instant>,
    context_opened: Option<(Instant, bool)>,
}

/// Inputs describing how `cur` differs from `prev` (everything when nothing was sent yet).
fn fact_changes(prev: Option<&FocusFacts>, cur: &FocusFacts) -> Vec<FocusInput> {
    let mut out = Vec::new();
    let changed = |f: fn(&FocusFacts) -> bool| prev.is_none_or(|p| f(p) != f(cur));
    if prev.is_none_or(|p| p.tray_opened != cur.tray_opened) {
        if prev.is_some_and(|p| p.tray_opened.is_some()) {
            out.push(FocusInput::TrayMenuClosed);
        }
        if cur.tray_opened.is_some() {
            out.push(FocusInput::TrayMenuOpened);
        }
    }
    if prev.is_none_or(|p| p.context_opened != cur.context_opened) {
        if prev.is_some_and(|p| p.context_opened.is_some()) {
            out.push(FocusInput::ContextMenuClosed);
        }
        if let Some((_, non_activating)) = cur.context_opened {
            out.push(FocusInput::ContextMenuOpened { non_activating });
        }
    }
    if prev.is_none_or(|p| p.stage != cur.stage) {
        out.push(FocusInput::Stage(cur.stage));
    }
    if prev.is_none_or(|p| p.exemptions != cur.exemptions) {
        out.push(FocusInput::Exemptions(cur.exemptions));
    }
    if prev.is_none_or(|p| p.mode != cur.mode || p.has_anchor != cur.has_anchor) {
        out.push(FocusInput::Mode {
            mode: cur.mode,
            has_anchor: cur.has_anchor,
        });
    }
    if changed(|f| f.own_foreground) || changed(|f| f.anchor_in_front) {
        out.push(FocusInput::Foreground {
            own_process: cur.own_foreground,
            anchor_in_front: cur.anchor_in_front,
        });
    }
    let surfaces = [
        (
            FocusSurface::MainPanel,
            cur.main_active,
            prev.map(|p| p.main_active),
        ),
        (
            FocusSurface::HoverPreview,
            cur.preview_active,
            prev.map(|p| p.preview_active),
        ),
        (
            FocusSurface::ContextMenu,
            cur.context_active,
            prev.map(|p| p.context_active),
        ),
        (
            FocusSurface::TrayMenu,
            cur.tray_active,
            prev.map(|p| p.tray_active),
        ),
    ];
    for (surface, active, before) in surfaces {
        if before != Some(active) {
            out.push(FocusInput::SurfaceActivation { surface, active });
        }
    }
    if changed(|f| f.pointer_over) {
        out.push(FocusInput::PointerOverSurfaces(cur.pointer_over));
    }
    out
}

/// Whether a toolkit window is active; `None` when the window is gone.
fn window_active(handle: AnyWindowHandle, cx: &mut App) -> Option<bool> {
    handle
        .update(cx, |_, window, _| window.is_window_active())
        .ok()
}

impl ShellController {
    /// Starts the platform event sources that feed the focus policy. Platform threads post
    /// [`ShellAction`]s and wake the controller; they never touch shell state.
    pub(crate) fn install_focus_event_sources(&mut self, remote_wake: Arc<dyn Fn() + Send + Sync>) {
        let tx = self.action_tx.clone();
        let wake = Arc::clone(&remote_wake);
        self.ports
            .platform
            .window_focus
            .watch_foreground_changes(Some(Arc::new(move |change| {
                if tx.send(ShellAction::Foreground(change)).is_ok() {
                    wake();
                }
            })));
        let tx = self.action_tx.clone();
        let wake = Arc::clone(&remote_wake);
        cbx_platform_shared::global_window_chrome().set_size_move_end_sink(Some(Arc::new(
            move || {
                if tx.send(ShellAction::ResizeSettled).is_ok() {
                    wake();
                }
            },
        )));
        self.remote_wake = Some(remote_wake);
    }

    /// Queues a lifecycle input that happened now.
    pub(crate) fn queue_focus(&mut self, input: FocusInput) {
        self.queue_focus_at(Instant::now(), input);
    }

    fn queue_focus_at(&mut self, at: Instant, input: FocusInput) {
        self.focus_queue.push_back((at, input));
        self.focus_dirty = true;
    }

    /// Marks the focus facts stale from code that runs outside the action drain (window open
    /// completions) and schedules a drain.
    pub(crate) fn mark_focus_dirty(&mut self) {
        self.focus_dirty = true;
        (self.wake_drain)();
    }

    pub(crate) fn on_foreground_changed(&mut self, change: ForegroundChange) {
        if !change.own_process {
            self.ports.capture().remember_foreground_window();
        }
        if !self.fullscreen_watch_armed {
            let cfg = self.ports.config().snapshot_config();
            if cfg.portable.hide_capsule_in_fullscreen
                && effective_blur_behavior(&cfg) == WindowBlurBehavior::DockRightCapsule
            {
                self.last_fullscreen_active =
                    self.ports.platform.window_focus.is_fullscreen_app_active();
            }
        }
        self.focus_dirty = true;
    }

    /// Processes an on-demand desktop pointer motion event for mouse-hold drift cancellation,
    /// active hover-preview aim corridors, external context menus, and capsule hover tracking.
    pub(crate) fn on_pointer_moved(&mut self, pos: cbx_domain::ScreenPoint, cx: &mut App) {
        let now = Instant::now();
        if self.mouse_hold_fsm.is_holding() {
            let _ = self.mouse_hold_fsm.moved(pos);
        }
        if self.context_popup_window.is_some() {
            self.evaluate_context_menu_hover(Some(pos), now, cx);
        }
        if self.hover_preview_visible || self.hover_preview_pending.is_some() {
            self.evaluate_hover_preview_lifecycle(Some(pos), now, cx);
        }
        if !self.main_window_hidden && self.active_window.is_some() {
            self.evaluate_pointer_hover(Some(pos), now, cx);
        }
    }

    pub(crate) fn on_pointer_button(&mut self, event: PointerButtonEvent, cx: &mut App) {
        self.handle_mouse_hold_pointer_event(event, cx);
        if event.pressed {
            let press = self.locate_pointer_press(cx);
            let in_capsule = self.focus_facts.is_some_and(|facts| facts.stage.in_capsule);
            if !in_capsule && press.over_panel == Some(true) {
                self.ports.control.trigger_mark_interacted();
            }
            self.queue_focus_at(event.occurred_at, FocusInput::PointerPressed(press));
            return;
        }
        if event.button == PointerButton::Left
            && is_blind_dragging()
            && let Some((handle, view)) = self.active_window.as_ref().cloned()
        {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| {
                    ws.finish_blind_drag(window, cx);
                    cx.notify();
                });
            });
        }
        self.commit_pending_window_dimensions(cx);
        self.focus_dirty = true;
    }

    /// The policy's wake-up fired. Stale messages from cancelled or rescheduled timers are
    /// ignored so the policy clock never advances early.
    pub(crate) fn on_focus_wake(&mut self, armed_for: Instant) {
        if !self
            .focus_wake
            .as_ref()
            .is_some_and(|(armed, _)| *armed == armed_for)
        {
            return;
        }
        self.focus_wake = None;
        self.queue_focus_at(armed_for.max(Instant::now()), FocusInput::Tick);
    }

    /// Where a press landed relative to the panel surfaces and the open menus.
    fn locate_pointer_press(&self, cx: &App) -> PointerPress {
        let focus = &self.ports.platform.window_focus;
        let cursor = self.ports.platform.display.cursor_screen_pos();
        let over_popup = focus.is_cursor_over_tray_menu();
        PointerPress {
            over_panel: self.panel_pointer_coverage(cx),
            over_tray_menu: over_popup,
            over_context_menu: over_popup
                .or_else(|| self.context_hover_tracker.is_cursor_over_menu_card(cursor)),
        }
    }

    /// Whether the pointer is over the main panel, the hover preview, or (while a context menu
    /// is open) the menu and its corridor; `None` when the platform cannot tell.
    fn panel_pointer_coverage(&self, cx: &App) -> Option<bool> {
        let focus = &self.ports.platform.window_focus;
        let context_present = self.context_popup_window.is_some() || self.context_popup_opening;
        let over_context = context_present
            && (focus.is_cursor_over_tray_menu().unwrap_or(false)
                || self.context_hover_tracker.is_cursor_over_menu_or_bridge(
                    self.ports.platform.display.cursor_screen_pos(),
                    CONTEXT_MENU_CORRIDOR_PX,
                ));
        merge_panel_cursor_coverage(
            focus.is_cursor_over_main_window(),
            self.is_pointer_over_hover_preview(cx),
            over_context,
        )
    }

    /// Runs queued inputs and fact changes through the policy until the shell settles.
    pub(crate) fn pump_focus(&mut self, cx: &mut App) {
        if self.focus_pumping || !self.focus_dirty {
            return;
        }
        self.focus_pumping = true;
        // On platforms without global pointer release watches (such as Wayland or X11 without
        // libXi), commit an armed user resize once the primary button is no longer held so
        // `exemptions.resizing` can never stay stuck at `true`.
        if !self.pointer_watch_armed
            && crate::is_main_window_user_resizing()
            && !self.ports.platform.input.is_left_mouse_button_down()
        {
            self.commit_pending_window_dimensions(cx);
        }
        for _ in 0..MAX_FOCUS_ROUNDS {
            self.focus_dirty = false;
            let now = Instant::now();
            let facts = self.sample_focus_facts(cx);
            let fact_inputs = fact_changes(self.focus_facts.as_ref(), &facts);
            self.focus_facts = Some(facts);
            let queued = self.focus_queue.pop_front();
            if fact_inputs.is_empty() && queued.is_none() {
                break;
            }
            // Apply current fact changes at `now` separately from queued historical events (such
            // as pointer presses stamped by an OS hook) so a newly opened menu's `opened_at` is
            // never backdated onto an earlier click timestamp.
            if !fact_inputs.is_empty() {
                for effect in self.focus.step_batch(now, &fact_inputs) {
                    self.run_focus_effect(effect, cx);
                }
            }
            if let Some((at, input)) = queued {
                for effect in self.focus.step(at, input) {
                    self.run_focus_effect(effect, cx);
                }
            }
        }
        if !self.focus_queue.is_empty() {
            self.focus_dirty = true;
            (self.wake_drain)();
        }
        self.sync_pointer_watch();
        self.sync_panel_topmost(cx);
        self.focus_pumping = false;
    }

    fn sample_focus_facts(&mut self, cx: &mut App) -> FocusFacts {
        let platform = Arc::clone(&self.ports.platform);
        let anchor = self.passive_anchor_target();
        let mut stage = PanelStage::default();
        let mut exemptions = PanelExemptions {
            modal_dialog: self.ports.shell().has_active_modal_dialog(),
            resizing: crate::is_main_window_user_resizing(),
            blind_dragging: is_blind_dragging(),
            hotkey_held: is_hotkey_held(),
            companion_overlay: self.color_loupe_window.is_some()
                || self.color_loupe_opening
                || self.context_popup_opening,
            ..PanelExemptions::default()
        };
        let mut main_active = false;
        let mut view_pointer_over = false;
        if let Some((handle, view)) = self.active_window.as_ref().cloned() {
            let delay_ms = self
                .ports
                .config()
                .snapshot_config()
                .portable
                .capsule_collapse_delay_ms;
            let alive = handle
                .update(cx, |_, window, cx| {
                    main_active = window.is_window_active();
                    let ws = view.read(cx);
                    let history = ws.history().map(|history| history.read(cx));
                    stage = PanelStage {
                        in_capsule: ws.stage == FloatingStage::MiniCapsuleIdle,
                        closing_to_idle: ws.shell_morph.is_some_and(|m| m.is_closing_to_idle()),
                        transition_pending: ws.pending_stage_transition,
                        hover_expanded: ws.hover_expanded_panel,
                        hover_collapse_delay: Duration::from_millis(delay_ms),
                    };
                    exemptions.on_settings = ws.is_on_settings();
                    exemptions.window_pinned = ws.is_effectively_window_pinned(cx);
                    exemptions.transient_hold =
                        history.is_some_and(|history| history.is_transient_hold_exempt(cx));
                    exemptions.hover_locked = history.is_some_and(|history| {
                        history.is_search_focused(window, cx) || history.is_editing_inline()
                    });
                    view_pointer_over = ws.is_pointer_over;
                })
                .is_ok();
            if !alive {
                self.forget_lost_main_window(cx);
            }
        }
        let preview_active = self.hover_preview_visible
            && self
                .hover_preview_window
                .as_ref()
                .is_some_and(|(handle, _)| window_active(*handle, cx).unwrap_or(false));
        let context_active = match self.context_popup_window {
            Some((handle, _)) => match window_active(handle, cx) {
                Some(active) => active,
                None => {
                    self.close_external_context_menu(cx);
                    false
                }
            },
            None => false,
        };
        let tray_active = match self.tray_menu_window {
            Some((handle, _)) => match window_active(handle, cx) {
                Some(active) => active,
                None => {
                    self.close_tray_menu(cx);
                    false
                }
            },
            None => false,
        };
        FocusFacts {
            stage,
            exemptions,
            mode: self.panel_focus_mode(),
            has_anchor: anchor.is_some(),
            own_foreground: platform.window_focus.is_own_process_foreground(),
            anchor_in_front: anchor
                .is_none_or(|token| platform.window_focus.is_anchor_context_foreground(token)),
            main_active,
            preview_active,
            context_active,
            tray_active,
            pointer_over: self.panel_pointer_coverage(cx).unwrap_or(view_pointer_over),
            tray_opened: self.tray_menu_window.map(|(_, opened)| opened),
            context_opened: self
                .context_popup_window
                .map(|(_, opened)| (opened, self.context_popup_non_activating)),
        }
    }

    /// Clears the shell's hold on a main window that no longer exists.
    pub(crate) fn forget_lost_main_window(&mut self, cx: &mut App) {
        self.active_window = None;
        self.main_window_hidden = false;
        self.unbind_main_window_handle();
        self.ports.control.trigger_mark_hidden();
        self.close_hover_preview(cx);
        self.queue_focus(FocusInput::PanelHidden);
    }

    fn run_focus_effect(&mut self, effect: FocusEffect, cx: &mut App) {
        match effect {
            FocusEffect::DismissPanel => {
                self.awaiting_initial_focus = false;
                if effective_blur_behavior(&self.ports.config().snapshot_config())
                    == WindowBlurBehavior::DockRightCapsule
                {
                    self.enter_standby_for_config(cx);
                } else {
                    self.hide_panel(cx);
                }
            }
            FocusEffect::YieldToBystander => self.enter_pinned_bystander(cx),
            FocusEffect::DismissTransientPopovers => {
                if let Some((handle, view)) = self.active_window.as_ref().cloned() {
                    let _ = handle.update(cx, |_, _, cx| {
                        view.update(cx, |ws, cx| {
                            ws.dismiss_transient_popovers(cx);
                        });
                    });
                }
            }
            FocusEffect::PromoteToActiveInput => self.promote_to_active_input(cx),
            FocusEffect::PromoteHoverExpanded => {
                self.restore_focused_panel(false, cx);
                self.promote_to_active_input(cx);
            }
            FocusEffect::PanelFocused => {
                self.awaiting_initial_focus = false;
                self.restore_focused_panel(true, cx);
            }
            FocusEffect::CollapseHoverExpanded => {
                self.close_hover_preview(cx);
                self.queue_focus(FocusInput::PanelParked);
                if let Some((handle, view)) = self.active_window.as_ref().cloned() {
                    let _ = handle.update(cx, |_, window, cx| {
                        view.update(cx, |ws, cx| ws.enter_mini_capsule_idle(window, cx));
                    });
                }
            }
            FocusEffect::CloseTrayMenu => self.close_tray_menu(cx),
            FocusEffect::CloseContextMenu => self.close_external_context_menu(cx),
            FocusEffect::WakeAt(at) => self.arm_focus_wake(at, cx),
            FocusEffect::CancelWake => self.focus_wake = None,
        }
    }

    /// Restores the full panel after it gained focus; a parked capsule never expands here, nor
    /// does a panel inside its post-toggle expand suppression.
    fn restore_focused_panel(&mut self, summon: bool, cx: &mut App) {
        let Some((handle, view)) = self.active_window.as_ref().cloned() else {
            return;
        };
        let in_capsule = self.focus_facts.is_some_and(|facts| facts.stage.in_capsule);
        let allow_expand = !in_capsule
            && self
                .suppress_focus_expand_until
                .is_none_or(|until| Instant::now() >= until);
        let _ = handle.update(cx, |_, window, cx| {
            view.update(cx, |ws, cx| {
                ws.restore_full_panel(allow_expand, false, summon, window, cx);
            });
        });
    }

    fn arm_focus_wake(&mut self, at: Instant, cx: &mut App) {
        let delay = at.saturating_duration_since(Instant::now());
        let tx = self.action_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        let task = cx.spawn(async move |cx| {
            cx.background_executor().timer(delay).await;
            if tx.send(ShellAction::FocusWake(at)).is_ok() {
                wake();
            }
        });
        self.focus_wake = Some((at, task));
    }

    /// Installs the desktop pointer watch only while a press can change a decision: a visible
    /// full panel, an open menu, a blind drag that may end outside the window, or an enabled
    /// mouse-button hold summon trigger.
    pub(crate) fn sync_pointer_watch(&mut self) {
        let mouse_trigger_enabled = self
            .ports
            .config()
            .snapshot_config()
            .portable
            .mouse_trigger_button
            .is_enabled();
        let panel_open = !self.main_window_hidden
            && self.active_window.is_some()
            && !self.focus_facts.is_some_and(|facts| facts.stage.in_capsule);
        let needed = panel_open
            || self.tray_menu_window.is_some()
            || self.context_popup_window.is_some()
            || is_blind_dragging()
            || mouse_trigger_enabled;
        if needed == self.pointer_watch_armed {
            return;
        }
        let Some(remote_wake) = self.remote_wake.clone() else {
            return;
        };
        let input = &self.ports.platform.input;
        if needed {
            let tx = self.action_tx.clone();
            let installed = input.watch_pointer_buttons(Some(Arc::new(move |event| {
                if tx.send(ShellAction::PointerButton(event)).is_ok() {
                    remote_wake();
                }
            })));
            self.pointer_watch_armed = installed;
        } else {
            let _ = input.watch_pointer_buttons(None);
            self.pointer_watch_armed = false;
        }
    }

    /// Subscribes to desktop pointer motion events only during short-lived gestures or hover
    /// corridors (active mouse-hold summon, visible/pending hover preview, open external context
    /// menu, hover-expanded panel, or pointer resting on the docked capsule). Quiet hidden and
    /// quiet capsule standby always keep the motion hook disarmed.
    pub(crate) fn sync_pointer_motion_watch(&mut self, cx: &App) {
        let panel_hover_active = !self.main_window_hidden
            && self.active_window.as_ref().is_some_and(|(_, view)| {
                let ws = view.read(cx);
                ws.hover_expanded_panel
                    || (ws.stage == FloatingStage::MiniCapsuleIdle
                        && (ws.is_pointer_over || ws.suppress_hover_until_leave))
            });
        let needed = self.mouse_hold_fsm.is_holding()
            || self.hover_preview_visible
            || self.hover_preview_pending.is_some()
            || self.context_popup_window.is_some()
            || self.context_popup_opening
            || self.context_hover_tracker.is_active()
            || panel_hover_active;
        if needed == self.pointer_motion_watch_armed {
            return;
        }
        let Some(remote_wake) = self.remote_wake.clone() else {
            return;
        };
        let input = &self.ports.platform.input;
        if needed {
            let tx = self.action_tx.clone();
            let installed = input.watch_pointer_motion(Some(Arc::new(move |pos| {
                if tx.send(ShellAction::PointerMoved(pos)).is_ok() {
                    remote_wake();
                }
            })));
            self.pointer_motion_watch_armed = installed;
        } else {
            let _ = input.watch_pointer_motion(None);
            self.pointer_motion_watch_armed = false;
        }
    }

    /// Keeps the visible panel's topmost layer in line with settings, modal dialogs and pinning.
    fn sync_panel_topmost(&mut self, cx: &mut App) {
        if self.main_window_hidden || self.active_window.is_none() {
            return;
        }
        let Some(facts) = self.focus_facts else {
            return;
        };
        let desired = resolve_visible_panel_topmost(
            facts.exemptions.on_settings,
            facts.exemptions.modal_dialog,
            facts.exemptions.window_pinned,
        );
        if self.last_applied_topmost == Some(desired) {
            return;
        }
        self.last_applied_topmost = Some(desired);
        let platform = Arc::clone(&self.ports.platform);
        cx.spawn(async move |_| {
            platform.window_frame.set_main_window_topmost(desired);
        })
        .detach();
    }

    /// Commits an armed user resize and persists pending panel dimensions once no native
    /// size-move loop is running.
    pub(crate) fn commit_pending_window_dimensions(&mut self, cx: &mut App) {
        if cbx_platform_shared::global_window_chrome().is_main_os_size_move_active() {
            return;
        }
        let Some((handle, view)) = self.active_window.as_ref().cloned() else {
            return;
        };
        let _ = handle.update(cx, |_, window, cx| {
            view.update(cx, |ws, cx| {
                ws.commit_user_resize_if_armed(window, cx);
            });
        });
        let pending_h = view.update(cx, |ws, _| ws.take_pending_height_persist());
        if let Some(h) = pending_h {
            self.ports.config().persist_window_height(Some(h));
        }
        let pending_w = view.update(cx, |ws, _| ws.take_pending_width_persist());
        if let Some((is_slim, w)) = pending_w {
            self.ports.config().persist_window_width(is_slim, Some(w));
        }
    }

    /// Follows pointer motion and hover transitions over the panel for capsule hover expansion
    /// and hover-preview leave timing, and reports coverage changes to the focus policy.
    pub(crate) fn evaluate_pointer_hover(
        &mut self,
        cursor_override: Option<(i32, i32)>,
        now: Instant,
        cx: &mut App,
    ) {
        if self.tray_menu_window.is_some()
            || self.color_loupe_window.is_some()
            || self.color_loupe_opening
            || self.main_window_hidden
        {
            return;
        }
        let Some((handle, view)) = self.active_window.as_ref().cloned() else {
            return;
        };
        let focus = Arc::clone(&self.ports.platform);
        let over_preview = self.is_pointer_over_hover_preview(cx);
        let cursor_over_main = focus.window_focus.is_cursor_over_main_window();
        if self.context_popup_window.is_some() || self.context_popup_opening {
            if self.context_popup_opening || !view.read(cx).hover_expanded_panel {
                return;
            }
            let just_opened = self.context_popup_window.is_some_and(|(_, opened)| {
                opened.elapsed() < Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS)
            });
            let cursor_pos = cursor_override.or_else(|| focus.display.cursor_screen_pos());
            let over_context = just_opened
                || focus
                    .window_focus
                    .is_cursor_over_tray_menu()
                    .unwrap_or(false)
                || self
                    .context_hover_tracker
                    .is_cursor_over_menu_or_bridge(cursor_pos, CONTEXT_MENU_CORRIDOR_PX);
            let cursor_over_any =
                merge_panel_cursor_coverage(cursor_over_main, over_preview, over_context);
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| {
                    let _ = ws.tick_capsule_hover(now, cursor_over_any, window, cx);
                });
            });
            return;
        }
        if is_blind_dragging() {
            return;
        }
        let cursor_over_opt = merge_panel_cursor_coverage(cursor_over_main, over_preview, false);
        let (ws_pointer_over, capsule_dwell_pending, in_capsule) = {
            let ws = view.read(cx);
            let in_capsule = ws.stage == FloatingStage::MiniCapsuleIdle;
            (
                ws.is_pointer_over,
                in_capsule && ws.is_pointer_over && ws.hover_entered_at.is_some(),
                in_capsule,
            )
        };
        let hover_state_changed = cursor_over_opt.is_some_and(|over| over != ws_pointer_over);
        let mut left_window = false;
        if hover_state_changed || capsule_dwell_pending {
            let alive = handle
                .update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        left_window = ws.tick_capsule_hover(now, cursor_over_opt, window, cx);
                    });
                })
                .is_ok();
            if !alive {
                self.forget_lost_main_window(cx);
                return;
            }
        }
        if left_window && self.hover_preview_visible && !over_preview {
            self.hover_preview_keyboard_pinned = false;
            self.hover_preview_leave_at.get_or_insert(now);
        }
        if should_restore_main_focus_from_hover_preview(
            in_capsule,
            focus.window_focus.is_own_process_foreground(),
            self.hover_preview_visible,
            over_preview,
            false,
            focus.input.is_any_mouse_button_down(),
            cursor_over_main,
        ) {
            schedule_hover_popup_restore_main_focus(&self.hover_op_gen, cx);
        }
        if hover_state_changed {
            self.focus_dirty = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> FocusFacts {
        FocusFacts {
            stage: PanelStage::default(),
            exemptions: PanelExemptions::default(),
            mode: PanelFocusMode::PassiveOverlay,
            has_anchor: true,
            own_foreground: false,
            anchor_in_front: true,
            main_active: false,
            preview_active: false,
            context_active: false,
            tray_active: false,
            pointer_over: false,
            tray_opened: None,
            context_opened: None,
        }
    }

    #[test]
    fn unchanged_facts_send_nothing() {
        let f = facts();
        assert!(fact_changes(Some(&f), &f).is_empty());
        assert!(!fact_changes(None, &f).is_empty());
    }

    #[test]
    fn a_replaced_menu_closes_the_old_one_before_opening_the_new_one() {
        let base = Instant::now();
        let first = FocusFacts {
            tray_opened: Some(base),
            ..facts()
        };
        let second = FocusFacts {
            tray_opened: Some(base + Duration::from_millis(5)),
            ..facts()
        };
        assert_eq!(
            fact_changes(Some(&first), &second),
            vec![FocusInput::TrayMenuClosed, FocusInput::TrayMenuOpened]
        );
        assert_eq!(
            fact_changes(Some(&second), &facts()),
            vec![FocusInput::TrayMenuClosed]
        );
    }

    #[test]
    fn only_the_changed_surface_is_reported() {
        let before = facts();
        let after = FocusFacts {
            preview_active: true,
            ..facts()
        };
        assert_eq!(
            fact_changes(Some(&before), &after),
            vec![FocusInput::SurfaceActivation {
                surface: FocusSurface::HoverPreview,
                active: true,
            }]
        );
    }
}
